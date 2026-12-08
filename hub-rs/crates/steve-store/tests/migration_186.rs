//! 186: `profile_facts` and `profile_source_exclusions` tables (#1208).

use rusqlite::{Connection, params};
use steve_store::{NoPublisher, Store, db};

#[test]
fn migration_186_creates_profile_facts_and_source_exclusions() {
    let migration_sql = include_str!("../migrations/186.sql");
    let before = db::MIGRATIONS
        .iter()
        .position(|sql| *sql == migration_sql)
        .expect("186.sql registered in db::MIGRATIONS");
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("steve_186.sqlite3");
    db::testkit::migrate_to(&path, before).unwrap();

    let store = Store::open(&path, NoPublisher).unwrap();
    assert_eq!(store.schema_compat().unwrap().schema, db::SCHEMA_VERSION);
    drop(store);

    let c = Connection::open(&path).unwrap();

    // Valid row in `profile_facts`.
    c.execute(
        "INSERT INTO profile_facts(workspace_id,user_id,field,origin_class,value_json,computed_at,sample_days,updated_at)
         VALUES('default','u_1','online_hours','computed','{\"weekdays\":null,\"weekends\":null,\"weekday_active_days\":0,\"weekend_active_days\":0,\"total_active_days\":9}',1000,9,1000)",
        [],
    )
    .unwrap();

    // CHECK constraints must reject unknown fields, origins, and negative sample_days.
    assert!(
        c.execute(
            "INSERT INTO profile_facts(workspace_id,user_id,field,origin_class,value_json,computed_at,sample_days,updated_at)
             VALUES('default','u_1','unknown_field','computed','{}',1000,0,1000)",
            [],
        )
        .is_err()
    );
    assert!(
        c.execute(
            "INSERT INTO profile_facts(workspace_id,user_id,field,origin_class,value_json,computed_at,sample_days,updated_at)
             VALUES('default','u_1','languages','bogus_origin','[]',1000,0,1000)",
            [],
        )
        .is_err()
    );
    assert!(
        c.execute(
            "INSERT INTO profile_facts(workspace_id,user_id,field,origin_class,value_json,computed_at,sample_days,updated_at)
             VALUES('default','u_1','languages','computed','[]',1000,-1,1000)",
            [],
        )
        .is_err()
    );

    // Valid exclusion & CHECK constraint on `source_kind`.
    c.execute(
        "INSERT INTO profile_source_exclusions(workspace_id,user_id,source_kind,source_id,created_at)
         VALUES('default','u_1','channel_space','sp_1',1000)",
        [],
    )
    .unwrap();
    assert!(
        c.execute(
            "INSERT INTO profile_source_exclusions(workspace_id,user_id,source_kind,source_id,created_at)
             VALUES('default','u_1','invalid_kind','sp_1',1000)",
            [],
        )
        .is_err()
    );
    // Reopening is idempotent.
    let store2 = Store::open(&path, NoPublisher).unwrap();
    drop(store2);
    let c2 = Connection::open(&path).unwrap();
    assert_eq!(
        c2.query_row(
            "SELECT sample_days FROM profile_facts WHERE workspace_id=?1 AND user_id=?2 AND field='online_hours'",
            params!["default", "u_1"],
            |row| row.get::<_, i64>(0),
        )
        .unwrap(),
        9
    );
}
