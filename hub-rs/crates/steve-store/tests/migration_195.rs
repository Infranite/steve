use rusqlite::{Connection, params};
use steve_store::attention_intake::{
    self, NewCandidateLog, NewTypeReview, act_rate_stats_since,
    count_recent_created_for_connection, dismiss_noted_bucket, get_type_review, get_type_setting,
    has_recent_or_open_review, insert_tombstone, insert_type_review, is_tombstoned,
    list_noted_buckets, mark_todo_acted, record_candidate, set_type_review_state,
    upsert_type_setting,
};
use steve_store::digest::{TodoFields, TodoInput, TodoSyncMeta, Todos};
use steve_store::{NoPublisher, Store, db};
use steve_types::{SourceRef, StepWait, TodoOrigin, TodoRequester, UpstreamState};

const WS: &str = steve_store::WS;
const ME: &str = "usr_1";

#[test]
fn migration_195_replaces_source_with_typed_origin_and_enforces_invariants() {
    let idx = db::MIGRATIONS
        .iter()
        .position(|sql| sql.contains("CREATE TABLE attention_type_settings"))
        .expect("attention P3 migration registered");
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("hub.db");

    {
        db::testkit::migrate_to(&path, idx).unwrap();
        let c = Connection::open(&path).unwrap();
        c.execute(
            "INSERT INTO workspaces(id, name, created) VALUES (?1, 'W', 1)",
            [WS],
        )
        .unwrap();
        c.execute(
            "INSERT INTO users(id, workspace_id, subject, name, email, role, created)
             VALUES (?1, ?2, 'sub_1', 'Owner', 'owner@example.test', 'owner', 1)",
            [ME, WS],
        )
        .unwrap();
        c.execute(
            "INSERT INTO workspace_members(workspace_id, user_id, role, created)
             VALUES (?1, ?2, 'owner', 1)",
            [WS, ME],
        )
        .unwrap();
        // Minimal accounts, connections, space, and mail thread for `todo_refs` backfill.
        c.execute(
            "INSERT INTO parties(id, workspace_id, type, name, user_id, created_by, created, updated)
             VALUES ('pty_1', ?1, 'person', 'Owner', ?2, ?2, 1, 1)",
            [WS, ME],
        )
        .unwrap();
        c.execute(
            "INSERT INTO accounts(id, workspace_id, system_id, family, party_id, kind, handle, handle_display, source, created, updated)
             VALUES ('acc_ch', ?1, 'slack', 'chat', 'pty_1', 'personal', 'h1', 'h1', 'connect', 1, 1),
                    ('acc_ml', ?1, 'imap', 'email', 'pty_1', 'work_email', 'm@example.test', 'm@example.test', 'connect', 1, 1)",
            [WS],
        )
        .unwrap();
        c.execute(
            "INSERT INTO connections(id, workspace_id, account_id, adapter, auth, status, created_by, created, updated)
             VALUES ('conn_ch', ?1, 'acc_ch', 'slack_v2', 'oauth', 'ok', ?2, 1, 1),
                    ('conn_ml', ?1, 'acc_ml', 'imap', 'credential', 'ok', ?2, 1, 1)",
            [WS, ME],
        )
        .unwrap();
        c.execute(
            "INSERT INTO spaces(id, workspace_id, system_id, connection_id, kind, external_id, name, created, updated)
             VALUES ('sp_1', ?1, 'slack', 'conn_ch', 'group', 'ext_sp', 'Team Chat', 1, 1)",
            [WS],
        )
        .unwrap();
        c.execute(
            "INSERT INTO mail_threads(id, workspace_id, connection_id, thread_key, subject, last_at, created_by, created, updated)
             VALUES ('mt_1', ?1, 'conn_ml', 'tk_1', 'Hello', 10, ?2, 1, 1)",
            [WS, ME],
        )
        .unwrap();

        // Seed pre-cutover rows across all old `source` values.
        c.execute(
            "INSERT INTO todos(id, workspace_id, owner, text, kind, state, source, writer, created, updated)
             VALUES
               ('td_you', ?1, ?2, 'Buy milk', 'todo', 'open', 'you', ?2, 10, 10),
               ('td_agent', ?1, ?2, 'Draft plan', 'todo', 'open', 'agent', 'bot_1', 11, 11),
               ('td_steve_sp', ?1, ?2, 'Reply in chat', 'todo', 'open', 'steve', 'bot_digest', 12, 12),
               ('td_steve_ml', ?1, ?2, 'Reply to mail', 'todo', 'open', 'steve', 'bot_digest', 13, 13),
               ('td_steve_bare', ?1, ?2, 'Follow up', 'todo', 'open', 'steve', 'bot_digest', 14, 14)",
            [WS, ME],
        )
        .unwrap();
        c.execute(
            "UPDATE todos SET inferred_kind = 'request_to_owner' WHERE id = 'td_steve_sp'",
            [],
        )
        .unwrap();
        c.execute(
            "INSERT INTO todo_refs(todo_id, conv, message_id)
             VALUES ('td_steve_sp', 'space:sp_1', 'msg_1'),
                    ('td_steve_ml', 'mail_thread:mt_1', 'mail_1')",
            [],
        )
        .unwrap();
    }

    let store = Store::open(&path, NoPublisher).unwrap();

    // Verify `source` column is removed and all rows mapped deterministically.
    store
        .read(|r| {
            let td_you = Todos(r).get(WS, "td_you")?.expect("td_you");
            assert_eq!(
                td_you.origin,
                TodoOrigin::Requested {
                    by: TodoRequester::Owner
                }
            );

            let td_agent = Todos(r).get(WS, "td_agent")?.expect("td_agent");
            assert_eq!(
                td_agent.origin,
                TodoOrigin::Requested {
                    by: TodoRequester::Agent
                }
            );

            let td_sp = Todos(r).get(WS, "td_steve_sp")?.expect("td_steve_sp");
            assert_eq!(
                td_sp.origin,
                TodoOrigin::inferred(SourceRef::ChannelSpace {
                    connection_id: "conn_ch".into(),
                    adapter: "slack_v2".into(),
                    space_id: "sp_1".into(),
                    thread_id: None,
                    sender_id: None,
                })
            );
            assert_eq!(td_sp.candidate_type.as_deref(), Some("asked_me"));

            let td_ml = Todos(r).get(WS, "td_steve_ml")?.expect("td_steve_ml");
            assert_eq!(
                td_ml.origin,
                TodoOrigin::inferred(SourceRef::MailFolder {
                    connection_id: "conn_ml".into(),
                    adapter: "imap".into(),
                    folder_ext_id: "inbox".into(),
                    thread_id: Some("mt_1".into()),
                    sender_addr: None,
                })
            );

            let td_bare = Todos(r).get(WS, "td_steve_bare")?.expect("td_steve_bare");
            assert_eq!(
                td_bare.origin,
                TodoOrigin::inferred(SourceRef::FlowSource {
                    connection_id: None,
                    source: "digest".into(),
                    scope_ext_id: Some("td_steve_bare".into()),
                })
            );

            // Guard invariant: every persisted todo decodes to a valid origin, and every
            // Inferred todo carries a non-empty typed SourceRef.
            let all = Todos(r).list_all_in_workspace(WS, 100)?;
            assert_eq!(all.len(), 5);
            for td in &all {
                td.origin.validate().expect("valid origin");
                if td.origin.is_inferred() {
                    assert!(td.origin.source_ref().is_some());
                }
            }
            Ok::<(), steve_store::StoreError>(())
        })
        .unwrap();

    // Verify `StepWait::Source` and new attention P3 contract tables work end-to-end.
    let gh_source = SourceRef::GithubRepo {
        connection_id: "conn_gh".into(),
        repo_id: "ghr_1".into(),
        repo_full_name: "acme/widget".into(),
        event_type: "review_requested".into(),
    };
    store
        .write(|w| {
            let step_id = Todos(w).insert(TodoInput {
                ws: WS,
                owner: ME,
                fields: &TodoFields {
                    text: "Wait on CI".into(),
                    kind: "todo".into(),
                    assignee: "steve".into(),
                    parent: Some("td_you".into()),
                    ..Default::default()
                },
                origin: TodoOrigin::derived("td_you"),
                writer: "steve",
                packet: None,
                inferred_kind: None,
                sync: TodoSyncMeta::default(),
                now: 500,
            })?;
            let sw = StepWait::Source(Box::new(gh_source.clone()));
            assert!(Todos(w).add_wait(&step_id, sw.kind(), &sw.ref_str(), 500)?);
            let waits = Todos(w).waits(&step_id)?;
            assert_eq!(waits.len(), 1);
            assert_eq!(
                StepWait::from_parts(&waits[0].kind, &waits[0].r#ref).unwrap(),
                sw
            );

            let gh_todo = Todos(w).insert(TodoInput {
                ws: WS,
                owner: ME,
                fields: &TodoFields {
                    text: "Review PR #42".into(),
                    kind: "todo".into(),
                    ..Default::default()
                },
                origin: TodoOrigin::inferred(gh_source.clone()),
                writer: "source:conn_gh",
                packet: None,
                inferred_kind: Some(steve_types::InferredTodoKind::ApprovalWaiting),
                sync: TodoSyncMeta {
                    connection: Some("conn_gh"),
                    dedupe_key: Some("pr:42:review_requested"),
                    candidate_type: Some("review_requested"),
                    link: Some("https://github.com/acme/widget/pull/42"),
                    link_label: Some("acme/widget#42"),
                    closed_label: None,
                    upstream_state: Some(UpstreamState::Open),
                    requester: Some("alice"),
                },
                now: 600,
            })?;
            assert_eq!(
                Todos(w)
                    .find_by_source_dedupe(WS, ME, "conn_gh", "pr:42:review_requested")?
                    .unwrap()
                    .id,
                gh_todo
            );

            upsert_type_setting(w, WS, ME, "github", "review_requested", true, false, 600)?;
            assert!(
                get_type_setting(w, WS, ME, "github", "review_requested")?
                    .unwrap()
                    .enabled
            );
            insert_tombstone(w, WS, ME, &gh_source.scope_key(), "pr_assigned", 600)?;
            assert!(is_tombstoned(
                w,
                WS,
                ME,
                &gh_source.scope_key(),
                "pr_assigned"
            )?);

            record_candidate(
                w,
                &NewCandidateLog {
                    ws: WS,
                    owner: ME,
                    source_id: "github",
                    source_connection: "conn_gh",
                    source_kind: "github",
                    source_label: "GitHub",
                    scope_key: &gh_source.scope_key(),
                    candidate_type: "review_requested",
                    kind: "owner_todo",
                    dedupe_key: "pr:42:review_requested",
                    title: "Review PR #42",
                    link: Some("https://github.com/acme/widget/pull/42"),
                    outcome: "created",
                    reason: None,
                    todo_id: Some(&gh_todo),
                    now: 600,
                },
            )?;
            record_candidate(
                w,
                &NewCandidateLog {
                    ws: WS,
                    owner: ME,
                    source_id: "github",
                    source_connection: "conn_gh",
                    source_kind: "github",
                    source_label: "GitHub",
                    scope_key: &gh_source.scope_key(),
                    candidate_type: "review_requested",
                    kind: "owner_todo",
                    dedupe_key: "pr:43:review_requested",
                    title: "Review PR #43",
                    link: None,
                    outcome: "capped",
                    reason: Some("rate_limited"),
                    todo_id: None,
                    now: 601,
                },
            )?;
            assert_eq!(
                count_recent_created_for_connection(w, WS, ME, "conn_gh", 0)?,
                1
            );
            assert_eq!(list_noted_buckets(w, WS, ME)?.len(), 1);
            assert_eq!(mark_todo_acted(w, WS, &gh_todo, 700)?, 1);
            let stats = act_rate_stats_since(w, WS, ME, 0)?;
            let s = stats[&("github".to_owned(), "review_requested".to_owned())];
            assert_eq!((s.acted, s.total), (1, 1));
            assert_eq!(dismiss_noted_bucket(w, WS, ME, "conn_gh", 800)?, 1);
            assert!(list_noted_buckets(w, WS, ME)?.is_empty());

            insert_type_review(
                w,
                &NewTypeReview {
                    id: "atr_1",
                    ws: WS,
                    owner: ME,
                    source_id: "github",
                    candidate_type: "pr_assigned",
                    decision_id: None,
                    acted_count: 0,
                    total_count: 10,
                    window_start: 0,
                    now: 900,
                },
            )?;
            assert!(has_recent_or_open_review(
                w,
                WS,
                ME,
                "github",
                "pr_assigned",
                850
            )?);
            assert!(set_type_review_state(w, WS, "atr_1", "disabled", 950)?);
            assert_eq!(get_type_review(w, WS, "atr_1")?.unwrap().state, "disabled");
            assert!(attention_intake::remove_tombstone(
                w,
                WS,
                ME,
                &gh_source.scope_key(),
                "pr_assigned"
            )?);
            Ok::<(), steve_store::StoreError>(())
        })
        .unwrap();
    drop(store);

    // Direct SQLite schema & trigger guards: `source` is gone, invalid origins are aborted.
    {
        let c = Connection::open(&path).unwrap();
        let has_source: bool = c
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM pragma_table_info('todos') WHERE name = 'source')",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(!has_source, "todos.source column must be dropped");

        let invalid_inserts = [
            "INSERT INTO todos(id, workspace_id, owner, text, origin_kind, writer, created, updated)
             VALUES ('bad_1', 'default', 'usr_1', 'x', 'requested', 'usr_1', 1, 1)",
            "INSERT INTO todos(id, workspace_id, owner, text, origin_kind, writer, created, updated)
             VALUES ('bad_2', 'default', 'usr_1', 'x', 'inferred', 'bot', 1, 1)",
            "INSERT INTO todos(id, workspace_id, owner, text, origin_kind, origin_source_ref, writer, created, updated)
             VALUES ('bad_3', 'default', 'usr_1', 'x', 'inferred', '{\"kind\":\"bogus\"}', 'bot', 1, 1)",
            "INSERT INTO todos(id, workspace_id, owner, text, origin_kind, writer, created, updated)
             VALUES ('bad_4', 'default', 'usr_1', 'x', 'derived', 'bot', 1, 1)",
        ];
        for sql in invalid_inserts {
            let err = c.execute(sql, []).unwrap_err();
            assert!(
                err.to_string().contains("valid typed origin"),
                "expected origin guard trigger failure for `{sql}`, got: {err}"
            );
        }

        let bad_update = c
            .execute(
                "UPDATE todos SET origin_source_ref = NULL WHERE id = ?1",
                params!["td_steve_sp"],
            )
            .unwrap_err();
        assert!(bad_update.to_string().contains("valid typed origin"));
    }

    // Reopening Store is idempotent.
    let reopened = Store::open(&path, NoPublisher).unwrap();
    let count = reopened
        .read(|r| Todos(r).list_all_in_workspace(WS, 100))
        .unwrap()
        .len();
    assert_eq!(count, 7);
}
