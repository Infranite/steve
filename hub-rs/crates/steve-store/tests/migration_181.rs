//! 181: clear the retired `verify_failed` error state on Feishu / Lark app registrations (#1120).

use rusqlite::{Connection, params};
use steve_store::{NoPublisher, Store, db};

#[test]
fn migration_181_clears_verify_failed_without_touching_vault_or_grants() {
    let migration_sql = include_str!("../migrations/181.sql");
    let before = db::MIGRATIONS
        .iter()
        .position(|sql| *sql == migration_sql)
        .expect("181.sql registered in db::MIGRATIONS");
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("steve_181.sqlite3");
    db::testkit::migrate_to(&path, before).unwrap();

    let dek = vec![0x11u8; 16];
    let ciphertext = vec![0xABu8; 32];

    {
        let c = Connection::open(&path).unwrap();
        c.execute_batch(
            "PRAGMA foreign_keys = ON;
             INSERT INTO workspaces(id,name,created) VALUES('default','Fixture',1);
             INSERT INTO vaults(id,workspace_id,name,scope,owner_user,backend,created)
               VALUES('v_sys','default','System','system',NULL,'builtin',1);",
        )
        .unwrap();

        for (id, title, ext_ref) in [
            ("vi_cred_active", "Feishu app secret", Some("ext_1")),
            ("vi_dev_active", "Feishu device ticket", None),
            ("vi_cred_other", "Lark app secret", Some("ext_2")),
            ("vi_unrelated", "Personal SSH token", None),
        ] {
            c.execute(
                "INSERT INTO vault_items(id,workspace_id,vault_id,template,title,site,account_id,sensitivity,dek_wrapped,kek_version,external_ref,status,created_by,created,updated)
                 VALUES(?1,'default','v_sys','api_token',?2,'',NULL,'high',?3,1,?4,'active','u_1',10,100)",
                params![id, title, &dek, ext_ref],
            )
            .unwrap();
            c.execute(
                "INSERT INTO vault_fields(id,workspace_id,item_id,label,type,secret,value_plain,value_ct,hint,sort,updated)
                 VALUES(?1,'default',?2,'secret','password',1,'plain-keep',?3,'••••1234',0,100)",
                params![format!("vf_{id}"), id, &ciphertext],
            )
            .unwrap();
            c.execute(
                "INSERT INTO grants(id,workspace_id,subject_type,subject_id,capability,resource_type,resource_id,scope,until,created_by,decision_id,revoked,created)
                 VALUES(?1,'default','bot','bot_1','secret.use','vault_item',?2,'{}',9999999999999,'u_1',NULL,NULL,10)",
                params![format!("gr_{id}"), id],
            )
            .unwrap();
        }

        let insert_reg = "INSERT INTO chan_app_registrations
            (id,workspace_id,initiator,brand_requested,brand,switched,device_item,user_code,verification_uri_complete,interval_s,expires_at,state,error,error_kind,app_may_exist,client_id,vault_item,connection_id,account_id,created,updated)
            VALUES(?1,'default',?2,'feishu','feishu',0,?3,'USR-1','https://open.feishu.cn/verify',5,9999999999999,?4,?5,?6,1,'cli_1',?7,NULL,NULL,10,100)";

        // (a) Active `credentials_saved` row stuck in retired `verify_failed`.
        c.execute(
            insert_reg,
            params![
                "reg_saved_vf",
                "u_1",
                Some("vi_dev_active"),
                "credentials_saved",
                Some("之前的校验失败文案"),
                Some("verify_failed"),
                Some("vi_cred_active"),
            ],
        )
        .unwrap();

        // (b) Terminal row carrying `verify_failed` must not be reactivated.
        c.execute(
            insert_reg,
            params![
                "reg_cancelled_vf",
                "u_2",
                Option::<&str>::None,
                "cancelled",
                Some("cancelled error"),
                Some("verify_failed"),
                Option::<&str>::None,
            ],
        )
        .unwrap();

        // (c) Active row already carrying a specific verify classification stays untouched.
        c.execute(
            insert_reg,
            params![
                "reg_saved_specific",
                "u_3",
                Option::<&str>::None,
                "credentials_saved",
                Some("app secret rejected"),
                Some("verify_token_rejected"),
                Some("vi_cred_other"),
            ],
        )
        .unwrap();
    }

    let store = Store::open(&path, NoPublisher).unwrap();
    assert_eq!(store.schema_compat().unwrap().schema, db::SCHEMA_VERSION);
    drop(store);

    let updated_saved: i64 = {
        let c = Connection::open(&path).unwrap();
        let (state, err, kind, updated, dev_item, cred_item): (
            String,
            Option<String>,
            Option<String>,
            i64,
            Option<String>,
            Option<String>,
        ) = c
            .query_row(
                "SELECT state, error, error_kind, updated, device_item, vault_item FROM chan_app_registrations WHERE id = 'reg_saved_vf'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)),
            )
            .unwrap();
        assert_eq!(state, "credentials_saved");
        assert_eq!(err, None);
        assert_eq!(kind, None);
        assert!(updated > 100, "updated timestamp should advance: {updated}");
        assert_eq!(dev_item.as_deref(), Some("vi_dev_active"));
        assert_eq!(cred_item.as_deref(), Some("vi_cred_active"));

        let (term_state, term_err, term_kind, term_updated): (
            String,
            Option<String>,
            Option<String>,
            i64,
        ) = c
            .query_row(
                "SELECT state, error, error_kind, updated FROM chan_app_registrations WHERE id = 'reg_cancelled_vf'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .unwrap();
        assert_eq!(term_state, "cancelled");
        assert_eq!(term_err, None);
        assert_eq!(term_kind, None);
        assert!(term_updated > 100);

        let (sp_state, sp_err, sp_kind, sp_updated): (
            String,
            Option<String>,
            Option<String>,
            i64,
        ) = c
            .query_row(
                "SELECT state, error, error_kind, updated FROM chan_app_registrations WHERE id = 'reg_saved_specific'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .unwrap();
        assert_eq!(sp_state, "credentials_saved");
        assert_eq!(sp_err.as_deref(), Some("app secret rejected"));
        assert_eq!(sp_kind.as_deref(), Some("verify_token_rejected"));
        assert_eq!(sp_updated, 100);

        for (id, expected_ext) in [
            ("vi_cred_active", Some("ext_1")),
            ("vi_dev_active", None),
            ("vi_cred_other", Some("ext_2")),
            ("vi_unrelated", None),
        ] {
            let (status, got_dek, kek_v, ext_ref): (
                String,
                Option<Vec<u8>>,
                Option<i64>,
                Option<String>,
            ) = c
                .query_row(
                    "SELECT status, dek_wrapped, kek_version, external_ref FROM vault_items WHERE id = ?1",
                    [id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                )
                .unwrap();
            assert_eq!(status, "active", "{id}");
            assert_eq!(got_dek.as_deref(), Some(dek.as_slice()), "{id}");
            assert_eq!(kek_v, Some(1), "{id}");
            assert_eq!(ext_ref.as_deref(), expected_ext, "{id}");

            let (v_plain, v_ct, hint): (Option<String>, Option<Vec<u8>>, String) = c
                .query_row(
                    "SELECT value_plain, value_ct, hint FROM vault_fields WHERE item_id = ?1",
                    [id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .unwrap();
            assert_eq!(v_plain.as_deref(), Some("plain-keep"), "{id}");
            assert_eq!(v_ct.as_deref(), Some(ciphertext.as_slice()), "{id}");
            assert_eq!(hint, "••••1234", "{id}");

            let revoked: Option<i64> = c
                .query_row(
                    "SELECT revoked FROM grants WHERE resource_id = ?1",
                    [id],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(revoked, None, "grant for {id} must stay active");
        }
        updated
    };

    // Reopening the database must be idempotent and leave timestamps untouched.
    let store2 = Store::open(&path, NoPublisher).unwrap();
    drop(store2);
    let c2 = Connection::open(&path).unwrap();
    let reopen_updated: i64 = c2
        .query_row(
            "SELECT updated FROM chan_app_registrations WHERE id = 'reg_saved_vf'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(reopen_updated, updated_saved);
}
