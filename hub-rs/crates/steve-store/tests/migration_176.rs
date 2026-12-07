//! 176: drop workspace `quiet` settings outside allowed schema values (including former "关闭").

use rusqlite::Connection;
use serde_json::json;
use steve_store::testkit::SqliteFixtures;
use steve_store::{NoPublisher, Store, db};

mod common;
use common::count;

#[test]
fn migration_176_drops_invalid_quiet_settings() {
    let before = db::MIGRATIONS
        .iter()
        .position(|sql| sql.contains("WHERE key = 'quiet'"))
        .expect("176.sql invalid quiet cleanup migration registered");
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("steve_176.sqlite3");
    db::testkit::migrate_to(&path, before).unwrap();

    {
        let c = Connection::open(&path).unwrap();
        c.execute_batch(
            "INSERT INTO workspaces(id,name,created) VALUES
               ('default','Default',1),
               ('ws_keep_alt','Keep Alt',2),
               ('ws_keep_off','Keep Off',3),
               ('ws_bad_zh','Bad Chinese',4),
               ('ws_bad_fmt','Bad Format',5),
               ('ws_bad_num','Bad Number',6);
             INSERT INTO settings(workspace_id,key,value,updated) VALUES
               ('default','quiet','\"23:00 – 08:00\"',1),
               ('ws_keep_alt','quiet','\"22:00 – 09:00\"',2),
               ('ws_keep_off','quiet','\"off\"',3),
               ('ws_bad_zh','quiet','\"关闭\"',4),
               ('ws_bad_fmt','quiet','\"not-a-window\"',5),
               ('ws_bad_num','quiet','123',6),
               ('default','archDays','\"关闭\"',7);",
        )
        .unwrap();
        assert_eq!(
            count(&c, "SELECT count(*) FROM settings WHERE key = 'quiet'"),
            6
        );
    }

    let store = Store::open(&path, NoPublisher).unwrap();
    assert_eq!(store.schema_compat().unwrap().schema, db::SCHEMA_VERSION);

    assert_eq!(
        store.settings().all("default").unwrap().get("quiet"),
        Some(&json!("23:00 – 08:00"))
    );
    assert_eq!(
        store.settings().all("ws_keep_alt").unwrap().get("quiet"),
        Some(&json!("22:00 – 09:00"))
    );
    assert_eq!(
        store.settings().all("ws_keep_off").unwrap().get("quiet"),
        Some(&json!("off"))
    );
    for dropped_ws in ["ws_bad_zh", "ws_bad_fmt", "ws_bad_num"] {
        assert!(
            !store
                .settings()
                .all(dropped_ws)
                .unwrap()
                .contains_key("quiet"),
            "invalid quiet setting in {dropped_ws} must be deleted by migration"
        );
    }
    assert_eq!(
        store.settings().all("default").unwrap().get("archDays"),
        Some(&json!("关闭")),
        "unrelated settings keys must remain untouched"
    );

    store
        .fixture_write(|c| {
            let compat = db::compat(c)?;
            assert_eq!(
                (compat.schema, compat.min_reader),
                (db::SCHEMA_VERSION, db::SCHEMA_VERSION)
            );
            assert_eq!(
                count(c, "SELECT count(*) FROM settings WHERE key = 'quiet'"),
                3
            );
            assert_eq!(
                c.query_row("PRAGMA integrity_check", [], |r| r.get::<_, String>(0))?,
                "ok"
            );
            assert_eq!(count(c, "SELECT count(*) FROM pragma_foreign_key_check"), 0);
            Ok(())
        })
        .unwrap();
}
