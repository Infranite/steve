//! 180: routine Bot action pre-authorization switches and durable plugin_install decision effects (#946).

use rusqlite::{Connection, params};
use steve_store::{NoPublisher, Store, approval, db};

#[test]
fn migration_180_adds_preauth_defaults_and_plugin_install_effects_table() {
    let migration_sql = include_str!("../migrations/180.sql");
    let before = db::MIGRATIONS
        .iter()
        .position(|sql| *sql == migration_sql)
        .expect("180.sql registered in db::MIGRATIONS");
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("steve_180.sqlite3");
    db::testkit::migrate_to(&path, before).unwrap();

    {
        let c = Connection::open(&path).unwrap();
        c.execute_batch(
            "INSERT INTO workspaces(id,name,created)
               VALUES('default','Fixture',1),('ws_auto','Auto WS',1);
             INSERT INTO approval_policies(workspace_id,mode,revision,actor)
               VALUES('default','ask',3,'usr_owner'),
                     ('ws_auto','auto',1,'usr_owner');",
        )
        .unwrap();
    }

    let store = Store::open(&path, NoPublisher).unwrap();
    assert_eq!(store.schema_compat().unwrap().schema, db::SCHEMA_VERSION);

    // Existing rows receive default `1` (enabled) on all three routine pre-authorization switches.
    let (default_policy, auto_policy) = store
        .read(|r| {
            Ok::<_, steve_store::StoreError>((
                approval::policy(r, "default")?,
                approval::policy(r, "ws_auto")?,
            ))
        })
        .unwrap();
    assert_eq!(default_policy.revision, 3);
    assert!(default_policy.preauthorized.public_repo_push);
    assert!(default_policy.preauthorized.plugin_repo_merge);
    assert!(default_policy.preauthorized.plugin_install);
    assert_eq!(auto_policy.revision, 1);
    assert!(auto_policy.preauthorized.public_repo_push);
    assert!(auto_policy.preauthorized.plugin_repo_merge);
    assert!(auto_policy.preauthorized.plugin_install);
    drop(store);

    // Verify table, CHECK constraints, and covering index exist.
    {
        let c = Connection::open(&path).unwrap();
        let idx_count: i64 = c
            .query_row(
                "SELECT count(*) FROM sqlite_master WHERE type = 'index' AND name = 'idx_plugin_install_effects_state'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(idx_count, 1);

        c.execute_batch(
            "INSERT INTO items(id,workspace_id,no,title,bot_id,phase,created,updated)
               VALUES('ST-1','default',1,'Item',NULL,'active',1,1);
             INSERT INTO decisions(id,workspace_id,kind,subject_type,subject_id,item_id,question,status,requested_by,created,resolved)
               VALUES('dec_1','default','approve','plugin_install','plug_1','ST-1','Install plugin?','resolved','steve',1,2);",
        )
        .unwrap();
        c.execute(
            "INSERT INTO plugin_install_effects(decision_id,workspace_id,choice,state,attempts,error,created,updated)
             VALUES(?1,?2,?3,'pending',0,NULL,10,10)",
            params!["dec_1", "default", "yes"],
        )
        .unwrap();
        let err = c
            .execute(
                "INSERT INTO plugin_install_effects(decision_id,workspace_id,choice,state,attempts,error,created,updated)
                 VALUES('dec_1','default','yes','bogus',0,NULL,10,10)",
                [],
            )
            .unwrap_err();
        assert!(
            err.to_string().contains("CHECK constraint"),
            "unexpected error for invalid state: {err}"
        );
    }

    // Reopening Store is idempotent and preserves existing data.
    let reopened = Store::open(&path, NoPublisher).unwrap();
    assert_eq!(reopened.schema_compat().unwrap().schema, db::SCHEMA_VERSION);
    let reopened_policy = reopened
        .read(|r| approval::policy(r, "default"))
        .unwrap();
    assert_eq!(reopened_policy, default_policy);
}
