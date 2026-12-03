//! 161: track explicitly owner-disabled connection capabilities (`connections.disabled_caps`)
//! and perform one-time convergence of pre-existing `ext_ws` / `ext_ws.bot` connector rows.

use rusqlite::Connection;
use steve_store::{NoPublisher, Store, db};

fn row_caps(c: &Connection, id: &str) -> (Vec<String>, Vec<String>) {
    let (caps, disabled): (String, String) = c
        .query_row(
            "SELECT caps, disabled_caps FROM connections WHERE id = ?1",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    (
        serde_json::from_str(&caps).unwrap(),
        serde_json::from_str(&disabled).unwrap(),
    )
}

#[test]
fn migration_161_converges_pre_023_calendar_connectors_and_preserves_explicit_opt_outs() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("store_161.sqlite3");
    db::testkit::migrate_to(&path, 160).unwrap();

    {
        let c = Connection::open(&path).unwrap();
        c.execute_batch(
            "INSERT INTO workspaces(id,name,created) VALUES ('default','Default',1);
             INSERT INTO parties(id,workspace_id,type,name,status,source,created_by,created,updated)
               VALUES ('p_me','default','contact','Owner','active','me','u1',1,1);
             INSERT INTO accounts(id,workspace_id,system_id,family,party_id,kind,handle,handle_display,source,created,updated) VALUES
               ('acc_v22','default','ext_ws','other','p_me','personal','h1','h1','connect',1,1),
               ('acc_v22_noflag','default','ext_ws','other','p_me','personal','h2','h2','connect',2,2),
               ('acc_optout','default','ext_ws','other','p_me','personal','h3','h3','connect',3,3),
               ('acc_all_off','default','ext_ws','other','p_me','personal','h4','h4','connect',4,4),
               ('acc_write_off','default','ext_ws','other','p_me','personal','h5','h5','connect',5,5),
               ('acc_im','default','ext_ws','other','p_me','personal','h6','h6','connect',6,6);",
        )
        .unwrap();

        let cal_cfg = serde_json::json!({
            "platform": "feishu",
            "plugin_id": "openlark-connector",
            "channel_messaging": false,
            "connector": {
                "version": 2,
                "id": "openlark-connector",
                "profiles": [
                    { "id": "calendar.v1", "caps": ["cal.read"], "features": ["instances"] }
                ]
            }
        });
        let cal_cfg_no_flag = serde_json::json!({
            "platform": "feishu",
            "connector": {
                "version": 2,
                "id": "openlark-connector",
                "profiles": [
                    { "id": "calendar.v1", "caps": [], "features": ["changes"] }
                ]
            }
        });
        let write_op_cfg = serde_json::json!({
            "channel_messaging": false,
            "connector": {
                "version": 2,
                "id": "docs-writer",
                "operations": [
                    {
                        "name": "edit_doc",
                        "description": "Edit doc",
                        "capability": "write",
                        "bindings": { "doc_id": "reference" },
                        "inputSchema": {
                            "type": "object",
                            "properties": { "doc_id": { "type": "string" } },
                            "required": ["doc_id"],
                            "additionalProperties": false
                        },
                        "annotations": {
                            "readOnlyHint": false,
                            "steve": { "resources": ["document"], "asYou": false }
                        }
                    }
                ]
            }
        });
        let im_cfg = serde_json::json!({
            "platform": "feishu",
            "plugin_id": "openlark",
            "channel_messaging": true
        });

        let insert_conn = |id: &str, acc: &str, caps: &str, cfg: &serde_json::Value| {
            c.execute(
                "INSERT INTO connections
                 (id,workspace_id,account_id,adapter,auth,granted_scopes,caps,status,health,config,created_by,revision,created,updated)
                 VALUES (?1,'default',?2,'ext_ws','credential','[]',?3,'ok','{}',?4,'u1',1,1,1)",
                rusqlite::params![id, acc, caps, cfg.to_string()],
            )
            .unwrap();
        };

        // 1. Exact v0.22 production shape: stored caps still have stale msg.send_as_user and lack cal.read.
        insert_conn(
            "con_v22",
            "acc_v22",
            r#"["msg.receive","msg.send_as_user"]"#,
            &cal_cfg,
        );
        c.execute(
            "INSERT INTO audit(workspace_id,ts,actor,action,target,detail)
             VALUES('default',10,'u1','connection.create','con_v22',?1)",
            [r#"{"adapter":"ext_ws","caps":["msg.receive","msg.send_as_user"]}"#],
        )
        .unwrap();

        // 2. Pre-0.23 calendar connector without channel_messaging flag and empty profile.caps.
        insert_conn(
            "con_v22_noflag",
            "acc_v22_noflag",
            r#"["msg.receive","msg.send_as_user"]"#,
            &cal_cfg_no_flag,
        );

        // 3. v0.23.0 calendar connector where owner previously had cal.read enabled and explicitly patched it off.
        insert_conn("con_optout", "acc_optout", r#"["msg.receive"]"#, &cal_cfg);
        c.execute(
            "INSERT INTO audit(workspace_id,ts,actor,action,target,detail) VALUES
             ('default',10,'u1','connection.create','con_optout','{\"adapter\":\"ext_ws\",\"caps\":[\"msg.receive\",\"cal.read\"]}'),
             ('default',20,'u1','connection.patch','con_optout','{\"status\":\"ok\",\"caps\":[\"msg.receive\"]}')",
            [],
        )
        .unwrap();

        // 4. v0.23.0 calendar connector where owner explicitly turned ALL caps off.
        insert_conn("con_all_off", "acc_all_off", r#"[]"#, &cal_cfg);
        c.execute(
            "INSERT INTO audit(workspace_id,ts,actor,action,target,detail) VALUES
             ('default',10,'u1','connection.create','con_all_off','{\"adapter\":\"ext_ws\",\"caps\":[\"msg.receive\",\"cal.read\"]}'),
             ('default',20,'u1','connection.patch','con_all_off','{\"status\":\"ok\",\"caps\":[]}')",
            [],
        )
        .unwrap();

        // 5. Write-op connector where owner kept msg.send_as_user off: must NOT auto-enable write cap.
        insert_conn(
            "con_write_off",
            "acc_write_off",
            r#"["msg.receive"]"#,
            &write_op_cfg,
        );

        // 6. Pure messaging bridge: untouched.
        insert_conn(
            "con_im",
            "acc_im",
            r#"["msg.receive","msg.send_as_user"]"#,
            &im_cfg,
        );
    }

    // Upgrade via Store::open (runs migration 161 atomically) and verify idempotence.
    let store = Store::open(&path, NoPublisher).unwrap();
    assert_eq!(store.schema_compat().unwrap().schema, db::SCHEMA_VERSION);
    drop(store);
    let _store2 = Store::open(&path, NoPublisher).unwrap();

    let c = Connection::open(&path).unwrap();
    assert_eq!(
        row_caps(&c, "con_v22"),
        (
            vec!["msg.receive".to_string(), "cal.read".to_string()],
            Vec::<String>::new(),
        ),
        "0.22 calendar connector must enable cal.read and prune unavailable msg.send_as_user"
    );
    assert_eq!(
        row_caps(&c, "con_v22_noflag"),
        (
            vec!["msg.receive".to_string(), "cal.read".to_string()],
            Vec::<String>::new(),
        ),
        "0.22 calendar connector without channel_messaging flag must enable cal.read and prune msg.send_as_user"
    );
    assert_eq!(
        row_caps(&c, "con_optout"),
        (
            vec!["msg.receive".to_string()],
            vec!["cal.read".to_string()]
        ),
        "owner explicit cal.read opt-out on 0.23.0 must be preserved in disabled_caps"
    );
    assert_eq!(
        row_caps(&c, "con_all_off"),
        (
            Vec::<String>::new(),
            vec!["cal.read".to_string(), "msg.receive".to_string()],
        ),
        "explicit all-caps-off must record available caps in disabled_caps"
    );
    assert_eq!(
        row_caps(&c, "con_write_off"),
        (vec!["msg.receive".to_string()], Vec::<String>::new()),
        "write capability must never be auto-enabled"
    );
    assert_eq!(
        row_caps(&c, "con_im"),
        (
            vec!["msg.receive".to_string(), "msg.send_as_user".to_string()],
            Vec::<String>::new(),
        ),
        "pure messaging bridge must retain its capabilities"
    );
}
