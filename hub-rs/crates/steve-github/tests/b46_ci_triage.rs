//! End-to-end integration tests for B-46 deterministic CI failure triage (Rules ①–⑤):
//! - Rule ①: deduplicate per `(repo, PR/branch, head_sha)` and merge updates into the same card.
//! - Rule ②: reuse `CheckConclusion::is_failure()` (`failure`, `timed_out`, `action_required`,
//!   `startup_failure`) as the single source of truth; `cancelled`, `skipped`, and superseded
//!   commits are suppressed.
//! - Rule ③: deterministic infrastructure classification proposes `gh_ci_rerun` (executes GitHub
//!   `rerun-failed-jobs` on approval without creating a repair item) and alerts maintainers on
//!   consecutive default-branch infrastructure failures.
//! - Rule ④: PRs with existing owners (linked item or owner/external implementation lane) forward
//!   concise summaries instead of opening new proposal items.
//! - Rule ⑤: repository-declared required/gate checks scope evaluation and ignore non-gate checks.

use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::{Request, header};
use serde_json::{Value, json};
use steve_flow::testkit::{CoreCall as FlowCall, FakeCore};
use steve_flow::{FlowCx, FlowSetup, GraphEngine};
use steve_github::fake::{FakeGitHub, Fault, defaults};
use steve_github::{GitHub, GitHubEnv, accept, ci_triage, flow, hooks, manifest, repos};
use steve_modules::accounts::connections::{self, Connections, ConnectionsConfig};
use steve_modules::testkit::{ME, TestEnv, WS, call, caller};
use steve_modules::vault::Vault;
use steve_modules::vault::keystore::FileKeyStore;
use steve_modules::{Caller, decisions};
use steve_store::github::fixtures::{FixtureValue, Inspect, Seed};
use steve_types::{CiFailureCategory, CiSuggestedAction, DecisionPrompt, DecisionStatus};
use tempfile::TempDir;
use tower::ServiceExt;

const ORIGIN: &str = "http://hub.test:8440";
const REPO: &str = defaults::REPO;

struct H {
    env: TestEnv,
    _keys: TempDir,
    gh: GitHub,
    api: Router,
    fake: FakeGitHub,
    flow: Arc<FlowCx>,
    flow_core: Arc<FakeCore>,
    repo: String,
}

async fn nav(r: &Router, who: &Caller, uri: &str) -> (u16, String) {
    let mut req = Request::builder()
        .method("GET")
        .uri(uri)
        .body(Body::empty())
        .expect("request");
    req.extensions_mut().insert(who.clone());
    let res = r.clone().oneshot(req).await.expect("infallible");
    let loc = res
        .headers()
        .get(header::LOCATION)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_string();
    (res.status().as_u16(), loc)
}

fn q(h: &H, field: Inspect, p: &[&dyn FixtureValue]) -> Value {
    field.read(h.env.store(), p).expect("fixture assertion")
}

fn steve_main_messages(store: &steve_store::Store) -> Vec<steve_store::Message> {
    store
        .messages()
        .list(WS, steve_store::thread::MAIN_SPACE, 200)
        .expect("list main messages")
        .into_iter()
        .filter(|m| m.author == "steve")
        .collect()
}

fn all_notices(store: &steve_store::Store) -> Vec<steve_store::thread::ThreadNotice> {
    store
        .read(|r| steve_store::thread::list_notices(r, WS, 200))
        .expect("list thread_notices")
}

async fn setup() -> H {
    let fake = FakeGitHub::start().await.expect("fake github");
    let flow_core = Arc::new(FakeCore::default());
    let setup = FlowSetup::new(flow_core.clone())
        .item_finder(flow::BY, Arc::new(flow::GhPrFinder))
        .action(Arc::new(flow::GhItemLink));
    let mut slot = None;
    let env = TestEnv::new(|r| {
        connections::register(r);
        setup.register(r);
        slot = Some(accept::register(r));
    });
    *flow_core.store.lock().expect("lock") = Some(env.store().clone());
    let keys = tempfile::tempdir().expect("tmp");
    let vault = Vault::new(
        env.store().clone(),
        Arc::new(FileKeyStore::open(keys.path()).expect("keys")),
    );
    vault.init(WS, ME).expect("vault init");
    let cfg = ConnectionsConfig::new(vec![ORIGIN.into()], true, |_| None);
    let mut b = Connections::builder(env.modules.clone(), vault.clone(), cfg);
    for p in steve_github::providers() {
        b = b.provider(p);
    }
    let conns = b.build();
    let gh = GitHub::new(
        conns.clone(),
        GitHubEnv {
            api_base: fake.url(),
            ..Default::default()
        },
        Arc::new(steve_runtime::cache::Caches::new(Default::default())),
    );
    let flow_cx = setup
        .action(Arc::new(steve_github::automation::Analyze::new(&gh)))
        .connections(conns.clone())
        .build(env.modules.clone(), Arc::new(GraphEngine));
    slot.expect("slot").bind(&gh);
    gh.set_flow(flow_cx.clone());
    gh.set_event_sink(Arc::new(flow::FlowSink(Arc::new(flow_cx.clone()))));

    let api = manifest::routes(gh.clone())
        .merge(repos::routes(gh.clone()))
        .merge(connections::routes(conns.clone()))
        .with_state(env.modules.clone());
    let root: Router = hooks::routes(gh.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    tokio::spawn(async move {
        let _ = axum::serve(listener, root).await;
    });
    fake.set_webhook_target(&format!("http://{addr}/hooks/github"));

    env.store()
        .write::<_, steve_store::StoreError>(|c| {
            Seed::InsertBots.apply(c, &[])?;
            Ok(())
        })
        .expect("main bot");

    let mut h = H {
        env,
        _keys: keys,
        gh,
        api,
        fake,
        flow: flow_cx,
        flow_core,
        repo: String::new(),
    };
    let me = caller(WS, ME);
    let (s, v) = call(
        &h.api,
        Some(&me),
        "POST",
        "/github/app/manifest",
        Some(&json!({})),
    )
    .await;
    assert_eq!(s, 200, "{v}");
    let state = v["state"].as_str().expect("state");
    let code = h.fake.manifest_code();
    let (s, loc1) = nav(
        &h.api,
        &me,
        &format!("/github/app/manifest/callback?code={code}&state={state}"),
    )
    .await;
    assert_eq!(s, 302, "callback redirect: {loc1}");
    assert!(!loc1.contains("err"), "callback failed: {loc1}");
    let (s, loc2) = nav(
        &h.api,
        &me,
        &format!(
            "/github/app/installed?installation_id={}&setup_action=install",
            defaults::INSTALLATION_ID
        ),
    )
    .await;
    assert_eq!(s, 302, "installed redirect: {loc2}");
    assert!(!loc2.contains("err"), "installed failed: {loc2}");
    let conn_id = q(&h, Inspect::ConnectionsId2, &[])
        .as_str()
        .expect("connection")
        .to_string();
    let (s, v) = call(
        &h.api,
        Some(&me),
        "POST",
        "/github/repos",
        Some(&json!({"connection_id": conn_id, "gh_id": defaults::REPO_ID})),
    )
    .await;
    assert_eq!(s, 200, "{v}");
    h.gh.settle().await;
    h.repo = v["id"].as_str().expect("repo").to_string();
    h
}

async fn settle_all(h: &H) {
    for _ in 0..5 {
        h.gh.settle().await;
        h.flow.run_followups().await;
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

const TEST_CI_WORKFLOW_YAML: &str = r#"
jobs:
  web:
    timeout-minutes: 20
  rust-build-linux:
    name: rust-build (ubuntu-22.04)
    timeout-minutes: 45
  rust-build-macos:
    name: rust-build (macos-15)
    timeout-minutes: 60
  rust-test-linux:
    name: rust-test (ubuntu-22.04, ${{ matrix.shard }}/${{ matrix.shards }})
    needs: [rust-build-linux]
    timeout-minutes: 45
  rust-test-macos:
    name: rust-test (macos-15, ${{ matrix.shard }}/${{ matrix.shards }})
    needs: [rust-build-macos]
    timeout-minutes: 45
  rust-linux:
    name: rust (ubuntu-22.04)
    needs: [rust-build-linux, rust-test-linux]
    timeout-minutes: 5
  rust-macos:
    name: rust (macos-15)
    needs: [rust-build-macos, rust-test-macos]
    timeout-minutes: 5
  test:
    name: CI gate
    needs: [web, rust-build-linux, rust-build-macos, rust-test-linux, rust-test-macos, rust-linux, rust-macos]
    timeout-minutes: 5
"#;

fn install_ci_workflow(h: &H, sha: &str) {
    h.fake
        .set_repo_file(REPO, sha, ".github/workflows/ci.yml", TEST_CI_WORKFLOW_YAML);
}

async fn emit_suite_completed(h: &H, sha: &str, branch: &str) {
    let payload = json!({
        "action": "completed",
        "check_suite": {
            "id": 9001,
            "head_branch": branch,
            "head_sha": sha,
            "status": "completed",
            "conclusion": "failure",
            "pull_requests": []
        },
        "repository": {"id": defaults::REPO_ID, "full_name": REPO},
        "installation": {"id": defaults::INSTALLATION_ID}
    });
    let res = h.fake.emit("check_suite", &payload).await.expect("emit");
    assert_eq!(res.status, 202);
    settle_all(h).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn b46_rule2_cancelled_and_superseded_do_not_trigger_proposals() {
    let h = setup().await;
    let main_sha = defaults::BASE_SHA;

    // Cancelled + skipped on main -> zero proposal items and zero rerun cards.
    h.fake.set_check(REPO, main_sha, "build", Some("success"));
    h.fake.set_check(REPO, main_sha, "e2e", Some("cancelled"));
    h.fake.set_check(REPO, main_sha, "docs", Some("skipped"));
    emit_suite_completed(&h, main_sha, "main").await;
    assert!(
        h.flow_core.created().is_empty(),
        "cancelled/skipped must never create proposal items"
    );
    assert!(
        h.env.store().decisions().open(WS).unwrap().is_empty(),
        "cancelled/skipped must never open rerun cards"
    );

    // Superseded commit on main (live ref already moved to newer_sha) -> suppressed.
    let old_sha = "1111111111111111111111111111111111111111";
    let newer_sha = "2222222222222222222222222222222222222222";
    h.fake.with(|w| {
        if let Some(r) = w.repos.get_mut(REPO) {
            r.branches.insert("main".into(), newer_sha.into());
        }
    });
    h.fake.set_check(REPO, old_sha, "build", Some("failure"));
    emit_suite_completed(&h, old_sha, "main").await;
    assert!(
        h.flow_core.created().is_empty(),
        "superseded default-branch commit must not propose a fix item"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn b46_rule1_and_rule3_infra_failure_dedupes_reruns_and_alerts_maintainer() {
    let h = setup().await;
    let sha1 = defaults::BASE_SHA;

    // 1) First failing run on main: runner received shutdown signal -> opens 1 gh_ci_rerun card, 0 repair items.
    let job1 = h.fake.set_check(REPO, sha1, "macos-1", Some("failure"));
    let run1 = h.fake.run_of(job1).expect("actions run_id");
    h.fake.set_check_steps(job1, &["Set up job", "Run tests"]);
    h.fake.set_check_annotations(
        job1,
        vec![json!({
            "path": ".github",
            "annotation_level": "failure",
            "title": "",
            "message": "The runner has received a shutdown signal."
        })],
    );
    emit_suite_completed(&h, sha1, "main").await;
    assert!(
        h.flow_core.created().is_empty(),
        "infra failure must propose rerun instead of opening a code-fix item"
    );
    let open = h.env.store().decisions().open(WS).unwrap();
    assert_eq!(open.len(), 1);
    assert_eq!(open[0].subject_type, steve_types::GH_CI_RERUN);
    assert_eq!(open[0].revision, 1);

    // 2) Second failing run on the SAME (repo, sha1, ["macos-1"]) (e.g. second run/attempt) merges into the SAME card.
    let (job2, run2) = h.fake.with(|w| {
        let suite = w.id();
        let run_id = w.id();
        let job_id = w.id();
        let started = w.check_runs.last().map(|c| c.started + 1).unwrap_or(2);
        w.check_runs.push(steve_github::fake::CheckRun {
            id: job_id,
            repo: REPO.into(),
            head_sha: sha1.into(),
            name: "macos-1".into(),
            status: "completed".into(),
            conclusion: Some("failure".into()),
            suite_id: suite,
            run_id: Some(run_id),
            started,
            completed: Some(started),
        });
        (job_id, run_id)
    });
    assert_ne!(run1, run2);
    h.fake.set_check_steps(job2, &["Set up job", "Run tests"]);
    h.fake.set_check_annotations(
        job2,
        vec![json!({
            "path": ".github",
            "annotation_level": "failure",
            "title": "",
            "message": "Artifact service responded with 503"
        })],
    );
    emit_suite_completed(&h, sha1, "main").await;
    let open = h.env.store().decisions().open(WS).unwrap();
    assert_eq!(
        open.len(),
        1,
        "must merge into the single open card for the same failed job set"
    );
    assert_eq!(open[0].revision, 2);
    let Some(DecisionPrompt::CiFailureProposal {
        failed,
        category,
        suggested_action,
        ..
    }) = &open[0].question_template
    else {
        panic!("expected CiFailureProposal");
    };
    assert_eq!(failed.len(), 1);
    assert_eq!(failed[0].name, "macos-1");
    assert_eq!(*category, CiFailureCategory::Infrastructure);
    assert_eq!(*suggested_action, CiSuggestedAction::RerunFailedJobs);

    // 3) Owner approves "yes" -> executes GitHub rerun-failed-jobs for BOTH runs via durable gh_effects.
    let dec_id = open[0].id.clone();
    let (m, who, did) = (h.env.modules.clone(), caller(WS, ME), dec_id.clone());
    let decided = tokio::task::spawn_blocking(move || {
        decisions::dispatch(&m, &who, &did, "yes", "").expect("gh_ci_rerun module decision")
    })
    .await
    .expect("join")
    .expect("approve rerun");
    assert_eq!(decided.result["choice"], json!("yes"));
    assert_eq!(decided.status, DecisionStatus::Resolved);
    settle_all(&h).await;
    assert_eq!(
        h.fake.reruns(run1),
        1,
        "must invoke GitHub rerun-failed-jobs on run1"
    );
    assert_eq!(
        h.fake.reruns(run2),
        1,
        "must invoke GitHub rerun-failed-jobs on run2"
    );
    assert!(
        steve_main_messages(h.env.store()).is_empty(),
        "rerun_done must not post an untyped message into main thread: {:?}",
        steve_main_messages(h.env.store())
    );
    let notices = all_notices(h.env.store());
    let rerun_notices: Vec<_> = notices
        .iter()
        .filter(|n| n.code.as_deref() == Some("github.ci.rerun_done"))
        .collect();
    assert_eq!(rerun_notices.len(), 1, "{notices:?}");
    assert_eq!(rerun_notices[0].kind, "system");
    assert_eq!(rerun_notices[0].level, "success");
    assert!(rerun_notices[0].host_message_id.is_none());

    // 4) Second consecutive default-branch infra failure (GitHub 618) alerts maintainer via typed notice.
    let sha2 = "3333333333333333333333333333333333333333";
    h.fake.with(|w| {
        if let Some(r) = w.repos.get_mut(REPO) {
            r.branches.insert("main".into(), sha2.into());
        }
    });
    let job3 = h.fake.set_check(REPO, sha2, "build", Some("failure"));
    h.fake.set_check_annotations(
        job3,
        vec![json!({
            "path": ".github",
            "annotation_level": "failure",
            "title": "",
            "message": "Failed to download action: HTTP status 618"
        })],
    );
    emit_suite_completed(&h, sha2, "main").await;
    assert!(
        steve_main_messages(h.env.store()).is_empty(),
        "consecutive infra alert must not post an untyped message into main thread: {:?}",
        steve_main_messages(h.env.store())
    );
    let expected_key = ci_triage::default_branch_infra_streak_causal_key(&h.repo);
    let notices = all_notices(h.env.store());
    let infra_notice = notices
        .iter()
        .find(|n| n.code.as_deref() == Some(ci_triage::CI_INFRA_STREAK_NOTICE_CODE))
        .expect("expected consecutive infra alert notice");
    assert_eq!(
        infra_notice.causal_key.as_deref(),
        Some(expected_key.as_str())
    );
    assert_eq!(infra_notice.kind, "system");
    assert_eq!(infra_notice.level, "warn");
    assert!(infra_notice.host_message_id.is_none());
    assert!(infra_notice.closed_at.is_none());
    assert_eq!(
        infra_notice.params.as_ref().and_then(|p| p.get("count")),
        Some(&json!(3))
    );
    assert_eq!(
        notices
            .iter()
            .filter(
                |n| n.causal_key.as_deref() == Some(expected_key.as_str()) && n.closed_at.is_none()
            )
            .count(),
        1,
        "consecutive infra failures must dedupe into one open notice per branch: {notices:?}"
    );

    // 5) Passing check run on default branch auto-closes the open infra-streak notice (`closed_by = "recovered"`).
    let sha3 = "4444444444444444444444444444444444444444";
    h.fake.with(|w| {
        if let Some(r) = w.repos.get_mut(REPO) {
            r.branches.insert("main".into(), sha3.into());
        }
    });
    h.fake.set_check(REPO, sha3, "build", Some("success"));
    let ok_payload = json!({
        "action": "completed",
        "check_suite": {
            "id": 9002,
            "head_branch": "main",
            "head_sha": sha3,
            "status": "completed",
            "conclusion": "success",
            "pull_requests": []
        },
        "repository": {"id": defaults::REPO_ID, "full_name": REPO},
        "installation": {"id": defaults::INSTALLATION_ID}
    });
    let res = h.fake.emit("check_suite", &ok_payload).await.expect("emit");
    assert_eq!(res.status, 202);
    settle_all(&h).await;
    let closed_notice = all_notices(h.env.store())
        .into_iter()
        .find(|n| n.id == infra_notice.id)
        .expect("infra notice still present as closed row");
    assert!(closed_notice.closed_at.is_some());
    assert_eq!(closed_notice.closed_by.as_deref(), Some("recovered"));

    // 6) Re-trigger consecutive infra alerts, then reset via non-rerun code failure -> also auto-closes.
    for sha_n in [
        "5555555555555555555555555555555555555555",
        "6666666666666666666666666666666666666666",
    ] {
        h.fake.with(|w| {
            if let Some(r) = w.repos.get_mut(REPO) {
                r.branches.insert("main".into(), sha_n.into());
            }
        });
        let j = h.fake.set_check(REPO, sha_n, "build", Some("failure"));
        h.fake.set_check_annotations(
            j,
            vec![json!({
                "path": ".github",
                "annotation_level": "failure",
                "title": "",
                "message": "Artifact service responded with 503"
            })],
        );
        emit_suite_completed(&h, sha_n, "main").await;
    }
    let reopened = all_notices(h.env.store())
        .into_iter()
        .find(|n| n.causal_key.as_deref() == Some(expected_key.as_str()) && n.closed_at.is_none())
        .expect("reopened infra streak notice");
    let sha_code = "7777777777777777777777777777777777777777";
    h.fake.with(|w| {
        if let Some(r) = w.repos.get_mut(REPO) {
            r.branches.insert("main".into(), sha_code.into());
        }
    });
    let j_code = h.fake.set_check(REPO, sha_code, "build", Some("failure"));
    h.fake.set_check_annotations(
        j_code,
        vec![json!({
            "path": "src/main.rs",
            "annotation_level": "failure",
            "title": "",
            "message": "assertion failed in unit test"
        })],
    );
    emit_suite_completed(&h, sha_code, "main").await;
    let closed_by_code = all_notices(h.env.store())
        .into_iter()
        .find(|n| n.id == reopened.id)
        .expect("closed notice");
    assert!(closed_by_code.closed_at.is_some());
    assert_eq!(closed_by_code.closed_by.as_deref(), Some("reset"));
    assert!(steve_main_messages(h.env.store()).is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn b46_rule4_owned_pr_forwards_summary_and_never_opens_new_item() {
    let h = setup().await;
    // Connect PAT so `defaults::USER` is recognized as the workspace owner's GitHub handle (`opened_by == "me"`).
    let me = caller(WS, ME);
    let (s, c) = call(
        &h.api,
        Some(&me),
        "POST",
        "/connections",
        Some(&json!({"adapter": "github_pat", "fields": {"令牌": defaults::PAT}, "config": {"api_base": h.fake.url()}})),
    )
    .await;
    assert_eq!(s, 200, "{c}");

    let sha = "4444444444444444444444444444444444444444";
    let pr_no = h
        .fake
        .open_pr(
            REPO,
            "feat/lane-x",
            sha,
            "feat: external lane PR",
            "",
            defaults::USER,
        )
        .expect("open pr");
    h.gh.poll_repo(&h.repo).await.expect("poll pr");
    settle_all(&h).await;

    let job = h.fake.set_check(REPO, sha, "rust-test", Some("failure"));
    h.fake.set_check_annotations(
        job,
        vec![json!({
            "path": "src/lib.rs",
            "annotation_level": "failure",
            "title": "test failed",
            "message": "assertion failed"
        })],
    );
    h.gh.poll_repo(&h.repo).await.expect("poll checks");
    settle_all(&h).await;

    assert!(
        h.flow_core.created().is_empty(),
        "owned external-lane PR must never open a new proposal item"
    );
    assert!(
        steve_main_messages(h.env.store()).is_empty(),
        "owned external-lane PR code failure must stay out of main thread: {:?}",
        steve_main_messages(h.env.store())
    );
    assert!(
        all_notices(h.env.store()).is_empty(),
        "owned external-lane PR code failure must suppress notice: {:?}",
        all_notices(h.env.store())
    );
    assert!(
        !h.flow_core
            .calls()
            .iter()
            .any(|c| matches!(c, FlowCall::Create(_)))
    );
    let persisted = persisted_poll_state(h.env.store(), &h.repo);
    let pr = h
        .env
        .store()
        .read(|r| steve_store::github::pr_by_number(r, &h.repo, pr_no as i64))
        .expect("db")
        .expect("pr");
    let expected_ext = ci_triage::ci_failure_external_id_for_pr(&pr.id, sha, &job.to_string());
    assert!(
        persisted["emitted_ci_failures"]
            .as_array()
            .is_some_and(|arr| arr
                .iter()
                .any(|v| v.as_str() == Some(expected_ext.as_str()))),
        "owned PR failure must still record github.check_failed signal: {persisted}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn b46_rule5_non_gate_checks_ignored_and_gate_deps_included() {
    let h = setup().await;
    let sha = defaults::BASE_SHA;
    h.fake
        .set_branch_required_checks(REPO, "main", &["CI Gate"]);

    // Non-gate check (e.g. advisory code reviewer) fails while declared CI Gate succeeds -> ignored.
    h.fake
        .set_external_check(REPO, sha, "Copilot", Some("failure"));
    h.fake.set_check(REPO, sha, "CI Gate", Some("success"));
    emit_suite_completed(&h, sha, "main").await;
    assert!(
        h.flow_core.created().is_empty(),
        "non-gate check failure must not propose an item when declared gate checks pass"
    );

    // Same-workflow dependency job + CI Gate fail -> proposes item listing gate + dep, NOT Copilot.
    let sha2 = "5555555555555555555555555555555555555555";
    h.fake.with(|w| {
        if let Some(r) = w.repos.get_mut(REPO) {
            r.branches.insert("main".into(), sha2.into());
        }
    });
    h.fake
        .set_external_check(REPO, sha2, "Copilot", Some("failure"));
    h.fake.set_check(REPO, sha2, "rust-test", Some("failure"));
    h.fake.set_check(REPO, sha2, "CI Gate", Some("failure"));
    emit_suite_completed(&h, sha2, "main").await;

    assert!(h.flow_core.created().is_empty());
    let candidates = h.flow_core.candidates();
    assert_eq!(candidates.len(), 1);
    let Some(steve_types::CiFailureProposalData { failed, .. }) = &candidates[0].ci_failure else {
        panic!("expected structured ci_failure: {:?}", candidates[0]);
    };
    let names: Vec<&str> = failed.iter().map(|c| c.name.as_str()).collect();
    assert!(names.contains(&"CI Gate"), "{names:?}");
    assert!(names.contains(&"rust-test"), "{names:?}");
    assert!(
        !names.contains(&"Copilot"),
        "non-gate check must stay excluded: {names:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn b46_unowned_pr_code_failure_reaches_item_proposal_through_template_graph() {
    let h = setup().await;
    let sha = "6666666666666666666666666666666666666666";
    // Third-party non-draft PR with no linked item, no assignees, and not opened by workspace owner.
    let pr_no = h
        .fake
        .open_pr(
            REPO,
            "contrib/fix-docs",
            sha,
            "docs: external contributor PR",
            "",
            "contrib-alice",
        )
        .expect("open third-party pr");
    h.gh.poll_repo(&h.repo).await.expect("poll pr");
    settle_all(&h).await;

    let job = h.fake.set_check(REPO, sha, "rust-test", Some("failure"));
    h.fake.set_check_annotations(
        job,
        vec![json!({
            "path": "src/main.rs",
            "annotation_level": "failure",
            "title": "compile error",
            "message": "mismatched types"
        })],
    );
    h.gh.poll_repo(&h.repo).await.expect("poll checks");
    settle_all(&h).await;

    assert!(h.flow_core.created().is_empty());
    let candidates = h.flow_core.candidates();
    assert_eq!(
        candidates.len(),
        1,
        "unowned third-party PR code failure must route through template_graph to item.create"
    );
    let Some(steve_types::CiFailureProposalData {
        target,
        category,
        failed,
        ..
    }) = &candidates[0].ci_failure
    else {
        panic!("expected ci_failure: {:?}", candidates[0]);
    };
    assert!(
        matches!(
            target,
            steve_types::CiFailureTarget::PullRequest { number, .. } if *number == pr_no as i64
        ),
        "expected PullRequest #{pr_no}, got {target:?}"
    );
    assert_eq!(*category, CiFailureCategory::CodeFailure);
    assert_eq!(failed.len(), 1);
    assert_eq!(failed[0].name, "rust-test");
}

#[tokio::test(flavor = "multi_thread")]
async fn b46_late_infra_shard_merges_into_open_item_proposal_without_conflicting_rerun_card() {
    let h = setup().await;
    let sha = defaults::BASE_SHA;

    // Seed an existing open code-fix `item` proposal for (REPO, sha, ["macos-runner", "rust-test"]).
    let item = h
        .env
        .store()
        .items()
        .create(
            WS,
            &steve_store::NewItem {
                title: "Fix main CI".into(),
                goal: "Fix macos-runner and rust-test".into(),
                bot_id: String::new(),
                project_id: None,
                kind: None,
                phase: None,
                source: None,
                parent: None,
                tags: vec![],
                requested_by: None,
                title_fallback: false,
                origin: steve_types::ItemOrigin::Requested {
                    by: steve_types::RequestedBy::Member { id: ME.into() },
                },
            },
        )
        .unwrap()
        .expect("item");
    // Seed an existing open code-fix `item_proposal` decision for (REPO, sha, ["macos-runner"]).
    let item_ci = steve_types::CiFailureProposalData {
        repo: REPO.into(),
        target: steve_types::CiFailureTarget::Branch {
            name: "main".into(),
        },
        head_sha: Some(sha.into()),
        url: Some(format!("https://github.com/{REPO}/commit/{sha}")),
        failed: vec![steve_types::CiFailedCheck {
            name: "macos-runner".into(),
            conclusion: Some("failure".into()),
            url: None,
        }],
        category: CiFailureCategory::CodeFailure,
        suggested_action: CiSuggestedAction::FixCode,
        configured_goal: None,
    };
    let item_prompt = DecisionPrompt::ItemProposal(Box::new(steve_types::ItemProposalPrompt {
        path: steve_types::ItemIntakePath::GithubTemplate,
        source_ref: steve_types::SourceRef::GithubRepo {
            connection_id: "c_gh".into(),
            repo_id: h.repo.clone(),
            repo_full_name: REPO.into(),
            event_type: "github.check_failed".into(),
        },
        source_label: format!("GitHub {REPO}"),
        sender_name: None,
        space_id: None,
        title: "Fix main CI".into(),
        summary: "Fix macos-runner".into(),
        link_host: None,
        recent: vec![],
        total_count: 1,
        first_at: 1,
        last_at: 1,
        tier_decide: false,
        extra_options: vec![],
        ci_failure: Some(item_ci),
    }));
    let item_card = h
        .env
        .store()
        .decisions()
        .create(&steve_store::NewDecision {
            workspace_id: WS.into(),
            kind: "propose".into(),
            subject_type: steve_types::ITEM_PROPOSAL_SUBJECT_TYPE.into(),
            subject_id: format!("prp_{}", item.id),
            item_id: None,
            session_id: None,
            question: String::new(),
            question_template: Some(item_prompt),
            draft: Some(
                json!({
                    "repo": REPO,
                    "failed": [{"name": "macos-runner", "conclusion": "failure"}]
                })
                .to_string(),
            ),
            options: Some(vec![
                steve_types::ITEM_PROPOSAL_CHOICE_CREATE.into(),
                steve_types::ITEM_PROPOSAL_CHOICE_DISMISS.into(),
            ]),
            requested_by: "steve".into(),
            source: Some(steve_store::DecisionSource::Revision {
                revision: "create:1".into(),
            }),
            ..Default::default()
        })
        .unwrap()
        .expect("item proposal card");

    // 1) A runtime infra failure matching the SAME `(repo, sha, ["macos-runner"])` merges into the
    //    open item proposal instead of opening a conflicting gh_ci_rerun card.
    let job = h.fake.set_check(REPO, sha, "macos-runner", Some("failure"));
    h.fake.set_check_steps(job, &["Set up job"]);
    h.fake.set_check_annotations(
        job,
        vec![json!({
            "path": ".github",
            "annotation_level": "failure",
            "title": "",
            "message": "The runner has received a shutdown signal."
        })],
    );
    emit_suite_completed(&h, sha, "main").await;

    let open = h.env.store().decisions().open(WS).unwrap();
    assert_eq!(
        open.len(),
        1,
        "matching infra update must merge into open item proposal instead of opening a gh_ci_rerun card"
    );
    assert_eq!(open[0].id, item_card.id);
    assert_eq!(
        open[0].subject_type,
        steve_types::ITEM_PROPOSAL_SUBJECT_TYPE
    );
    assert_eq!(open[0].revision, 2);
    let Some(steve_types::CiFailureProposalData {
        failed,
        category,
        suggested_action,
        ..
    }) = open[0]
        .question_template
        .as_ref()
        .and_then(DecisionPrompt::ci_failure_data)
    else {
        panic!("expected CI failure data on ItemProposal");
    };
    let names: Vec<&str> = failed.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(names, vec!["macos-runner"]);
    assert_eq!(category, CiFailureCategory::CodeFailure);
    assert_eq!(suggested_action, CiSuggestedAction::FixCode);
}

#[tokio::test(flavor = "multi_thread")]
async fn b46_multi_run_rerun_recovers_from_lost_answer_and_partial_failure_without_double_post() {
    let h = setup().await;
    let sha = defaults::BASE_SHA;

    // Two distinct Actions workflow runs failing with infra errors on the same commit.
    let job1 = h.fake.set_check(REPO, sha, "macos-1", Some("failure"));
    let run1 = h.fake.run_of(job1).expect("run1");
    let (job2, run2) = h.fake.with(|w| {
        let suite = w.id();
        let run_id = w.id();
        let job_id = w.id();
        let now = w.check_runs.last().map(|c| c.started).unwrap_or(1);
        w.check_runs.push(steve_github::fake::CheckRun {
            id: job_id,
            repo: REPO.into(),
            head_sha: sha.into(),
            name: "macos-2".into(),
            status: "completed".into(),
            conclusion: Some("failure".into()),
            suite_id: suite,
            run_id: Some(run_id),
            started: now,
            completed: Some(now),
        });
        (job_id, run_id)
    });
    assert_ne!(run1, run2);
    for job in [job1, job2] {
        h.fake.set_check_steps(job, &["Set up job"]);
        h.fake.set_check_annotations(
            job,
            vec![json!({
                "path": ".github",
                "annotation_level": "failure",
                "title": "",
                "message": "The runner has received a shutdown signal."
            })],
        );
    }
    emit_suite_completed(&h, sha, "main").await;

    let open = h.env.store().decisions().open(WS).unwrap();
    assert_eq!(open.len(), 1);
    assert_eq!(open[0].subject_type, steve_types::GH_CI_RERUN);
    // Lock Blocker 1 end-to-end: gh_ci_rerun must surface in DecisionTier::Decide (not Folded).
    let views = {
        use steve_store::Views;
        h.env
            .store()
            .read(|r| r.decision_views().open())
            .expect("decision views")
    };
    let rerun_view = views
        .iter()
        .find(|v| v.id.as_str() == open[0].id)
        .expect("rerun view");
    assert_eq!(
        rerun_view.tier,
        steve_types::DecisionTier::Decide,
        "gh_ci_rerun proposal must surface in Decide tier"
    );

    let dec_id = open[0].id.clone();
    // Attempt 1: run1 gets LostAnswer (queued on GitHub, caller sees 502).
    // Attempt 2: run1 reconciles via GET /actions/runs/{run1} (status=queued), run2 gets 502.
    h.fake.fail_next_on(
        &format!("/actions/runs/{run1}/rerun-failed-jobs"),
        steve_github::fake::Fault::LostAnswer,
    );
    h.fake.fail_next_on(
        &format!("/actions/runs/{run2}/rerun-failed-jobs"),
        steve_github::fake::Fault::Status {
            status: 502,
            message: "Bad Gateway".into(),
        },
    );

    let (m, who, did) = (h.env.modules.clone(), caller(WS, ME), dec_id.clone());
    tokio::task::spawn_blocking(move || {
        decisions::dispatch(&m, &who, &did, "yes", "").expect("approve rerun")
    })
    .await
    .expect("join")
    .expect("approved");
    settle_all(&h).await;

    assert_eq!(q(&h, Inspect::GhEffectsState, &[&dec_id]), json!("unknown"));
    assert_eq!(
        h.fake.reruns(run1),
        1,
        "run1 actually ran before LostAnswer"
    );
    assert_eq!(h.fake.reruns(run2), 0, "run2 not attempted yet");

    // Attempt 2: reconcile run1 (must NOT re-POST run1), attempt run2 -> hits 502 -> Unknown.
    h.env.clock.advance(steve_store::outbox::backoff(1) + 1);
    settle_all(&h).await;
    assert_eq!(q(&h, Inspect::GhEffectsState, &[&dec_id]), json!("unknown"));
    assert_eq!(
        h.fake.reruns(run1),
        1,
        "reconcile must detect queued run1 and not re-POST it"
    );
    assert_eq!(h.fake.reruns(run2), 0, "run2 hit 502 before running");

    // Poison run1 with 403 to prove Attempt 3 skips run1 via persisted `rerun_done` and completes run2.
    h.fake.fail_next_on(
        &format!("/actions/runs/{run1}/rerun-failed-jobs"),
        steve_github::fake::Fault::Status {
            status: 403,
            message: "run already in progress".into(),
        },
    );
    h.env.clock.advance(steve_store::outbox::backoff(2) + 1);
    settle_all(&h).await;

    assert_eq!(q(&h, Inspect::GhEffectsState, &[&dec_id]), json!("done"));
    assert_eq!(h.fake.reruns(run1), 1, "run1 must never be double-POSTed");
    assert_eq!(h.fake.reruns(run2), 1, "run2 must complete on retry");
}

#[tokio::test(flavor = "multi_thread")]
async fn b46_unacquired_macos_runner_with_ci_gate_is_suppressed_with_zero_cards() {
    let h = setup().await;
    h.fake
        .set_branch_required_checks(REPO, "main", &["CI gate"]);

    // 1) ST-544/545/548/549 exact repro: macOS job waited out queue without getting a runner
    //    (`conclusion = cancelled`, `steps = []`, `"not acquired by Runner"`), `rust (macos-15)`
    //    was skipped, Linux jobs succeeded, and `if: always()` `CI gate` exited 1 (`failure`).
    //    Must be treated as non-failure: ZERO proposal items and ZERO rerun cards!
    let sha1 = defaults::BASE_SHA;
    install_ci_workflow(&h, sha1);
    let web1 = h.fake.set_check(REPO, sha1, "web", Some("success"));
    h.fake.set_check_steps(web1, &["Checkout", "Run web"]);
    let mac1 = h
        .fake
        .set_check(REPO, sha1, "rust-build (macos-15)", Some("cancelled"));
    // Zero steps executed on `mac1` (`steps = []` in FakeGitHub default).
    h.fake.set_check_annotations(
        mac1,
        vec![json!({
            "path": ".github",
            "annotation_level": "failure",
            "title": "",
            "message": "The job was not acquired by Runner of type hosted even after multiple attempts"
        })],
    );
    h.fake
        .set_check(REPO, sha1, "rust (macos-15)", Some("skipped"));
    let gate1 = h.fake.set_check(REPO, sha1, "CI gate", Some("failure"));
    h.fake.set_check_steps(gate1, &["Require every job"]);
    emit_suite_completed(&h, sha1, "main").await;

    assert!(
        h.flow_core.created().is_empty(),
        "unacquired macOS runner + failing CI gate must NOT open any code-fix proposal"
    );
    assert!(
        h.env.store().decisions().open(WS).unwrap().is_empty(),
        "unacquired macOS runner must NOT open gh_ci_rerun either (scripts/rerun-unacquired.py owns it)"
    );

    // 2) Same unacquired case when GitHub marks the unacquired job `failure` (0 steps) and
    //    both `rust (macos-15)` and `CI gate` fail -> still ZERO cards.
    let sha2 = "7777777777777777777777777777777777777777";
    h.fake.with(|w| {
        if let Some(r) = w.repos.get_mut(REPO) {
            r.branches.insert("main".into(), sha2.into());
        }
    });
    install_ci_workflow(&h, sha2);
    let web2 = h.fake.set_check(REPO, sha2, "web", Some("success"));
    h.fake.set_check_steps(web2, &["Run web"]);
    let mac2 = h
        .fake
        .set_check(REPO, sha2, "rust-test (macos-15, 2/2)", Some("failure"));
    h.fake.set_check_annotations(
        mac2,
        vec![json!({
            "path": ".github",
            "annotation_level": "failure",
            "title": "",
            "message": "The job was not acquired by Runner of type hosted even after multiple attempts"
        })],
    );
    let rust2 = h
        .fake
        .set_check(REPO, sha2, "rust (macos-15)", Some("failure"));
    h.fake.set_check_steps(rust2, &["Verify shards"]);
    let gate2 = h.fake.set_check(REPO, sha2, "CI gate", Some("failure"));
    h.fake.set_check_steps(gate2, &["Require every job"]);
    emit_suite_completed(&h, sha2, "main").await;

    assert!(h.flow_core.created().is_empty());
    assert!(h.env.store().decisions().open(WS).unwrap().is_empty());

    // 3) Negative guard (rerun-unacquired.py parity): if a sibling job (`web`) actually ran steps
    //    and failed alongside an unacquired macOS job, Steve MUST still propose a fix!
    let sha3 = "8888888888888888888888888888888888888888";
    h.fake.with(|w| {
        if let Some(r) = w.repos.get_mut(REPO) {
            r.branches.insert("main".into(), sha3.into());
        }
    });
    install_ci_workflow(&h, sha3);
    let web3 = h.fake.set_check(REPO, sha3, "web", Some("failure"));
    h.fake.set_check_steps(web3, &["Checkout", "npm run check"]);
    let mac3 = h
        .fake
        .set_check(REPO, sha3, "rust-build (macos-15)", Some("cancelled"));
    h.fake.set_check_annotations(
        mac3,
        vec![json!({
            "path": ".github",
            "annotation_level": "failure",
            "title": "",
            "message": "The job was not acquired by Runner of type hosted even after multiple attempts"
        })],
    );
    let gate3 = h.fake.set_check(REPO, sha3, "CI gate", Some("failure"));
    h.fake.set_check_steps(gate3, &["Require every job"]);
    emit_suite_completed(&h, sha3, "main").await;

    assert!(h.flow_core.created().is_empty());
    let candidates = h.flow_core.candidates();
    assert_eq!(
        candidates.len(),
        1,
        "real failing sibling alongside unacquired job must still propose a fix"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn b46_manually_cancelled_workflow_run_with_failing_ci_gate_opens_no_card() {
    let h = setup().await;
    h.fake
        .set_branch_required_checks(REPO, "main", &["CI gate"]);

    // 1) Whole workflow run manually cancelled: running jobs end `cancelled`, `if: always()`
    //    `CI gate` ends `failure`, and `workflow_run.completed` reports `conclusion = "cancelled"`.
    let sha1 = defaults::BASE_SHA;
    let web1 = h.fake.set_check(REPO, sha1, "web", Some("cancelled"));
    let run1 = h.fake.run_of(web1).expect("run1");
    h.fake.set_check(
        REPO,
        sha1,
        "rust-test (ubuntu-22.04, 1/4)",
        Some("cancelled"),
    );
    let gate1 = h.fake.set_check(REPO, sha1, "CI gate", Some("failure"));
    h.fake.set_check_steps(gate1, &["Require every job"]);
    h.fake.set_run_conclusion(run1, "cancelled");

    let wf_payload = json!({
        "action": "completed",
        "workflow_run": {
            "id": run1,
            "head_branch": "main",
            "head_sha": sha1,
            "status": "completed",
            "conclusion": "cancelled",
            "pull_requests": []
        },
        "repository": {"id": defaults::REPO_ID, "full_name": REPO},
        "installation": {"id": defaults::INSTALLATION_ID}
    });
    let res = h
        .fake
        .emit("workflow_run", &wf_payload)
        .await
        .expect("emit workflow_run");
    assert_eq!(res.status, 202);
    settle_all(&h).await;

    assert!(
        h.flow_core.created().is_empty(),
        "manually cancelled workflow_run with failing CI gate must NOT open any proposal"
    );
    assert!(h.env.store().decisions().open(WS).unwrap().is_empty());

    // 2) Out-of-order `check_run` for `CI gate` failing when run was manually cancelled
    //    (before cancelled sibling check_runs were synced into gh_checks): `/actions/runs/{id}`
    //    and `/actions/runs/{id}/jobs` reveal the cancellation -> still ZERO cards!
    let sha2 = "9999999999999999999999999999999999999999";
    h.fake.with(|w| {
        if let Some(r) = w.repos.get_mut(REPO) {
            r.branches.insert("main".into(), sha2.into());
        }
    });
    let web2 = h.fake.set_check(REPO, sha2, "web", Some("cancelled"));
    let run2 = h.fake.run_of(web2).expect("run2");
    let gate2 = h.fake.set_check(REPO, sha2, "CI gate", Some("failure"));
    h.fake.set_check_steps(gate2, &["Require every job"]);
    // Per real GitHub Actions semantics, a manually cancelled workflow run reports
    // `conclusion = "cancelled"` on `GET /actions/runs/{id}`.
    h.fake.set_run_conclusion(run2, "cancelled");
    let cr_payload = json!({
        "action": "completed",
        "check_run": {
            "id": gate2,
            "name": "CI gate",
            "head_sha": sha2,
            "status": "completed",
            "conclusion": "failure",
            "app": {"slug": "github-actions"},
            "html_url": format!("https://github.com/{REPO}/actions/runs/{run2}/job/{gate2}"),
            "check_suite": {"id": 9002, "head_branch": "main", "head_sha": sha2},
            "pull_requests": []
        },
        "repository": {"id": defaults::REPO_ID, "full_name": REPO},
        "installation": {"id": defaults::INSTALLATION_ID}
    });
    let res = h
        .fake
        .emit("check_run", &cr_payload)
        .await
        .expect("emit check_run");
    assert_eq!(res.status, 202);
    settle_all(&h).await;

    assert!(
        h.flow_core.created().is_empty(),
        "out-of-order CI gate check_run on cancelled run must NOT open any proposal"
    );
    assert!(h.env.store().decisions().open(WS).unwrap().is_empty());

    // 3) Standalone `CI gate` failure when all upstream jobs succeeded (0 cancelled, 0 unacquired)
    //    MUST still open a proposal so broken gate logic is never masked!
    let sha3 = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    h.fake.with(|w| {
        if let Some(r) = w.repos.get_mut(REPO) {
            r.branches.insert("main".into(), sha3.into());
        }
    });
    let web3 = h.fake.set_check(REPO, sha3, "web", Some("success"));
    h.fake.set_check_steps(web3, &["Run web"]);
    let gate3 = h.fake.set_check(REPO, sha3, "CI gate", Some("failure"));
    h.fake.set_check_steps(gate3, &["Require every job"]);
    emit_suite_completed(&h, sha3, "main").await;

    assert!(h.flow_core.created().is_empty());
    let candidates = h.flow_core.candidates();
    assert_eq!(
        candidates.len(),
        1,
        "genuine CI gate failure with all siblings passing must still propose a fix"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn b46_superseded_run_attempt_never_opens_card_while_newer_attempt_runs_or_passes() {
    let h = setup().await;
    h.fake
        .set_branch_required_checks(REPO, "main", &["CI gate"]);

    // 1) ST-550 exact repro: Attempt 1 fails (`rust-test` + `CI gate`), and before Attempt 1's
    //    failure is processed, Attempt 2 is already `in_progress` on GitHub (`run_attempt = 2`).
    //    Steve must check the run's live latest attempt and open ZERO cards!
    let sha1 = defaults::BASE_SHA;
    let test1 = h.fake.set_check(REPO, sha1, "rust-test", Some("failure"));
    h.fake.set_check_steps(test1, &["Checkout", "Run tests"]);
    let gate1 = h.fake.set_check(REPO, sha1, "CI gate", Some("failure"));
    h.fake.set_check_steps(gate1, &["Require every job"]);
    let run1 = h.fake.run_of(gate1).expect("run1");
    h.fake.set_run_state(run1, "in_progress", None, 2);

    emit_suite_completed(&h, sha1, "main").await;
    assert!(
        h.flow_core.created().is_empty(),
        "Attempt 1 failure must NOT open a card while Attempt 2 is still running"
    );
    assert!(h.env.store().decisions().open(WS).unwrap().is_empty());

    // 2) Delayed Attempt 1 `workflow_run.completed` (`run_attempt = 1`, `conclusion = failure`)
    //    arrives AFTER Attempt 2 has already completed with `conclusion = "success"` (`run_attempt = 2`).
    h.fake.set_run_state(run1, "completed", Some("success"), 2);
    let stale_wf = json!({
        "action": "completed",
        "workflow_run": {
            "id": run1,
            "run_attempt": 1,
            "head_branch": "main",
            "head_sha": sha1,
            "status": "completed",
            "conclusion": "failure",
            "pull_requests": []
        },
        "repository": {"id": defaults::REPO_ID, "full_name": REPO},
        "installation": {"id": defaults::INSTALLATION_ID}
    });
    let res = h
        .fake
        .emit("workflow_run", &stale_wf)
        .await
        .expect("emit stale workflow_run");
    assert_eq!(res.status, 202);
    settle_all(&h).await;
    assert!(
        h.flow_core.created().is_empty(),
        "delayed Attempt 1 failure must NOT open a card after Attempt 2 passed"
    );
    assert!(h.env.store().decisions().open(WS).unwrap().is_empty());

    // 3) 2-second gap during Attempt 2: Attempt 2's re-run job finished `success` while Attempt 1's
    //    stale `CI gate` failure row is still the newest `CI gate` in `gh_checks`, and the live
    //    run is still `in_progress` (Attempt 2) waiting to run `CI gate` -> ZERO cards!
    let sha2 = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    h.fake.with(|w| {
        if let Some(r) = w.repos.get_mut(REPO) {
            r.branches.insert("main".into(), sha2.into());
        }
    });
    let mac2 = h
        .fake
        .set_check(REPO, sha2, "rust-build (macos-15)", Some("success"));
    h.fake.set_check_steps(mac2, &["Build"]);
    let gate2 = h.fake.set_check(REPO, sha2, "CI gate", Some("failure"));
    h.fake.set_check_steps(gate2, &["Require every job"]);
    let run2 = h.fake.run_of(gate2).expect("run2");
    h.fake.set_run_state(run2, "in_progress", None, 2);
    emit_suite_completed(&h, sha2, "main").await;
    assert!(
        h.flow_core.created().is_empty(),
        "stale Attempt 1 CI gate must NOT open a card during Attempt 2"
    );

    // 4) Negative guard: when the latest attempt (Attempt 2) ITSELF settles as `completed` +
    //    `failure` with a real failing job, Steve MUST open 1 clean proposal card!
    let test2_fail = h.fake.set_check(REPO, sha2, "rust-test", Some("failure"));
    h.fake.set_check_steps(test2_fail, &["Run tests"]);
    h.fake.set_run_state(run2, "completed", Some("failure"), 2);
    let wf_a2_fail = json!({
        "action": "completed",
        "workflow_run": {
            "id": run2,
            "run_attempt": 2,
            "head_branch": "main",
            "head_sha": sha2,
            "status": "completed",
            "conclusion": "failure",
            "pull_requests": []
        },
        "repository": {"id": defaults::REPO_ID, "full_name": REPO},
        "installation": {"id": defaults::INSTALLATION_ID}
    });
    let res = h
        .fake
        .emit("workflow_run", &wf_a2_fail)
        .await
        .expect("emit attempt 2 failure");
    assert_eq!(res.status, 202);
    settle_all(&h).await;

    assert!(h.flow_core.created().is_empty());
    let candidates = h.flow_core.candidates();
    assert_eq!(
        candidates.len(),
        1,
        "genuine latest-attempt failure must still open a proposal card"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn b46_in_progress_check_run_then_completed_workflow_run_still_emits_real_failure() {
    let h = setup().await;
    h.fake
        .set_branch_required_checks(REPO, "main", &["CI gate"]);

    // Repro 1A (default branch): `rust-test` and `CI gate` genuinely fail; `check_suite.completed`
    // arrives while `GET /actions/runs/{rid}` still reports `status = "in_progress"` (API lag).
    // Failing check rows are persisted into `gh_checks` and emission is deferred (`Pending`, 0
    // cards). When `workflow_run.completed` arrives with `status = "completed", conclusion =
    // "failure"`, `before == after` in `gh_checks` MUST NOT swallow the real failure!
    let sha1 = defaults::BASE_SHA;
    let test1 = h.fake.set_check(REPO, sha1, "rust-test", Some("failure"));
    h.fake.set_check_steps(test1, &["Checkout", "Run tests"]);
    let gate1 = h.fake.set_check(REPO, sha1, "CI gate", Some("failure"));
    h.fake.set_check_steps(gate1, &["Require every job"]);
    let run1 = h.fake.run_of(gate1).expect("run1");
    h.fake.set_run_state(run1, "in_progress", None, 1);

    emit_suite_completed(&h, sha1, "main").await;
    assert!(
        h.flow_core.created().is_empty() && h.flow_core.candidates().is_empty(),
        "while live workflow run is still in_progress, failure emission must wait"
    );

    h.fake.set_run_state(run1, "completed", Some("failure"), 1);
    let wf_completed = json!({
        "action": "completed",
        "workflow_run": {
            "id": run1,
            "run_attempt": 1,
            "head_branch": "main",
            "head_sha": sha1,
            "status": "completed",
            "conclusion": "failure",
            "pull_requests": []
        },
        "repository": {"id": defaults::REPO_ID, "full_name": REPO},
        "installation": {"id": defaults::INSTALLATION_ID}
    });
    let res = h
        .fake
        .emit("workflow_run", &wf_completed)
        .await
        .expect("emit workflow_run.completed");
    assert_eq!(res.status, 202);
    settle_all(&h).await;

    assert!(h.flow_core.created().is_empty());
    assert_eq!(
        h.flow_core.candidates().len(),
        1,
        "settling from in_progress to completed failure with unchanged gh_checks must open 1 card"
    );

    // Duplicate redelivery of the same settled failure must stay deduplicated (still 1 card).
    let res_dup = h
        .fake
        .emit("workflow_run", &wf_completed)
        .await
        .expect("emit duplicate workflow_run.completed");
    assert_eq!(res_dup.status, 202);
    settle_all(&h).await;
    assert_eq!(
        h.flow_core.candidates().len(),
        1,
        "duplicate delivery of already-emitted failure must not open a second card"
    );

    // Same timing on an open third-party PR: `check_suite.completed` arrives while live run is
    // `in_progress`, followed by `workflow_run.completed` (`completed / failure`).
    let pr_sha = "cccccccccccccccccccccccccccccccccccccccc";
    let pr_num = h
        .fake
        .open_pr(
            REPO,
            "contrib/real-failure",
            pr_sha,
            "Third-party PR",
            "",
            "outside-contrib",
        )
        .expect("open PR");
    h.gh.poll_repo(&h.repo).await.expect("poll PR");
    settle_all(&h).await;

    let pr_test = h.fake.set_check(REPO, pr_sha, "rust-test", Some("failure"));
    h.fake.set_check_steps(pr_test, &["Checkout", "Run tests"]);
    let pr_gate = h.fake.set_check(REPO, pr_sha, "CI gate", Some("failure"));
    h.fake.set_check_steps(pr_gate, &["Require every job"]);
    let pr_run = h.fake.run_of(pr_gate).expect("pr_run");
    h.fake.set_run_state(pr_run, "in_progress", None, 1);

    emit_suite_completed(&h, pr_sha, "contrib/real-failure").await;
    assert_eq!(
        h.flow_core.candidates().len(),
        1,
        "PR failure must wait while live workflow run is in_progress"
    );

    h.fake
        .set_run_state(pr_run, "completed", Some("failure"), 1);
    let pr_wf = json!({
        "action": "completed",
        "workflow_run": {
            "id": pr_run,
            "run_attempt": 1,
            "head_branch": "contrib/real-failure",
            "head_sha": pr_sha,
            "status": "completed",
            "conclusion": "failure",
            "pull_requests": [{"number": pr_num, "base": {"ref": "main"}}]
        },
        "repository": {"id": defaults::REPO_ID, "full_name": REPO},
        "installation": {"id": defaults::INSTALLATION_ID}
    });
    let res = h
        .fake
        .emit("workflow_run", &pr_wf)
        .await
        .expect("emit PR workflow_run.completed");
    assert_eq!(res.status, 202);
    settle_all(&h).await;

    assert!(h.flow_core.created().is_empty());
    assert_eq!(
        h.flow_core.candidates().len(),
        2,
        "PR failure transitioning from in_progress to completed must open 1 proposal card"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn b46_delayed_attempt1_webhook_does_not_swallow_attempt2_real_failure() {
    let h = setup().await;
    h.fake
        .set_branch_required_checks(REPO, "main", &["CI gate"]);

    // Repro 1B (out-of-order attempts): Attempt 2 already failed on GitHub (`completed`,
    // `failure`, `run_attempt = 2`). A delayed Attempt 1 `workflow_run.completed` (`run_attempt =
    // 1`) arrives first, fetches `/actions/runs/{rid}/jobs?filter=latest` (storing Attempt 2's
    // failing rows in `gh_checks`), and suppresses emission (`live_attempt > ev_attempt`).
    // When Attempt 2's own `workflow_run.completed` (`run_attempt = 2`) arrives next, Steve MUST
    // still emit `github.check_failed` and open 1 proposal card!
    let sha = defaults::BASE_SHA;
    let test = h.fake.set_check(REPO, sha, "rust-test", Some("failure"));
    h.fake.set_check_steps(test, &["Checkout", "Run tests"]);
    let gate = h.fake.set_check(REPO, sha, "CI gate", Some("failure"));
    h.fake.set_check_steps(gate, &["Require every job"]);
    let run = h.fake.run_of(gate).expect("run");
    h.fake.set_run_state(run, "completed", Some("failure"), 2);

    let delayed_a1 = json!({
        "action": "completed",
        "workflow_run": {
            "id": run,
            "run_attempt": 1,
            "head_branch": "main",
            "head_sha": sha,
            "status": "completed",
            "conclusion": "failure",
            "pull_requests": []
        },
        "repository": {"id": defaults::REPO_ID, "full_name": REPO},
        "installation": {"id": defaults::INSTALLATION_ID}
    });
    let res1 = h
        .fake
        .emit("workflow_run", &delayed_a1)
        .await
        .expect("emit delayed attempt 1");
    assert_eq!(res1.status, 202);
    settle_all(&h).await;
    assert!(
        h.flow_core.created().is_empty(),
        "delayed Attempt 1 webhook must be suppressed while live run is at Attempt 2"
    );

    let fresh_a2 = json!({
        "action": "completed",
        "workflow_run": {
            "id": run,
            "run_attempt": 2,
            "head_branch": "main",
            "head_sha": sha,
            "status": "completed",
            "conclusion": "failure",
            "pull_requests": []
        },
        "repository": {"id": defaults::REPO_ID, "full_name": REPO},
        "installation": {"id": defaults::INSTALLATION_ID}
    });
    let res2 = h
        .fake
        .emit("workflow_run", &fresh_a2)
        .await
        .expect("emit fresh attempt 2");
    assert_eq!(res2.status, 202);
    settle_all(&h).await;
    assert!(h.flow_core.created().is_empty());
    assert_eq!(
        h.flow_core.candidates().len(),
        1,
        "Attempt 2 real failure must NOT be poisoned by earlier delayed Attempt 1 webhook"
    );

    // Redelivery of Attempt 2 stays idempotent (still 1 card).
    let res3 = h
        .fake
        .emit("workflow_run", &fresh_a2)
        .await
        .expect("emit duplicate attempt 2");
    assert_eq!(res3.status, 202);
    settle_all(&h).await;
    assert_eq!(h.flow_core.candidates().len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn b46_step_running_timeout_cancelled_job_with_ci_gate_still_opens_proposal() {
    let h = setup().await;
    h.fake
        .set_branch_required_checks(REPO, "main", &["CI gate"]);

    // Repro / Issues #903 & #962: In GitHub Actions, a job that ran steps and exceeded
    // workflow `timeout-minutes` (45m) ends with `conclusion = "cancelled"`, non-empty `steps`,
    // and elapsed runtime >= `timeout-minutes`, while `if: always()` `CI gate` fails and
    // `workflow_run.conclusion` is `"failure"`.
    // Steve must include the timed-out job in `failed` alongside `CI gate` and classify it as
    // `Infrastructure` + `RerunFailedJobs` (opening 1 `gh_ci_rerun` card and 0 code-fix items).
    let sha1 = defaults::BASE_SHA;
    install_ci_workflow(&h, sha1);
    let web1 = h.fake.set_check(REPO, sha1, "web", Some("success"));
    h.fake.set_check_steps(web1, &["Checkout", "npm test"]);
    let hung1 = h.fake.set_check(
        REPO,
        sha1,
        "rust-test (ubuntu-22.04, 4/4)",
        Some("cancelled"),
    );
    h.fake
        .set_check_steps(hung1, &["Set up job", "Checkout", "Run cargo test"]);
    h.fake.set_check_duration(hung1, 45 * 60 + 12);
    let gate1 = h.fake.set_check(REPO, sha1, "CI gate", Some("failure"));
    h.fake.set_check_steps(gate1, &["Require every job"]);
    h.fake.set_check_annotations(
        gate1,
        vec![json!({
            "path": ".github",
            "annotation_level": "failure",
            "title": "",
            "message": "Process completed with exit code 1."
        })],
    );
    let run1 = h.fake.run_of(gate1).expect("run1");
    h.fake.set_run_state(run1, "completed", Some("failure"), 1);

    let wf1 = json!({
        "action": "completed",
        "workflow_run": {
            "id": run1,
            "run_attempt": 1,
            "head_branch": "main",
            "head_sha": sha1,
            "status": "completed",
            "conclusion": "failure",
            "pull_requests": []
        },
        "repository": {"id": defaults::REPO_ID, "full_name": REPO},
        "installation": {"id": defaults::INSTALLATION_ID}
    });
    let res = h
        .fake
        .emit("workflow_run", &wf1)
        .await
        .expect("emit timeout-minutes workflow_run");
    assert_eq!(res.status, 202);
    settle_all(&h).await;

    assert!(
        h.flow_core.created().is_empty(),
        "timeout-cancelled job must never open a code_failure/fix_code repair item"
    );
    let open = h.env.store().decisions().open(WS).unwrap();
    assert_eq!(
        open.len(),
        1,
        "step-running timeout-minutes cancelled job with failing CI gate must open 1 gh_ci_rerun card"
    );
    assert_eq!(open[0].subject_type, steve_types::GH_CI_RERUN);
    let Some(DecisionPrompt::CiFailureProposal {
        failed,
        category,
        suggested_action,
        ..
    }) = &open[0].question_template
    else {
        panic!("expected CiFailureProposal: {:?}", open[0]);
    };
    assert_eq!(*category, CiFailureCategory::Infrastructure);
    assert_eq!(*suggested_action, CiSuggestedAction::RerunFailedJobs);
    let failed_names: Vec<&str> = failed.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(
        failed_names,
        vec!["CI gate", "rust-test (ubuntu-22.04, 4/4)"],
        "timed-out cancelled job must be included alongside CI gate"
    );
    assert_eq!(
        failed
            .iter()
            .find(|c| c.name == "rust-test (ubuntu-22.04, 4/4)")
            .and_then(|c| c.conclusion.as_deref()),
        Some("cancelled")
    );
    assert_eq!(
        failed
            .iter()
            .find(|c| c.name == "CI gate")
            .and_then(|c| c.conclusion.as_deref()),
        Some("failure")
    );
    let draft1: Value = serde_json::from_str(&open[0].draft).expect("draft JSON");
    assert_eq!(draft1["infra_reasons"], json!(["job_timeout"]));
    assert_eq!(draft1["suggested_action"], json!("rerun_failed_jobs"));

    // Mixed run: one unacquired macOS job (`steps = []`, `"not acquired by Runner"`) + one
    // step-running timed-out/cancelled Linux job (`steps` non-empty, 45m05s >= 45m) + failing `CI gate` ->
    // `scripts/rerun-unacquired.py` refuses unacquired-only, so Steve opens a 2nd `gh_ci_rerun`
    // card (`Infrastructure` / `RerunFailedJobs`) including `rust-test (ubuntu-22.04, 1/4)`.
    let sha2 = "dddddddddddddddddddddddddddddddddddddddd";
    h.fake.with(|w| {
        if let Some(r) = w.repos.get_mut(REPO) {
            r.branches.insert("main".into(), sha2.into());
        }
    });
    install_ci_workflow(&h, sha2);
    let mac2 = h
        .fake
        .set_check(REPO, sha2, "rust-build (macos-15)", Some("cancelled"));
    h.fake.set_check_annotations(
        mac2,
        vec![json!({
            "path": ".github",
            "annotation_level": "failure",
            "title": "",
            "message": "The job was not acquired by Runner of type hosted even after multiple attempts"
        })],
    );
    let hung2 = h.fake.set_check(
        REPO,
        sha2,
        "rust-test (ubuntu-22.04, 1/4)",
        Some("cancelled"),
    );
    h.fake
        .set_check_steps(hung2, &["Checkout", "Run cargo test"]);
    h.fake.set_check_duration(hung2, 45 * 60 + 5);
    let gate2 = h.fake.set_check(REPO, sha2, "CI gate", Some("failure"));
    h.fake.set_check_steps(gate2, &["Require every job"]);
    let run2 = h.fake.run_of(gate2).expect("run2");
    h.fake.set_run_state(run2, "completed", Some("failure"), 1);

    emit_suite_completed(&h, sha2, "main").await;
    assert!(
        h.flow_core.created().is_empty(),
        "mixed unacquired + timeout run must still not open a code-fix item"
    );
    let open = h.env.store().decisions().open(WS).unwrap();
    assert_eq!(
        open.len(),
        2,
        "mixed unacquired macOS + step-running timeout-cancelled Linux run must open a second rerun card"
    );
    let card2 = open
        .iter()
        .find(|d| {
            matches!(
                &d.question_template,
                Some(DecisionPrompt::CiFailureProposal { head_sha: Some(s), .. }) if s == sha2
            )
        })
        .expect("sha2 card");
    let Some(DecisionPrompt::CiFailureProposal {
        failed: failed2,
        category: cat2,
        suggested_action: act2,
        ..
    }) = &card2.question_template
    else {
        panic!("expected CiFailureProposal for mixed run: {card2:?}");
    };
    assert_eq!(*cat2, CiFailureCategory::Infrastructure);
    assert_eq!(*act2, CiSuggestedAction::RerunFailedJobs);
    let names2: Vec<&str> = failed2.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(names2, vec!["CI gate", "rust-test (ubuntu-22.04, 1/4)"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn b46_timeout_cancelled_job_handles_out_of_order_gate_no_gate_run_and_owned_pr() {
    let h = setup().await;
    h.fake
        .set_branch_required_checks(REPO, "main", &["CI gate"]);

    // 1) Out-of-order `check_run.completed` for `CI gate` ONLY (before `rust-test` is written to
    //    `gh_checks`): `sync.rs` fetches `/actions/runs/{rid}/jobs?filter=latest` + workflow YAML
    //    `timeout-minutes` (45m), includes `rust-test (ubuntu-22.04, 4/4)` in `failed`, classifies
    //    as `Infrastructure` + `RerunFailedJobs`, and deduplicates the subsequent `workflow_run.completed`.
    let sha1 = defaults::BASE_SHA;
    install_ci_workflow(&h, sha1);
    let web1 = h.fake.set_check(REPO, sha1, "web", Some("success"));
    h.fake.set_check_steps(web1, &["Checkout", "npm test"]);
    let hung1 = h.fake.set_check(
        REPO,
        sha1,
        "rust-test (ubuntu-22.04, 4/4)",
        Some("cancelled"),
    );
    h.fake
        .set_check_steps(hung1, &["Set up job", "Checkout", "Run cargo test"]);
    h.fake.set_check_duration(hung1, 45 * 60 + 10);
    let gate1 = h.fake.set_check(REPO, sha1, "CI gate", Some("failure"));
    h.fake.set_check_steps(gate1, &["Require every job"]);
    let run1 = h.fake.run_of(gate1).expect("run1");
    h.fake.set_run_state(run1, "completed", Some("failure"), 1);

    let cr_gate = json!({
        "action": "completed",
        "check_run": {
            "id": gate1,
            "name": "CI gate",
            "head_sha": sha1,
            "status": "completed",
            "conclusion": "failure",
            "app": {"slug": "github-actions"},
            "html_url": format!("https://github.com/{REPO}/actions/runs/{run1}/job/{gate1}"),
            "check_suite": {"id": 9101, "head_branch": "main", "head_sha": sha1},
            "pull_requests": []
        },
        "repository": {"id": defaults::REPO_ID, "full_name": REPO},
        "installation": {"id": defaults::INSTALLATION_ID}
    });
    let res = h
        .fake
        .emit("check_run", &cr_gate)
        .await
        .expect("emit out-of-order CI gate check_run");
    assert_eq!(res.status, 202);
    settle_all(&h).await;

    assert!(h.flow_core.created().is_empty());
    let open = h.env.store().decisions().open(WS).unwrap();
    assert_eq!(open.len(), 1);
    assert_eq!(open[0].subject_type, steve_types::GH_CI_RERUN);
    let Some(DecisionPrompt::CiFailureProposal {
        failed,
        category,
        suggested_action,
        ..
    }) = &open[0].question_template
    else {
        panic!("expected CiFailureProposal: {:?}", open[0]);
    };
    assert_eq!(*category, CiFailureCategory::Infrastructure);
    assert_eq!(*suggested_action, CiSuggestedAction::RerunFailedJobs);
    assert_eq!(
        failed.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(),
        vec!["CI gate", "rust-test (ubuntu-22.04, 4/4)"]
    );
    let draft_ooo: Value = serde_json::from_str(&open[0].draft).expect("ooo draft");
    assert_eq!(draft_ooo["infra_reasons"], json!(["job_timeout"]));

    // Subsequent `workflow_run.completed` produces the identical identity -> 0 duplicate cards.
    let wf1 = json!({
        "action": "completed",
        "workflow_run": {
            "id": run1,
            "run_attempt": 1,
            "head_branch": "main",
            "head_sha": sha1,
            "status": "completed",
            "conclusion": "failure",
            "pull_requests": []
        },
        "repository": {"id": defaults::REPO_ID, "full_name": REPO},
        "installation": {"id": defaults::INSTALLATION_ID}
    });
    let res_wf = h
        .fake
        .emit("workflow_run", &wf1)
        .await
        .expect("emit follow-up workflow_run");
    assert_eq!(res_wf.status, 202);
    settle_all(&h).await;
    assert_eq!(
        h.env.store().decisions().open(WS).unwrap().len(),
        1,
        "follow-up workflow_run after out-of-order CI gate check_run must stay deduplicated"
    );

    // 2) Workflow WITHOUT `CI gate` where `rust-test` hit `timeout-minutes` and GitHub marked
    //    `workflow_run.conclusion = "cancelled"`: must open 1 Infrastructure/RerunFailedJobs card.
    h.fake.set_branch_required_checks(REPO, "main", &[]);
    h.env
        .clock
        .advance(ci_triage::REQUIRED_CHECKS_TTL_MS + 1_000);
    let sha2 = "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee";
    h.fake.with(|w| {
        if let Some(r) = w.repos.get_mut(REPO) {
            r.branches.insert("main".into(), sha2.into());
        }
    });
    install_ci_workflow(&h, sha2);
    let web2 = h.fake.set_check(REPO, sha2, "web", Some("success"));
    h.fake.set_check_steps(web2, &["Checkout", "npm test"]);
    let hung2 = h.fake.set_check(
        REPO,
        sha2,
        "rust-test (ubuntu-22.04, 4/4)",
        Some("cancelled"),
    );
    h.fake
        .set_check_steps(hung2, &["Set up job", "Checkout", "Run cargo test"]);
    h.fake.set_check_duration(hung2, 45 * 60 + 10);
    let run2 = h.fake.run_of(hung2).expect("run2");
    h.fake
        .set_run_state(run2, "completed", Some("cancelled"), 1);

    let wf2 = json!({
        "action": "completed",
        "workflow_run": {
            "id": run2,
            "run_attempt": 1,
            "head_branch": "main",
            "head_sha": sha2,
            "status": "completed",
            "conclusion": "cancelled",
            "pull_requests": []
        },
        "repository": {"id": defaults::REPO_ID, "full_name": REPO},
        "installation": {"id": defaults::INSTALLATION_ID}
    });
    let res2 = h
        .fake
        .emit("workflow_run", &wf2)
        .await
        .expect("emit no-gate timeout workflow_run");
    assert_eq!(res2.status, 202);
    settle_all(&h).await;

    assert!(h.flow_core.created().is_empty());
    let open = h.env.store().decisions().open(WS).unwrap();
    assert_eq!(
        open.len(),
        2,
        "timeout-minutes run without CI gate must open a rerun card instead of manual cancel"
    );
    let card2 = open
        .iter()
        .find(|d| {
            matches!(
                &d.question_template,
                Some(DecisionPrompt::CiFailureProposal { head_sha: Some(s), .. }) if s == sha2
            )
        })
        .expect("sha2 rerun card");
    let Some(DecisionPrompt::CiFailureProposal {
        failed: failed2,
        category: cat2,
        suggested_action: act2,
        ..
    }) = &card2.question_template
    else {
        panic!("expected CiFailureProposal: {card2:?}");
    };
    assert_eq!(*cat2, CiFailureCategory::Infrastructure);
    assert_eq!(*act2, CiSuggestedAction::RerunFailedJobs);
    assert_eq!(
        failed2.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(),
        vec!["rust-test (ubuntu-22.04, 4/4)"]
    );

    // 3) Timeout-cancelled job + real code failure sibling -> CodeFailure + FixCode takes precedence,
    //    while both the failing job and timed-out job appear in `failed`.
    let sha3 = "ffffffffffffffffffffffffffffffffffffffff";
    h.fake.with(|w| {
        if let Some(r) = w.repos.get_mut(REPO) {
            r.branches.insert("main".into(), sha3.into());
        }
    });
    install_ci_workflow(&h, sha3);
    let web3 = h.fake.set_check(REPO, sha3, "web", Some("failure"));
    h.fake.set_check_steps(web3, &["Checkout", "npm test"]);
    h.fake.set_check_annotations(
        web3,
        vec![json!({
            "path": "web/src/app.tsx",
            "annotation_level": "failure",
            "title": "TypeError",
            "message": "Cannot read properties of undefined"
        })],
    );
    let hung3 = h.fake.set_check(
        REPO,
        sha3,
        "rust-test (ubuntu-22.04, 4/4)",
        Some("cancelled"),
    );
    h.fake
        .set_check_steps(hung3, &["Set up job", "Checkout", "Run cargo test"]);
    h.fake.set_check_duration(hung3, 45 * 60 + 10);
    let gate3 = h.fake.set_check(REPO, sha3, "CI gate", Some("failure"));
    h.fake.set_check_steps(gate3, &["Require every job"]);
    let run3 = h.fake.run_of(gate3).expect("run3");
    h.fake.set_run_state(run3, "completed", Some("failure"), 1);
    emit_suite_completed(&h, sha3, "main").await;

    assert!(h.flow_core.created().is_empty());
    let candidates = h.flow_core.candidates();
    assert_eq!(candidates.len(), 1);
    let Some(steve_types::CiFailureProposalData {
        failed: failed3,
        category: cat3,
        suggested_action: act3,
        ..
    }) = &candidates[0].ci_failure
    else {
        panic!("expected ci_failure on candidate: {:?}", candidates[0]);
    };
    assert_eq!(*cat3, CiFailureCategory::CodeFailure);
    assert_eq!(*act3, CiSuggestedAction::FixCode);
    let names3: Vec<&str> = failed3.iter().map(|c| c.name.as_str()).collect();
    assert!(names3.contains(&"web"));
    assert!(names3.contains(&"rust-test (ubuntu-22.04, 4/4)"));

    // 4) Owned PR (#962 + #881 + #1163): Rule ④ opens 0 new repair items. A test-step timeout
    //    still classifies as Infrastructure + RerunFailedJobs, but `InfraReason::JobTimeout` is
    //    not platform-attributed so it is excluded from automatic reruns and opens 1
    //    `gh_ci_rerun` card whose `failed` list explicitly names `rust-test (ubuntu-22.04, 4/4)`.
    let me = caller(WS, ME);
    let (s, c) = call(
        &h.api,
        Some(&me),
        "POST",
        "/connections",
        Some(&json!({"adapter": "github_pat", "fields": {"令牌": defaults::PAT}, "config": {"api_base": h.fake.url()}})),
    )
    .await;
    assert_eq!(s, 200, "{c}");
    let pr_sha = "1212121212121212121212121212121212121212";
    install_ci_workflow(&h, pr_sha);
    let pr_no = h
        .fake
        .open_pr(
            REPO,
            "fix/auto-smoke-flake",
            pr_sha,
            "fix: auto smoke flake",
            "",
            defaults::USER,
        )
        .expect("open owned PR");
    h.gh.poll_repo(&h.repo).await.expect("poll owned PR");
    settle_all(&h).await;

    let pr_hung = h.fake.set_check(
        REPO,
        pr_sha,
        "rust-test (ubuntu-22.04, 4/4)",
        Some("cancelled"),
    );
    h.fake
        .set_check_steps(pr_hung, &["Set up job", "Checkout", "Run cargo test"]);
    h.fake.set_check_duration(pr_hung, 45 * 60 + 10);
    let pr_gate = h.fake.set_check(REPO, pr_sha, "CI gate", Some("failure"));
    h.fake.set_check_steps(pr_gate, &["Require every job"]);
    let pr_run = h.fake.run_of(pr_gate).expect("pr_run");
    h.fake
        .set_run_state(pr_run, "completed", Some("failure"), 1);

    let pr_wf = json!({
        "action": "completed",
        "workflow_run": {
            "id": pr_run,
            "run_attempt": 1,
            "head_branch": "fix/auto-smoke-flake",
            "head_sha": pr_sha,
            "status": "completed",
            "conclusion": "failure",
            "pull_requests": [{"number": pr_no, "base": {"ref": "main"}}]
        },
        "repository": {"id": defaults::REPO_ID, "full_name": REPO},
        "installation": {"id": defaults::INSTALLATION_ID}
    });
    let res_pr = h
        .fake
        .emit("workflow_run", &pr_wf)
        .await
        .expect("emit owned PR timeout workflow_run");
    assert_eq!(res_pr.status, 202);
    settle_all(&h).await;

    assert!(h.flow_core.created().is_empty());
    assert_eq!(
        h.flow_core.candidates().len(),
        1,
        "owned PR timeout must still follow Rule ④ and never open a new code-fix proposal"
    );
    assert_eq!(
        h.fake.reruns(pr_run),
        0,
        "owned PR job/step timeout is not platform-attributed and must never auto-rerun"
    );
    let audits = h
        .env
        .store()
        .audit_page(WS, ME, None, 100)
        .expect("audit page");
    assert!(
        !audits
            .entries
            .iter()
            .any(|e| e.action == "github.ci_auto_rerun" && e.detail["pr_number"] == json!(pr_no)),
        "owned PR job/step timeout must not record github.ci_auto_rerun audit: {:?}",
        audits.entries
    );
    let open = h.env.store().decisions().open(WS).unwrap();
    let pr_card = open
        .iter()
        .find(|d| {
            matches!(
                &d.question_template,
                Some(DecisionPrompt::CiFailureProposal { head_sha: Some(s), .. }) if s == pr_sha
            )
        })
        .expect("owned PR rerun card for step timeout");
    let Some(DecisionPrompt::CiFailureProposal {
        failed: pr_failed,
        category: pr_cat,
        suggested_action: pr_act,
        ..
    }) = &pr_card.question_template
    else {
        panic!("expected CiFailureProposal: {pr_card:?}");
    };
    assert_eq!(*pr_cat, CiFailureCategory::Infrastructure);
    assert_eq!(*pr_act, CiSuggestedAction::RerunFailedJobs);
    assert!(
        pr_failed
            .iter()
            .any(|c| c.name == "rust-test (ubuntu-22.04, 4/4)"),
        "owned PR rerun card must name the timed-out upstream job: {pr_failed:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn b46_962_966_timeout_manual_cancel_and_job_set_dedup() {
    let h = setup().await;
    h.fake
        .set_branch_required_checks(REPO, "main", &["CI gate"]);

    // 1) Self-hosted macOS `rust-build (macos-15)` cancelled due to 60m timeout (60m53s elapsed) +
    //    failing `CI gate`: opens 1 `gh_ci_rerun` card (Infrastructure + RerunFailedJobs) naming both
    //    `CI gate` and `rust-build (macos-15)`, and ZERO code-fix items.
    let sha_to = defaults::BASE_SHA;
    install_ci_workflow(&h, sha_to);
    let build_to = h
        .fake
        .set_check(REPO, sha_to, "rust-build (macos-15)", Some("cancelled"));
    h.fake
        .set_check_steps(build_to, &["Checkout", "Compile, archive Rust tests"]);
    h.fake.set_check_duration(build_to, 3653);
    let gate_to = h.fake.set_check(REPO, sha_to, "CI gate", Some("failure"));
    h.fake.set_check_steps(gate_to, &["Require every job"]);
    let run_to = h.fake.run_of(gate_to).expect("run_to");
    h.fake
        .set_run_state(run_to, "completed", Some("failure"), 1);
    emit_suite_completed(&h, sha_to, "main").await;

    assert!(h.flow_core.created().is_empty());
    let open = h.env.store().decisions().open(WS).unwrap();
    assert_eq!(open.len(), 1);
    assert_eq!(open[0].subject_type, steve_types::GH_CI_RERUN);
    let Some(DecisionPrompt::CiFailureProposal {
        failed,
        category,
        suggested_action,
        ..
    }) = &open[0].question_template
    else {
        panic!("expected CiFailureProposal");
    };
    assert_eq!(*category, CiFailureCategory::Infrastructure);
    assert_eq!(*suggested_action, CiSuggestedAction::RerunFailedJobs);
    assert_eq!(
        failed.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(),
        vec!["CI gate", "rust-build (macos-15)"]
    );

    // 1b) Exact real Actions timeout shape when `workflow_run.conclusion = "cancelled"` alongside
    //     a failing `CI gate` (Attempt 1 of a 60m self-hosted macOS build timeout): MUST also
    //     open a `gh_ci_rerun` card (Infrastructure + RerunFailedJobs) naming both jobs, 0 items.
    let sha_to_wf_cancelled = "1212121212121212121212121212121212121212";
    h.fake.with(|w| {
        if let Some(r) = w.repos.get_mut(REPO) {
            r.branches.insert("main".into(), sha_to_wf_cancelled.into());
        }
    });
    install_ci_workflow(&h, sha_to_wf_cancelled);
    let build_to_wc = h.fake.set_check(
        REPO,
        sha_to_wf_cancelled,
        "rust-build (macos-15)",
        Some("cancelled"),
    );
    h.fake
        .set_check_steps(build_to_wc, &["Checkout", "Compile, archive Rust tests"]);
    h.fake.set_check_duration(build_to_wc, 3653);
    let gate_to_wc = h
        .fake
        .set_check(REPO, sha_to_wf_cancelled, "CI gate", Some("failure"));
    h.fake.set_check_steps(gate_to_wc, &["Require every job"]);
    let run_to_wc = h.fake.run_of(gate_to_wc).expect("run_to_wc");
    h.fake
        .set_run_state(run_to_wc, "completed", Some("cancelled"), 1);
    let wf_to_cancelled = json!({
        "action": "completed",
        "workflow_run": {
            "id": run_to_wc,
            "run_attempt": 1,
            "head_branch": "main",
            "head_sha": sha_to_wf_cancelled,
            "status": "completed",
            "conclusion": "cancelled",
            "pull_requests": []
        },
        "repository": {"id": defaults::REPO_ID, "full_name": REPO},
        "installation": {"id": defaults::INSTALLATION_ID}
    });
    assert_eq!(
        h.fake
            .emit("workflow_run", &wf_to_cancelled)
            .await
            .unwrap()
            .status,
        202
    );
    settle_all(&h).await;

    assert!(h.flow_core.created().is_empty());
    let open_after_wc = h.env.store().decisions().open(WS).unwrap();
    assert_eq!(open_after_wc.len(), 2);
    let card_wc = open_after_wc
        .iter()
        .find(|d| {
            matches!(
                &d.question_template,
                Some(DecisionPrompt::CiFailureProposal { head_sha: Some(s), .. }) if s == sha_to_wf_cancelled
            )
        })
        .expect("workflow_run cancelled timeout card");
    assert_eq!(card_wc.subject_type, steve_types::GH_CI_RERUN);
    let Some(DecisionPrompt::CiFailureProposal {
        failed: failed_wc,
        category: cat_wc,
        suggested_action: act_wc,
        ..
    }) = &card_wc.question_template
    else {
        panic!("expected CiFailureProposal");
    };
    assert_eq!(*cat_wc, CiFailureCategory::Infrastructure);
    assert_eq!(*act_wc, CiSuggestedAction::RerunFailedJobs);
    assert_eq!(
        failed_wc
            .iter()
            .map(|c| c.name.as_str())
            .collect::<Vec<_>>(),
        vec!["CI gate", "rust-build (macos-15)"]
    );

    // 2) Manual cancel on upstream `rust-build (macos-15)` (17m46s << 60m) + `if: always()` failing
    //    `CI gate` (even when GitHub reports `workflow_run.conclusion = "failure"`): must open 0 cards!
    let sha_man = "2121212121212121212121212121212121212121";
    h.fake.with(|w| {
        if let Some(r) = w.repos.get_mut(REPO) {
            r.branches.insert("main".into(), sha_man.into());
        }
    });
    install_ci_workflow(&h, sha_man);
    let build_man = h
        .fake
        .set_check(REPO, sha_man, "rust-build (macos-15)", Some("cancelled"));
    h.fake
        .set_check_steps(build_man, &["Checkout", "Compile, archive Rust tests"]);
    h.fake.set_check_duration(build_man, 1066);
    h.fake.set_check_annotations(
        build_man,
        vec![json!({
            "path": ".github",
            "annotation_level": "failure",
            "title": "",
            "message": "The run was canceled by @maintainer."
        })],
    );
    let gate_man = h.fake.set_check(REPO, sha_man, "CI gate", Some("failure"));
    h.fake.set_check_steps(gate_man, &["Require every job"]);
    let run_man = h.fake.run_of(gate_man).expect("run_man");
    h.fake
        .set_run_state(run_man, "completed", Some("failure"), 1);
    emit_suite_completed(&h, sha_man, "main").await;

    assert!(h.flow_core.created().is_empty());
    assert_eq!(
        h.env.store().decisions().open(WS).unwrap().len(),
        2,
        "manual cancel + failing gate must open no additional card"
    );

    // 3) Real code failure evaluated twice (Attempt 1 check_suite + Attempt 2 with same job set
    //    while Card 1 is open) stays deduplicated; different failed job set on same head_sha
    //    distinguishes as a 2nd card.
    let sha_code = "3131313131313131313131313131313131313131";
    h.fake.with(|w| {
        if let Some(r) = w.repos.get_mut(REPO) {
            r.branches.insert("main".into(), sha_code.into());
        }
    });
    install_ci_workflow(&h, sha_code);
    let test_a1 = h
        .fake
        .set_check(REPO, sha_code, "rust-test (macos-15, 1/1)", Some("failure"));
    h.fake.set_check_steps(test_a1, &["Checkout", "Run tests"]);
    h.fake.set_check_annotations(
        test_a1,
        vec![json!({
            "path": "hub-rs/crates/steve-core/src/lib.rs",
            "annotation_level": "failure",
            "title": "test failed",
            "message": "assertion failed"
        })],
    );
    let gate_a1 = h.fake.set_check(REPO, sha_code, "CI gate", Some("failure"));
    h.fake.set_check_steps(gate_a1, &["Require every job"]);
    let run_a1 = h.fake.run_of(gate_a1).expect("run_a1");
    h.fake
        .set_run_state(run_a1, "completed", Some("failure"), 1);

    // First evaluation via out-of-order `check_run` for `CI gate`, followed by `workflow_run`.
    let cr_gate_a1 = json!({
        "action": "completed",
        "check_run": {
            "id": gate_a1,
            "name": "CI gate",
            "head_sha": sha_code,
            "status": "completed",
            "conclusion": "failure",
            "app": {"slug": "github-actions"},
            "html_url": format!("https://github.com/{REPO}/actions/runs/{run_a1}/job/{gate_a1}"),
            "check_suite": {"id": 9201, "head_branch": "main", "head_sha": sha_code},
            "pull_requests": []
        },
        "repository": {"id": defaults::REPO_ID, "full_name": REPO},
        "installation": {"id": defaults::INSTALLATION_ID}
    });
    assert_eq!(
        h.fake.emit("check_run", &cr_gate_a1).await.unwrap().status,
        202
    );
    settle_all(&h).await;
    emit_suite_completed(&h, sha_code, "main").await;

    assert!(h.flow_core.created().is_empty());
    assert_eq!(
        h.flow_core.candidates().len(),
        1,
        "evaluating the same run twice (check_run + check_suite) must open 1 code-fix proposal"
    );
    let candidates = h.flow_core.candidates();
    let Some(steve_types::CiFailureProposalData {
        failed: code_failed,
        category: code_cat,
        suggested_action: code_act,
        ..
    }) = &candidates[0].ci_failure
    else {
        panic!("expected ci_failure on candidate");
    };
    assert_eq!(*code_cat, CiFailureCategory::CodeFailure);
    assert_eq!(*code_act, CiSuggestedAction::FixCode);
    assert_eq!(
        code_failed
            .iter()
            .map(|c| c.name.as_str())
            .collect::<Vec<_>>(),
        vec!["CI gate", "rust-test (macos-15, 1/1)"]
    );

    // FakeCore::submit_item_candidate already opened an `item_proposal` decision row; verify it is
    // open before firing a fresh workflow run with the exact same vs distinct failed job set.
    let open_code: Vec<_> = h
        .env
        .store()
        .decisions()
        .open(WS)
        .unwrap()
        .into_iter()
        .filter(|d| d.subject_type == steve_types::ITEM_PROPOSAL_SUBJECT_TYPE)
        .collect();
    assert_eq!(open_code.len(), 1);
    assert_eq!(
        open_code[0].subject_type,
        steve_types::ITEM_PROPOSAL_SUBJECT_TYPE
    );

    // Re-run with NEW job IDs failing on the EXACT SAME job names -> merged into open card, 0 new items!
    h.fake.with(|w| {
        let suite = w.id();
        let run_id = w.id();
        let started = w.check_runs.last().map(|c| c.started + 1).unwrap_or(10);
        for (name, steps_list) in [
            ("rust-test (macos-15, 1/1)", vec!["Checkout", "Run tests"]),
            ("CI gate", vec!["Require every job"]),
        ] {
            let jid = w.id();
            w.check_runs.push(steve_github::fake::CheckRun {
                id: jid,
                repo: REPO.into(),
                head_sha: sha_code.into(),
                name: name.into(),
                status: "completed".into(),
                conclusion: Some("failure".into()),
                suite_id: suite,
                run_id: Some(run_id),
                started,
                completed: Some(started),
            });
            w.check_steps
                .insert(jid, steps_list.into_iter().map(String::from).collect());
        }
    });
    emit_suite_completed(&h, sha_code, "main").await;
    assert_eq!(
        h.flow_core.candidates().len(),
        1,
        "fresh run with identical failed job set on open card must merge and never open a 2nd proposal"
    );

    // Distinct failed job set (`["CI gate", "web"]` replacing `"rust-test (macos-15, 1/1)"`) on
    // the SAME `sha_code` MUST NOT be conflated and opens a distinct 2nd proposal!
    h.fake.with(|w| {
        let suite = w.id();
        let run_id = w.id();
        let started = w.check_runs.last().map(|c| c.started + 2).unwrap_or(20);
        let ok_id = w.id();
        w.check_runs.push(steve_github::fake::CheckRun {
            id: ok_id,
            repo: REPO.into(),
            head_sha: sha_code.into(),
            name: "rust-test (macos-15, 1/1)".into(),
            status: "completed".into(),
            conclusion: Some("success".into()),
            suite_id: suite,
            run_id: Some(run_id),
            started,
            completed: Some(started),
        });
        let web_id = w.id();
        w.check_runs.push(steve_github::fake::CheckRun {
            id: web_id,
            repo: REPO.into(),
            head_sha: sha_code.into(),
            name: "web".into(),
            status: "completed".into(),
            conclusion: Some("failure".into()),
            suite_id: suite,
            run_id: Some(run_id),
            started,
            completed: Some(started),
        });
        w.check_steps
            .insert(web_id, vec!["Checkout".into(), "npm test".into()]);
        w.check_annotations.insert(
            web_id,
            vec![json!({
                "path": "web/src/app.tsx",
                "annotation_level": "failure",
                "title": "lint failed",
                "message": "unused variable"
            })],
        );
        let gate_id = w.id();
        w.check_runs.push(steve_github::fake::CheckRun {
            id: gate_id,
            repo: REPO.into(),
            head_sha: sha_code.into(),
            name: "CI gate".into(),
            status: "completed".into(),
            conclusion: Some("failure".into()),
            suite_id: suite,
            run_id: Some(run_id),
            started,
            completed: Some(started),
        });
        w.check_steps
            .insert(gate_id, vec!["Require every job".into()]);
    });
    emit_suite_completed(&h, sha_code, "main").await;
    assert_eq!(
        h.flow_core.candidates().len(),
        2,
        "changed failed job set on the same head_sha must be distinguished as a separate proposal"
    );
    assert!(h.flow_core.created().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn b46_structured_workflow_yaml_drives_timeout_step_timeout_and_custom_dag() {
    let h = setup().await;
    h.fake
        .set_branch_required_checks(REPO, "main", &["All checks passed", "unit-suite"]);

    let custom_yaml = r#"
jobs:
  compile-app:
    timeout-minutes: 30
  summary-checks:
    needs: [compile-app]
  unit-suite:
    timeout-minutes: 15
  final-gate:
    name: All checks passed
    needs: [compile-app, summary-checks, unit-suite]
"#;
    let default_timeout_yaml = r#"
jobs:
  slow-job:
    runs-on: ubuntu-latest
  final-gate:
    name: All checks passed
    needs: [slow-job]
"#;

    // 1) Custom workflow YAML `.github/workflows/verify.yml`: `compile-app` cancelled at 30m15s with
    //    ZERO annotations -> opens 1 `gh_ci_rerun` card (`Infrastructure` + `RerunFailedJobs`).
    let sha1 = defaults::BASE_SHA;
    h.fake
        .set_repo_file(REPO, sha1, ".github/workflows/verify.yml", custom_yaml);
    let c1 = h
        .fake
        .set_check(REPO, sha1, "compile-app", Some("cancelled"));
    h.fake.set_check_steps(c1, &["Checkout", "Build"]);
    h.fake.set_check_duration(c1, 30 * 60 + 15);
    let g1 = h
        .fake
        .set_check(REPO, sha1, "All checks passed", Some("failure"));
    h.fake.set_check_steps(g1, &["Verify"]);
    let r1 = h.fake.run_of(g1).expect("r1");
    h.fake
        .set_run_workflow_path(r1, ".github/workflows/verify.yml");
    h.fake.set_run_state(r1, "completed", Some("failure"), 1);
    emit_suite_completed(&h, sha1, "main").await;

    assert!(h.flow_core.created().is_empty());
    let open = h.env.store().decisions().open(WS).unwrap();
    assert_eq!(open.len(), 1);
    let Some(DecisionPrompt::CiFailureProposal {
        failed: f1,
        category: cat1,
        suggested_action: act1,
        ..
    }) = &open[0].question_template
    else {
        panic!("expected CiFailureProposal");
    };
    assert_eq!(*cat1, CiFailureCategory::Infrastructure);
    assert_eq!(*act1, CiSuggestedAction::RerunFailedJobs);
    assert_eq!(
        f1.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(),
        vec!["All checks passed", "compile-app"]
    );

    // 2) B1 + B2 + B3 end-to-end: `compile-app` cancelled at only 12m00s (< 30m) EVEN WITH a
    //    misleading `"has exceeded the maximum execution time of 30m0s"` annotation + downstream
    //    cancelled `summary-checks` (`needs: [compile-app]`) + failing `All checks passed` ->
    //    suppressed completely (still 1 card, 0 items)!
    let sha2 = "4141414141414141414141414141414141414141";
    h.fake.with(|w| {
        if let Some(r) = w.repos.get_mut(REPO) {
            r.branches.insert("main".into(), sha2.into());
        }
    });
    h.fake
        .set_repo_file(REPO, sha2, ".github/workflows/verify.yml", custom_yaml);
    let c2 = h
        .fake
        .set_check(REPO, sha2, "compile-app", Some("cancelled"));
    h.fake.set_check_steps(c2, &["Checkout", "Build"]);
    h.fake.set_check_duration(c2, 12 * 60);
    h.fake.set_check_annotations(
        c2,
        vec![json!({
            "path": ".github",
            "annotation_level": "failure",
            "title": "",
            "message": "The job has exceeded the maximum execution time of 30m0s"
        })],
    );
    let s2 = h
        .fake
        .set_check(REPO, sha2, "summary-checks", Some("cancelled"));
    h.fake.set_check_steps(s2, &["Summarize"]);
    let g2 = h
        .fake
        .set_check(REPO, sha2, "All checks passed", Some("failure"));
    h.fake.set_check_steps(g2, &["Verify"]);
    let r2 = h.fake.run_of(g2).expect("r2");
    h.fake
        .set_run_workflow_path(r2, ".github/workflows/verify.yml");
    h.fake.set_run_state(r2, "completed", Some("failure"), 1);
    emit_suite_completed(&h, sha2, "main").await;

    assert!(
        h.flow_core.created().is_empty(),
        "manual cancel with misleading timeout phrase + downstream cancelled aggregator must suppress"
    );
    assert_eq!(h.env.store().decisions().open(WS).unwrap().len(), 1);

    // 3) B2 timestamp-fallback removal end-to-end: independent required check `unit-suite`
    //    (`needs: []`) started AFTER unrelated cancelled `compile-app` completed and failed ->
    //    MUST NOT be suppressed; opens 1 code-fix proposal item!
    let sha3 = "4242424242424242424242424242424242424242";
    h.fake.with(|w| {
        if let Some(r) = w.repos.get_mut(REPO) {
            r.branches.insert("main".into(), sha3.into());
        }
    });
    h.fake
        .set_repo_file(REPO, sha3, ".github/workflows/verify.yml", custom_yaml);
    let base_t = 1_793_448_000;
    let c3 = h
        .fake
        .set_check(REPO, sha3, "compile-app", Some("cancelled"));
    h.fake.set_check_steps(c3, &["Checkout"]);
    h.fake.set_check_times(c3, base_t, Some(base_t + 300));
    let u3 = h.fake.set_check(REPO, sha3, "unit-suite", Some("failure"));
    h.fake.set_check_steps(u3, &["Run unit tests"]);
    h.fake.set_check_times(u3, base_t + 400, Some(base_t + 500));
    h.fake.set_check_annotations(
        u3,
        vec![json!({
            "path": "src/lib.rs",
            "annotation_level": "failure",
            "title": "test failed",
            "message": "assertion failed"
        })],
    );
    let r3 = h.fake.run_of(u3).expect("r3");
    h.fake
        .set_run_workflow_path(r3, ".github/workflows/verify.yml");
    h.fake.set_run_state(r3, "completed", Some("failure"), 1);
    emit_suite_completed(&h, sha3, "main").await;

    assert!(h.flow_core.created().is_empty());
    assert_eq!(
        h.flow_core.candidates().len(),
        1,
        "independent failing check starting after cancelled job must NEVER be suppressed"
    );

    // 4) SF2 end-to-end: step-level `conclusion = "timed_out"` at 5m (< 30m job timeout) with zero
    //    annotations -> opens 2nd `gh_ci_rerun` card!
    let sha4 = "4343434343434343434343434343434343434343";
    h.fake.with(|w| {
        if let Some(r) = w.repos.get_mut(REPO) {
            r.branches.insert("main".into(), sha4.into());
        }
    });
    h.fake
        .set_repo_file(REPO, sha4, ".github/workflows/verify.yml", custom_yaml);
    let c4 = h
        .fake
        .set_check(REPO, sha4, "compile-app", Some("cancelled"));
    h.fake
        .set_check_steps_with_conclusions(c4, &[("Checkout", "success"), ("Smoke", "timed_out")]);
    h.fake.set_check_duration(c4, 300);
    let g4 = h
        .fake
        .set_check(REPO, sha4, "All checks passed", Some("failure"));
    h.fake.set_check_steps(g4, &["Verify"]);
    let r4 = h.fake.run_of(g4).expect("r4");
    h.fake
        .set_run_workflow_path(r4, ".github/workflows/verify.yml");
    h.fake.set_run_state(r4, "completed", Some("failure"), 1);
    emit_suite_completed(&h, sha4, "main").await;

    let open4 = h.env.store().decisions().open(WS).unwrap();
    let open4_reruns: Vec<_> = open4
        .iter()
        .filter(|d| d.subject_type == steve_types::GH_CI_RERUN)
        .collect();
    let open4_items: Vec<_> = open4
        .iter()
        .filter(|d| {
            d.subject_type == steve_types::ITEM_PROPOSAL_SUBJECT_TYPE && d.kind == "propose"
        })
        .collect();
    assert_eq!(
        open4_reruns.len(),
        2,
        "step-level timed_out must open a rerun card"
    );
    assert_eq!(
        open4_items.len(),
        1,
        "code-fix item opened by FakeCore must carry its propose item decision"
    );
    assert_eq!(open4.len(), 3);

    // 5) Default omitted `timeout-minutes` (360m): `.github/workflows/default-timeout.yml`
    //    cancelled at 360m + 2s -> opens 3rd `gh_ci_rerun` card!
    let sha5 = "4444444444444444444444444444444444444444";
    h.fake.with(|w| {
        if let Some(r) = w.repos.get_mut(REPO) {
            r.branches.insert("main".into(), sha5.into());
        }
    });
    h.fake.set_repo_file(
        REPO,
        sha5,
        ".github/workflows/default-timeout.yml",
        default_timeout_yaml,
    );
    let c5 = h.fake.set_check(REPO, sha5, "slow-job", Some("cancelled"));
    h.fake.set_check_steps(c5, &["Run long test"]);
    h.fake.set_check_duration(c5, 360 * 60 + 2);
    let g5 = h
        .fake
        .set_check(REPO, sha5, "All checks passed", Some("failure"));
    h.fake.set_check_steps(g5, &["Verify"]);
    let r5 = h.fake.run_of(g5).expect("r5");
    h.fake
        .set_run_workflow_path(r5, ".github/workflows/default-timeout.yml");
    h.fake.set_run_state(r5, "completed", Some("failure"), 1);
    emit_suite_completed(&h, sha5, "main").await;

    let open5 = h.env.store().decisions().open(WS).unwrap();
    let open5_reruns: Vec<_> = open5
        .iter()
        .filter(|d| d.subject_type == steve_types::GH_CI_RERUN)
        .collect();
    let open5_items: Vec<_> = open5
        .iter()
        .filter(|d| {
            d.subject_type == steve_types::ITEM_PROPOSAL_SUBJECT_TYPE && d.kind == "propose"
        })
        .collect();
    assert_eq!(
        open5_reruns.len(),
        3,
        "default omitted 360m timeout-minutes must classify elapsed >= 360m as timeout rerun"
    );
    assert_eq!(
        open5_items.len(),
        1,
        "code-fix proposal opened by FakeCore must carry its item_proposal decision"
    );
    assert_eq!(open5.len(), 4);
    assert!(h.flow_core.created().is_empty());
    assert_eq!(
        h.flow_core.candidates().len(),
        1,
        "step-timeout and default-360m timeout must not open code-fix proposals"
    );
}

fn persisted_poll_state(store: &steve_store::Store, repo: &str) -> Value {
    let raw = Inspect::GhReposPollState
        .read(store, &[&repo])
        .expect("read gh_repos.poll_state");
    let parsed: Value = serde_json::from_str(raw.as_str().expect("poll_state text"))
        .expect("parse poll_state json");
    assert!(
        parsed.is_object(),
        "poll_state must be JSON object: {parsed}"
    );
    parsed
}

async fn connect_pat_for_owner(h: &H) {
    let me = caller(WS, ME);
    let (s, c) = call(
        &h.api,
        Some(&me),
        "POST",
        "/connections",
        Some(&json!({
            "adapter": "github_pat",
            "fields": {"令牌": defaults::PAT},
            "config": {"api_base": h.fake.url()}
        })),
    )
    .await;
    assert_eq!(s, 200, "{c}");
}

async fn settle_gh(gh: &GitHub, flow: &Arc<FlowCx>) {
    for _ in 0..5 {
        gh.settle().await;
        flow.run_followups().await;
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[derive(Default)]
struct PrWebhookPatch<'a> {
    head_sha: Option<&'a str>,
    draft: Option<bool>,
    closed: Option<bool>,
    assignees: Option<&'a [&'a str]>,
}

async fn sync_fake_pr_webhook(
    fake: &FakeGitHub,
    gh: &GitHub,
    flow: &Arc<FlowCx>,
    pr_number: u64,
    action: &str,
    patch: PrWebhookPatch<'_>,
) {
    let pr_json = fake.with(|w| {
        let pull = w
            .pulls
            .iter_mut()
            .find(|p| p.repo == REPO && p.number == pr_number)
            .expect("pull exists in fake");
        let now = (steve_store::now() / 1_000).max(pull.updated + 1);
        if let Some(sha) = patch.head_sha {
            pull.head_sha = sha.to_owned();
        }
        if let Some(d) = patch.draft {
            pull.draft = d;
        }
        if let Some(is_closed) = patch.closed {
            pull.state = if is_closed {
                pull.closed_at = Some(now);
                "closed".into()
            } else {
                pull.closed_at = None;
                "open".into()
            };
        }
        pull.updated = now;
        let snapshot = pull.clone();
        let mut v = w.pull_json(&snapshot);
        if let Some(list) = patch.assignees {
            v["assignees"] = json!(
                list.iter()
                    .map(|login| json!({ "login": login }))
                    .collect::<Vec<_>>()
            );
        }
        v
    });
    let res = fake
        .emit(
            "pull_request",
            &json!({
                "action": action,
                "pull_request": pr_json,
                "sender": { "login": defaults::USER },
                "repository": { "id": defaults::REPO_ID, "full_name": REPO },
                "installation": { "id": defaults::INSTALLATION_ID }
            }),
        )
        .await
        .expect("emit pull_request");
    assert_eq!(res.status, 202);
    settle_gh(gh, flow).await;
}

struct RestartedPrHarness {
    store: steve_store::Store,
    flow_core: Arc<FakeCore>,
    gh: GitHub,
    flow: Arc<FlowCx>,
}

async fn restart_pr_harness(h: &H) -> RestartedPrHarness {
    let store = steve_store::Store::open(
        h.env.dir.path().join("steve.sqlite3"),
        steve_store::NoPublisher,
    )
    .expect("reopen persisted store");
    let flow_core = Arc::new(FakeCore::default());
    *flow_core.store.lock().expect("lock") = Some(store.clone());
    let setup2 = FlowSetup::new(flow_core.clone())
        .item_finder(flow::BY, Arc::new(flow::GhPrFinder))
        .action(Arc::new(flow::GhItemLink));
    let mut reg2 = steve_modules::Registry::new();
    connections::register(&mut reg2);
    setup2.register(&mut reg2);
    let slot2 = accept::register(&mut reg2);
    let modules2 = steve_modules::Modules::with_clock(
        store.clone(),
        steve_modules::testkit::FakeGateway::new(),
        reg2,
        h.env.clock.clone(),
    );
    let vault2 = Vault::new(
        store.clone(),
        Arc::new(FileKeyStore::open(h._keys.path()).expect("reopen keys")),
    );
    let cfg2 = ConnectionsConfig::new(vec![ORIGIN.into()], true, |_| None);
    let mut b2 = Connections::builder(modules2.clone(), vault2, cfg2);
    for p in steve_github::providers() {
        b2 = b2.provider(p);
    }
    let conns2 = b2.build();
    let gh = GitHub::new(
        conns2.clone(),
        GitHubEnv {
            api_base: h.fake.url(),
            ..Default::default()
        },
        Arc::new(steve_runtime::cache::Caches::new(Default::default())),
    );
    let flow = setup2
        .action(Arc::new(steve_github::automation::Analyze::new(&gh)))
        .connections(conns2)
        .build(modules2, Arc::new(GraphEngine));
    slot2.bind(&gh);
    gh.set_flow(flow.clone());
    gh.set_event_sink(Arc::new(flow::FlowSink(Arc::new(flow.clone()))));
    let root2: Router = hooks::routes(gh.clone());
    let listener2 = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind restarted webhook listener");
    let addr2 = listener2.local_addr().expect("addr2");
    tokio::spawn(async move {
        let _ = axum::serve(listener2, root2).await;
    });
    h.fake
        .set_webhook_target(&format!("http://{addr2}/hooks/github"));
    RestartedPrHarness {
        store,
        flow_core,
        gh,
        flow,
    }
}

/// Inserts a fresh suite + workflow run of check runs on `(REPO, sha)` with newly allocated IDs so
/// repeated deliveries on the same SHA mirror real GitHub reruns rather than mutating existing rows.
fn push_pr_check_run_batch(
    fake: &FakeGitHub,
    sha: &str,
    checks: &[(&str, &str)],
    infra_shutdown: bool,
) -> (u64, u64) {
    let (suite_id, run_id, jobs) = fake.with(|w| {
        let suite_id = w.id();
        let run_id = w.id();
        let now = steve_store::now() / 1_000;
        let mut jobs = Vec::new();
        for &(name, conclusion) in checks {
            let job_id = w.id();
            w.check_runs.push(steve_github::fake::CheckRun {
                id: job_id,
                repo: REPO.into(),
                head_sha: sha.into(),
                name: name.into(),
                status: "completed".into(),
                conclusion: Some(conclusion.into()),
                suite_id,
                run_id: Some(run_id),
                started: now,
                completed: Some(now),
            });
            jobs.push((job_id, name.to_owned(), conclusion.to_owned()));
            w.check_steps
                .insert(job_id, vec!["Set up job".into(), "Run check".into()]);
            if infra_shutdown {
                w.check_annotations.insert(
                    job_id,
                    vec![json!({
                        "path": ".github",
                        "annotation_level": "failure",
                        "title": "",
                        "message": "The runner has received a shutdown signal."
                    })],
                );
            }
        }
        w.run_statuses.insert(run_id, "completed".into());
        let overall = if checks.iter().all(|(_, c)| *c == "success") {
            "success"
        } else {
            "failure"
        };
        w.run_conclusions.insert(run_id, overall.into());
        w.run_attempts.insert(run_id, 1);
        (suite_id, run_id, jobs)
    });
    for (job_id, name, conclusion) in jobs {
        fake.set_job_log(job_id, &format!("{name}: {conclusion}\n"));
    }
    (suite_id, run_id)
}

async fn emit_pr_check_suite(
    fake: &FakeGitHub,
    pr_number: u64,
    branch: &str,
    sha: &str,
    suite_id: u64,
    conclusion: &str,
) {
    let payload = json!({
        "action": "completed",
        "check_suite": {
            "id": suite_id,
            "head_branch": branch,
            "head_sha": sha,
            "status": "completed",
            "conclusion": conclusion,
            "pull_requests": [{"number": pr_number, "base": {"ref": "main"}}]
        },
        "repository": {"id": defaults::REPO_ID, "full_name": REPO},
        "installation": {"id": defaults::INSTALLATION_ID}
    });
    let res = fake
        .emit("check_suite", &payload)
        .await
        .expect("emit check_suite");
    assert_eq!(res.status, 202);
}

async fn emit_pr_workflow_run(
    fake: &FakeGitHub,
    pr_number: u64,
    branch: &str,
    sha: &str,
    run_id: u64,
    conclusion: &str,
) {
    let payload = json!({
        "action": "completed",
        "workflow_run": {
            "id": run_id,
            "run_attempt": 1,
            "head_branch": branch,
            "head_sha": sha,
            "status": "completed",
            "conclusion": conclusion,
            "pull_requests": [{"number": pr_number, "base": {"ref": "main"}}]
        },
        "repository": {"id": defaults::REPO_ID, "full_name": REPO},
        "installation": {"id": defaults::INSTALLATION_ID}
    });
    let res = fake
        .emit("workflow_run", &payload)
        .await
        .expect("emit workflow_run");
    assert_eq!(res.status, 202);
}

#[tokio::test(flavor = "multi_thread")]
async fn b46_owner_notice_dedupes_across_runs_pushes_and_restart_and_resets_on_pass() {
    let h = setup().await;
    connect_pat_for_owner(&h).await;

    let branch = "feat/ci-notify-dedupe";
    let sha1 = "a111111111111111111111111111111111111111";
    let pr_no = h
        .fake
        .open_pr(REPO, branch, sha1, "fix: notify dedupe", "", defaults::USER)
        .expect("open PR");
    sync_fake_pr_webhook(
        &h.fake,
        &h.gh,
        &h.flow,
        pr_no,
        "opened",
        PrWebhookPatch {
            assignees: Some(&[]),
            ..Default::default()
        },
    )
    .await;

    // 1) First failing run (`PR description`) on owned PR -> suppressed (0 main messages, 0 notices).
    let (suite1, _) =
        push_pr_check_run_batch(&h.fake, sha1, &[("PR description", "failure")], false);
    emit_pr_check_suite(&h.fake, pr_no, branch, sha1, suite1, "failure").await;
    settle_all(&h).await;
    assert!(
        steve_main_messages(h.env.store()).is_empty(),
        "owned PR failure must not post to main thread: {:?}",
        steve_main_messages(h.env.store())
    );
    assert!(all_notices(h.env.store()).is_empty());

    // 2) Rerun on the SAME commit with a new run ID -> still quiet.
    let (_, run2) = push_pr_check_run_batch(&h.fake, sha1, &[("PR description", "failure")], false);
    emit_pr_workflow_run(&h.fake, pr_no, branch, sha1, run2, "failure").await;
    settle_all(&h).await;
    assert!(steve_main_messages(h.env.store()).is_empty());
    assert!(all_notices(h.env.store()).is_empty());

    // 3) New commit push (`sha2`) failing the same check -> still quiet.
    let sha2 = "b222222222222222222222222222222222222222";
    sync_fake_pr_webhook(
        &h.fake,
        &h.gh,
        &h.flow,
        pr_no,
        "synchronize",
        PrWebhookPatch {
            head_sha: Some(sha2),
            assignees: Some(&[]),
            ..Default::default()
        },
    )
    .await;
    let (suite3, _) =
        push_pr_check_run_batch(&h.fake, sha2, &[("PR description", "failure")], false);
    emit_pr_check_suite(&h.fake, pr_no, branch, sha2, suite3, "failure").await;
    settle_all(&h).await;
    assert!(steve_main_messages(h.env.store()).is_empty());
    assert!(all_notices(h.env.store()).is_empty());

    // 4) Simulate Hub restart and fail additional checks on new commits -> still 0 chat notices,
    //    0 created items, 0 decisions.
    let restarted = restart_pr_harness(&h).await;
    let store2 = restarted.store;
    let flow_core2 = restarted.flow_core;
    let gh2 = restarted.gh;
    let flow2 = restarted.flow;

    let sha3 = "c333333333333333333333333333333333333333";
    sync_fake_pr_webhook(
        &h.fake,
        &gh2,
        &flow2,
        pr_no,
        "synchronize",
        PrWebhookPatch {
            head_sha: Some(sha3),
            assignees: Some(&[]),
            ..Default::default()
        },
    )
    .await;
    let (suite5, _) = push_pr_check_run_batch(
        &h.fake,
        sha3,
        &[("PR description", "failure"), ("rust-test", "failure")],
        false,
    );
    emit_pr_check_suite(&h.fake, pr_no, branch, sha3, suite5, "failure").await;
    settle_gh(&gh2, &flow2).await;
    assert!(
        steve_main_messages(&store2).is_empty(),
        "new failing check names on owned PR must also suppress main-thread messages: {:?}",
        steve_main_messages(&store2)
    );
    assert!(all_notices(&store2).is_empty());

    // Closing the PR keeps chat quiet and leaves 0 notices/decisions.
    sync_fake_pr_webhook(
        &h.fake,
        &gh2,
        &flow2,
        pr_no,
        "closed",
        PrWebhookPatch {
            closed: Some(true),
            assignees: Some(&[]),
            ..Default::default()
        },
    )
    .await;
    assert!(steve_main_messages(&store2).is_empty());
    assert!(all_notices(&store2).is_empty());

    assert!(h.flow_core.created().is_empty());
    assert!(flow_core2.created().is_empty());
    assert!(store2.decisions().open(WS).unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn b46_owner_notice_suppresses_assigned_and_draft_prs_without_affecting_decisions() {
    let h = setup().await;
    connect_pat_for_owner(&h).await;

    // A) PR opened by workspace owner with explicit assignee -> 0 chat messages, 0 items.
    let sha_a = "2000000000000000000000000000000000000001";
    let pr_a = h
        .fake
        .open_pr(
            REPO,
            "feat/assigned-me",
            sha_a,
            "feat: assigned PR opened by owner",
            "",
            defaults::USER,
        )
        .expect("open PR A");
    sync_fake_pr_webhook(
        &h.fake,
        &h.gh,
        &h.flow,
        pr_a,
        "opened",
        PrWebhookPatch {
            draft: Some(false),
            assignees: Some(&["lane-bot"]),
            ..Default::default()
        },
    )
    .await;
    let (suite_a, _) =
        push_pr_check_run_batch(&h.fake, sha_a, &[("PR description", "failure")], false);
    emit_pr_check_suite(&h.fake, pr_a, "feat/assigned-me", sha_a, suite_a, "failure").await;
    settle_all(&h).await;
    assert!(
        steve_main_messages(h.env.store()).is_empty(),
        "assigned PR opened by me must not post main-thread message: {:?}",
        steve_main_messages(h.env.store())
    );
    assert!(all_notices(h.env.store()).is_empty());
    assert!(h.flow_core.created().is_empty());

    // B) External contributor PR explicitly assigned to the workspace owner -> 0 chat messages, 0 items.
    let sha_b = "2000000000000000000000000000000000000002";
    let pr_b = h
        .fake
        .open_pr(
            REPO,
            "feat/assigned-to-owner",
            sha_b,
            "feat: assigned to workspace owner",
            "",
            "someone-else",
        )
        .expect("open PR B");
    sync_fake_pr_webhook(
        &h.fake,
        &h.gh,
        &h.flow,
        pr_b,
        "opened",
        PrWebhookPatch {
            draft: Some(false),
            assignees: Some(&[defaults::USER]),
            ..Default::default()
        },
    )
    .await;
    let (suite_b, _) =
        push_pr_check_run_batch(&h.fake, sha_b, &[("PR description", "failure")], false);
    emit_pr_check_suite(
        &h.fake,
        pr_b,
        "feat/assigned-to-owner",
        sha_b,
        suite_b,
        "failure",
    )
    .await;
    settle_all(&h).await;
    assert!(
        steve_main_messages(h.env.store()).is_empty(),
        "PR explicitly assigned to workspace owner must stay quiet: {:?}",
        steve_main_messages(h.env.store())
    );
    assert!(all_notices(h.env.store()).is_empty());
    assert!(h.flow_core.created().is_empty());

    // C) Same assigned PR suffers an infrastructure failure -> gh_ci_rerun decision IS still opened!
    let sha_c = "2000000000000000000000000000000000000003";
    sync_fake_pr_webhook(
        &h.fake,
        &h.gh,
        &h.flow,
        pr_b,
        "synchronize",
        PrWebhookPatch {
            head_sha: Some(sha_c),
            draft: Some(false),
            assignees: Some(&[defaults::USER]),
            ..Default::default()
        },
    )
    .await;
    let (suite_c, _) = push_pr_check_run_batch(&h.fake, sha_c, &[("macos-build", "failure")], true);
    emit_pr_check_suite(
        &h.fake,
        pr_b,
        "feat/assigned-to-owner",
        sha_c,
        suite_c,
        "failure",
    )
    .await;
    settle_all(&h).await;
    assert!(
        steve_main_messages(h.env.store()).is_empty(),
        "infra rerun on assigned PR should open decision card without spamming chat"
    );
    let open_decisions = h.env.store().decisions().open(WS).unwrap();
    assert_eq!(
        open_decisions.len(),
        1,
        "assigned PR infra failure must keep gh_ci_rerun decision card intact"
    );
    assert_eq!(open_decisions[0].subject_type, steve_types::GH_CI_RERUN);

    // D) Draft WIP PR opened by workspace owner (`assignees: []`, matching #1010) AND once marked
    //    ready for review both stay quiet in chat, while infra failures still open `gh_ci_rerun`.
    let sha_d = "2000000000000000000000000000000000000004";
    let pr_d = h
        .fake
        .open_pr(
            REPO,
            "pre-online",
            sha_d,
            "chore: release train",
            "",
            defaults::USER,
        )
        .expect("open draft PR D");
    sync_fake_pr_webhook(
        &h.fake,
        &h.gh,
        &h.flow,
        pr_d,
        "opened",
        PrWebhookPatch {
            draft: Some(true),
            assignees: Some(&[]),
            ..Default::default()
        },
    )
    .await;
    let (suite_d1, _) =
        push_pr_check_run_batch(&h.fake, sha_d, &[("PR description", "failure")], false);
    emit_pr_check_suite(&h.fake, pr_d, "pre-online", sha_d, suite_d1, "failure").await;
    settle_all(&h).await;
    assert!(
        steve_main_messages(h.env.store()).is_empty(),
        "draft PR must not post check-failure notice: {:?}",
        steve_main_messages(h.env.store())
    );
    assert!(all_notices(h.env.store()).is_empty());

    sync_fake_pr_webhook(
        &h.fake,
        &h.gh,
        &h.flow,
        pr_d,
        "ready_for_review",
        PrWebhookPatch {
            draft: Some(false),
            assignees: Some(&[]),
            ..Default::default()
        },
    )
    .await;
    let (suite_d2, _) =
        push_pr_check_run_batch(&h.fake, sha_d, &[("PR description", "failure")], false);
    emit_pr_check_suite(&h.fake, pr_d, "pre-online", sha_d, suite_d2, "failure").await;
    settle_all(&h).await;
    assert!(
        steve_main_messages(h.env.store()).is_empty(),
        "ready unassigned owned PR must suppress chat notices: {:?}",
        steve_main_messages(h.env.store())
    );
    assert!(all_notices(h.env.store()).is_empty());

    // E) Infra failure on the unassigned non-draft owned PR now auto-reruns within budget without
    //    opening a second `gh_ci_rerun` decision card, and writes a `github.ci_auto_rerun` audit row.
    let sha_e = "2000000000000000000000000000000000000005";
    sync_fake_pr_webhook(
        &h.fake,
        &h.gh,
        &h.flow,
        pr_d,
        "synchronize",
        PrWebhookPatch {
            head_sha: Some(sha_e),
            draft: Some(false),
            assignees: Some(&[]),
            ..Default::default()
        },
    )
    .await;
    let (suite_e, run_e) =
        push_pr_check_run_batch(&h.fake, sha_e, &[("macos-build", "failure")], true);
    emit_pr_check_suite(&h.fake, pr_d, "pre-online", sha_e, suite_e, "failure").await;
    settle_all(&h).await;
    assert_eq!(
        h.fake.reruns(run_e),
        1,
        "owner-opened PR infra failure within budget must auto-rerun"
    );
    assert!(steve_main_messages(h.env.store()).is_empty());
    assert!(all_notices(h.env.store()).is_empty());
    assert_eq!(
        h.env.store().decisions().open(WS).unwrap().len(),
        1,
        "only Case C's assigned third-party PR card should remain open"
    );
    assert!(h.flow_core.created().is_empty());
    let audits_e = h
        .env
        .store()
        .audit_page(WS, ME, None, 50)
        .expect("audit page");
    assert!(
        audits_e.entries.iter().any(|a| {
            a.action == "github.ci_auto_rerun"
                && a.detail["pr_number"] == json!(pr_d)
                && a.detail["outcome"] == json!("done")
        }),
        "expected github.ci_auto_rerun done audit entry for PR #{pr_d}: {:?}",
        audits_e
            .entries
            .iter()
            .map(|e| (&e.action, &e.detail))
            .collect::<Vec<_>>()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn b46_owner_notice_stays_quiet_across_partial_runs_and_required_checks() {
    // Owned PRs stay quiet in chat across single checks, reruns, poll_repo, and required gate checks
    // without writing main-thread messages or notifications.
    let h = setup().await;
    connect_pat_for_owner(&h).await;

    let branch = "feat/r2-replay";
    let sha1 = "3000000000000000000000000000000000000001";
    let pr_no = h
        .fake
        .open_pr(REPO, branch, sha1, "fix: r2 dedupe", "", defaults::USER)
        .expect("open PR");
    sync_fake_pr_webhook(
        &h.fake,
        &h.gh,
        &h.flow,
        pr_no,
        "opened",
        PrWebhookPatch {
            assignees: Some(&[]),
            ..Default::default()
        },
    )
    .await;

    let (suite1, _) = push_pr_check_run_batch(&h.fake, sha1, &[("rust-test", "failure")], false);
    emit_pr_check_suite(&h.fake, pr_no, branch, sha1, suite1, "failure").await;
    settle_all(&h).await;
    assert!(steve_main_messages(h.env.store()).is_empty());
    assert!(all_notices(h.env.store()).is_empty());

    let (_, run1_rerun) =
        push_pr_check_run_batch(&h.fake, sha1, &[("rust-test", "failure")], false);
    emit_pr_workflow_run(&h.fake, pr_no, branch, sha1, run1_rerun, "failure").await;
    settle_all(&h).await;
    assert!(steve_main_messages(h.env.store()).is_empty());
    assert!(all_notices(h.env.store()).is_empty());

    h.gh.poll_repo(&h.repo).await.expect("poll_repo");
    assert!(steve_main_messages(h.env.store()).is_empty());
    assert!(all_notices(h.env.store()).is_empty());

    // Required-checks failure on owned PR also stays quiet in chat without creating items.
    h.fake
        .set_branch_required_checks(REPO, "main", &["PR description", "CI gate"]);
    let sha2 = "3000000000000000000000000000000000000002";
    sync_fake_pr_webhook(
        &h.fake,
        &h.gh,
        &h.flow,
        pr_no,
        "synchronize",
        PrWebhookPatch {
            head_sha: Some(sha2),
            assignees: Some(&[]),
            ..Default::default()
        },
    )
    .await;
    let (suite2, _) = push_pr_check_run_batch(
        &h.fake,
        sha2,
        &[("PR description", "success"), ("CI gate", "failure")],
        false,
    );
    emit_pr_check_suite(&h.fake, pr_no, branch, sha2, suite2, "failure").await;
    settle_all(&h).await;
    assert!(steve_main_messages(h.env.store()).is_empty());
    assert!(all_notices(h.env.store()).is_empty());
    assert!(h.flow_core.created().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn b46_workflow_yaml_fetch_failure_stays_fail_closed_and_applies_360m_transient_fallback() {
    let h = setup().await;
    let verify_yaml = r#"
jobs:
  compile-app:
    timeout-minutes: 30
  final-gate:
    name: All checks passed
    needs: [compile-app]
"#;

    // 1) All-cancelled run (no failing gate, no timed_out step) hitting transient HTTP 500 on
    //    workflow YAML fetch falls back to Actions' 360m limit when elapsed >= 360m - tolerance.
    let sha1 = "5151515151515151515151515151515151515151";
    h.fake.with(|w| {
        if let Some(r) = w.repos.get_mut(REPO) {
            r.branches.insert("main".into(), sha1.into());
        }
    });
    h.fake
        .set_repo_file(REPO, sha1, ".github/workflows/verify.yml", verify_yaml);
    h.fake.fail_next_on(
        "/contents/.github/workflows/verify.yml",
        Fault::Status {
            status: 500,
            message: "internal server error".into(),
        },
    );
    let c1 = h.fake.set_check(REPO, sha1, "slow-job", Some("cancelled"));
    h.fake.set_check_steps(c1, &["Checkout", "Long job"]);
    h.fake.set_check_duration(c1, 360 * 60 + 2);
    let r1 = h.fake.run_of(c1).expect("r1");
    h.fake
        .set_run_workflow_path(r1, ".github/workflows/verify.yml");
    h.fake.set_run_state(r1, "completed", Some("failure"), 1);
    emit_suite_completed(&h, sha1, "main").await;

    assert!(h.flow_core.created().is_empty());
    let open1 = h.env.store().decisions().open(WS).unwrap();
    assert_eq!(
        open1.len(),
        1,
        "all-cancelled 360m run under transient YAML 500 must open a rerun proposal"
    );
    assert!(matches!(
        &open1[0].question_template,
        Some(DecisionPrompt::CiFailureProposal {
            category: CiFailureCategory::Infrastructure,
            suggested_action: CiSuggestedAction::RerunFailedJobs,
            ..
        })
    ));

    // 2) All-cancelled run at 12m under transient HTTP 500 remains suppressed as manual cancel.
    let sha2 = "5252525252525252525252525252525252525252";
    h.fake.with(|w| {
        if let Some(r) = w.repos.get_mut(REPO) {
            r.branches.insert("main".into(), sha2.into());
        }
    });
    h.fake
        .set_repo_file(REPO, sha2, ".github/workflows/verify.yml", verify_yaml);
    h.fake.fail_next_on(
        "/contents/.github/workflows/verify.yml",
        Fault::Status {
            status: 500,
            message: "internal server error".into(),
        },
    );
    let c2 = h.fake.set_check(REPO, sha2, "fast-job", Some("cancelled"));
    h.fake.set_check_steps(c2, &["Checkout", "Fast job"]);
    h.fake.set_check_duration(c2, 12 * 60);
    let r2 = h.fake.run_of(c2).expect("r2");
    h.fake
        .set_run_workflow_path(r2, ".github/workflows/verify.yml");
    h.fake.set_run_state(r2, "completed", Some("cancelled"), 1);
    emit_suite_completed(&h, sha2, "main").await;

    assert_eq!(h.env.store().decisions().open(WS).unwrap().len(), 1);
    assert!(h.flow_core.created().is_empty());

    // 3) All-cancelled 360m run with non-transient YAML 404 (no workflow file at SHA) stays
    //    suppressed; fallback is strictly gated on transient fetch failures.
    let sha3 = "5353535353535353535353535353535353535353";
    h.fake.with(|w| {
        if let Some(r) = w.repos.get_mut(REPO) {
            r.branches.insert("main".into(), sha3.into());
        }
    });
    let c3 = h.fake.set_check(REPO, sha3, "slow-job", Some("cancelled"));
    h.fake.set_check_steps(c3, &["Checkout", "Long job"]);
    h.fake.set_check_duration(c3, 360 * 60 + 2);
    let r3 = h.fake.run_of(c3).expect("r3");
    h.fake
        .set_run_workflow_path(r3, ".github/workflows/missing.yml");
    h.fake.set_run_state(r3, "completed", Some("failure"), 1);
    emit_suite_completed(&h, sha3, "main").await;

    assert_eq!(h.env.store().decisions().open(WS).unwrap().len(), 1);
    assert!(h.flow_core.created().is_empty());

    // 4) Required gate failing + YAML 404 stays fail-closed: NEVER guesses `needs`, NEVER
    //    suppresses, and opens an `Unknown` + `FixCode` item proposal.
    h.fake
        .set_branch_required_checks(REPO, "main", &["All checks passed"]);
    let sha4 = "5454545454545454545454545454545454545454";
    h.fake.with(|w| {
        if let Some(r) = w.repos.get_mut(REPO) {
            r.branches.insert("main".into(), sha4.into());
        }
    });
    let c4 = h
        .fake
        .set_check(REPO, sha4, "compile-app", Some("cancelled"));
    h.fake.set_check_steps(c4, &["Checkout", "Build"]);
    h.fake.set_check_duration(c4, 12 * 60);
    let g4 = h
        .fake
        .set_check(REPO, sha4, "All checks passed", Some("failure"));
    h.fake.set_check_steps(g4, &["Verify"]);
    let r4 = h.fake.run_of(g4).expect("r4");
    h.fake
        .set_run_workflow_path(r4, ".github/workflows/missing.yml");
    h.fake.set_run_state(r4, "completed", Some("failure"), 1);
    emit_suite_completed(&h, sha4, "main").await;

    assert!(h.flow_core.created().is_empty());
    let created4 = h.flow_core.candidates();
    assert_eq!(
        created4.len(),
        1,
        "failing gate with YAML 404 must stay fail-closed and not suppress"
    );
    match &created4[0].ci_failure {
        Some(steve_types::CiFailureProposalData {
            category,
            suggested_action,
            failed,
            ..
        }) => {
            assert_eq!(*category, CiFailureCategory::Unknown);
            assert_eq!(*suggested_action, CiSuggestedAction::FixCode);
            assert_eq!(
                failed.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(),
                vec!["All checks passed"]
            );
        }
        other => panic!("expected Unknown/FixCode proposal on YAML 404: {other:?}"),
    }

    // 5) Required gate failing + YAML HTTP 500 likewise stays fail-closed (`Unknown` + `FixCode`),
    //    even though `verify.yml` declares `All checks passed` `needs: [compile-app]`.
    let sha5 = "5555555555555555555555555555555555555555";
    h.fake.with(|w| {
        if let Some(r) = w.repos.get_mut(REPO) {
            r.branches.insert("main".into(), sha5.into());
        }
    });
    h.fake
        .set_repo_file(REPO, sha5, ".github/workflows/verify.yml", verify_yaml);
    h.fake.fail_next_on(
        "/contents/.github/workflows/verify.yml",
        Fault::Status {
            status: 500,
            message: "internal server error".into(),
        },
    );
    let c5 = h
        .fake
        .set_check(REPO, sha5, "compile-app", Some("cancelled"));
    h.fake.set_check_steps(c5, &["Checkout", "Build"]);
    h.fake.set_check_duration(c5, 12 * 60);
    let g5 = h
        .fake
        .set_check(REPO, sha5, "All checks passed", Some("failure"));
    h.fake.set_check_steps(g5, &["Verify"]);
    let r5 = h.fake.run_of(g5).expect("r5");
    h.fake
        .set_run_workflow_path(r5, ".github/workflows/verify.yml");
    h.fake.set_run_state(r5, "completed", Some("failure"), 1);
    emit_suite_completed(&h, sha5, "main").await;

    assert!(h.flow_core.created().is_empty());
    let created5 = h.flow_core.candidates();
    assert_eq!(
        created5.len(),
        2,
        "failing gate with YAML 500 must stay fail-closed and not suppress"
    );
    match &created5[1].ci_failure {
        Some(steve_types::CiFailureProposalData {
            category,
            suggested_action,
            failed,
            ..
        }) => {
            assert_eq!(*category, CiFailureCategory::Unknown);
            assert_eq!(*suggested_action, CiSuggestedAction::FixCode);
            assert_eq!(
                failed.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(),
                vec!["All checks passed"]
            );
        }
        other => panic!("expected Unknown/FixCode proposal on YAML 500: {other:?}"),
    }
    let open5 = h.env.store().decisions().open(WS).unwrap();
    let open5_reruns: Vec<_> = open5
        .iter()
        .filter(|d| d.subject_type == steve_types::GH_CI_RERUN)
        .collect();
    let open5_items: Vec<_> = open5
        .iter()
        .filter(|d| {
            d.subject_type == steve_types::ITEM_PROPOSAL_SUBJECT_TYPE && d.kind == "propose"
        })
        .collect();
    assert_eq!(open5_reruns.len(), 1);
    assert_eq!(
        open5_items.len(),
        2,
        "failing gate items on YAML 404 and YAML 500 must open propose item decisions"
    );
    assert_eq!(open5.len(), 3);
}

#[tokio::test(flavor = "multi_thread")]
async fn stale_closed_pr_webhook_does_not_expire_live_ci_rerun_card() {
    let h = setup().await;
    connect_pat_for_owner(&h).await;

    let branch = "feat/stale-close-guard";
    let sha = "4000000000000000000000000000000000000001";
    let pr_no = h
        .fake
        .open_pr(
            REPO,
            branch,
            sha,
            "fix: stale close guard",
            "",
            "someone-else",
        )
        .expect("open PR");
    sync_fake_pr_webhook(
        &h.fake,
        &h.gh,
        &h.flow,
        pr_no,
        "opened",
        PrWebhookPatch {
            assignees: Some(&[]),
            ..Default::default()
        },
    )
    .await;

    let (suite_id, _) = push_pr_check_run_batch(&h.fake, sha, &[("macos-build", "failure")], true);
    emit_pr_check_suite(&h.fake, pr_no, branch, sha, suite_id, "failure").await;
    settle_all(&h).await;

    let open = h.env.store().decisions().open(WS).unwrap();
    assert_eq!(open.len(), 1);
    assert_eq!(open[0].subject_type, steve_types::GH_CI_RERUN);
    let rerun_id = open[0].id.clone();

    let closed_json = h.fake.with(|w| {
        let mut stale = w
            .pulls
            .iter()
            .find(|p| p.repo == REPO && p.number == pr_no)
            .expect("pull exists in fake")
            .clone();
        // Send a stale "closed" payload whose `updated_at` predates the stored PR row (`fx.late = false`).
        stale.state = "closed".into();
        stale.updated -= 120;
        stale.closed_at = Some(stale.updated);
        w.pull_json(&stale)
    });
    let stale_res = h
        .fake
        .emit(
            "pull_request",
            &json!({
                "action": "closed",
                "pull_request": closed_json,
                "sender": { "login": defaults::USER },
                "repository": { "id": defaults::REPO_ID, "full_name": REPO },
                "installation": { "id": defaults::INSTALLATION_ID }
            }),
        )
        .await
        .expect("emit stale pull_request");
    assert_eq!(stale_res.status, 202);
    settle_all(&h).await;

    let after_stale = h
        .env
        .store()
        .decisions()
        .get(&rerun_id)
        .unwrap()
        .expect("rerun decision exists");
    assert_eq!(
        after_stale.status,
        DecisionStatus::Open,
        "stale closed PR payload must not expire a newer PR CI rerun card"
    );

    // A closed PR payload omitting `updated_at` also fails closed for known PRs.
    let mut missing_updated_json = closed_json;
    missing_updated_json
        .as_object_mut()
        .expect("pull object")
        .remove("updated_at");
    let missing_res = h
        .fake
        .emit(
            "pull_request",
            &json!({
                "action": "closed",
                "pull_request": missing_updated_json,
                "sender": { "login": defaults::USER },
                "repository": { "id": defaults::REPO_ID, "full_name": REPO },
                "installation": { "id": defaults::INSTALLATION_ID }
            }),
        )
        .await
        .expect("emit missing updated_at pull_request");
    assert_eq!(missing_res.status, 202);
    settle_all(&h).await;

    let after_missing = h
        .env
        .store()
        .decisions()
        .get(&rerun_id)
        .unwrap()
        .expect("rerun decision exists");
    assert_eq!(
        after_missing.status,
        DecisionStatus::Open,
        "closed PR payload omitting updated_at must not expire a known PR CI rerun card"
    );

    // Advance the fake PR's updated timestamp past Hub `now` (the missing-timestamp webhook wrote
    // Hub `now` into `gh_prs.updated`), then send a fresh "closed" payload (`updated_at >= prev.updated`).
    h.fake.with(|w| {
        let pull = w
            .pulls
            .iter_mut()
            .find(|p| p.repo == REPO && p.number == pr_no)
            .expect("pull exists in fake");
        pull.updated = pull.updated.max(steve_store::now() / 1_000 + 5);
    });
    sync_fake_pr_webhook(
        &h.fake,
        &h.gh,
        &h.flow,
        pr_no,
        "closed",
        PrWebhookPatch {
            closed: Some(true),
            assignees: Some(&[]),
            ..Default::default()
        },
    )
    .await;
    let after_fresh = h
        .env
        .store()
        .decisions()
        .get(&rerun_id)
        .unwrap()
        .expect("rerun decision exists");
    assert_eq!(after_fresh.status, DecisionStatus::Expired);
    assert_eq!(
        after_fresh
            .result
            .get("expire_reason")
            .and_then(Value::as_str),
        Some("ci_pr_closed")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn b46_owner_pr_infra_auto_reruns_within_budget_and_opens_one_card_past_budget() {
    let h = setup().await;
    connect_pat_for_owner(&h).await;

    // Third-party PR assigned to owner must still ask via `gh_ci_rerun` card rather than auto-rerun.
    let other_sha = "6000000000000000000000000000000000000000";
    let other_pr = h
        .fake
        .open_pr(
            REPO,
            "feat/third-party-assigned",
            other_sha,
            "fix: third-party PR",
            "",
            "someone-else",
        )
        .expect("open third-party PR");
    sync_fake_pr_webhook(
        &h.fake,
        &h.gh,
        &h.flow,
        other_pr,
        "opened",
        PrWebhookPatch {
            assignees: Some(&[defaults::USER]),
            ..Default::default()
        },
    )
    .await;
    let (other_suite, other_run) =
        push_pr_check_run_batch(&h.fake, other_sha, &[("macos-build", "failure")], true);
    emit_pr_check_suite(
        &h.fake,
        other_pr,
        "feat/third-party-assigned",
        other_sha,
        other_suite,
        "failure",
    )
    .await;
    settle_all(&h).await;
    assert_eq!(
        h.fake.reruns(other_run),
        0,
        "third-party PR assigned to owner must not auto-rerun"
    );
    let initial_open = h.env.store().decisions().open(WS).unwrap();
    assert_eq!(initial_open.len(), 1);
    assert_eq!(initial_open[0].subject_type, steve_types::GH_CI_RERUN);
    let m = h.env.modules.clone();
    let who = caller(WS, ME);
    let dec_to_close = initial_open[0].id.clone();
    let dismissed = tokio::task::spawn_blocking(move || {
        decisions::dispatch(&m, &who, &dec_to_close, "no", "").expect("gh_ci_rerun module decision")
    })
    .await
    .expect("join")
    .expect("dismiss third-party card");
    assert_eq!(dismissed.status, DecisionStatus::Resolved);
    settle_all(&h).await;

    // Owner-opened PR auto-reruns infra failures up to budget (3 per commit), records timeline/audit,
    // and only opens 1 `gh_ci_rerun` card once budget is exhausted.
    let branch = "feat/owner-auto-rerun";
    let sha1 = "6111111111111111111111111111111111111111";
    let pr_no = h
        .fake
        .open_pr(
            REPO,
            branch,
            sha1,
            "fix: flaky macos runner",
            "",
            defaults::USER,
        )
        .expect("open owner PR");
    sync_fake_pr_webhook(
        &h.fake,
        &h.gh,
        &h.flow,
        pr_no,
        "opened",
        PrWebhookPatch {
            assignees: Some(&[]),
            ..Default::default()
        },
    )
    .await;
    let pr_id = h
        .env
        .store()
        .read(|r| steve_store::github::pr_by_number(r, &h.repo, pr_no as i64))
        .expect("read pr")
        .expect("pr exists")
        .id;

    let mut run_ids = Vec::new();
    for attempt in 1..=3u64 {
        let (suite_id, run_id) =
            push_pr_check_run_batch(&h.fake, sha1, &[("macos-build", "failure")], true);
        h.fake
            .set_run_state(run_id, "completed", Some("failure"), attempt);
        emit_pr_check_suite(&h.fake, pr_no, branch, sha1, suite_id, "failure").await;
        settle_all(&h).await;
        assert_eq!(
            h.fake.reruns(run_id),
            1,
            "attempt {attempt} within budget must auto-rerun"
        );
        assert!(
            h.env.store().decisions().open(WS).unwrap().is_empty(),
            "attempt {attempt} within budget must not open a decision card"
        );
        run_ids.push(run_id);
    }

    assert!(
        steve_main_messages(h.env.store()).is_empty(),
        "auto-reruns must not spam main chat: {:?}",
        steve_main_messages(h.env.store())
    );
    assert!(
        all_notices(h.env.store()).is_empty(),
        "auto-reruns must not create stray notices: {:?}",
        all_notices(h.env.store())
    );
    assert!(
        h.flow_core.created().is_empty(),
        "auto-reruns must not create new items: {:?}",
        h.flow_core.created()
    );

    let audits = h
        .env
        .store()
        .audit_page(WS, ME, None, 100)
        .expect("audit page");
    let rerun_audits: Vec<_> = audits
        .entries
        .iter()
        .filter(|e| {
            e.action == "github.ci_auto_rerun"
                && e.detail["pr_number"] == json!(pr_no)
                && e.detail["head_sha"] == json!(sha1)
        })
        .collect();
    assert_eq!(rerun_audits.len(), 3, "expected 3 auto-rerun audit entries");
    for (idx, used) in (1..=3u64).enumerate() {
        let expected_run = run_ids[idx];
        assert!(
            rerun_audits.iter().any(|e| {
                e.detail["budget_used"] == json!(used)
                    && e.detail["outcome"] == json!("done")
                    && e.detail["rerun_done"] == json!([expected_run])
            }),
            "missing audit for budget_used={used} run={expected_run}: {:?}",
            rerun_audits
        );
    }

    let thread_events = h
        .env
        .store()
        .read(|c| {
            let mut sr = steve_store::SignalRows(c);
            let ids = sr.thread_events(WS, &format!("pr:{pr_id}"), "")?;
            let mut auto_events = Vec::new();
            for (id, _) in ids {
                if let Some(ev) = sr.event(&id)?
                    && ev.kind == "github.ci_auto_rerun"
                {
                    let triage = sr.triage(WS, &id)?;
                    auto_events.push((ev, triage));
                }
            }
            Ok::<_, steve_store::StoreError>(auto_events)
        })
        .expect("read thread events");
    assert_eq!(
        thread_events.len(),
        3,
        "PR thread must record 3 github.ci_auto_rerun timeline events"
    );
    for (ev, triage) in &thread_events {
        assert_eq!(
            triage.as_ref().map(|t| t.outcome.as_str()),
            Some("recorded"),
            "auto-rerun timeline signal must be recorded without launching flows"
        );
        assert!(
            !ev.summary.is_empty(),
            "auto-rerun timeline event must carry human-readable summary"
        );
    }

    // 4th infra failure on sha1 exceeds budget -> opens ONE `gh_ci_rerun` decision card.
    let (suite4, run4) =
        push_pr_check_run_batch(&h.fake, sha1, &[("macos-build", "failure")], true);
    h.fake.set_run_state(run4, "completed", Some("failure"), 4);
    emit_pr_check_suite(&h.fake, pr_no, branch, sha1, suite4, "failure").await;
    settle_all(&h).await;
    assert_eq!(
        h.fake.reruns(run4),
        0,
        "4th failure past budget must not auto-rerun"
    );
    let open4 = h.env.store().decisions().open(WS).unwrap();
    assert_eq!(open4.len(), 1, "expected 1 decision card past budget");
    assert_eq!(open4[0].subject_type, steve_types::GH_CI_RERUN);
    let card_id = open4[0].id.clone();

    // 5th infra failure on sha1 merges into that same 1 card without auto-rerunning.
    let (suite5, run5) =
        push_pr_check_run_batch(&h.fake, sha1, &[("macos-build", "failure")], true);
    h.fake.set_run_state(run5, "completed", Some("failure"), 5);
    emit_pr_check_suite(&h.fake, pr_no, branch, sha1, suite5, "failure").await;
    settle_all(&h).await;
    assert_eq!(h.fake.reruns(run5), 0);
    let open5 = h.env.store().decisions().open(WS).unwrap();
    assert_eq!(
        open5.len(),
        1,
        "subsequent failure past budget must merge into the existing card"
    );
    assert_eq!(open5[0].id, card_id);

    // Dismiss sha1's card before advancing to sha2 (`sync_pr` does not expire `PrShaSuperseded` on
    // bare `synchronize`; `PrShaSuperseded` fires when a stale-SHA check settles).
    let (m_s1, who_s1, dec_s1) = (h.env.modules.clone(), caller(WS, ME), card_id.clone());
    let dismissed_s1 = tokio::task::spawn_blocking(move || {
        decisions::dispatch(&m_s1, &who_s1, &dec_s1, "no", "").expect("gh_ci_rerun module decision")
    })
    .await
    .expect("join")
    .expect("dismiss sha1 card");
    assert_eq!(dismissed_s1.status, DecisionStatus::Resolved);
    settle_all(&h).await;

    // Advancing PR to sha2 resets budget; HTTP 403 permanent refusal must finalize as "failed"
    // without wedging the outbox, so a subsequent failure on sha2 still executes cleanly.
    let sha2 = "6222222222222222222222222222222222222222";
    sync_fake_pr_webhook(
        &h.fake,
        &h.gh,
        &h.flow,
        pr_no,
        "synchronize",
        PrWebhookPatch {
            head_sha: Some(sha2),
            assignees: Some(&[]),
            ..Default::default()
        },
    )
    .await;
    settle_all(&h).await;
    assert!(
        h.env.store().decisions().open(WS).unwrap().is_empty(),
        "expected no open rerun card before testing sha2"
    );

    let (suite_s2_a, run_s2_a) =
        push_pr_check_run_batch(&h.fake, sha2, &[("macos-build", "failure")], true);
    h.fake.fail_next_on(
        &format!("/actions/runs/{run_s2_a}/rerun-failed-jobs"),
        Fault::Status {
            status: 403,
            message: "forbidden".into(),
        },
    );
    emit_pr_check_suite(&h.fake, pr_no, branch, sha2, suite_s2_a, "failure").await;
    settle_all(&h).await;
    assert_eq!(
        h.fake.reruns(run_s2_a),
        0,
        "HTTP 403 refusal should not count as executed rerun"
    );
    let open_s2 = h.env.store().decisions().open(WS).unwrap();
    assert_eq!(
        open_s2.len(),
        1,
        "HTTP 403 auto-rerun failure must open one gh_ci_rerun recovery decision card: {open_s2:?}"
    );
    assert_eq!(open_s2[0].subject_type, steve_types::GH_CI_RERUN);
    let draft_s2 = &open_s2[0].draft;
    assert!(
        draft_s2.contains("auto_rerun_error") && draft_s2.contains("forbidden"),
        "recovery decision card draft must include auto_rerun_error details: {draft_s2}"
    );
    let audits_s2 = h
        .env
        .store()
        .audit_page(WS, ME, None, 100)
        .expect("audit page sha2");
    assert!(
        audits_s2.entries.iter().any(|e| {
            e.action == "github.ci_auto_rerun"
                && e.detail["pr_number"] == json!(pr_no)
                && e.detail["head_sha"] == json!(sha2)
                && e.detail["outcome"] == json!("failed")
        }),
        "expected failed auto-rerun audit on HTTP 403"
    );
    let m_s2 = h.env.modules.clone();
    let who_s2 = caller(WS, ME);
    let dec_s2 = open_s2[0].id.clone();
    let dismissed_s2 = tokio::task::spawn_blocking(move || {
        decisions::dispatch(&m_s2, &who_s2, &dec_s2, "no", "").expect("gh_ci_rerun module decision")
    })
    .await
    .expect("join")
    .expect("dismiss recovery card");
    assert_eq!(dismissed_s2.status, DecisionStatus::Resolved);
    settle_all(&h).await;

    // Outbox must NOT be wedged: next infra failure on sha2 still runs auto-rerun.
    let (suite_s2_b, run_s2_b) =
        push_pr_check_run_batch(&h.fake, sha2, &[("macos-build", "failure")], true);
    h.fake
        .set_run_state(run_s2_b, "completed", Some("failure"), 2);
    emit_pr_check_suite(&h.fake, pr_no, branch, sha2, suite_s2_b, "failure").await;
    settle_all(&h).await;
    assert_eq!(
        h.fake.reruns(run_s2_b),
        1,
        "outbox must keep processing after permanent HTTP 403 refusal"
    );
    assert!(
        h.env.store().decisions().open(WS).unwrap().is_empty(),
        "successful follow-up auto-rerun should leave no open rerun cards"
    );

    // Advancing PR to sha3 with live GitHub run_attempt=4 (3 prior reruns already consumed outside
    // Steve) must respect external attempts and open a `gh_ci_rerun` card instead of auto-rerunning.
    let sha3 = "6333333333333333333333333333333333333333";
    sync_fake_pr_webhook(
        &h.fake,
        &h.gh,
        &h.flow,
        pr_no,
        "synchronize",
        PrWebhookPatch {
            head_sha: Some(sha3),
            assignees: Some(&[]),
            ..Default::default()
        },
    )
    .await;
    let (suite3, run3) =
        push_pr_check_run_batch(&h.fake, sha3, &[("macos-build", "failure")], true);
    h.fake.set_run_state(run3, "completed", Some("failure"), 4);
    emit_pr_check_suite(&h.fake, pr_no, branch, sha3, suite3, "failure").await;
    settle_all(&h).await;
    assert_eq!(
        h.fake.reruns(run3),
        0,
        "external run_attempt=4 must count toward per-commit rerun budget"
    );
    let open3 = h.env.store().decisions().open(WS).unwrap();
    assert_eq!(open3.len(), 1);
    assert_eq!(open3[0].subject_type, steve_types::GH_CI_RERUN);

    // A stale "closed" webhook must not clear persisted `owner_pr_auto_reruns` state or expire the open card.
    let stale_closed_json = h.fake.with(|w| {
        let mut stale = w
            .pulls
            .iter()
            .find(|p| p.repo == REPO && p.number == pr_no)
            .expect("pull exists in fake")
            .clone();
        stale.state = "closed".into();
        stale.updated -= 120;
        stale.closed_at = Some(stale.updated);
        w.pull_json(&stale)
    });
    let stale_close_res = h
        .fake
        .emit(
            "pull_request",
            &json!({
                "action": "closed",
                "pull_request": stale_closed_json,
                "sender": { "login": defaults::USER },
                "repository": { "id": defaults::REPO_ID, "full_name": REPO },
                "installation": { "id": defaults::INSTALLATION_ID }
            }),
        )
        .await
        .expect("emit stale pull_request close");
    assert_eq!(stale_close_res.status, 202);
    settle_all(&h).await;
    let poll_after_stale_close = h
        .env
        .store()
        .read(|r| {
            steve_store::github::Repositories::new(r)
                .poll_state(&h.repo)
                .map(|opt| opt.unwrap_or(Value::Null))
        })
        .expect("read poll_state after stale close");
    assert!(
        poll_after_stale_close["owner_pr_auto_reruns"]
            .get(&pr_id)
            .is_some(),
        "stale closed PR webhook must preserve owner_pr_auto_reruns: {poll_after_stale_close}"
    );
    assert_eq!(
        h.env.store().decisions().open(WS).unwrap().len(),
        1,
        "stale closed PR webhook must leave open gh_ci_rerun card open"
    );

    // Closing the PR freshly must clear persisted `poll_state["owner_pr_auto_reruns"]` for that PR.
    h.fake.with(|w| {
        let pull = w
            .pulls
            .iter_mut()
            .find(|p| p.repo == REPO && p.number == pr_no)
            .expect("pull exists in fake");
        pull.updated = pull.updated.max(steve_store::now() / 1_000 + 5);
    });
    sync_fake_pr_webhook(
        &h.fake,
        &h.gh,
        &h.flow,
        pr_no,
        "closed",
        PrWebhookPatch {
            closed: Some(true),
            assignees: Some(&[]),
            ..Default::default()
        },
    )
    .await;
    let poll_after_close = h
        .env
        .store()
        .read(|r| {
            steve_store::github::Repositories::new(r)
                .poll_state(&h.repo)
                .map(|opt| opt.unwrap_or(Value::Null))
        })
        .expect("read poll_state");
    assert!(
        poll_after_close.get("owner_pr_auto_reruns").is_none()
            || poll_after_close["owner_pr_auto_reruns"]
                .get(&pr_id)
                .is_none(),
        "closing PR must clear poll_state owner_pr_auto_reruns: {poll_after_close}"
    );
    assert!(
        h.env.store().decisions().open(WS).unwrap().is_empty(),
        "fresh closed PR webhook must expire remaining gh_ci_rerun card"
    );
}

async fn emit_two_infra_failures(h: &H, branch: &str, sha_a: &str, sha_b: &str) {
    for sha in [sha_a, sha_b] {
        h.fake.with(|w| {
            if let Some(r) = w.repos.get_mut(REPO) {
                r.branches.insert(branch.into(), sha.into());
            }
        });
        let job = h.fake.set_check(REPO, sha, "build", Some("failure"));
        h.fake.set_check_annotations(
            job,
            vec![json!({
                "path": ".github",
                "annotation_level": "failure",
                "title": "",
                "message": "Failed to download action: HTTP status 503"
            })],
        );
        emit_suite_completed(h, sha, branch).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn b46_infra_streak_closes_on_repo_disable_and_unlink() {
    let h = setup().await;
    let me = caller(WS, ME);
    let key = ci_triage::default_branch_infra_streak_causal_key(&h.repo);

    emit_two_infra_failures(
        &h,
        "main",
        "bbbb111111111111111111111111111111111111",
        "bbbb222222222222222222222222222222222222",
    )
    .await;
    let first = all_notices(h.env.store())
        .into_iter()
        .find(|n| n.causal_key.as_deref() == Some(key.as_str()) && n.closed_at.is_none())
        .expect("open notice before disable");

    let (s, v) = call(
        &h.api,
        Some(&me),
        "PATCH",
        &format!("/github/repos/{}", h.repo),
        Some(&json!({"enabled": false})),
    )
    .await;
    assert_eq!(s, 200, "{v}");
    let after_disable = all_notices(h.env.store())
        .into_iter()
        .find(|n| n.id == first.id)
        .expect("disabled notice row");
    assert!(after_disable.closed_at.is_some());
    assert_eq!(after_disable.closed_by.as_deref(), Some("repo_disabled"));

    let (s, v) = call(
        &h.api,
        Some(&me),
        "PATCH",
        &format!("/github/repos/{}", h.repo),
        Some(&json!({"enabled": true})),
    )
    .await;
    assert_eq!(s, 200, "{v}");

    // Disabling must clear the consecutive-failure streak counter so a single post-enable infra
    // failure does not alert immediately; a second consecutive failure re-opens the alert.
    let sha_single = "bbbb333333333333333333333333333333333333";
    h.fake.with(|w| {
        if let Some(r) = w.repos.get_mut(REPO) {
            r.branches.insert("main".into(), sha_single.into());
        }
    });
    let job_single = h.fake.set_check(REPO, sha_single, "build", Some("failure"));
    h.fake.set_check_annotations(
        job_single,
        vec![json!({
            "path": ".github",
            "annotation_level": "failure",
            "title": "",
            "message": "Failed to download action: HTTP status 503"
        })],
    );
    emit_suite_completed(&h, sha_single, "main").await;
    assert!(
        all_notices(h.env.store())
            .into_iter()
            .all(|n| n.causal_key.as_deref() != Some(key.as_str()) || n.closed_at.is_some()),
        "single infra failure after re-enabling must not trigger consecutive infra alert"
    );

    let sha_second = "bbbb444444444444444444444444444444444444";
    h.fake.with(|w| {
        if let Some(r) = w.repos.get_mut(REPO) {
            r.branches.insert("main".into(), sha_second.into());
        }
    });
    let job_second = h.fake.set_check(REPO, sha_second, "build", Some("failure"));
    h.fake.set_check_annotations(
        job_second,
        vec![json!({
            "path": ".github",
            "annotation_level": "failure",
            "title": "",
            "message": "Failed to download action: HTTP status 503"
        })],
    );
    emit_suite_completed(&h, sha_second, "main").await;
    let second = all_notices(h.env.store())
        .into_iter()
        .find(|n| n.causal_key.as_deref() == Some(key.as_str()) && n.closed_at.is_none())
        .expect("reopened notice before unlink");
    assert_ne!(second.id, first.id);

    let (s, v) = call(
        &h.api,
        Some(&me),
        "DELETE",
        &format!("/github/repos/{}", h.repo),
        None,
    )
    .await;
    assert_eq!(s, 200, "{v}");
    let after_unlink = all_notices(h.env.store())
        .into_iter()
        .find(|n| n.id == second.id)
        .expect("unlinked notice row");
    assert!(after_unlink.closed_at.is_some());
    assert_eq!(after_unlink.closed_by.as_deref(), Some("repo_unlinked"));
    assert!(
        h.env
            .store()
            .read(|r| steve_store::github::repo_get(r, &h.repo))
            .expect("read repo")
            .is_none()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn b46_owner_pr_auto_rerun_write_cap_disabled_opens_card_without_consuming_budget() {
    let h = setup().await;
    connect_pat_for_owner(&h).await;

    let conn_id = h
        .env
        .store()
        .read(|r| steve_store::github::repo_get(r, &h.repo))
        .expect("read repo")
        .expect("repo exists")
        .connection_id;
    h.env
        .store()
        .write(|tx| {
            Seed::UpdateConnectionsStatus2
                .apply(tx, &[&"ok", &r#"["repo.read","events"]"#, &conn_id])?;
            Ok::<_, steve_store::StoreError>(())
        })
        .expect("disable repo.write capability");

    let branch = "feat/write-cap-disabled";
    let sha1 = "7100000000000000000000000000000000000001";
    let pr_no = h
        .fake
        .open_pr(REPO, branch, sha1, "fix: owner PR", "", defaults::USER)
        .expect("open owner PR");
    sync_fake_pr_webhook(
        &h.fake,
        &h.gh,
        &h.flow,
        pr_no,
        "opened",
        PrWebhookPatch::default(),
    )
    .await;

    let (suite1, run1) =
        push_pr_check_run_batch(&h.fake, sha1, &[("macos-build", "failure")], true);
    emit_pr_check_suite(&h.fake, pr_no, branch, sha1, suite1, "failure").await;
    settle_all(&h).await;

    assert_eq!(
        h.fake.reruns(run1),
        0,
        "disabled repo.write capability must not attempt auto-rerun"
    );
    let open1 = h.env.store().decisions().open(WS).unwrap();
    assert_eq!(
        open1.len(),
        1,
        "expected 1 gh_ci_rerun decision card: {open1:?}"
    );
    assert_eq!(open1[0].subject_type, steve_types::GH_CI_RERUN);
    let audits1 = h
        .env
        .store()
        .audit_page(WS, ME, None, 100)
        .expect("audit page");
    assert!(
        !audits1
            .entries
            .iter()
            .any(|e| e.action == "github.ci_auto_rerun" && e.detail["pr_number"] == json!(pr_no)),
        "write-disabled refusal at decision time must not record auto-rerun audit"
    );
    let (pr_id, poll_state_1) = h
        .env
        .store()
        .read(|r| {
            let pr =
                steve_store::github::pr_by_number(r, &h.repo, pr_no as i64)?.expect("pr exists");
            let repo = steve_store::github::repo_get(r, &h.repo)?.expect("repo exists");
            Ok::<_, steve_store::StoreError>((pr.id, repo.poll_state))
        })
        .expect("read pr and poll_state");
    assert_eq!(
        steve_github::ci_triage::owner_pr_auto_reruns_used(&poll_state_1, &pr_id, sha1),
        0,
        "AskOwnerRerun when write capability is disabled must not consume auto-rerun budget"
    );

    // Dismiss the card and restore repo.write; a subsequent platform failure on the same SHA
    // starts at budget_used == 1.
    let m = h.env.modules.clone();
    let who = caller(WS, ME);
    let dec_id = open1[0].id.clone();
    let dismissed = tokio::task::spawn_blocking(move || {
        decisions::dispatch(&m, &who, &dec_id, "no", "").expect("dismiss card")
    })
    .await
    .expect("join")
    .expect("dismissed");
    assert_eq!(dismissed.status, DecisionStatus::Resolved);
    settle_all(&h).await;

    h.env
        .store()
        .write(|tx| {
            Seed::UpdateConnectionsStatus2.apply(
                tx,
                &[&"ok", &r#"["repo.read","repo.write","events"]"#, &conn_id],
            )?;
            Ok::<_, steve_store::StoreError>(())
        })
        .expect("restore repo.write capability");

    let (suite2, run2) =
        push_pr_check_run_batch(&h.fake, sha1, &[("macos-build-2", "failure")], true);
    emit_pr_check_suite(&h.fake, pr_no, branch, sha1, suite2, "failure").await;
    settle_all(&h).await;

    assert_eq!(h.fake.reruns(run2), 1);
    assert!(
        h.env.store().decisions().open(WS).unwrap().is_empty(),
        "restored write capability should auto-rerun cleanly without opening a card"
    );
    let audits2 = h
        .env
        .store()
        .audit_page(WS, ME, None, 100)
        .expect("audit page 2");
    assert!(
        audits2.entries.iter().any(|e| {
            e.action == "github.ci_auto_rerun"
                && e.detail["pr_number"] == json!(pr_no)
                && e.detail["head_sha"] == json!(sha1)
                && e.detail["outcome"] == json!("done")
                && e.detail["budget_used"] == json!(1)
        }),
        "first auto-rerun after restoring write capability should report budget_used = 1: {:?}",
        audits2.entries
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn b46_owner_pr_auto_rerun_local_count_caps_budget_at_attempt_one() {
    let h = setup().await;
    connect_pat_for_owner(&h).await;

    let branch = "feat/local-count-cap";
    let sha1 = "7200000000000000000000000000000000000001";
    let pr_no = h
        .fake
        .open_pr(
            REPO,
            branch,
            sha1,
            "fix: local budget cap",
            "",
            defaults::USER,
        )
        .expect("open owner PR");
    sync_fake_pr_webhook(
        &h.fake,
        &h.gh,
        &h.flow,
        pr_no,
        "opened",
        PrWebhookPatch::default(),
    )
    .await;

    for i in 0..steve_github::ci_triage::OWNER_PR_AUTO_RERUN_BUDGET {
        let check_name = format!("macos-build-{i}");
        let (suite_i, run_i) =
            push_pr_check_run_batch(&h.fake, sha1, &[(&check_name, "failure")], true);
        emit_pr_check_suite(&h.fake, pr_no, branch, sha1, suite_i, "failure").await;
        settle_all(&h).await;
        assert_eq!(
            h.fake.reruns(run_i),
            1,
            "fresh run #{i} at attempt=1 should auto-rerun within budget"
        );
        assert!(
            h.env.store().decisions().open(WS).unwrap().is_empty(),
            "run #{i} within local budget must not open a rerun decision card"
        );
        // Settle the previously rerun batch at run_attempt = 1 so every run on sha1 stays at
        // attempt=1 while the local reservation count advances toward the budget limit.
        h.fake.set_check(REPO, sha1, &check_name, Some("success"));
        h.fake.set_run_state(run_i, "completed", Some("success"), 1);
    }

    let (suite_over, run_over) =
        push_pr_check_run_batch(&h.fake, sha1, &[("macos-build-over", "failure")], true);
    emit_pr_check_suite(&h.fake, pr_no, branch, sha1, suite_over, "failure").await;
    settle_all(&h).await;

    assert_eq!(
        h.fake.reruns(run_over),
        0,
        "local reservation count must enforce OWNER_PR_AUTO_RERUN_BUDGET even when every run has run_attempt=1"
    );
    let open = h.env.store().decisions().open(WS).unwrap();
    assert_eq!(
        open.len(),
        1,
        "expected 1 gh_ci_rerun card once local budget is exhausted"
    );
    assert_eq!(open[0].subject_type, steve_types::GH_CI_RERUN);
}

#[tokio::test(flavor = "multi_thread")]
async fn b46_owner_pr_auto_rerun_unknown_notifies_reconciles_and_gives_up() {
    let h = setup().await;
    connect_pat_for_owner(&h).await;

    let branch = "feat/unknown-reconcile-giveup";
    let sha1 = "7300000000000000000000000000000000000001";
    let pr_no = h
        .fake
        .open_pr(
            REPO,
            branch,
            sha1,
            "fix: unknown handling",
            "",
            defaults::USER,
        )
        .expect("open owner PR");
    sync_fake_pr_webhook(
        &h.fake,
        &h.gh,
        &h.flow,
        pr_no,
        "opened",
        PrWebhookPatch::default(),
    )
    .await;

    // Subcase A: transient 500 -> first-attempt warn notice -> reconcile queued run without a second POST.
    let (suite1, run1) =
        push_pr_check_run_batch(&h.fake, sha1, &[("macos-build", "failure")], true);
    h.fake.fail_next_on(
        &format!("/actions/runs/{run1}/rerun-failed-jobs"),
        Fault::Status {
            status: 500,
            message: "upstream unavailable".into(),
        },
    );
    emit_pr_check_suite(&h.fake, pr_no, branch, sha1, suite1, "failure").await;
    settle_all(&h).await;

    let notices_1 = all_notices(h.env.store());
    let unknown_1: Vec<_> = notices_1
        .iter()
        .filter(|n| {
            n.code.as_deref() == Some(steve_github::ci_triage::CI_AUTO_RERUN_UNKNOWN_NOTICE_CODE)
        })
        .collect();
    assert_eq!(
        unknown_1.len(),
        1,
        "first unknown must emit 1 warn notice: {notices_1:?}"
    );
    assert_eq!(unknown_1[0].level, "warn");
    assert!(unknown_1[0].closed_at.is_none());
    assert!(
        !notices_1.iter().any(|n| {
            n.code.as_deref() == Some(steve_github::ci_triage::CI_AUTO_RERUN_GAVE_UP_NOTICE_CODE)
        }),
        "must not emit gave_up notice after first attempt"
    );
    let audits_1 = h
        .env
        .store()
        .audit_page(WS, ME, None, 100)
        .expect("audit page 1");
    assert!(
        !audits_1
            .entries
            .iter()
            .any(|e| e.action == "github.ci_auto_rerun" && e.detail["head_sha"] == json!(sha1)),
        "retryable unknown must not settle audit before reconcile/give-up"
    );

    let pump_at = |ts: i64| {
        let gh = h.gh.clone();
        let store = h.env.store().clone();
        async move {
            tokio::task::spawn_blocking(move || {
                let d = steve_store::outbox::Dispatcher::new(vec![gh.outbox_consumer()]);
                d.register(&store).expect("register outbox consumer");
                d.pump(&store, ts).expect("pump outbox at test ts")
            })
            .await
            .expect("join outbox pump")
        }
    };

    // GitHub actually queued the rerun before returning 500; reconcile on retry marks it reconciled
    // without issuing another POST.
    h.fake.set_run_state(run1, "queued", None, 1);
    let ts_a = steve_store::now() + steve_store::outbox::backoff(1) + 1;
    let pumped_a = pump_at(ts_a).await;
    assert_eq!(
        pumped_a.done, 1,
        "reconcile outbox retry must settle: {pumped_a:?}"
    );
    settle_all(&h).await;

    assert_eq!(
        h.fake.reruns(run1),
        0,
        "reconcile seeing queued run must not issue a duplicate POST"
    );
    let audits_rec = h
        .env
        .store()
        .audit_page(WS, ME, None, 100)
        .expect("audit page reconcile");
    assert_eq!(
        audits_rec
            .entries
            .iter()
            .filter(|e| {
                e.action == "github.ci_auto_rerun"
                    && e.detail["head_sha"] == json!(sha1)
                    && e.detail["outcome"] == json!("reconciled")
            })
            .count(),
        1,
        "reconciled retry must settle 1 audit entry: {:?}",
        audits_rec.entries
    );
    let notices_rec = all_notices(h.env.store());
    let unknown_rec: Vec<_> = notices_rec
        .iter()
        .filter(|n| {
            n.code.as_deref() == Some(steve_github::ci_triage::CI_AUTO_RERUN_UNKNOWN_NOTICE_CODE)
        })
        .collect();
    assert_eq!(unknown_rec.len(), 1);
    assert!(
        unknown_rec[0].closed_at.is_some(),
        "unknown warn notice must close as recovered on reconcile"
    );
    assert!(
        !notices_rec.iter().any(|n| {
            n.code.as_deref() == Some(steve_github::ci_triage::CI_AUTO_RERUN_GAVE_UP_NOTICE_CODE)
        }),
        "reconciled unknown must not emit gave_up notice"
    );
    assert!(h.env.store().decisions().open(WS).unwrap().is_empty());

    // Subcase B: persistent 500 across OWNER_PR_AUTO_RERUN_MAX_UNKNOWN_ATTEMPTS -> closes unknown
    // notice, emits 1 gave_up warn notice, settles unknown audit once, and leaves outbox unblocked.
    let sha2 = "7300000000000000000000000000000000000002";
    sync_fake_pr_webhook(
        &h.fake,
        &h.gh,
        &h.flow,
        pr_no,
        "synchronize",
        PrWebhookPatch {
            head_sha: Some(sha2),
            ..Default::default()
        },
    )
    .await;
    let (suite2, run2) =
        push_pr_check_run_batch(&h.fake, sha2, &[("macos-build", "failure")], true);
    h.fake.fail_next_on(
        &format!("/actions/runs/{run2}/rerun-failed-jobs"),
        Fault::Status {
            status: 500,
            message: "persistent 500".into(),
        },
    );
    emit_pr_check_suite(&h.fake, pr_no, branch, sha2, suite2, "failure").await;
    settle_all(&h).await;

    let mut ts_b = steve_store::now();
    for attempt in 1..steve_github::ci_triage::OWNER_PR_AUTO_RERUN_MAX_UNKNOWN_ATTEMPTS {
        h.fake.fail_next_on(
            &format!("/actions/runs/{run2}"),
            Fault::Status {
                status: 500,
                message: "persistent 500".into(),
            },
        );
        ts_b += steve_store::outbox::backoff(i64::from(attempt)) + 1;
        let pumped = pump_at(ts_b).await;
        if attempt + 1 < steve_github::ci_triage::OWNER_PR_AUTO_RERUN_MAX_UNKNOWN_ATTEMPTS {
            assert_eq!(
                pumped.retried, 1,
                "retry #{attempt} should remain retryable: {pumped:?}"
            );
        } else {
            assert_eq!(
                pumped.done, 1,
                "final attempt #{attempt} should settle as give-up: {pumped:?}"
            );
        }
    }
    settle_all(&h).await;

    let notices_b = all_notices(h.env.store());
    let unknown_all: Vec<_> = notices_b
        .iter()
        .filter(|n| {
            n.code.as_deref() == Some(steve_github::ci_triage::CI_AUTO_RERUN_UNKNOWN_NOTICE_CODE)
        })
        .collect();
    assert_eq!(
        unknown_all.len(),
        2,
        "each PR head should emit at most 1 unknown warn notice across all retries: {unknown_all:?}"
    );
    assert!(
        unknown_all.iter().all(|n| n.closed_at.is_some()),
        "both unknown warn notices must be closed after settle: {unknown_all:?}"
    );
    let gave_up: Vec<_> = notices_b
        .iter()
        .filter(|n| {
            n.code.as_deref() == Some(steve_github::ci_triage::CI_AUTO_RERUN_GAVE_UP_NOTICE_CODE)
        })
        .collect();
    assert_eq!(gave_up.len(), 1, "expected 1 gave_up notice: {notices_b:?}");
    assert_eq!(gave_up[0].level, "warn");
    assert!(gave_up[0].closed_at.is_none());

    let audits_b = h
        .env
        .store()
        .audit_page(WS, ME, None, 100)
        .expect("audit page give-up");
    assert_eq!(
        audits_b
            .entries
            .iter()
            .filter(|e| {
                e.action == "github.ci_auto_rerun"
                    && e.detail["head_sha"] == json!(sha2)
                    && e.detail["outcome"] == json!("unknown")
            })
            .count(),
        1,
        "expected 1 settled unknown audit after give-up: {:?}",
        audits_b.entries
    );

    // Outbox continues processing cleanly for subsequent events.
    let sha3 = "7300000000000000000000000000000000000003";
    sync_fake_pr_webhook(
        &h.fake,
        &h.gh,
        &h.flow,
        pr_no,
        "synchronize",
        PrWebhookPatch {
            head_sha: Some(sha3),
            ..Default::default()
        },
    )
    .await;
    let (suite3, run3) =
        push_pr_check_run_batch(&h.fake, sha3, &[("macos-build", "failure")], true);
    emit_pr_check_suite(&h.fake, pr_no, branch, sha3, suite3, "failure").await;
    settle_all(&h).await;
    assert_eq!(h.fake.reruns(run3), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn b46_owner_pr_auto_rerun_duplicate_after_event_is_idempotent() {
    let h = setup().await;
    connect_pat_for_owner(&h).await;

    let branch = "feat/dup-after-idempotent";
    let sha1 = "7400000000000000000000000000000000000001";
    let pr_no = h
        .fake
        .open_pr(
            REPO,
            branch,
            sha1,
            "fix: duplicate after",
            "",
            defaults::USER,
        )
        .expect("open owner PR");
    sync_fake_pr_webhook(
        &h.fake,
        &h.gh,
        &h.flow,
        pr_no,
        "opened",
        PrWebhookPatch::default(),
    )
    .await;

    let (suite1, run1) =
        push_pr_check_run_batch(&h.fake, sha1, &[("macos-build", "failure")], true);
    emit_pr_check_suite(&h.fake, pr_no, branch, sha1, suite1, "failure").await;
    settle_all(&h).await;

    let pr_id = h
        .env
        .store()
        .read(|r| {
            Ok::<_, steve_store::StoreError>(
                steve_store::github::pr_by_number(r, &h.repo, pr_no as i64)?
                    .expect("pr exists")
                    .id,
            )
        })
        .expect("read pr_id");
    let thread_key = format!("pr:{pr_id}");

    let count_signals = || {
        h.env
            .store()
            .read(|c| {
                let mut sr = steve_store::SignalRows(c);
                let mut count = 0_usize;
                for (id, _) in sr.thread_events(WS, &thread_key, "")? {
                    if sr
                        .event(&id)?
                        .is_some_and(|ev| ev.kind == "github.ci_auto_rerun")
                    {
                        count += 1;
                    }
                }
                Ok::<_, steve_store::StoreError>(count)
            })
            .expect("count ext_events")
    };
    let count_audits = || {
        h.env
            .store()
            .audit_page(WS, ME, None, 100)
            .expect("audit page")
            .entries
            .into_iter()
            .filter(|e| e.action == "github.ci_auto_rerun" && e.detail["head_sha"] == json!(sha1))
            .count()
    };

    assert_eq!(h.fake.reruns(run1), 1);
    assert_eq!(count_audits(), 1);
    assert_eq!(count_signals(), 1);
    assert!(h.env.store().decisions().open(WS).unwrap().is_empty());

    let after_payload =
        steve_store::testkit::flow::outbox_payloads::<Value>(h.env.store(), "github.after")
            .expect("load github.after outbox payloads")
            .pop()
            .expect("latest github.after payload exists");
    let after_event = steve_store::outbox::Event {
        seq: 1,
        id: "replay".into(),
        workspace_id: WS.into(),
        topic: "github.after".into(),
        version: 1,
        payload: after_payload,
        created: 1,
    };

    // Replay `effect()` directly on a blocking thread (Consumer::effect calls Handle::block_on).
    let consumer = h.gh.outbox_consumer();
    let replay_ev = after_event.clone();
    tokio::task::spawn_blocking(move || consumer.effect(&replay_ev))
        .await
        .expect("join replay")
        .expect("replay effect succeeds");

    assert_eq!(
        h.fake.reruns(run1),
        1,
        "direct replay must not re-POST rerun"
    );
    assert_eq!(count_audits(), 1, "direct replay must not duplicate audit");
    assert_eq!(
        count_signals(),
        1,
        "direct replay must not duplicate signal"
    );
    assert!(h.env.store().decisions().open(WS).unwrap().is_empty());

    // Enqueue a brand-new outbox row carrying the same `github.after` payload and pump it through
    // the full outbox dispatcher.
    h.env
        .store()
        .write(|tx| {
            steve_store::outbox::append(tx, WS, "github.after", 1, &after_event.payload)?;
            Ok::<_, steve_store::StoreError>(())
        })
        .expect("append duplicate github.after outbox event");
    settle_all(&h).await;

    assert_eq!(
        h.fake.reruns(run1),
        1,
        "duplicate outbox event must not re-POST rerun"
    );
    assert_eq!(
        count_audits(),
        1,
        "duplicate outbox event must not duplicate audit"
    );
    assert_eq!(
        count_signals(),
        1,
        "duplicate outbox event must not duplicate signal"
    );
    assert!(h.env.store().decisions().open(WS).unwrap().is_empty());
}
