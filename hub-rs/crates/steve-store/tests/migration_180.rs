//! 180: unify space participation/intake switches, backfill typed item origins + `item_proposals`,
//! strip `mode` from rules and non-schedule flows, clamp open inferred `item/propose` cards, and
//! strip deleted `bot_notice_proposal` templates so historical rows remain readable.

use rusqlite::{Connection, params};
use steve_store::testkit::SqliteFixtures;
use steve_store::{NoPublisher, Store, Views, db, decision_repo};

const START: i64 = 1_700_000_000_000;
const SEVEN_DAYS_MS: i64 = 7 * 86_400_000;

#[test]
fn migration_180_backfills_enforces_triggers_and_is_idempotent() {
    let before = db::MIGRATIONS
        .iter()
        .position(|sql| sql.contains("CREATE TABLE IF NOT EXISTS item_proposals"))
        .expect("180.sql registered in MIGRATIONS");
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("steve_180.sqlite3");
    db::testkit::migrate_to(&path, before).unwrap();

    {
        let c = Connection::open(&path).unwrap();
        c.execute_batch(
            "INSERT INTO workspaces (id, name, created) VALUES ('default', '个人', 1);
             INSERT INTO systems (id, workspace_id, name, kind, family, created)
               VALUES ('feishu', '*', 'Feishu', 'comm', 'feishu', 1);
             INSERT INTO parties (id, workspace_id, type, name, created_by, created, updated)
               VALUES ('p_me', 'default', 'person', 'Me', 'usr_dev', 1, 1);
             INSERT INTO accounts (id, workspace_id, system_id, family, party_id, kind, handle, handle_display, source, created, updated)
               VALUES ('acc_1', 'default', 'feishu', 'feishu_user', 'p_me', 'personal', 'ou_1', 'Me', 'connect', 1, 1);
             INSERT INTO connections (id, workspace_id, account_id, adapter, auth, config, created_by, created, updated)
               VALUES ('con_1', 'default', 'acc_1', 'feishu_user', 'oauth', '{}', 'usr_dev', 1, 1);
             INSERT INTO spaces (id, workspace_id, system_id, connection_id, kind, external_id, name, has_external, created, updated) VALUES
               ('sp_off', 'default', 'feishu', 'con_1', 'group', 'oc_off', 'Off Group', 0, 1, 1),
               ('sp_muted', 'default', 'feishu', 'con_1', 'group', 'oc_muted', 'Muted Group', 1, 1, 1),
               ('sp_rec', 'default', 'feishu', 'con_1', 'group', 'oc_rec', 'Record Group', 0, 1, 1),
               ('sp_dm_rec', 'default', 'feishu', 'con_1', 'dm', 'oc_dm_rec', 'Alert Bot DM', 0, 1, 1),
               ('sp_grp_bn', 'default', 'feishu', 'con_1', 'group', 'oc_grp_bn', 'Group With Old BN', 0, 1, 1),
               ('sp_active', 'default', 'feishu', 'con_1', 'group', 'oc_active', 'Active Group', 0, 1, 1);
             -- Seed 5 spaces in `space_settings`; deliberately omit `sp_dm_rec` from `space_settings`
             -- so 180.sql must backfill a missing row from `space_prefs`.
             INSERT INTO space_settings (space_id, workspace_id, disclosure, muted, updated) VALUES
               ('sp_off', 'default', 'conclusion', 0, 10),
               ('sp_muted', 'default', 'reasoning', 1, 10),
               ('sp_rec', 'default', 'conclusion', 0, 10),
               ('sp_grp_bn', 'default', 'conclusion', 0, 10),
               ('sp_active', 'default', 'conclusion', 0, 10);
             INSERT INTO space_prefs (space_id, workspace_id, reply_as_you, bot_notices, updated) VALUES
               ('sp_off', 'default', 'off', 'auto', 11),
               ('sp_muted', 'default', 'draft', 'item', 11),
               ('sp_rec', 'default', 'record', 'auto', 11),
               ('sp_dm_rec', 'default', 'draft', 'record', 12),
               ('sp_grp_bn', 'default', 'draft', 'record', 11),
               ('sp_active', 'default', 'draft', 'auto', 11);

             -- Items spanning requested, derived, and inferred origins.
             INSERT INTO items (id, workspace_id, no, kind, title, phase, source, parent, requested_by, created, updated) VALUES
               ('ST-REQ-USER', 'default', 1, 'task', 'User task', 'active', '[\"对话\",\"chat\"]', NULL, 'usr_dev', 1, 1),
               ('ST-DERIVED', 'default', 2, 'task', 'Forked task', 'active', '[\"派生\",\"fork\"]', '{\"item\":\"ST-REQ-USER\"}', NULL, 2, 2),
               ('ST-INF-CHAN', 'default', 3, 'task', 'Inferred chan', 'paused', '[\"消息\",\"chan\"]', NULL, NULL, 3, 3),
               ('ST-INF-SIG', 'default', 4, 'task', 'Inferred sig', 'active', '[\"邮件\",\"sig\"]', NULL, NULL, 4, 4),
               ('ST-INF-PROP', 'default', 5, 'task', 'Inferred proposal', 'paused', '[\"建议\",\"chat_proposal\"]', NULL, NULL, 5, 5);

             -- Rules with create_item mode alongside other actions.
             INSERT INTO channel_settings (connection_id, workspace_id, mode, rules, updated) VALUES
               ('con_1', 'default', 'self', '[{\"when\":\"always\",\"act\":\"create_item\",\"mode\":\"start\"},{\"when\":\"mention\",\"act\":\"reply\",\"mode\":\"keep\"}]', 10);
             UPDATE space_settings
                SET rules = '[{\"when\":\"intent\",\"act\":\"create_item\",\"mode\":\"propose\"},{\"when\":\"always\",\"act\":\"record\"}]'
              WHERE space_id = 'sp_active';

             -- Non-schedule flow and schedule flow + flow_versions.
             INSERT INTO flows (id, workspace_id, kind, name, graph, enabled, version, origin, created_by, created, updated) VALUES
               ('fl_event', 'default', 'flow', 'Mail Flow', '{\"nodes\":[{\"id\":\"n1\",\"config\":{\"action\":\"item.create\",\"mode\":\"start\",\"title\":\"T\"}},{\"id\":\"n2\",\"config\":{\"action\":\"item.link\",\"fallback\":\"create\",\"mode\":\"propose\"}}]}', 1, 1, 'me', 'usr_dev', 1, 1),
               ('fl_sched', 'default', 'schedule', 'Daily Cron', '{\"nodes\":[{\"id\":\"n1\",\"config\":{\"action\":\"item.create\",\"mode\":\"start\",\"title\":\"Digest\"}}]}', 1, 1, 'me', 'usr_dev', 1, 1);
             INSERT INTO flow_versions (flow_id, workspace_id, version, graph, author, created) VALUES
               ('fl_event', 'default', 1, '{\"nodes\":[{\"id\":\"n1\",\"config\":{\"action\":\"item.create\",\"mode\":\"propose\"}},{\"id\":\"n2\",\"config\":{\"action\":\"reply\",\"mode\":\"keep\"}}]}', 'usr_dev', 1),
               ('fl_sched', 'default', 1, '{\"nodes\":[{\"id\":\"n1\",\"config\":{\"action\":\"item.create\",\"mode\":\"start\"}}]}', 'usr_dev', 1);

             -- Open propose decisions: inferred vs requested, plus deleted bot_notice_proposal rows.
             INSERT INTO decisions
               (id, workspace_id, kind, subject_type, subject_id, item_id, question, draft, options, status, requested_by, created, wait_owner, wait_started_at, wait_deadline, wait_on_timeout)
             VALUES
               ('d_inf_open', 'default', 'propose', 'item', 'ST-INF-CHAN', 'ST-INF-CHAN', 'Create inferred?', '{}', '[\"create\",\"dismiss\"]', 'open', 'steve', 100, 'owner', 100, 100 + 604800000, 'close'),
               ('d_req_open', 'default', 'propose', 'item', 'ST-REQ-USER', 'ST-REQ-USER', 'Confirm requested?', '{}', '[\"create\",\"dismiss\"]', 'open', 'usr_dev', 100, 'owner', 100, 100 + 604800000, 'close'),
               ('d_bn_open', 'default', 'propose', 'item', 'ST-INF-PROP', 'ST-INF-PROP', '', 'body', '[\"start\",\"dismiss\"]', 'open', 'steve', 100, 'owner', 100, 100 + 86400000, 'close'),
               ('d_bn_closed', 'default', 'propose', 'item', 'ST-INF-SIG', 'ST-INF-SIG', '', 'body', '[\"start\",\"dismiss\"]', 'resolved', 'steve', 100, 'owner', 100, 100 + 86400000, 'close');
            ",
        )
        .unwrap();
        let bn_tpl = serde_json::json!({
            "code": "bot_notice_proposal",
            "space_id": "sp_dm_rec",
            "space_name": "Alert Bot DM",
            "sender_id": "bot_1",
            "sender_name": "AlertBot",
            "kind_key": "alarm",
            "bot_notices": "auto",
            "total_count": 2,
            "first_at": START,
            "last_at": START + 100,
            "recent": []
        })
        .to_string();
        for did in ["d_bn_open", "d_bn_closed"] {
            c.execute(
                "UPDATE decisions SET question_template = ?2 WHERE id = ?1",
                params![did, bn_tpl],
            )
            .unwrap();
        }
        c.execute(
            "UPDATE decisions SET wait_deadline = ?1 WHERE id IN ('d_inf_open', 'd_req_open')",
            params![START + SEVEN_DAYS_MS],
        )
        .unwrap();
    }

    let store = Store::open(&path, NoPublisher).unwrap();
    assert_eq!(store.schema_compat().unwrap().schema, db::SCHEMA_VERSION);

    // Integrity & FK checks.
    store
        .fixture_write(|c| {
            let ic: String = c.query_row("PRAGMA integrity_check", [], |r| r.get(0))?;
            assert_eq!(ic, "ok");
            let fks: i64 = c.query_row("SELECT count(*) FROM pragma_foreign_key_check", [], |r| r.get(0))?;
            assert_eq!(fks, 0);

            // 1. Verify participation_mode backfill across all 5 cases + missing space_settings row.
            let mode_of = |sp: &str| -> (String, String) {
                c.query_row(
                    "SELECT participation_mode, disclosure FROM space_settings WHERE space_id = ?1",
                    [sp],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap()
            };
            assert_eq!(mode_of("sp_off").0, "off");
            assert_eq!(mode_of("sp_muted").0, "record");
            assert_eq!(mode_of("sp_rec").0, "record");
            assert_eq!(mode_of("sp_dm_rec"), ("record".into(), "reasoning".into()));
            assert_eq!(mode_of("sp_grp_bn").0, "active");
            assert_eq!(mode_of("sp_active").0, "active");

            // 2. Verify space_prefs.bot_notices normalized to 'auto' and trigger rejects 'record'.
            let bn_dm: String = c.query_row(
                "SELECT bot_notices FROM space_prefs WHERE space_id = 'sp_dm_rec'",
                [],
                |r| r.get(0),
            )?;
            let bn_muted: String = c.query_row(
                "SELECT bot_notices FROM space_prefs WHERE space_id = 'sp_muted'",
                [],
                |r| r.get(0),
            )?;
            assert_eq!(bn_dm, "auto");
            assert_eq!(bn_muted, "item");
            assert!(
                c.execute(
                    "INSERT INTO space_prefs (space_id, workspace_id, bot_notices, updated) VALUES ('sp_x', 'default', 'record', 1)",
                    [],
                )
                .is_err()
            );
            assert!(
                c.execute(
                    "UPDATE space_prefs SET bot_notices = 'record' WHERE space_id = 'sp_active'",
                    [],
                )
                .is_err()
            );

            // 3. Items origin backfill + trigger enforcement.
            let origin_of = |id: &str| -> String {
                c.query_row("SELECT origin FROM items WHERE id = ?1", [id], |r| r.get(0))
                    .unwrap()
            };
            assert_eq!(origin_of("ST-REQ-USER"), "requested");
            assert_eq!(origin_of("ST-DERIVED"), "derived");
            assert_eq!(origin_of("ST-INF-CHAN"), "inferred");
            assert_eq!(origin_of("ST-INF-SIG"), "inferred");
            assert_eq!(origin_of("ST-INF-PROP"), "inferred");

            // Updating unrelated columns on historical inferred item succeeds.
            c.execute(
                "UPDATE items SET title = 'Renamed inferred' WHERE id = 'ST-INF-CHAN'",
                [],
            )?;
            // Bare inferred insert without proposal_id / origin_source_ref aborts.
            assert!(
                c.execute(
                    "INSERT INTO items (id, workspace_id, no, kind, title, origin, created, updated) VALUES ('ST-BAD-INS', 'default', 99, 'task', 'Bad', 'inferred', 1, 1)",
                    [],
                )
                .is_err()
            );
            // Updating origin to inferred without proposal_id / origin_source_ref aborts.
            assert!(
                c.execute(
                    "UPDATE items SET origin = 'inferred' WHERE id = 'ST-REQ-USER'",
                    [],
                )
                .is_err()
            );

            // 4. Rules and non-schedule flows stripped `mode` with real JSON arrays intact.
            let conn_rules: String = c.query_row(
                "SELECT rules FROM channel_settings WHERE connection_id = 'con_1'",
                [],
                |r| r.get(0),
            )?;
            let conn_val: serde_json::Value = serde_json::from_str(&conn_rules).unwrap();
            assert!(conn_val[0].get("mode").is_none());
            assert_eq!(conn_val[1]["mode"], "keep");

            let sp_rules: String = c.query_row(
                "SELECT rules FROM space_settings WHERE space_id = 'sp_active'",
                [],
                |r| r.get(0),
            )?;
            let sp_val: serde_json::Value = serde_json::from_str(&sp_rules).unwrap();
            assert!(sp_val[0].get("mode").is_none());

            let (ev_graph_type, ev_graph): (String, String) = c.query_row(
                "SELECT json_type(graph, '$.nodes'), graph FROM flows WHERE id = 'fl_event'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            assert_eq!(ev_graph_type, "array");
            let ev_val: serde_json::Value = serde_json::from_str(&ev_graph).unwrap();
            assert!(ev_val["nodes"][0]["config"].get("mode").is_none());
            assert!(ev_val["nodes"][1]["config"].get("mode").is_none());

            let (fv_type, fv_graph): (String, String) = c.query_row(
                "SELECT json_type(graph, '$.nodes'), graph FROM flow_versions WHERE flow_id = 'fl_event' AND version = 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            assert_eq!(fv_type, "array");
            let fv_val: serde_json::Value = serde_json::from_str(&fv_graph).unwrap();
            assert!(fv_val["nodes"][0]["config"].get("mode").is_none());
            assert_eq!(fv_val["nodes"][1]["config"]["mode"], "keep");

            let sched_graph: String = c.query_row(
                "SELECT graph FROM flows WHERE id = 'fl_sched'",
                [],
                |r| r.get(0),
            )?;
            let sched_val: serde_json::Value = serde_json::from_str(&sched_graph).unwrap();
            assert_eq!(sched_val["nodes"][0]["config"]["mode"], "start");

            // 5. Inferred open `item/propose` clamped while requested open `item/propose` preserved.
            let (inf_start, inf_dead): (i64, i64) = c.query_row(
                "SELECT wait_started_at, wait_deadline FROM decisions WHERE id = 'd_inf_open'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            assert_eq!(inf_dead, inf_start);
            let req_dead: i64 = c.query_row(
                "SELECT wait_deadline FROM decisions WHERE id = 'd_req_open'",
                [],
                |r| r.get(0),
            )?;
            assert_eq!(req_dead, START + SEVEN_DAYS_MS);

            Ok(())
        })
        .unwrap();

    // 6. Historical `bot_notice_proposal` rows decode cleanly through both DecisionRows and DecisionViews.
    store
        .read(|r| {
            let open = decision_repo::get(r, "d_bn_open")?.expect("d_bn_open");
            assert!(open.question_template.is_none());
            assert_eq!(open.question, "Alert Bot DM：机器人消息建议");
            let closed = decision_repo::get(r, "d_bn_closed")?.expect("d_bn_closed");
            assert!(closed.question_template.is_none());
            assert_eq!(closed.question, "Alert Bot DM：机器人消息建议");
            let views = r.decision_views().open()?;
            assert!(views.iter().any(|d| d.id.as_str() == "d_bn_open"));
            Ok::<_, steve_store::StoreError>(())
        })
        .unwrap();

    drop(store);
    // 7. Reopening Store is idempotent.
    let reopened = Store::open(&path, NoPublisher).unwrap();
    assert_eq!(reopened.schema_compat().unwrap().schema, db::SCHEMA_VERSION);
}
