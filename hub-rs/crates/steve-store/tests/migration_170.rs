//! 170: remove unused workspace settings `lang` and `home`, while preserving unrelated workspace
//! settings (`awayH`, `quiet`, `node.hub_id`) and per-person contact language (`attribute_defs` `ad_lang`).

use rusqlite::Connection;
use serde_json::json;
use steve_store::testkit::SqliteFixtures;
use steve_store::{NoPublisher, Store, db};

mod common;
use common::count;

#[test]
fn migration_170_drops_lang_and_home_settings_and_preserves_other_settings_and_contact_lang() {
    let before = db::MIGRATIONS
        .iter()
        .position(|sql| sql.contains("DELETE FROM settings WHERE key IN ('lang', 'home')"))
        .expect("170.sql workspace lang/home cleanup migration registered");
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("steve_170.sqlite3");
    db::testkit::migrate_to(&path, before).unwrap();

    {
        let c = Connection::open(&path).unwrap();
        c.execute_batch(
            "INSERT INTO workspaces(id,name,created) VALUES('default','Fixture',1),('other','Other',2);
             INSERT INTO settings(workspace_id,key,value,updated) VALUES
               ('default','lang','\"English\"',1),
               ('default','home','\"事项\"',2),
               ('default','awayH','\"8\"',3),
               ('other','lang','\"简体中文\"',4),
               ('other','home','\"待处理\"',5),
               ('other','quiet','\"关闭\"',6),
               ('*','node.hub_id','\"hub_keep_me\"',7);",
        )
        .unwrap();
        // Pre-migration state: retired keys can still be read directly before migration runs.
        assert_eq!(
            count(
                &c,
                "SELECT count(*) FROM settings WHERE key IN ('lang', 'home')"
            ),
            4
        );
    }

    let store = Store::open(&path, NoPublisher).unwrap();
    assert_eq!(store.schema_compat().unwrap().schema, db::SCHEMA_VERSION);

    // Post-migration reads: `lang` and `home` are deleted across all workspaces; unrelated settings stay.
    let default_all = store.settings().all("default").unwrap();
    assert!(!default_all.contains_key("lang"));
    assert!(!default_all.contains_key("home"));
    assert_eq!(default_all.get("awayH"), Some(&json!("8")));

    let other_all = store.settings().all("other").unwrap();
    assert!(!other_all.contains_key("lang"));
    assert!(!other_all.contains_key("home"));
    assert_eq!(other_all.get("quiet"), Some(&json!("关闭")));

    // Post-migration write/read on valid workspace settings continues to work cleanly.
    let mut patch = serde_json::Map::new();
    patch.insert("awayH".into(), json!("2"));
    store.settings().set("default", &patch, "me").unwrap();
    assert_eq!(
        store
            .settings()
            .get("default", "awayH", String::new())
            .unwrap(),
        "2"
    );

    store
        .fixture_write(|c| {
            let compat = db::compat(c)?;
            assert_eq!(
                (compat.schema, compat.min_reader),
                (db::SCHEMA_VERSION, db::SCHEMA_VERSION)
            );
            assert_eq!(
                count(
                    c,
                    "SELECT count(*) FROM settings WHERE key IN ('lang', 'home')"
                ),
                0
            );
            let hub_id: String = c.query_row(
                "SELECT value FROM settings WHERE workspace_id='*' AND key='node.hub_id'",
                [],
                |r| r.get(0),
            )?;
            assert_eq!(hub_id, "\"hub_keep_me\"");
            assert_eq!(
                count(
                    c,
                    "SELECT count(*) FROM attr_defs WHERE id='ad_lang' AND applies='contact' AND key='lang'",
                ),
                1,
                "per-person contact language attribute def must remain intact"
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
