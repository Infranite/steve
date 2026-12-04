//! 165: strip stale WebSocket transport keys (`url`, `pin`) from `ext_ws` / `ext_ws.bot`
//! connections whose active Vault credential uses a Unix socket (`socket_path` without `token`),
//! while leaving remote WebSocket connections, pre-v2 token connections, deleted credentials,
//! mixed credentials, and unrelated adapters untouched.

use rusqlite::{Connection, params};
use serde_json::json;
use steve_store::{NoPublisher, Store, db};

#[test]
fn migration_165_strips_stale_ws_transport_keys_only_from_socket_ext_ws_connections() {
    let before = db::MIGRATIONS
        .iter()
        .position(|sql| sql.contains("json_remove(config, '$.url', '$.pin')"))
        .expect("165.sql ext_ws transport key cleanup migration registered");
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("steve_165.sqlite3");
    db::testkit::migrate_to(&path, before).unwrap();

    {
        let c = Connection::open(&path).unwrap();
        c.execute_batch(
            "INSERT INTO workspaces(id,name,created) VALUES('default','Fixture',1);
             INSERT INTO parties(id,workspace_id,type,name,status,source,created_by,created,updated)
               VALUES('p_me','default','contact','Owner','active','me','u1',1,1);
             INSERT INTO vaults(id,workspace_id,name,scope,created)
               VALUES('v_sys','default','System','system',1);
             INSERT INTO accounts(id,workspace_id,system_id,family,party_id,kind,handle,handle_display,source,created,updated) VALUES
               ('a_dirty_self','default','ext_ws','ext_ws','p_me','personal','h1','h1','connect',1,1),
               ('a_dirty_bot','default','ext_ws','ext_ws','p_me','app_bot','h2','h2','connect',2,2),
               ('a_pin_only','default','ext_ws','ext_ws','p_me','personal','h3','h3','connect',3,3),
               ('a_null_url','default','ext_ws','ext_ws','p_me','personal','h4','h4','connect',4,4),
               ('a_remote_ws','default','ext_ws','ext_ws','p_me','personal','h5','h5','connect',5,5),
               ('a_v1_plugin','default','ext_ws','ext_ws','p_me','personal','h6','h6','connect',6,6),
               ('a_clean_v2','default','ext_ws','ext_ws','p_me','personal','h7','h7','connect',7,7),
               ('a_mixed','default','ext_ws','ext_ws','p_me','personal','h8','h8','connect',8,8),
               ('a_deleted','default','ext_ws','ext_ws','p_me','personal','h9','h9','connect',9,9),
               ('a_other','default','ics','calendar','p_me','personal','h10','h10','connect',10,10);",
        )
        .unwrap();

        let insert_cred = |id: &str, status: &str| {
            c.execute(
                "INSERT INTO vault_items(id,workspace_id,vault_id,template,title,sensitivity,status,created_by,created,updated)
                 VALUES(?1,'default','v_sys','connection_credential','cred','high',?2,'u1',1,1)",
                params![id, status],
            )
            .unwrap();
        };
        let insert_secret = |fid: &str, item_id: &str, label: &str| {
            c.execute(
                "INSERT INTO vault_fields(id,workspace_id,item_id,label,type,secret,value_plain,value_ct,updated)
                 VALUES(?1,'default',?2,?3,'password',1,NULL,zeroblob(32),1)",
                params![fid, item_id, label],
            )
            .unwrap();
        };
        for (id, status) in [
            ("vi_dirty_self", "active"),
            ("vi_dirty_bot", "active"),
            ("vi_pin_only", "active"),
            ("vi_null_url", "active"),
            ("vi_remote_ws", "active"),
            ("vi_v1_plugin", "active"),
            ("vi_clean_v2", "active"),
            ("vi_mixed", "active"),
            ("vi_deleted", "deleted"),
            ("vi_other", "active"),
        ] {
            insert_cred(id, status);
        }

        insert_secret("f1", "vi_dirty_self", "socket_path");
        insert_secret("f2", "vi_dirty_bot", "socket_path");
        insert_secret("f3", "vi_pin_only", "socket_path");
        insert_secret("f4", "vi_null_url", "socket_path");
        insert_secret("f5", "vi_remote_ws", "token");
        insert_secret("f6a", "vi_v1_plugin", "url");
        insert_secret("f6b", "vi_v1_plugin", "token");
        insert_secret("f7", "vi_clean_v2", "socket_path");
        insert_secret("f8a", "vi_mixed", "socket_path");
        insert_secret("f8b", "vi_mixed", "token");
        insert_secret("f9", "vi_deleted", "socket_path");
        insert_secret("f10", "vi_other", "socket_path");

        let insert_conn = |id: &str,
                           acc: &str,
                           adapter: &str,
                           status: &str,
                           cred: &str,
                           cfg: serde_json::Value| {
            c.execute(
                    "INSERT INTO connections
                     (id,workspace_id,account_id,adapter,auth,granted_scopes,caps,credential_item,status,health,config,created_by,revision,created,updated)
                     VALUES(?1,'default',?2,?3,'credential','[]','[]',?4,?5,'{}',?6,'u1',1,1,1)",
                    params![id, acc, adapter, cred, status, cfg.to_string()],
                )
                .unwrap();
        };

        insert_conn(
            "con_dirty_self",
            "a_dirty_self",
            "ext_ws",
            "error",
            "vi_dirty_self",
            json!({
                "url": "ws://127.0.0.1:18701/ws",
                "pin": "sha256:old",
                "plugin_id": "openlark",
                "platform": "feishu",
                "realm": "feishu:tenant_prod"
            }),
        );
        insert_conn(
            "con_dirty_bot",
            "a_dirty_bot",
            "ext_ws.bot",
            "ok",
            "vi_dirty_bot",
            json!({
                "url": "ws://127.0.0.1:18702/ws",
                "plugin_id": "openlark-bot"
            }),
        );
        insert_conn(
            "con_dirty_pin_only",
            "a_pin_only",
            "ext_ws",
            "ok",
            "vi_pin_only",
            json!({"pin": "sha256:stale", "plugin_id": "openlark"}),
        );
        insert_conn(
            "con_dirty_null_url",
            "a_null_url",
            "ext_ws",
            "ok",
            "vi_null_url",
            json!({"url": null, "plugin_id": "openlark"}),
        );
        insert_conn(
            "con_remote_ws",
            "a_remote_ws",
            "ext_ws",
            "ok",
            "vi_remote_ws",
            json!({"url": "wss://gw.example.com/ws", "pin": "sha256:valid"}),
        );
        insert_conn(
            "con_v1_plugin",
            "a_v1_plugin",
            "ext_ws",
            "ok",
            "vi_v1_plugin",
            json!({"url": "ws://127.0.0.1:18703/ws", "plugin_id": "openlark"}),
        );
        insert_conn(
            "con_clean_v2",
            "a_clean_v2",
            "ext_ws",
            "ok",
            "vi_clean_v2",
            json!({"plugin_id": "openlark", "platform": "feishu"}),
        );
        insert_conn(
            "con_mixed_cred",
            "a_mixed",
            "ext_ws",
            "ok",
            "vi_mixed",
            json!({"url": "ws://127.0.0.1:18704/ws", "plugin_id": "openlark"}),
        );
        insert_conn(
            "con_deleted_cred",
            "a_deleted",
            "ext_ws",
            "ok",
            "vi_deleted",
            json!({"url": "ws://127.0.0.1:18705/ws", "plugin_id": "openlark"}),
        );
        insert_conn(
            "con_other_adapter",
            "a_other",
            "ics",
            "ok",
            "vi_other",
            json!({"url": "https://cal.example/feed.ics"}),
        );
    }

    let store = Store::open(&path, NoPublisher).unwrap();
    assert_eq!(store.schema_compat().unwrap().schema, db::SCHEMA_VERSION);

    let c = Connection::open(&path).unwrap();
    let row = |id: &str| -> (serde_json::Value, i64) {
        let (cfg, rev): (String, i64) = c
            .query_row(
                "SELECT config, revision FROM connections WHERE id = ?1",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        (serde_json::from_str(&cfg).unwrap(), rev)
    };

    assert_eq!(
        row("con_dirty_self"),
        (
            json!({
                "plugin_id": "openlark",
                "platform": "feishu",
                "realm": "feishu:tenant_prod"
            }),
            2
        )
    );
    assert_eq!(
        row("con_dirty_bot"),
        (json!({"plugin_id": "openlark-bot"}), 2)
    );
    assert_eq!(
        row("con_dirty_pin_only"),
        (json!({"plugin_id": "openlark"}), 2)
    );
    assert_eq!(
        row("con_dirty_null_url"),
        (json!({"plugin_id": "openlark"}), 2)
    );

    assert_eq!(
        row("con_remote_ws"),
        (
            json!({"url": "wss://gw.example.com/ws", "pin": "sha256:valid"}),
            1
        )
    );
    assert_eq!(
        row("con_v1_plugin"),
        (
            json!({"url": "ws://127.0.0.1:18703/ws", "plugin_id": "openlark"}),
            1
        )
    );
    assert_eq!(
        row("con_clean_v2"),
        (json!({"plugin_id": "openlark", "platform": "feishu"}), 1)
    );
    assert_eq!(
        row("con_mixed_cred"),
        (
            json!({"url": "ws://127.0.0.1:18704/ws", "plugin_id": "openlark"}),
            1
        )
    );
    assert_eq!(
        row("con_deleted_cred"),
        (
            json!({"url": "ws://127.0.0.1:18705/ws", "plugin_id": "openlark"}),
            1
        )
    );
    assert_eq!(
        row("con_other_adapter"),
        (json!({"url": "https://cal.example/feed.ics"}), 1)
    );

    assert_eq!(
        c.query_row("PRAGMA integrity_check", [], |r| r.get::<_, String>(0))
            .unwrap(),
        "ok"
    );
    let fk_errors: i64 = c
        .query_row("SELECT count(*) FROM pragma_foreign_key_check", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(fk_errors, 0);
}
