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
use steve_github::fake::{FakeGitHub, defaults};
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

    // 1) First failing shard on main: runner received shutdown signal -> opens 1 gh_ci_rerun card, 0 repair items.
    let job1 = h.fake.set_check(REPO, sha1, "macos-1", Some("failure"));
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
    assert_eq!(open[0].subject_type, ci_triage::CI_RERUN_SUBJECT);
    assert_eq!(open[0].revision, 1);

    // 2) Second failing shard on the SAME (repo, main, sha1) with artifact timeout -> merges into SAME card.
    let job2 = h.fake.set_check(REPO, sha1, "macos-2", Some("failure"));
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
    assert_eq!(open.len(), 1, "must merge into the single open card");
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
    assert_eq!(failed.len(), 2);
    assert_eq!(*category, CiFailureCategory::Infrastructure);
    assert_eq!(*suggested_action, CiSuggestedAction::RerunFailedJobs);

    // 3) Owner approves "yes" -> executes GitHub rerun-failed-jobs via durable gh_effects.
    let dec_id = open[0].id.clone();
    let run_id = h.fake.with(|w| {
        w.check_runs
            .iter()
            .find(|c| c.id == job1)
            .and_then(|c| c.run_id)
            .expect("actions run_id")
    });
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
        h.fake.reruns(run_id),
        1,
        "must invoke GitHub rerun-failed-jobs"
    );

    // 4) Second consecutive default-branch infra failure (GitHub 618) alerts maintainer.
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
            "path": ".github/workflows/ci.yml",
            "annotation_level": "failure",
            "title": "",
            "message": "Failed to download action: HTTP status 618"
        })],
    );
    emit_suite_completed(&h, sha2, "main").await;
    let posts = h.flow_core.posts();
    assert!(
        posts
            .iter()
            .any(|(t, _)| t.contains("连续 2 次") || t.contains("2 consecutive")),
        "expected consecutive infra maintainer alert, got: {posts:?}"
    );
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
    let posts = h.flow_core.posts();
    assert!(
        posts
            .iter()
            .any(|(t, _)| t.contains(&format!("PR #{pr_no}")) && t.contains("rust-test")),
        "expected forwarded failure summary for PR #{pr_no}, got: {posts:?}"
    );
    assert!(
        !h.flow_core
            .calls()
            .iter()
            .any(|c| matches!(c, FlowCall::Create(_)))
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

    let created = h.flow_core.created();
    assert_eq!(created.len(), 1);
    let Some(DecisionPrompt::CiFailureProposal { failed, .. }) = &created[0].proposal_prompt else {
        panic!("expected structured CiFailureProposal: {:?}", created[0]);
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

    let created = h.flow_core.created();
    assert_eq!(
        created.len(),
        1,
        "unowned third-party PR code failure must route through template_graph to item.create"
    );
    let Some(DecisionPrompt::CiFailureProposal {
        target,
        category,
        failed,
        ..
    }) = &created[0].proposal_prompt
    else {
        panic!("expected CiFailureProposal: {:?}", created[0]);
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

    // Seed an existing open code-fix `item` proposal for (REPO, main, sha).
    let item = h
        .env
        .store()
        .items()
        .create(
            WS,
            &steve_store::NewItem {
                title: "Fix main CI".into(),
                goal: "Fix rust-test".into(),
                bot_id: String::new(),
                project_id: None,
                kind: None,
                phase: None,
                source: None,
                parent: None,
                tags: vec![],
                requested_by: None,
                title_fallback: false,
            },
        )
        .unwrap()
        .expect("item");
    let item_prompt = DecisionPrompt::CiFailureProposal {
        repo: REPO.into(),
        target: steve_types::CiFailureTarget::Branch {
            name: "main".into(),
        },
        head_sha: Some(sha.into()),
        url: Some(format!("https://github.com/{REPO}/commit/{sha}")),
        failed: vec![steve_types::CiFailedCheck {
            name: "rust-test".into(),
            conclusion: Some("failure".into()),
            url: None,
        }],
        category: CiFailureCategory::CodeFailure,
        suggested_action: CiSuggestedAction::FixCode,
        configured_goal: None,
    };
    let item_card = h
        .env
        .store()
        .decisions()
        .create(&steve_store::NewDecision {
            workspace_id: WS.into(),
            kind: "propose".into(),
            subject_type: "item".into(),
            subject_id: item.id.clone(),
            item_id: Some(item.id.clone()),
            session_id: None,
            question: String::new(),
            question_template: Some(item_prompt),
            draft: Some(
                json!({
                    "repo": REPO,
                    "failed": [{"name": "rust-test", "conclusion": "failure"}]
                })
                .to_string(),
            ),
            options: Some(vec!["yes".into(), "no".into()]),
            requested_by: "steve".into(),
            source: Some(steve_store::DecisionSource::Revision {
                revision: "create:1".into(),
            }),
            ..Default::default()
        })
        .unwrap()
        .expect("item proposal card");

    // Now a late runtime infrastructure failure shard arrives for the exact same (REPO, main, sha).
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
        "late infra shard must merge into open item proposal instead of opening a gh_ci_rerun card"
    );
    assert_eq!(open[0].id, item_card.id);
    assert_eq!(open[0].subject_type, "item");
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
    let names: Vec<&str> = failed.iter().map(|c| c.name.as_str()).collect();
    assert!(names.contains(&"rust-test"), "{names:?}");
    assert!(names.contains(&"macos-runner"), "{names:?}");
    assert_eq!(*category, CiFailureCategory::CodeFailure);
    assert_eq!(*suggested_action, CiSuggestedAction::FixCode);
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
    assert_eq!(open[0].subject_type, ci_triage::CI_RERUN_SUBJECT);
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

    let created = h.flow_core.created();
    assert_eq!(
        created.len(),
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

    let created = h.flow_core.created();
    assert_eq!(
        created.len(),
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

    let created = h.flow_core.created();
    assert_eq!(
        created.len(),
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
        h.flow_core.created().is_empty(),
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

    assert_eq!(
        h.flow_core.created().len(),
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
        h.flow_core.created().len(),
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
        h.flow_core.created().len(),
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

    assert_eq!(
        h.flow_core.created().len(),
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
    assert_eq!(
        h.flow_core.created().len(),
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
    assert_eq!(h.flow_core.created().len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn b46_step_running_timeout_cancelled_job_with_ci_gate_still_opens_proposal() {
    let h = setup().await;
    h.fake
        .set_branch_required_checks(REPO, "main", &["CI gate"]);

    // Repro 2 / Issue #903 (#881 exact scenario): In GitHub Actions, a job that ran steps and
    // exceeded `timeout-minutes` ends with `conclusion = "cancelled"`, non-empty `steps`, and a
    // `"The job has exceeded the maximum execution time of 45m0s"` platform annotation, while
    // `if: always()` `CI gate` fails and `workflow_run.conclusion` is `"failure"`.
    // Steve must include the timed-out job and its annotation in the evidence and classify it as
    // `Timeout` + `Investigate` (NOT `Unknown` + `FixCode`, NOT `gh_ci_rerun`, and NOT swallowed).
    let sha1 = defaults::BASE_SHA;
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
    h.fake.set_check_annotations(
        hung1,
        vec![json!({
            "path": ".github",
            "annotation_level": "failure",
            "title": "",
            "message": "The job has exceeded the maximum execution time of 45m0s"
        })],
    );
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
        h.env.store().decisions().open(WS).unwrap().is_empty(),
        "timeout-minutes hang must propose investigation rather than a blind gh_ci_rerun card"
    );
    let created = h.flow_core.created();
    assert_eq!(
        created.len(),
        1,
        "step-running timeout-minutes cancelled job with workflow_run.conclusion=failure must open 1 proposal"
    );
    let Some(DecisionPrompt::CiFailureProposal {
        failed,
        category,
        suggested_action,
        ..
    }) = &created[0].proposal_prompt
    else {
        panic!("expected CiFailureProposal: {:?}", created[0]);
    };
    assert_eq!(*category, CiFailureCategory::Timeout);
    assert_eq!(*suggested_action, CiSuggestedAction::Investigate);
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
    let draft1 = created[0]
        .proposal_draft
        .as_deref()
        .expect("raw evidence draft");
    assert!(
        draft1.contains("The job has exceeded the maximum execution time of 45m0s"),
        "raw proposal evidence must retain the timeout annotation: {draft1}"
    );

    // Mixed run: one unacquired macOS job (`steps = []`, `"not acquired by Runner"`) + one
    // step-running timed-out/cancelled Linux job (`steps` non-empty) + failing `CI gate` ->
    // `scripts/rerun-unacquired.py` refuses to treat this as unacquired-only, so Steve MUST open
    // a Timeout/Investigate proposal card including the timed-out Linux job (and excluding the
    // unacquired macOS job).
    let sha2 = "dddddddddddddddddddddddddddddddddddddddd";
    h.fake.with(|w| {
        if let Some(r) = w.repos.get_mut(REPO) {
            r.branches.insert("main".into(), sha2.into());
        }
    });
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
    h.fake.set_check_annotations(
        hung2,
        vec![json!({
            "path": ".github",
            "annotation_level": "failure",
            "title": "",
            "message": "The job running on runner GitHub Actions 19 has exceeded the maximum execution time of 45 minutes."
        })],
    );
    let gate2 = h.fake.set_check(REPO, sha2, "CI gate", Some("failure"));
    h.fake.set_check_steps(gate2, &["Require every job"]);
    let run2 = h.fake.run_of(gate2).expect("run2");
    h.fake.set_run_state(run2, "completed", Some("failure"), 1);

    emit_suite_completed(&h, sha2, "main").await;
    let created = h.flow_core.created();
    assert_eq!(
        created.len(),
        2,
        "mixed unacquired macOS + step-running timeout-cancelled Linux run must still open a proposal"
    );
    let Some(DecisionPrompt::CiFailureProposal {
        failed: failed2,
        category: cat2,
        suggested_action: act2,
        ..
    }) = &created[1].proposal_prompt
    else {
        panic!("expected CiFailureProposal for mixed run: {:?}", created[1]);
    };
    assert_eq!(*cat2, CiFailureCategory::Timeout);
    assert_eq!(*act2, CiSuggestedAction::Investigate);
    let names2: Vec<&str> = failed2.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(names2, vec!["CI gate", "rust-test (ubuntu-22.04, 1/4)"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn b46_timeout_cancelled_job_handles_out_of_order_gate_no_gate_run_and_owned_pr() {
    let h = setup().await;
    h.fake
        .set_branch_required_checks(REPO, "main", &["CI gate"]);

    // 1) Out-of-order `check_run.completed` for `CI gate` ONLY (before `rust-test` is written to
    //    `gh_checks`): `sync.rs` fetches `/actions/runs/{rid}/jobs?filter=latest` and the sibling
    //    timeout annotation, includes `rust-test (ubuntu-22.04, 4/4)` in `failed`, classifies as
    //    `Timeout` + `Investigate`, and deduplicates the subsequent `workflow_run.completed`.
    let sha1 = defaults::BASE_SHA;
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
    h.fake.set_check_annotations(
        hung1,
        vec![json!({
            "path": ".github",
            "annotation_level": "failure",
            "title": "",
            "message": "The job has exceeded the maximum execution time of 45m0s"
        })],
    );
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

    let created = h.flow_core.created();
    assert_eq!(created.len(), 1);
    let Some(DecisionPrompt::CiFailureProposal {
        failed,
        category,
        suggested_action,
        ..
    }) = &created[0].proposal_prompt
    else {
        panic!("expected CiFailureProposal: {:?}", created[0]);
    };
    assert_eq!(*category, CiFailureCategory::Timeout);
    assert_eq!(*suggested_action, CiSuggestedAction::Investigate);
    assert_eq!(
        failed.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(),
        vec!["CI gate", "rust-test (ubuntu-22.04, 4/4)"]
    );
    assert!(
        created[0]
            .proposal_draft
            .as_deref()
            .unwrap_or_default()
            .contains("The job has exceeded the maximum execution time of 45m0s")
    );

    // Subsequent `workflow_run.completed` produces the identical `fail_key` -> 0 duplicate cards.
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
        h.flow_core.created().len(),
        1,
        "follow-up workflow_run after out-of-order CI gate check_run must stay deduplicated"
    );

    // 2) Workflow WITHOUT `CI gate` where `rust-test` hit `timeout-minutes` and GitHub marked
    //    `workflow_run.conclusion = "cancelled"`: must open a Timeout/Investigate card (distinct
    //    from manual cancel).
    h.fake.set_branch_required_checks(REPO, "main", &[]);
    // Expire required_checks cache by advancing clock past TTL so empty required checks apply.
    h.env
        .clock
        .advance(ci_triage::REQUIRED_CHECKS_TTL_MS + 1_000);
    let sha2 = "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee";
    h.fake.with(|w| {
        if let Some(r) = w.repos.get_mut(REPO) {
            r.branches.insert("main".into(), sha2.into());
        }
    });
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
    h.fake.set_check_annotations(
        hung2,
        vec![json!({
            "path": ".github",
            "annotation_level": "failure",
            "title": "",
            "message": "The job has exceeded the maximum execution time of 45m0s"
        })],
    );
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

    let created = h.flow_core.created();
    assert_eq!(
        created.len(),
        2,
        "timeout-minutes run without CI gate must not be misclassified as manual cancel"
    );
    let Some(DecisionPrompt::CiFailureProposal {
        failed: failed2,
        category: cat2,
        suggested_action: act2,
        ..
    }) = &created[1].proposal_prompt
    else {
        panic!("expected CiFailureProposal: {:?}", created[1]);
    };
    assert_eq!(*cat2, CiFailureCategory::Timeout);
    assert_eq!(*act2, CiSuggestedAction::Investigate);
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
    h.fake.set_check_annotations(
        hung3,
        vec![json!({
            "path": ".github",
            "annotation_level": "failure",
            "title": "",
            "message": "The job has exceeded the maximum execution time of 45m0s"
        })],
    );
    let gate3 = h.fake.set_check(REPO, sha3, "CI gate", Some("failure"));
    h.fake.set_check_steps(gate3, &["Require every job"]);
    let run3 = h.fake.run_of(gate3).expect("run3");
    h.fake.set_run_state(run3, "completed", Some("failure"), 1);
    emit_suite_completed(&h, sha3, "main").await;

    let created = h.flow_core.created();
    assert_eq!(created.len(), 3);
    let Some(DecisionPrompt::CiFailureProposal {
        failed: failed3,
        category: cat3,
        suggested_action: act3,
        ..
    }) = &created[2].proposal_prompt
    else {
        panic!("expected CiFailureProposal: {:?}", created[2]);
    };
    assert_eq!(*cat3, CiFailureCategory::CodeFailure);
    assert_eq!(*act3, CiSuggestedAction::FixCode);
    let names3: Vec<&str> = failed3.iter().map(|c| c.name.as_str()).collect();
    assert!(names3.contains(&"web"));
    assert!(names3.contains(&"rust-test (ubuntu-22.04, 4/4)"));

    // 4) Owned PR (#881 exact ownership): Rule ④ opens 0 new items and 0 rerun cards, and the
    //    owner notice explicitly names `rust-test (ubuntu-22.04, 4/4)` (not just `CI gate`).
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
    h.fake.set_check_annotations(
        pr_hung,
        vec![json!({
            "path": ".github",
            "annotation_level": "failure",
            "title": "",
            "message": "The job has exceeded the maximum execution time of 45m0s"
        })],
    );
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

    assert_eq!(
        h.flow_core.created().len(),
        3,
        "owned PR timeout must still follow Rule ④ and never open a new proposal item"
    );
    assert!(h.env.store().decisions().open(WS).unwrap().is_empty());
    let posts = h.flow_core.posts();
    assert!(
        posts
            .iter()
            .any(|(text, _)| text.contains("rust-test (ubuntu-22.04, 4/4)")),
        "owned PR notice must name the timed-out job, got: {posts:?}"
    );
}
