//! 174: backfill `github_analysis_target` and `github_analysis_repo` index links from existing
//! `github_analysis` report rows so event invalidation uses a single indexed path without legacy
//! carrier fallbacks or prefix range scans.

mod common;

use common::Events;
use rusqlite::{Connection, params};
use steve_store::{BusEvent, FnPublisher, Store, db, github};
use steve_types::{DomainEvent, WorkEvent};

fn has_item_event_for(events: &[BusEvent], ws_id: &str, item_id: &str) -> bool {
    events.iter().any(|ev| {
        matches!(
            ev,
            BusEvent::Domain(DomainEvent::Work(WorkEvent::Item { ws, id }))
                if ws.as_str() == ws_id && id.as_str() == item_id
        )
    })
}

#[test]
fn migration_174_backfills_analysis_index_links_idempotently_and_enables_target_events() {
    let idx = db::MIGRATIONS
        .iter()
        .position(|sql| sql.contains("'github_analysis_target'"))
        .expect("174.sql migration backfilling github_analysis_target and github_analysis_repo");

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("steve_174.sqlite3");
    db::testkit::migrate_to(&path, idx).unwrap();

    // Seed workspace, connection/repo/PR/Issue rows, completed items, and pre-migration
    // `github_analysis` rows without auxiliary index links.
    {
        let c = Connection::open(&path).unwrap();
        c.execute_batch("PRAGMA foreign_keys = ON;").unwrap();
        c.execute_batch(
            "INSERT INTO workspaces(id, name, created) VALUES ('ws_1', 'Test WS', 1);
             INSERT INTO parties(id, workspace_id, type, name, created_by, created, updated)
               VALUES ('p_owner', 'ws_1', 'contact', 'Owner', 'owner', 1, 1);
             INSERT INTO accounts(id, workspace_id, system_id, family, party_id, kind, handle, handle_display, display_name, verified, confidence, source, source_label, created, updated)
               VALUES ('acc_1', 'ws_1', 'github', 'code', 'p_owner', 'user', 'owner', 'owner', 'Owner', 1, 1.0, 'manual', 'test', 1, 1);
             INSERT INTO connections(id, workspace_id, account_id, adapter, auth, status, created_by, created, updated)
               VALUES ('conn_1', 'ws_1', 'acc_1', 'github', 'oauth', 'ok', 'owner', 1, 1);
             INSERT INTO gh_repos(id, workspace_id, connection_id, gh_id, owner, name, full_name, default_branch, private, enabled, created, updated) VALUES
               ('ghr_1', 'ws_1', 'conn_1', 101, 'acme', 'one', 'acme/one', 'main', 0, 1, 1, 1),
               ('ghr_2', 'ws_1', 'conn_1', 102, 'acme', 'two', 'acme/two', 'main', 0, 1, 1, 1);
             INSERT INTO gh_prs(id, workspace_id, repo_id, number, gh_id, title, url, state, draft, head_ref, head_sha, base_ref, author_login, created, updated) VALUES
               ('ghp_10', 'ws_1', 'ghr_1', 10, 1010, 'Pre-carrier PR #10', 'https://github.com/acme/one/pull/10', 'open', 0, 'feat-10', 'sha_10_a', 'main', 'dev', 1, 1),
               ('ghp_11', 'ws_1', 'ghr_1', 11, 1011, 'Carrier PR #11', 'https://github.com/acme/one/pull/11', 'open', 0, 'feat-11', 'sha_11_a', 'main', 'dev', 1, 1),
               ('ghp_20', 'ws_1', 'ghr_2', 20, 1020, 'Already indexed PR #20', 'https://github.com/acme/two/pull/20', 'open', 0, 'feat-20', 'sha_20_a', 'main', 'dev', 1, 1);
             INSERT INTO gh_issues(id, workspace_id, repo_id, number, title, url, state, author_login, created, updated) VALUES
               ('ghi_30', 'ws_1', 'ghr_1', 30, 'Legacy Issue #30', 'https://github.com/acme/one/issues/30', 'open', 'dev', 1, 1);
             INSERT INTO items(id, workspace_id, no, kind, title, phase, outcome, created, updated) VALUES
               ('it_pr_pre_carrier', 'ws_1', 1, 'task', 'Pre-carrier PR report', 'closed', 'completed', 1, 1),
               ('it_pr_carrier', 'ws_1', 2, 'task', 'Carrier PR report', 'closed', 'completed', 1, 1),
               ('it_issue_legacy', 'ws_1', 3, 'task', 'Legacy Issue report', 'closed', 'completed', 1, 1),
               ('it_already_indexed', 'ws_1', 4, 'task', 'Already indexed PR report', 'closed', 'completed', 1, 1),
               ('it_bad_json', 'ws_1', 5, 'task', 'Bad JSON props', 'closed', 'completed', 1, 1),
               ('it_scalar_subj', 'ws_1', 6, 'task', 'Scalar subject', 'closed', 'completed', 1, 1),
               ('it_bad_kind', 'ws_1', 7, 'task', 'Unknown subject kind', 'closed', 'completed', 1, 1),
               ('it_empty_repo', 'ws_1', 8, 'task', 'Empty repo_id', 'closed', 'completed', 1, 1),
               ('it_float_num', 'ws_1', 9, 'task', 'Float number', 'closed', 'completed', 1, 1);",
        )
        .unwrap();

        let ins = "INSERT INTO links(workspace_id, subject_type, subject_id, predicate, object_type, object_id, props, source, confidence, created) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 'github', 1.0, ?8)";
        // 1. Pre-carrier PR report (no carrier, no aux links)
        c.execute(
            ins,
            params![
                "ws_1",
                "item",
                "it_pr_pre_carrier",
                "github_analysis",
                "event",
                "ev_10",
                r#"{"subject":{"kind":"pr_review","repo_id":"ghr_1","number":10,"head":"sha_10_a","base":"main"},"report":"r10"}"#,
                150_i64
            ],
        )
        .unwrap();

        // 2. Carrier PR report with TWO historical push rows (min created = 100) + carrier link, no aux links
        c.execute(
            ins,
            params![
                "ws_1",
                "item",
                "it_pr_carrier",
                "github_analysis",
                "event",
                "ev_11_a",
                r#"{"subject":{"kind":"pr_review","repo_id":"ghr_1","number":11,"head":"sha_11_old","base":"main"},"report":"r11a"}"#,
                100_i64
            ],
        )
        .unwrap();
        c.execute(
            ins,
            params![
                "ws_1",
                "item",
                "it_pr_carrier",
                "github_analysis",
                "event",
                "ev_11_b",
                r#"{"subject":{"kind":"pr_review","repo_id":"ghr_1","number":11,"head":"sha_11_a","base":"main"},"report":"r11b"}"#,
                250_i64
            ],
        )
        .unwrap();
        c.execute(
            ins,
            params![
                "ws_1",
                "item",
                "it_pr_carrier",
                "github_pr_review_carrier",
                "gh_pr_review",
                "ghr_1:11",
                "{}",
                100_i64
            ],
        )
        .unwrap();

        // 3. Legacy Issue report (no aux links)
        c.execute(
            ins,
            params![
                "ws_1",
                "item",
                "it_issue_legacy",
                "github_analysis",
                "event",
                "ev_30",
                r#"{"subject":{"kind":"issue_triage","repo_id":"ghr_1","number":30},"report":"r30"}"#,
                180_i64
            ],
        )
        .unwrap();

        // 4. Already-indexed PR report (created = 999 must stay untouched by ON CONFLICT DO NOTHING)
        c.execute(
            ins,
            params![
                "ws_1",
                "item",
                "it_already_indexed",
                "github_analysis",
                "event",
                "ev_20",
                r#"{"subject":{"kind":"pr_review","repo_id":"ghr_2","number":20,"head":"sha_20_a","base":"main"},"report":"r20"}"#,
                50_i64
            ],
        )
        .unwrap();
        c.execute(
            ins,
            params![
                "ws_1",
                "item",
                "it_already_indexed",
                "github_analysis_target",
                "gh_pr_review",
                "ghr_2:20",
                "{}",
                999_i64
            ],
        )
        .unwrap();
        c.execute(
            ins,
            params![
                "ws_1",
                "item",
                "it_already_indexed",
                "github_analysis_repo",
                "gh_repo",
                "ghr_2",
                "{}",
                999_i64
            ],
        )
        .unwrap();

        // 5. Invalid / non-matching rows that migration must safely skip
        c.execute(
            ins,
            params![
                "ws_1",
                "item",
                "it_bad_json",
                "github_analysis",
                "event",
                "ev_bad_json",
                "{not valid json",
                300_i64
            ],
        )
        .unwrap();
        c.execute(
            ins,
            params![
                "ws_1",
                "item",
                "it_scalar_subj",
                "github_analysis",
                "event",
                "ev_scalar",
                r#"{"subject":42,"report":"bad"}"#,
                301_i64
            ],
        )
        .unwrap();
        c.execute(
            ins,
            params![
                "ws_1",
                "item",
                "it_bad_kind",
                "github_analysis",
                "event",
                "ev_bad_kind",
                r#"{"subject":{"kind":"other","repo_id":"ghr_1","number":1}}"#,
                302_i64
            ],
        )
        .unwrap();
        c.execute(
            ins,
            params![
                "ws_1",
                "item",
                "it_empty_repo",
                "github_analysis",
                "event",
                "ev_empty_repo",
                r#"{"subject":{"kind":"pr_review","repo_id":"","number":1}}"#,
                303_i64
            ],
        )
        .unwrap();
        c.execute(
            ins,
            params![
                "ws_1",
                "item",
                "it_float_num",
                "github_analysis",
                "event",
                "ev_float",
                r#"{"subject":{"kind":"issue_triage","repo_id":"ghr_1","number":9.5}}"#,
                304_i64
            ],
        )
        .unwrap();
        c.execute(
            ins,
            params![
                "ws_1",
                "session",
                "sess_1",
                "github_analysis",
                "event",
                "ev_sess",
                r#"{"subject":{"kind":"pr_review","repo_id":"ghr_1","number":99}}"#,
                305_i64
            ],
        )
        .unwrap();
        c.execute(
            ins,
            params![
                "ws_1",
                "item",
                "it_bad_json",
                "follows",
                "event",
                "ev_follows",
                r#"{"subject":{"kind":"pr_review","repo_id":"ghr_1","number":98}}"#,
                306_i64
            ],
        )
        .unwrap();

        let snapshot =
            |conn: &Connection| -> Vec<(String, String, String, String, String, String, i64)> {
                let mut st = conn
                .prepare(
                    "SELECT workspace_id, subject_type, subject_id, predicate, object_type, object_id, created
                     FROM links
                     ORDER BY workspace_id, subject_type, subject_id, predicate, object_type, object_id",
                )
                .unwrap();
                st.query_map([], |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                        r.get(5)?,
                        r.get(6)?,
                    ))
                })
                .unwrap()
                .map(Result::unwrap)
                .collect()
            };

        db::migrate(&c).unwrap();
        let after_first = snapshot(&c);

        // Re-running migration SQL must be strictly idempotent.
        c.execute_batch(db::MIGRATIONS[idx]).unwrap();
        let after_second = snapshot(&c);
        assert_eq!(
            after_first, after_second,
            "migration 174 must be idempotent"
        );
        assert_eq!(db::compat(&c).unwrap().schema, db::SCHEMA_VERSION);
        let fk_errors: i64 = c
            .query_row("SELECT count(*) FROM pragma_foreign_key_check", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(fk_errors, 0);

        let aux_rows: Vec<(String, String, String, String, i64)> = after_first
            .into_iter()
            .filter(|(_, _, _, pred, _, _, _)| {
                pred == github::ANALYSIS_TARGET_PREDICATE || pred == github::ANALYSIS_REPO_PREDICATE
            })
            .map(|(_, _, subj, pred, obj_t, obj_id, created)| (subj, pred, obj_t, obj_id, created))
            .collect();

        assert_eq!(
            aux_rows,
            vec![
                (
                    "it_already_indexed".into(),
                    github::ANALYSIS_REPO_PREDICATE.into(),
                    github::REPO_TARGET_OBJECT_KIND.into(),
                    "ghr_2".into(),
                    999,
                ),
                (
                    "it_already_indexed".into(),
                    github::ANALYSIS_TARGET_PREDICATE.into(),
                    github::PR_TARGET_OBJECT_KIND.into(),
                    "ghr_2:20".into(),
                    999,
                ),
                (
                    "it_issue_legacy".into(),
                    github::ANALYSIS_REPO_PREDICATE.into(),
                    github::REPO_TARGET_OBJECT_KIND.into(),
                    "ghr_1".into(),
                    180,
                ),
                (
                    "it_issue_legacy".into(),
                    github::ANALYSIS_TARGET_PREDICATE.into(),
                    github::ISSUE_TARGET_OBJECT_KIND.into(),
                    "ghr_1:30".into(),
                    180,
                ),
                (
                    "it_pr_carrier".into(),
                    github::ANALYSIS_REPO_PREDICATE.into(),
                    github::REPO_TARGET_OBJECT_KIND.into(),
                    "ghr_1".into(),
                    100,
                ),
                (
                    "it_pr_carrier".into(),
                    github::ANALYSIS_TARGET_PREDICATE.into(),
                    github::PR_TARGET_OBJECT_KIND.into(),
                    "ghr_1:11".into(),
                    100,
                ),
                (
                    "it_pr_pre_carrier".into(),
                    github::ANALYSIS_REPO_PREDICATE.into(),
                    github::REPO_TARGET_OBJECT_KIND.into(),
                    "ghr_1".into(),
                    150,
                ),
                (
                    "it_pr_pre_carrier".into(),
                    github::ANALYSIS_TARGET_PREDICATE.into(),
                    github::PR_TARGET_OBJECT_KIND.into(),
                    "ghr_1:10".into(),
                    150,
                ),
            ]
        );
    }

    let events = Events::default();
    let sink = events.clone();
    let store = Store::open(&path, FnPublisher(move |e| sink.0.lock().unwrap().push(e))).unwrap();
    events.take();

    // Pre-carrier PR report (11-18..12-02) receives WorkEvent::Item when PR head updates.
    store
        .write(|tx| {
            github::upsert_pr(
                tx,
                &github::PrRow {
                    id: "ghp_10".into(),
                    workspace_id: "ws_1".into(),
                    repo_id: "ghr_1".into(),
                    number: 10,
                    gh_id: 1010,
                    title: "Pre-carrier PR #10".into(),
                    url: "https://github.com/acme/one/pull/10".into(),
                    state: "open".into(),
                    draft: false,
                    head_ref: "feat-10".into(),
                    head_sha: "sha_10_b".into(),
                    base_ref: "main".into(),
                    author_login: "dev".into(),
                    author_account_id: None,
                    opened_by: "other".into(),
                    body_excerpt: String::new(),
                    checks_state: "none".into(),
                    review_state: "none".into(),
                    mergeable: None,
                    item_id: None,
                    link_source: None,
                    created: 1,
                    updated: 10,
                    merged_at: None,
                    closed_at: None,
                },
            )
        })
        .unwrap();
    let evs = events.take();
    assert!(
        has_item_event_for(&evs, "ws_1", "it_pr_pre_carrier"),
        "pre-carrier PR report must emit WorkEvent::Item after migration 174"
    );

    // Carrier PR report receives WorkEvent::Item when PR closes.
    store
        .write(|tx| {
            github::upsert_pr(
                tx,
                &github::PrRow {
                    id: "ghp_11".into(),
                    workspace_id: "ws_1".into(),
                    repo_id: "ghr_1".into(),
                    number: 11,
                    gh_id: 1011,
                    title: "Carrier PR #11".into(),
                    url: "https://github.com/acme/one/pull/11".into(),
                    state: "closed".into(),
                    draft: false,
                    head_ref: "feat-11".into(),
                    head_sha: "sha_11_a".into(),
                    base_ref: "main".into(),
                    author_login: "dev".into(),
                    author_account_id: None,
                    opened_by: "other".into(),
                    body_excerpt: String::new(),
                    checks_state: "none".into(),
                    review_state: "none".into(),
                    mergeable: None,
                    item_id: None,
                    link_source: None,
                    created: 1,
                    updated: 10,
                    merged_at: None,
                    closed_at: Some(10),
                },
            )
        })
        .unwrap();
    let evs = events.take();
    assert!(
        has_item_event_for(&evs, "ws_1", "it_pr_carrier"),
        "carrier PR report must emit WorkEvent::Item after migration 174"
    );

    // Legacy Issue triage report receives WorkEvent::Item when issue closes.
    store
        .write(|tx| {
            github::upsert_issue(
                tx,
                &github::IssueRow {
                    id: "ghi_30".into(),
                    workspace_id: "ws_1".into(),
                    repo_id: "ghr_1".into(),
                    number: 30,
                    title: "Legacy Issue #30".into(),
                    url: "https://github.com/acme/one/issues/30".into(),
                    state: "closed".into(),
                    labels: Vec::new(),
                    author_login: "dev".into(),
                    author_account_id: None,
                    item_id: None,
                    created: 1,
                    updated: 10,
                },
            )
        })
        .unwrap();
    let evs = events.take();
    assert!(
        has_item_event_for(&evs, "ws_1", "it_issue_legacy"),
        "legacy Issue report must emit WorkEvent::Item after migration 174"
    );

    // Repo disable / delete emits WorkEvent::Item for all migrated reports in ghr_1.
    store.write(|tx| github::delete_repo(tx, "ghr_1")).unwrap();
    let evs = events.take();
    assert!(has_item_event_for(&evs, "ws_1", "it_pr_pre_carrier"));
    assert!(has_item_event_for(&evs, "ws_1", "it_pr_carrier"));
    assert!(has_item_event_for(&evs, "ws_1", "it_issue_legacy"));
    assert!(!has_item_event_for(&evs, "ws_1", "it_already_indexed"));
}
