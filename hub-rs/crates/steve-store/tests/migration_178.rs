//! 178: close open unkeyed item-less failure notices (#1125).

use rusqlite::{Connection, params};
use serde_json::json;
use steve_store::{NoPublisher, Store, Views, WS, db};

#[test]
fn migration_178_closes_unkeyed_itemless_failures_idempotently() {
    let migration_sql = include_str!("../migrations/178.sql");
    let before = db::MIGRATIONS
        .iter()
        .position(|sql| *sql == migration_sql)
        .expect("178.sql registered in db::MIGRATIONS");
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("steve_178.sqlite3");
    db::testkit::migrate_to(&path, before).unwrap();

    {
        let c = Connection::open(&path).unwrap();
        c.execute_batch(
            "INSERT INTO workspaces(id,name,created) VALUES('default','Fixture',1);
             INSERT INTO items(id,workspace_id,no,title,bot_id,phase,created,updated)
               VALUES('ST-1','default',1,'Linked item',NULL,'active',1,1);",
        )
        .unwrap();

        let host_meta = json!({
            "notice": {
                "kind": "system",
                "level": "fail",
                "ref": "n_unkeyed_coded",
                "code": "hub.notice.outbox_dead"
            }
        })
        .to_string();
        c.execute(
            "INSERT INTO messages(id,workspace_id,space,author,text,meta,created)
             VALUES('m_host_coded','default','steve','steve','unkeyed dead outbox',?1,100)",
            params![host_meta],
        )
        .unwrap();

        let insert_notice = "INSERT INTO thread_notices
            (id,workspace_id,causal_key,host_message_id,kind,level,item_id,text,code,params,closed_at,closed_by,created)
            VALUES(?1,'default',?2,?3,?4,?5,?6,?7,?8,NULL,?9,?10,?11)";

        // (a) Open unkeyed item-less fail (coded, with main-thread host line) -> closed='cleanup'
        c.execute(
            insert_notice,
            params![
                "n_unkeyed_coded",
                Option::<&str>::None,
                Some("m_host_coded"),
                "system",
                "fail",
                Option::<&str>::None,
                "unkeyed dead outbox",
                Some("hub.notice.outbox_dead"),
                Option::<i64>::None,
                Option::<&str>::None,
                100_i64,
            ],
        )
        .unwrap();

        // (b) Open unkeyed item-less fail (uncoded, blank item_id and whitespace causal_key) -> closed='cleanup'
        c.execute(
            insert_notice,
            params![
                "n_unkeyed_uncoded",
                Some("   "),
                Option::<&str>::None,
                "security",
                "fail",
                Some(""),
                "unkeyed uncoded alert",
                Option::<&str>::None,
                Option::<i64>::None,
                Option::<&str>::None,
                101_i64,
            ],
        )
        .unwrap();

        // (c) Open item-linked fail notice without causal_key -> MUST stay open
        c.execute(
            insert_notice,
            params![
                "n_item_fail",
                Option::<&str>::None,
                Option::<&str>::None,
                "release",
                "fail",
                Some("ST-1"),
                "release failed for ST-1",
                Some("hub.notice.not_released"),
                Option::<i64>::None,
                Option::<&str>::None,
                102_i64,
            ],
        )
        .unwrap();

        // (d1) Open health_watch keyed warn notice -> MUST stay open
        c.execute(
            insert_notice,
            params![
                "n_hw_warn",
                Some("health_watch:disk:local:/"),
                Option::<&str>::None,
                "disk",
                "warn",
                Option::<&str>::None,
                "disk low",
                Some("hub.node.disk_low"),
                Option::<i64>::None,
                Option::<&str>::None,
                103_i64,
            ],
        )
        .unwrap();

        // (d2) Open keyed item-less fail notice -> MUST stay open
        c.execute(
            insert_notice,
            params![
                "n_keyed_fail",
                Some("hub.node.takeover_suspected:n1"),
                Option::<&str>::None,
                "system",
                "fail",
                Option::<&str>::None,
                "takeover suspected",
                Some("hub.node.takeover_suspected"),
                Option::<i64>::None,
                Option::<&str>::None,
                104_i64,
            ],
        )
        .unwrap();

        // (e) Already-closed unkeyed fail notice -> closed_at & closed_by untouched
        c.execute(
            insert_notice,
            params![
                "n_already_closed",
                Option::<&str>::None,
                Option::<&str>::None,
                "system",
                "fail",
                Option::<&str>::None,
                "already dismissed by owner",
                Option::<&str>::None,
                Some(123_456_i64),
                Some("owner"),
                105_i64,
            ],
        )
        .unwrap();
    }

    let store = Store::open(&path, NoPublisher).unwrap();
    assert_eq!(store.schema_compat().unwrap().schema, db::SCHEMA_VERSION);

    let row_state = |id: &str| -> (Option<i64>, Option<String>) {
        let c = Connection::open(&path).unwrap();
        c.query_row(
            "SELECT closed_at, closed_by FROM thread_notices WHERE id = ?1",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap()
    };

    // Row count is preserved (closed, NOT deleted).
    let total_rows: i64 = Connection::open(&path)
        .unwrap()
        .query_row("SELECT count(*) FROM thread_notices", [], |r| r.get(0))
        .unwrap();
    assert_eq!(total_rows, 6);

    let (coded_closed_at, coded_closed_by) = row_state("n_unkeyed_coded");
    assert!(coded_closed_at.is_some());
    assert_eq!(coded_closed_by.as_deref(), Some("cleanup"));

    let (uncoded_closed_at, uncoded_closed_by) = row_state("n_unkeyed_uncoded");
    assert!(uncoded_closed_at.is_some());
    assert_eq!(uncoded_closed_by.as_deref(), Some("cleanup"));

    assert_eq!(row_state("n_item_fail"), (None, None));
    assert_eq!(row_state("n_hw_warn"), (None, None));
    assert_eq!(row_state("n_keyed_fail"), (None, None));
    assert_eq!(
        row_state("n_already_closed"),
        (Some(123_456), Some("owner".to_owned()))
    );

    // Host message projection reflects `closed = true` dynamically once thread_notices is closed.
    let host_view = store
        .read(|r| r.message_views().of(WS, &["m_host_coded".to_owned()]))
        .unwrap();
    let host_meta_out: serde_json::Value = serde_json::to_value(&host_view[0].meta).unwrap();
    assert_eq!(host_meta_out["notice"]["closed"], json!(true));

    // Re-running migration SQL is idempotent (touches 0 rows and preserves timestamps).
    let c = Connection::open(&path).unwrap();
    c.execute_batch(db::MIGRATIONS[before]).unwrap();
    assert_eq!(c.changes(), 0);
    assert_eq!(
        row_state("n_unkeyed_coded"),
        (coded_closed_at, coded_closed_by)
    );
    assert_eq!(
        row_state("n_unkeyed_uncoded"),
        (uncoded_closed_at, uncoded_closed_by)
    );
    assert_eq!(
        row_state("n_already_closed"),
        (Some(123_456), Some("owner".to_owned()))
    );
}
