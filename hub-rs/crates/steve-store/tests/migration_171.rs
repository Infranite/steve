//! Retire server-stored `settings['reduceMotion']` (now device-local in Web) and initialize
//! workspace-level `settings['stats.timezone']` from each workspace's primary owner `users.timezone`
//! without triggering a full stats rebuild.

use rusqlite::Connection;
use steve_store::statistics::{StatRebuilds, StatsSettings};
use steve_store::{NewWorkspace, NoPublisher, Store, TimezoneSettings, db};

fn raw_setting(c: &Connection, ws: &str, key: &str) -> Option<String> {
    c.query_row(
        "SELECT value FROM settings WHERE workspace_id = ?1 AND key = ?2",
        [ws, key],
        |r| r.get(0),
    )
    .ok()
}

fn count(c: &Connection, sql: &str) -> i64 {
    c.query_row(sql, [], |r| r.get(0)).unwrap()
}

#[test]
fn migration_drops_reduce_motion_and_backfills_workspace_stats_timezone_without_rebuild() {
    let idx = db::MIGRATIONS
        .iter()
        .position(|sql| sql.contains("DELETE FROM settings WHERE key = 'reduceMotion'"))
        .expect("migration for reduceMotion removal and stats.timezone backfill");

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("store.sqlite3");
    db::testkit::migrate_to(&path, idx).unwrap();

    let c = Connection::open(&path).unwrap();
    c.execute_batch(
        "INSERT INTO workspaces(id, name, created) VALUES
           ('ws_explicit', 'Explicit Owner TZ', 1),
           ('ws_explicit_utc', 'Explicit UTC Owner', 2),
           ('ws_unset', 'Unset Owner TZ', 3),
           ('ws_two_owners_primary_unset', 'Two Owners Primary NULL', 4),
           ('ws_two_owners_primary_set', 'Two Owners Primary Set', 5),
           ('ws_tied_created', 'Tied Owner Created', 6),
           ('ws_no_owner', 'Member Only', 7),
           ('ws_existing_stats_tz', 'Already Has Stats TZ', 8);

         INSERT INTO users(id, workspace_id, subject, name, role, created, timezone) VALUES
           ('u_shanghai', 'ws_explicit', 's1', 'Shanghai Owner', 'owner', 1, 'Asia/Shanghai'),
           ('u_utc', 'ws_explicit_utc', 's2', 'UTC Owner', 'owner', 2, 'UTC'),
           ('u_null', 'ws_unset', 's3', 'Null Owner', 'owner', 3, NULL),
           ('u_p_null', 'ws_two_owners_primary_unset', 's4', 'Primary Null', 'owner', 4, NULL),
           ('u_s_ny', 'ws_two_owners_primary_unset', 's5', 'Second NY', 'owner', 5, 'America/New_York'),
           ('u_p_tokyo', 'ws_two_owners_primary_set', 's6', 'Primary Tokyo', 'owner', 6, 'Asia/Tokyo'),
           ('u_s_paris', 'ws_two_owners_primary_set', 's7', 'Second Paris', 'owner', 7, 'Europe/Paris'),
           ('u_b', 'ws_tied_created', 's8', 'Tied B', 'owner', 8, 'America/Chicago'),
           ('u_a', 'ws_tied_created', 's9', 'Tied A', 'owner', 9, 'Europe/London'),
           ('u_member', 'ws_no_owner', 's10', 'Member Seoul', 'member', 10, 'Asia/Seoul'),
           ('u_existing', 'ws_existing_stats_tz', 's11', 'Existing', 'owner', 11, 'Asia/Shanghai');

         INSERT INTO workspace_members(workspace_id, user_id, role, created) VALUES
           ('ws_explicit', 'u_shanghai', 'owner', 10),
           ('ws_explicit_utc', 'u_utc', 'owner', 10),
           ('ws_unset', 'u_null', 'owner', 10),
           ('ws_two_owners_primary_unset', 'u_p_null', 'owner', 10),
           ('ws_two_owners_primary_unset', 'u_s_ny', 'owner', 20),
           ('ws_two_owners_primary_set', 'u_p_tokyo', 'owner', 10),
           ('ws_two_owners_primary_set', 'u_s_paris', 'owner', 20),
           ('ws_tied_created', 'u_b', 'owner', 10),
           ('ws_tied_created', 'u_a', 'owner', 10),
           ('ws_no_owner', 'u_member', 'member', 10),
           ('ws_existing_stats_tz', 'u_existing', 'owner', 10);

         INSERT INTO settings(workspace_id, key, value, updated) VALUES
           ('ws_explicit', 'reduceMotion', '\"开\"', 100),
           ('ws_explicit', 'archDays', '\"30\"', 100),
           ('ws_explicit_utc', 'reduceMotion', '\"关\"', 100),
           ('ws_existing_stats_tz', 'stats.timezone', '\"Australia/Sydney\"', 50);",
    )
    .unwrap();

    // Verify pre-migration rows exist as expected before applying the new migration.
    assert_eq!(
        count(
            &c,
            "SELECT count(*) FROM settings WHERE key = 'reduceMotion'"
        ),
        2
    );
    assert_eq!(count(&c, "SELECT count(*) FROM stat_rebuild_pending"), 0);

    db::migrate(&c).unwrap();
    // Re-running the SQL directly must remain idempotent.
    c.execute_batch(db::MIGRATIONS[idx]).unwrap();
    assert_eq!(db::compat(&c).unwrap().schema, db::SCHEMA_VERSION);

    // 1) All persisted `reduceMotion` rows deleted; unrelated settings preserved.
    assert_eq!(
        count(
            &c,
            "SELECT count(*) FROM settings WHERE key = 'reduceMotion'"
        ),
        0
    );
    assert_eq!(
        raw_setting(&c, "ws_explicit", "archDays").as_deref(),
        Some("\"30\"")
    );

    // 2) Workspace `stats.timezone` initialized iff earliest primary owner had an explicit zone.
    assert_eq!(
        raw_setting(&c, "ws_explicit", "stats.timezone").as_deref(),
        Some("\"Asia/Shanghai\"")
    );
    assert_eq!(
        raw_setting(&c, "ws_explicit_utc", "stats.timezone").as_deref(),
        Some("\"UTC\"")
    );
    assert_eq!(raw_setting(&c, "ws_unset", "stats.timezone"), None);
    assert_eq!(
        raw_setting(&c, "ws_two_owners_primary_unset", "stats.timezone"),
        None
    );
    assert_eq!(
        raw_setting(&c, "ws_two_owners_primary_set", "stats.timezone").as_deref(),
        Some("\"Asia/Tokyo\"")
    );
    assert_eq!(
        raw_setting(&c, "ws_tied_created", "stats.timezone").as_deref(),
        Some("\"Europe/London\"")
    );
    assert_eq!(raw_setting(&c, "ws_no_owner", "stats.timezone"), None);
    assert_eq!(
        raw_setting(&c, "ws_existing_stats_tz", "stats.timezone").as_deref(),
        Some("\"Australia/Sydney\"")
    );

    // 3) No full stats rebuild triggered and zero foreign-key violations.
    assert_eq!(count(&c, "SELECT count(*) FROM stat_rebuild_pending"), 0);
    assert_eq!(
        count(&c, "SELECT count(*) FROM pragma_foreign_key_check"),
        0
    );
    drop(c);

    // 4) Typed StatsSettings reads match and newly created workspaces inherit creator's timezone.
    let store = Store::open(&path, NoPublisher).unwrap();
    store.ensure_workspace().unwrap();
    store
        .read::<_, steve_store::StoreError>(|r| {
            assert_eq!(
                StatsSettings(r).timezone("ws_explicit")?.as_deref(),
                Some("Asia/Shanghai")
            );
            assert_eq!(
                StatsSettings(r).timezone("ws_explicit_utc")?.as_deref(),
                Some("UTC")
            );
            assert_eq!(StatsSettings(r).timezone("ws_unset")?, None);
            assert_eq!(
                StatsSettings(r).timezone("ws_two_owners_primary_unset")?,
                None
            );
            assert_eq!(
                StatsSettings(r)
                    .timezone("ws_two_owners_primary_set")?
                    .as_deref(),
                Some("Asia/Tokyo")
            );
            assert_eq!(
                StatsSettings(r)
                    .timezone("ws_existing_stats_tz")?
                    .as_deref(),
                Some("Australia/Sydney")
            );
            assert!(StatRebuilds(r).pending()?.is_empty());
            Ok(())
        })
        .unwrap();

    // Creator with explicit timezone -> copied to new workspace; stays independent when user changes theirs.
    let creator_set = store
        .users()
        .create("sub-set", "Creator Set", None, "member")
        .unwrap();
    store
        .write::<_, steve_store::StoreError>(|w| {
            TimezoneSettings(w).set_user(&creator_set, Some("America/New_York"))
        })
        .unwrap();
    let ws_new_set = store
        .workspaces()
        .create(
            &NewWorkspace {
                name: "Inherited NY".into(),
                description: None,
                item_prefix: None,
            },
            &creator_set,
        )
        .unwrap();
    store
        .write::<_, steve_store::StoreError>(|w| {
            TimezoneSettings(w).set_user(&creator_set, Some("Europe/Berlin"))
        })
        .unwrap();
    store
        .read::<_, steve_store::StoreError>(|r| {
            assert_eq!(
                StatsSettings(r).timezone(&ws_new_set.id)?.as_deref(),
                Some("America/New_York")
            );
            Ok(())
        })
        .unwrap();

    // Creator with explicit UTC -> copied cleanly as "UTC".
    let creator_utc = store
        .users()
        .create("sub-utc", "Creator UTC", None, "member")
        .unwrap();
    store
        .write::<_, steve_store::StoreError>(|w| {
            TimezoneSettings(w).set_user(&creator_utc, Some("UTC"))
        })
        .unwrap();
    let ws_new_utc = store
        .workspaces()
        .create(
            &NewWorkspace {
                name: "Inherited UTC".into(),
                description: None,
                item_prefix: None,
            },
            &creator_utc,
        )
        .unwrap();
    store
        .read::<_, steve_store::StoreError>(|r| {
            assert_eq!(
                StatsSettings(r).timezone(&ws_new_utc.id)?.as_deref(),
                Some("UTC")
            );
            Ok(())
        })
        .unwrap();

    // Creator with NULL timezone -> new workspace stays unset (follows Hub zone).
    let creator_unset = store
        .users()
        .create("sub-unset", "Creator Unset", None, "member")
        .unwrap();
    let ws_new_unset = store
        .workspaces()
        .create(
            &NewWorkspace {
                name: "Inherited Hub".into(),
                description: None,
                item_prefix: None,
            },
            &creator_unset,
        )
        .unwrap();
    store
        .read::<_, steve_store::StoreError>(|r| {
            assert_eq!(StatsSettings(r).timezone(&ws_new_unset.id)?, None);
            Ok(())
        })
        .unwrap();
}
