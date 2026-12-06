//! Per-member `awayH` and `notifySeen` storage (`member_settings`), backfill from workspace-level
//! `settings` rows, and deletion of the retired workspace-level keys.

use rusqlite::{Connection, OpenFlags};
use steve_store::testkit::SqliteFixtures;
use steve_store::{MemberSettings, NoPublisher, Store, StoreError, db};

fn count(c: &Connection, sql: &str) -> i64 {
    c.query_row(sql, [], |r| r.get(0)).unwrap()
}

#[test]
fn migration_moves_workspace_away_and_notify_seen_to_members_and_deletes_legacy_keys() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("store.sqlite3");

    let target = db::MIGRATIONS
        .iter()
        .position(|sql| sql.contains("CREATE TABLE member_settings"))
        .expect("member_settings migration must exist");
    db::testkit::migrate_to(&path, target).unwrap();

    let c = Connection::open(&path).unwrap();
    c.execute_batch(
        "INSERT INTO workspaces(id,name,created) VALUES
           ('default','Personal',1),
           ('ws2','Team',2),
           ('ws3','Corrupt',3),
           ('ws4','Empty',4);
         INSERT INTO users(id,workspace_id,subject,name,role,created) VALUES
           ('u_alice','default','sub_a','Alice','owner',10),
           ('u_bob','default','sub_b','Bob','member',20),
           ('u_carol','ws3','sub_c','Carol','owner',30);
         INSERT INTO workspace_members(workspace_id,user_id,role,created) VALUES
           ('default','u_alice','owner',10),
           ('default','u_bob','member',20),
           ('ws2','u_alice','member',25),
           ('ws3','u_carol','owner',30);
         -- Workspace 1: standard JSON-encoded string awayH + numeric notifySeen + unrelated key
         INSERT INTO settings(workspace_id,key,value,updated) VALUES
           ('default','awayH','\"8\"',100),
           ('default','notifySeen','1795000000123',200),
           ('default','archDays','\"7\"',150);
         -- Workspace 2: bare scalar awayH + JSON-quoted notifySeen for shared user u_alice
         INSERT INTO settings(workspace_id,key,value,updated) VALUES
           ('ws2','awayH','2',110),
           ('ws2','notifySeen','\"1795000000456\"',210);
         -- Workspace 3: corrupt awayH and non-numeric notifySeen fall back safely to NULL / 0
         INSERT INTO settings(workspace_id,key,value,updated) VALUES
           ('ws3','awayH','\"99\"',120),
           ('ws3','notifySeen','\"123abc\"',220);
         -- Workspace 4: zero members, legacy rows still deleted cleanly without FK violation
         INSERT INTO settings(workspace_id,key,value,updated) VALUES
           ('ws4','awayH','\"0\"',130),
           ('ws4','notifySeen','9999',230);",
    )
    .unwrap();
    drop(c);

    // Upgrade via Store::open and verify idempotent reopen + zero foreign-key violations.
    let store = Store::open(&path, NoPublisher).unwrap();
    store
        .read(|r| {
            let mut ms = MemberSettings(r);
            assert_eq!(ms.away_hours("default", "u_alice")?.as_deref(), Some("8"));
            assert_eq!(ms.notify_seen_at("default", "u_alice")?, 1_795_000_000_123);
            assert_eq!(ms.away_hours("default", "u_bob")?.as_deref(), Some("8"));
            assert_eq!(ms.notify_seen_at("default", "u_bob")?, 1_795_000_000_123);

            assert_eq!(ms.away_hours("ws2", "u_alice")?.as_deref(), Some("2"));
            assert_eq!(ms.notify_seen_at("ws2", "u_alice")?, 1_795_000_000_456);

            assert_eq!(ms.away_hours("ws3", "u_carol")?, None);
            assert_eq!(ms.notify_seen_at("ws3", "u_carol")?, 0);
            Ok::<_, StoreError>(())
        })
        .unwrap();

    // Legacy keys are deleted from `settings`; unrelated keys stay intact.
    store
        .fixture_read(|c| {
            assert_eq!(
                count(
                    c,
                    "SELECT count(*) FROM settings WHERE key IN ('awayH', 'notifySeen')"
                ),
                0
            );
            assert_eq!(count(c, "SELECT count(*) FROM pragma_foreign_key_check"), 0);
            assert_eq!(count(c, "SELECT count(*) FROM member_settings"), 4);

            let plan: String = c.query_row(
                "EXPLAIN QUERY PLAN SELECT away_hours, notify_seen_at FROM member_settings WHERE workspace_id = ?1 AND user_id = ?2",
                ["default", "u_alice"],
                |r| r.get(3),
            )?;
            assert!(
                plan.contains("SEARCH") && !plan.contains("SCAN"),
                "expected PK index search plan, got: {plan}"
            );
            Ok::<_, StoreError>(())
        })
        .unwrap();
    assert_eq!(
        store
            .settings()
            .get("default", "archDays", String::new())
            .unwrap(),
        "7"
    );

    // Per-member mutations are independent, preserve sibling columns, enforce monotonicity, and
    // honor validation + ON DELETE CASCADE.
    store
        .write(|w| {
            let mut ms = MemberSettings(w);
            ms.set_away_hours("default", "u_alice", "0", 500)?;
            assert_eq!(ms.notify_seen_at("default", "u_alice")?, 1_795_000_000_123);
            assert_eq!(ms.away_hours("default", "u_bob")?.as_deref(), Some("8"));

            let regressed = ms.mark_notify_seen("default", "u_alice", 100, 501)?;
            assert_eq!(regressed, (1_795_000_000_123, false));
            let unchanged = ms.mark_notify_seen("default", "u_alice", 1_795_000_000_123, 501)?;
            assert_eq!(unchanged, (1_795_000_000_123, false));
            let advanced = ms.mark_notify_seen("default", "u_alice", 1_800_000_000_000, 502)?;
            assert_eq!(advanced, (1_800_000_000_000, true));
            assert_eq!(ms.notify_seen_at("default", "u_bob")?, 1_795_000_000_123);
            Ok::<_, StoreError>(())
        })
        .unwrap();

    assert!(
        store
            .write(|w| MemberSettings(w).set_away_hours("default", "u_alice", "12", 503))
            .is_err()
    );
    assert!(
        store
            .write(|w| MemberSettings(w).mark_notify_seen("default", "u_alice", -1, 504))
            .is_err()
    );

    store
        .fixture_write(|c| {
            c.execute(
                "DELETE FROM workspace_members WHERE workspace_id = 'default' AND user_id = 'u_bob'",
                [],
            )?;
            assert_eq!(
                count(
                    c,
                    "SELECT count(*) FROM member_settings WHERE workspace_id = 'default' AND user_id = 'u_bob'"
                ),
                0
            );
            assert_eq!(
                count(
                    c,
                    "SELECT count(*) FROM member_settings WHERE workspace_id = 'default' AND user_id = 'u_alice'"
                ),
                1
            );
            c.execute(
                "INSERT INTO thread_notices(id,workspace_id,kind,level,text,created)
                 VALUES ('tn_old','default','system','info','Legacy notice before rejoin',1800000000000)",
                [],
            )?;
            Ok::<_, StoreError>(())
        })
        .unwrap();

    // Re-adding a removed member via Members::add resets away_hours to None and seeds
    // notify_seen_at at rejoin_ts so historical notices before rejoin do not flood unread.
    let rejoin_ts = 1_800_000_050_000_i64;
    store
        .write(|w| steve_store::Members::new(w).add("default", "u_bob", "member", rejoin_ts))
        .unwrap();
    store
        .read(|r| {
            let mut ms = MemberSettings(r);
            assert_eq!(ms.away_hours("default", "u_bob")?, None);
            assert_eq!(ms.notify_seen_at("default", "u_bob")?, rejoin_ts);
            Ok::<_, StoreError>(())
        })
        .unwrap();
    store
        .fixture_read(|c| {
            let unread: i64 = c.query_row(
                "SELECT count(*) FROM thread_notices
                 WHERE workspace_id = 'default'
                   AND created > (SELECT notify_seen_at FROM member_settings WHERE workspace_id = 'default' AND user_id = 'u_bob')",
                [],
                |r| r.get(0),
            )?;
            assert_eq!(unread, 0);
            Ok::<_, StoreError>(())
        })
        .unwrap();

    drop(store);
    let ro = Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    db::migrate(&ro).unwrap();
    drop(ro);
    let reopened = Store::open(&path, NoPublisher).unwrap();
    reopened
        .read(|r| {
            let mut ms = MemberSettings(r);
            assert_eq!(ms.away_hours("default", "u_alice")?.as_deref(), Some("0"));
            assert_eq!(ms.notify_seen_at("default", "u_alice")?, 1_800_000_000_000);
            assert_eq!(ms.away_hours("default", "u_bob")?, None);
            assert_eq!(ms.notify_seen_at("default", "u_bob")?, rejoin_ts);
            Ok::<_, StoreError>(())
        })
        .unwrap();
}
