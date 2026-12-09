//! Migration 175: purge historical untyped Steve main-thread notices and obsolete `gh_notice`
//! dedupe links while structurally preserving normal replies, onboard messages, and any referenced
//! rows.

use rusqlite::Connection;
use steve_store::{NoPublisher, Store, db};

fn count(c: &Connection, sql: &str) -> i64 {
    c.query_row(sql, [], |r| r.get(0)).unwrap()
}

fn surviving_message_ids(c: &Connection) -> Vec<String> {
    let mut stmt = c.prepare("SELECT id FROM messages ORDER BY id").unwrap();
    stmt.query_map([], |r| r.get(0))
        .unwrap()
        .map(|r| r.unwrap())
        .collect()
}

fn surviving_link_keys(c: &Connection) -> Vec<(String, String, String, String, String)> {
    let mut stmt = c
        .prepare(
            "SELECT workspace_id, subject_type, subject_id, predicate, object_type || ':' || object_id
               FROM links
              ORDER BY workspace_id, subject_type, subject_id, predicate, object_type, object_id",
        )
        .unwrap();
    stmt.query_map([], |r| {
        Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
    })
    .unwrap()
    .map(|r| r.unwrap())
    .collect()
}

#[test]
fn migration_175_purges_untyped_github_notices_and_preserves_referenced_rows_idempotently() {
    let idx = db::MIGRATIONS
        .iter()
        .position(|sql| sql.contains("AND object_type = 'gh_notice'"))
        .expect("migration 175 in MIGRATIONS");

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("steve.sqlite3");
    db::testkit::migrate_to(&path, idx).unwrap();

    let c = Connection::open(&path).unwrap();
    c.execute_batch(
        "PRAGMA foreign_keys = ON;
         INSERT INTO workspaces(id, name, created) VALUES
           ('ws1', 'Primary', 1),
           ('ws2', 'Secondary', 2);

         INSERT INTO items(id, workspace_id, no, kind, title, phase, cycle, created, updated) VALUES
           ('ST-1', 'ws1', 1, 'task', 'Linked item', 'active', 1, 1, 1);

         INSERT INTO thread_notices(id, workspace_id, causal_key, host_message_id, kind, level, item_id, text, code, params, created) VALUES
           ('ntc_host', 'ws1', 'ck:1', 'msg_keep_notice_host', 'system', 'fail', NULL, 'disk low', 'hub.notice.disk_low', '{}', 10);

         -- Messages to DELETE (unreferenced empty-object Steve main-thread GitHub notice rows).
         INSERT INTO messages(id, workspace_id, space, author, text, item_id, meta, created) VALUES
           ('msg_del_gh_empty_obj', 'ws1', 'steve', 'steve', 'PR #1046 check failed', NULL, '{}', 10),
           ('msg_del_spaced_obj', 'ws2', 'steve', 'steve', 'Spaced empty obj notice', NULL, ' { } ', 14);

         -- Messages to KEEP: user / non-main-space / item-linked / typed meta / pre-11-04 NULL replies / blank / JSON null / invalid JSON.
         INSERT INTO messages(id, workspace_id, space, author, text, item_id, meta, created) VALUES
           ('msg_keep_ts_null', 'ws1', 'steve', 'steve', 'Pre-11-04 reply null meta', NULL, NULL, 11),
           ('msg_keep_ts_stop_ack', 'ws1', 'steve', 'steve', '好，停下了。要我换个方式就直接说。', NULL, NULL, 1101),
           ('msg_keep_ts_digest_reply', 'ws1', 'steve', 'steve', '现在：0 件等你，1 件在进行', NULL, NULL, 1102),
           ('msg_keep_blank', 'ws1', 'steve', 'steve', 'Blank meta message', NULL, '   ', 12),
           ('msg_keep_json_null', 'ws2', 'steve', 'steve', 'JSON null meta message', NULL, 'null', 13),
           ('msg_keep_onboard_meta', 'ws1', 'steve', 'steve', 'Hi, I am Steve.', NULL, '{\"onboard\":true}', 20),
           ('msg_keep_item_null', 'ws1', 'steve', 'steve', 'Item msg null meta', 'ST-1', NULL, 21),
           ('msg_keep_item_empty', 'ws1', 'steve', 'steve', 'Item msg empty meta', 'ST-1', '{}', 22),
           ('msg_keep_typed_notice', 'ws1', 'steve', 'steve', 'System fail', NULL, '{\"notice\":{\"kind\":\"system\",\"level\":\"fail\",\"ref\":\"ntc_host\"}}', 23),
           ('msg_keep_user_null', 'ws1', 'steve', 'me', 'User question', NULL, NULL, 24),
           ('msg_keep_user_empty', 'ws1', 'steve', 'me', 'User empty obj', NULL, '{}', 25),
           ('msg_keep_channel_null', 'ws1', 'chan:sp_1', 'steve', 'Channel reply', NULL, NULL, 26),
           ('msg_keep_channel_empty', 'ws1', 'chan:sp_1', 'steve', 'Channel empty obj', NULL, '{}', 27),
           ('msg_keep_invalid_json', 'ws1', 'steve', 'steve', 'Malformed non-empty', NULL, 'not-json', 28);

         -- Messages with untyped signature that MUST BE KEPT via structural exclusions.
         INSERT INTO messages(id, workspace_id, space, author, text, item_id, meta, created) VALUES
           ('msg_keep_reply_receipt', 'ws1', 'steve', 'steve', 'Reply via reply_meta=Null', NULL, NULL, 30),
           ('msg_keep_reply_commit', 'ws1', 'steve', 'steve', 'Reply referenced by commit', NULL, '{}', 31),
           ('msg_keep_task_origin', 'ws1', 'steve', 'steve', 'Task origin ref', NULL, NULL, 32),
           ('msg_keep_task_reply_to', 'ws1', 'steve', 'steve', 'Task reply_to ref', NULL, NULL, 33),
           ('msg_keep_rcpt_origin', 'ws1', 'steve', 'steve', 'Receipt origin ref', NULL, NULL, 34),
           ('msg_keep_disp_origin', 'ws1', 'steve', 'steve', 'Dispatch origin ref', NULL, NULL, 35),
           ('msg_keep_disp_reply', 'ws1', 'steve', 'steve', 'Dispatch reply ref', NULL, NULL, 36),
           ('msg_keep_submit_key', 'ws1', 'steve', 'steve', 'Submit key ref', NULL, NULL, 37),
           ('msg_keep_forwarded', 'ws1', 'steve', 'steve', 'Forwarded origin ref', NULL, NULL, 38),
           ('msg_keep_deliv_origin', 'ws1', 'steve', 'steve', 'Delivery origin ref', NULL, NULL, 39),
           ('msg_keep_deliv_out', 'ws1', 'steve', 'steve', 'Delivery outbound ref', NULL, NULL, 40),
           ('msg_keep_notice_host', 'ws1', 'steve', 'steve', 'Notice host ref', NULL, NULL, 41),
           ('msg_keep_onboard_plain', 'ws1', 'steve', 'steve', 'Onboard plain setting', NULL, NULL, 42),
           ('msg_keep_onboard_json', 'ws2', 'steve', 'steve', 'Onboard json setting', NULL, NULL, 43),
           ('msg_keep_kb_use', 'ws1', 'steve', 'steve', 'KB use ref', NULL, NULL, 44),
           ('msg_keep_mems_chat', 'ws1', 'steve', 'steve', 'Mems chat ref', NULL, NULL, 45),
           ('msg_keep_mems_msg', 'ws1', 'steve', 'steve', 'Mems message ref', NULL, NULL, 46),
           ('msg_keep_mem_cand', 'ws1', 'steve', 'steve', 'Mem candidate ref', NULL, NULL, 47),
           ('msg_keep_mem_evidence', 'ws1', 'steve', 'steve', 'Memory evidence ref', NULL, NULL, 48),
           ('msg_keep_mem_about', 'ws1', 'steve', 'steve', 'Mem about ref', NULL, NULL, 49),
           ('msg_keep_link_subj', 'ws1', 'steve', 'steve', 'Link subject ref', NULL, NULL, 50),
           ('msg_keep_link_obj', 'ws1', 'steve', 'steve', 'Link object ref', NULL, NULL, 51);

         INSERT INTO thread_reply_tasks(
           id, workspace_id, space, origin_message_id, reply_revision, origin_version,
           input_seq, status, generation, reply_to_message_id, created, updated
         ) VALUES
           ('tr_1', 'ws1', 'steve', 'msg_keep_task_origin', 0, 1, 1, 'settled', 1, 'msg_keep_task_reply_to', 1, 1),
           ('tr_2', 'ws1', 'steve', 'msg_keep_rcpt_origin', 0, 1, 2, 'settled', 1, NULL, 1, 1);

         INSERT INTO thread_reply_receipts(
           id, task_id, workspace_id, space, origin_message_id, reply_revision, outcome,
           reply_message_id, route_kind, model_kind, generation, committed_at
         ) VALUES
           ('rcpt_1', 'tr_1', 'ws1', 'steve', 'msg_keep_task_origin', 0, 'answered', 'msg_keep_reply_receipt', 'answer', 'answer', 1, 10),
           ('rcpt_2', 'tr_2', 'ws1', 'steve', 'msg_keep_rcpt_origin', 0, 'answered', NULL, 'answer', 'answer', 1, 11);

         INSERT INTO thread_reply_commits(message_id, receipt_id, workspace_id, user_id) VALUES
           ('msg_keep_reply_commit', 'rcpt_1', 'ws1', 'usr_1');

         INSERT INTO thread_dispatch_refs(
           id, workspace_id, origin_message_id, effect_kind, dispatch_slot,
           target_item_id, reply_message_id, state, created, updated
         ) VALUES
           ('disp_1', 'ws1', 'msg_keep_disp_origin', 'create_item', '', 'ST-1', 'msg_keep_disp_reply', 'applied', 1, 1);

         INSERT INTO thread_submit_keys(
           workspace_id, space, actor_key, submit_key, payload_digest, message_id, input_seq, created, updated
         ) VALUES
           ('ws1', 'steve', 'u1', 'sk_1', 'dig_1', 'msg_keep_submit_key', 10, 1, 1);

         INSERT INTO thread_forwarded(item_id, workspace_id, origin_message_id, asked, created) VALUES
           ('ST-1', 'ws1', 'msg_keep_forwarded', 'forwarded', 1);

         INSERT INTO thread_delivery_refs(
           id, workspace_id, space, origin_message_id, purpose, outbound_op_id, outbound_message_id, state, created, updated
         ) VALUES
           ('deliv_1', 'ws1', 'steve', 'msg_keep_deliv_origin', 'reply', 'op_1', 'msg_keep_deliv_out', 'sent', 1, 1);

         INSERT INTO settings(workspace_id, key, value, updated) VALUES
           ('ws1', 'onboardFrom', 'msg_keep_onboard_plain', 1),
           ('ws2', 'onboardFrom', '\"msg_keep_onboard_json\"', 1);

         INSERT INTO kb_sources(id, workspace_id, kind, name, created_by, created, updated) VALUES
           ('kbs_1', 'ws1', 'chat', 'Chat', 'me', 1, 1);
         INSERT INTO kb_uses(id, workspace_id, consumer_type, consumer_id, query, hits, created) VALUES
           ('kbu_1', 'ws1', 'chat', 'msg_keep_kb_use', 'q', '[]', 1);

         INSERT INTO mems(id, workspace_id, kind, text, source_type, source_id, writer, created_by, created, updated) VALUES
           ('mem_1', 'ws1', 'fact', 'f1', 'chat', 'msg_keep_mems_chat', 'steve', 'me', 1, 1),
           ('mem_2', 'ws1', 'fact', 'f2', 'message', 'msg_keep_mems_msg', 'steve', 'me', 1, 1);

         INSERT INTO mem_candidates(mem_id, workspace_id, origin, origin_id, origin_label, created) VALUES
           ('mem_1', 'ws1', 'chat', 'msg_keep_mem_cand', 'chat', 1);

         INSERT INTO memory_entries(
           id, workspace_id, source_id, rel_path, block_anchor, content_sha256,
           origin_class, created_at, updated_at
         ) VALUES
           ('me_1', 'ws1', 'kbs_1', 'notes/a.md', 'b1', 'h', 'owner_explicit', 1, 1);

         INSERT INTO memory_evidence(
           id, workspace_id, entry_id, origin_kind, origin_id, episode_key, created_at
         ) VALUES
           ('mev_1', 'ws1', 'me_1', 'chat', 'msg_keep_mem_evidence', 'ep_1', 1);

         INSERT INTO mem_about(mem_id, workspace_id, object_type, object_id) VALUES
           ('me_1', 'ws1', 'message', 'msg_keep_mem_about');

         INSERT INTO links(workspace_id, subject_type, subject_id, predicate, object_type, object_id, source, confidence, created) VALUES
           ('ws1', 'workspace', 'ws1', 'from', 'gh_notice', 'conn1:ci_owner:ghp_1:sha1:gate', 'github', 1.0, 1),
           ('ws2', 'workspace', 'ws2', 'from', 'gh_notice', 'conn2:ci_infra_streak:ghr_1:main:sha2:k', 'github', 1.0, 2),
           ('ws1', 'item', 'ST-1', 'from', 'gh_signal', 'conn1:comment:99', 'github', 1.0, 3),
           ('ws1', 'message', 'msg_keep_link_subj', 'from', 'item', 'ST-1', 'core', 1.0, 4),
           ('ws1', 'item', 'ST-1', 'about', 'message', 'msg_keep_link_obj', 'core', 1.0, 5);

         INSERT INTO parties(id, workspace_id, type, name, created_by, created, updated) VALUES
           ('pty_1', 'ws1', 'person', 'Owner', 'me', 1, 1);
         INSERT INTO accounts(id, workspace_id, system_id, family, party_id, kind, handle, handle_display, source, created, updated) VALUES
           ('acc_1', 'ws1', 'github', 'github_user', 'pty_1', 'personal', 'owner', 'owner', 'connect', 1, 1);
         INSERT INTO connections(id, workspace_id, account_id, adapter, auth, created_by, created, updated) VALUES
           ('conn_1', 'ws1', 'acc_1', 'github_pat', 'credential', 'me', 1, 1);
         INSERT INTO gh_repos(id, workspace_id, connection_id, gh_id, owner, name, full_name, default_branch, private, poll_state, created, updated) VALUES
           ('ghr_1', 'ws1', 'conn_1', 101, 'org', 'one', 'org/one', 'main', 0, '{\"pulls_etag\":\"e1\",\"pr_ci_notices\":{\"ghp_1\":{\"sha\":\"abc\"}}}', 1, 1),
           ('ghr_2', 'ws1', 'conn_1', 102, 'org', 'two', 'org/two', 'main', 0, '{\"pr_ci_notices\":null,\"keep\":1}', 1, 1),
           ('ghr_3', 'ws1', 'conn_1', 103, 'org', 'three', 'org/three', 'main', 0, '{\"pulls_etag\":\"e2\"}', 1, 1),
           ('ghr_bad_json', 'ws1', 'conn_1', 104, 'org', 'bad', 'org/bad', 'main', 0, 'not-json', 1, 1);",
    )
    .unwrap();

    assert_eq!(count(&c, "SELECT count(*) FROM messages"), 38);
    assert_eq!(
        count(
            &c,
            "SELECT count(*) FROM links WHERE object_type = 'gh_notice'"
        ),
        2
    );

    db::migrate(&c).unwrap();
    assert_eq!(db::compat(&c).unwrap().schema, db::SCHEMA_VERSION);
    assert_eq!(
        count(&c, "SELECT count(*) FROM pragma_foreign_key_check"),
        0
    );

    let after_first = surviving_message_ids(&c);
    assert_eq!(after_first.len(), 36);
    for deleted_id in ["msg_del_gh_empty_obj", "msg_del_spaced_obj"] {
        assert!(
            !after_first.contains(&deleted_id.to_string()),
            "{deleted_id} must be deleted"
        );
    }
    for kept_id in [
        "msg_keep_ts_null",
        "msg_keep_ts_stop_ack",
        "msg_keep_ts_digest_reply",
        "msg_keep_blank",
        "msg_keep_json_null",
        "msg_keep_onboard_meta",
        "msg_keep_item_null",
        "msg_keep_item_empty",
        "msg_keep_typed_notice",
        "msg_keep_user_null",
        "msg_keep_user_empty",
        "msg_keep_channel_null",
        "msg_keep_channel_empty",
        "msg_keep_invalid_json",
        "msg_keep_reply_receipt",
        "msg_keep_reply_commit",
        "msg_keep_task_origin",
        "msg_keep_task_reply_to",
        "msg_keep_rcpt_origin",
        "msg_keep_disp_origin",
        "msg_keep_disp_reply",
        "msg_keep_submit_key",
        "msg_keep_forwarded",
        "msg_keep_deliv_origin",
        "msg_keep_deliv_out",
        "msg_keep_notice_host",
        "msg_keep_onboard_plain",
        "msg_keep_onboard_json",
        "msg_keep_kb_use",
        "msg_keep_mems_chat",
        "msg_keep_mems_msg",
        "msg_keep_mem_cand",
        "msg_keep_mem_evidence",
        "msg_keep_mem_about",
        "msg_keep_link_subj",
        "msg_keep_link_obj",
    ] {
        assert!(
            after_first.contains(&kept_id.to_string()),
            "{kept_id} must be preserved"
        );
    }
    assert_eq!(
        count(
            &c,
            "SELECT count(*) FROM thread_reply_commits WHERE message_id = 'msg_keep_reply_commit'"
        ),
        1
    );
    assert_eq!(
        count(
            &c,
            "SELECT count(*) FROM links WHERE object_type = 'gh_notice'"
        ),
        0
    );
    let links_after_first = surviving_link_keys(&c);
    assert_eq!(links_after_first.len(), 3);

    let poll_state_of = |repo_id: &str| -> String {
        c.query_row(
            "SELECT poll_state FROM gh_repos WHERE id = ?",
            [repo_id],
            |r| r.get(0),
        )
        .unwrap()
    };
    let ps1: serde_json::Value = serde_json::from_str(&poll_state_of("ghr_1")).unwrap();
    let ps2: serde_json::Value = serde_json::from_str(&poll_state_of("ghr_2")).unwrap();
    let ps3: serde_json::Value = serde_json::from_str(&poll_state_of("ghr_3")).unwrap();
    assert_eq!(ps1, serde_json::json!({"pulls_etag": "e1"}));
    assert_eq!(ps2, serde_json::json!({"keep": 1}));
    assert_eq!(ps3, serde_json::json!({"pulls_etag": "e2"}));
    assert_eq!(poll_state_of("ghr_bad_json"), "not-json");

    // Executing migration 175 a second time must be idempotent and leave identical rows.
    c.execute_batch(db::MIGRATIONS[idx]).unwrap();
    assert_eq!(surviving_message_ids(&c), after_first);
    assert_eq!(surviving_link_keys(&c), links_after_first);
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&poll_state_of("ghr_1")).unwrap(),
        ps1
    );
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&poll_state_of("ghr_2")).unwrap(),
        ps2
    );
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&poll_state_of("ghr_3")).unwrap(),
        ps3
    );
    assert_eq!(poll_state_of("ghr_bad_json"), "not-json");
    assert_eq!(
        count(&c, "SELECT count(*) FROM pragma_foreign_key_check"),
        0
    );
    drop(c);

    let store = Store::open(&path, NoPublisher).unwrap();
    assert!(
        store
            .messages()
            .get("msg_keep_reply_receipt")
            .unwrap()
            .is_some()
    );
    assert!(
        store
            .messages()
            .get("msg_del_gh_empty_obj")
            .unwrap()
            .is_none()
    );
}
