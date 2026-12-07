//! Unit ③ regression tests:
//! - Issue triage deterministic PR-linking (closing keywords + Issue Timeline `cross-referenced`),
//!   settle delay, and dual pre-model / pre-save checks;
//! - PR review single-carrier deduplication across `synchronize` pushes, preserving revision-pinned
//!   comment approval staleness (`409` / `"stale"`);
//! - Deterministic release-only PR skip and configurable `pr_review_scope` filtering;
//! - Exact `ignored` diagnostic messages for merged / closed / draft / head-changed / base-changed
//!   PRs and closed issues.

use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::{Request, header};
use serde_json::{Value, json};
use steve_flow::testkit::FakeCore;
use steve_flow::{FlowCx, FlowSetup, GraphEngine};
use steve_github::automation::ISSUE_TRIAGE_SETTLE_DELAY;
use steve_github::fake::{FakeGitHub, defaults};
use steve_github::{GitHub, GitHubEnv, accept, flow, hooks, manifest, repos};
use steve_modules::accounts::connections::{self, Connections, ConnectionsConfig};
use steve_modules::testkit::{ME, TestEnv, WS, call, caller};
use steve_modules::vault::Vault;
use steve_modules::vault::keystore::FileKeyStore;
use steve_modules::{Caller, decisions};
use steve_store::github::fixtures::{FixtureValue, Inspect, Seed};
use tempfile::TempDir;
use tower::ServiceExt;

const ORIGIN: &str = "http://hub.test:8440";
const REPO: &str = defaults::REPO;
const PROJECT: &str = "prj_u3";

struct Harness {
    env: TestEnv,
    _keys: TempDir,
    gh: GitHub,
    api: Router,
    fake: Arc<FakeGitHub>,
    _flow: Arc<FlowCx>,
    work: TempDir,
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

fn q(h: &Harness, field: Inspect, p: &[&dyn FixtureValue]) -> Value {
    field.read(h.env.store(), p).expect("fixture assertion")
}

async fn setup(settle_delay: Duration) -> Harness {
    let fake = Arc::new(FakeGitHub::start().await.expect("fake github"));
    let work = tempfile::tempdir().expect("work");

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
    gh.set_issue_triage_settle_delay(settle_delay);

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

    let work_path = work.path().display().to_string();
    env.store()
        .write::<_, steve_store::StoreError>(|c| {
            Seed::InsertProjects2.apply(c, &[&PROJECT, &WS, &work_path])?;
            Seed::InsertBots.apply(c, &[])?;
            Ok(())
        })
        .expect("seed project + bot");

    let mut h = Harness {
        env,
        _keys: keys,
        gh,
        api,
        fake,
        _flow: flow_cx,
        work,
        repo: String::new(),
    };
    let app = install(&h).await;
    let me = caller(WS, ME);
    let (s, v) = call(
        &h.api,
        Some(&me),
        "POST",
        "/github/repos",
        Some(&json!({"connection_id": app, "gh_id": defaults::REPO_ID, "project_id": PROJECT})),
    )
    .await;
    assert_eq!(s, 200, "{v}");
    h.gh.settle().await;
    h.repo = v["id"].as_str().expect("repo id").to_string();
    h
}

async fn install(h: &Harness) -> String {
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
    let (s, _) = nav(
        &h.api,
        &me,
        &format!("/github/app/manifest/callback?code={code}&state={state}"),
    )
    .await;
    assert_eq!(s, 302);
    let (s, _) = nav(
        &h.api,
        &me,
        &format!(
            "/github/app/installed?installation_id={}&setup_action=install",
            defaults::INSTALLATION_ID
        ),
    )
    .await;
    assert_eq!(s, 302);
    q(h, Inspect::ConnectionsId2, &[])
        .as_str()
        .expect("connection")
        .to_string()
}

async fn patch_settings(h: &Harness, settings: Value) -> Value {
    let (s, res) = call(
        &h.api,
        Some(&caller(WS, ME)),
        "PATCH",
        &format!("/github/repos/{}", h.repo),
        Some(&json!({"settings": settings})),
    )
    .await;
    assert_eq!(s, 200, "{res}");
    res
}

fn seed_item(h: &Harness, no: i64, branch: Option<&str>) -> String {
    let id = format!("ST-{no}");
    let cwd = h.work.path().display().to_string();
    h.env
        .store()
        .write::<_, steve_store::StoreError>(|c| {
            Seed::InsertItems.apply(c, &[&id, &WS, &no, &cwd, &branch, &PROJECT])?;
            Ok(())
        })
        .expect("seed item");
    id
}

async fn github_object(h: &Harness, kind: &str, n: u64) -> Value {
    let repo = h
        .env
        .store()
        .read(|c| steve_store::github::repo_get(c, &h.repo).map_err(steve_modules::ApiError::from))
        .unwrap()
        .unwrap();
    h.gh.conn(WS, &repo.connection_id)
        .unwrap()
        .get(&format!("/repos/{REPO}/{kind}/{n}"))
        .await
        .unwrap()
}

fn webhook_payload(event_obj: &str, action: &str, object: Value) -> Value {
    let mut p = json!({
        "action": action,
        "installation": {"id": defaults::INSTALLATION_ID},
        "repository": {"id": defaults::REPO_ID, "full_name": REPO}
    });
    p[event_obj] = object;
    p
}

async fn send_webhook(h: &Harness, event: &str, payload: &Value) -> String {
    let d = h.fake.emit(event, payload).await.expect("emit");
    assert_eq!(d.status, 202);
    h.gh.settle().await;
    d.id
}

async fn wait_trace(h: &Harness, delivery_id: &str, status: &str) -> Value {
    let path = format!("/github/deliveries?repo={}&automation=only", h.repo);
    for _ in 0..200 {
        let (s, res) = call(&h.api, Some(&caller(WS, ME)), "GET", &path, None).await;
        assert_eq!(s, 200, "{res}");
        let found = res
            .as_array()
            .unwrap()
            .iter()
            .find(|d| d["id"] == delivery_id);
        if let Some(d) = found.filter(|d| d["status"] != "received" && !d["automation"].is_null()) {
            let auto = &d["automation"];
            if auto["runs"][0]["status"] == status {
                return auto.clone();
            }
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("delivery {delivery_id} never reached {status}");
}

fn action_step_output(h: &Harness, run_id: &str) -> Value {
    h.env
        .store()
        .read(|c| {
            let steps = steve_store::RunRows(c).steps(run_id)?;
            Ok::<_, steve_store::StoreError>(
                steps
                    .into_iter()
                    .find(|s| s.node_id == "a")
                    .and_then(|s| s.output)
                    .unwrap_or(Value::Null),
            )
        })
        .expect("read step output")
}

async fn answer(h: &Harness, id: &str, choice: &str) -> Result<Value, (u16, String)> {
    let (m, who, id, choice) = (
        h.env.modules.clone(),
        caller(WS, ME),
        id.to_string(),
        choice.to_string(),
    );
    let r = tokio::task::spawn_blocking(move || {
        decisions::dispatch(&m, &who, &id, &choice, "").expect("a module decision")
    })
    .await
    .expect("join");
    h.gh.settle().await;
    match r {
        Ok(d) => Ok(d.result),
        Err(e) => {
            let res = axum::response::IntoResponse::into_response(e);
            let s = res.status().as_u16();
            let b = axum::body::to_bytes(res.into_body(), 1 << 16)
                .await
                .expect("body");
            Err((s, String::from_utf8_lossy(&b).to_string()))
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn issue_triage_settle_delay_links_to_pr_item_without_calling_model() {
    assert_eq!(ISSUE_TRIAGE_SETTLE_DELAY, Duration::from_secs(45));
    let h = setup(Duration::from_millis(250)).await;
    patch_settings(&h, json!({"issue_triage": true})).await;

    let item_id = seed_item(&h, 10, Some("steve/st-10"));
    let issue_no = h
        .fake
        .add_issue(REPO, "Crash on empty config", "Repro steps", &[])
        .unwrap();
    let issue_payload = webhook_payload(
        "issue",
        "opened",
        github_object(&h, "issues", issue_no).await,
    );
    h.env.gateway.script("你是 Steve", "不应调用模型。");

    let delivery = send_webhook(&h, "issues", &issue_payload).await;

    // Simulate the author opening a PR 60ms after opening the issue (within the 250ms settle delay).
    tokio::time::sleep(Duration::from_millis(60)).await;
    let base = "1".repeat(40);
    let head = "2".repeat(40);
    h.fake.set_branch(REPO, "main", &base);
    let pr_no = h
        .fake
        .open_pr(
            REPO,
            "steve/st-10",
            &head,
            "fix: handle empty config",
            &format!("Closes #{issue_no}"),
            "contributor",
        )
        .unwrap();
    let pr_payload = webhook_payload(
        "pull_request",
        "opened",
        github_object(&h, "pulls", pr_no).await,
    );
    let _ = send_webhook(&h, "pull_request", &pr_payload).await;

    let tr = wait_trace(&h, &delivery, "done").await;
    let run = &tr["runs"][0];
    assert_eq!(run["outcome"], "linked", "{run}");
    assert_eq!(run["item_id"], item_id, "{run}");
    assert_eq!(
        run["label"],
        format!("已有在途 PR #{pr_no}，关联到 {item_id}"),
        "{run}"
    );
    assert!(run["publication"].is_null());
    assert_eq!(
        h.env.gateway.calls.lock().unwrap().len(),
        0,
        "model must not be called when paired PR arrives during settle window"
    );

    let step = action_step_output(&h, run["id"].as_str().unwrap());
    assert_eq!(step["reason"], "issue_has_open_pr");
    assert_eq!(step["pr_number"], pr_no);

    let issue_row = h
        .env
        .store()
        .read(|c| {
            steve_store::github::issue_by_number(c, &h.repo, issue_no as i64)
                .map_err(steve_modules::ApiError::from)
        })
        .unwrap()
        .expect("issue row");
    assert_eq!(issue_row.item_id.as_deref(), Some(item_id.as_str()));
    assert_eq!(h.env.store().items().all(WS).unwrap().len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn issue_triage_skips_for_unlinked_pr_and_timeline_ref_but_triages_after_unmerged_closed_pr()
{
    let h = setup(Duration::ZERO).await;
    patch_settings(&h, json!({"issue_triage": true})).await;
    let base = "a".repeat(40);
    h.fake.set_branch(REPO, "main", &base);
    h.env.gateway.script("你是 Steve", "缺陷；需要日志。");

    // Case A: Unlinked open PR with closing keyword -> ignored + issue_has_open_pr.
    let i1 = h.fake.add_issue(REPO, "Issue A", "Body A", &[]).unwrap();
    let p1 = h
        .fake
        .open_pr(
            REPO,
            "fix/issue-a",
            &"b".repeat(40),
            "Fix A",
            &format!("Fixes #{i1}"),
            "contributor",
        )
        .unwrap();
    let _ = send_webhook(
        &h,
        "pull_request",
        &webhook_payload(
            "pull_request",
            "opened",
            github_object(&h, "pulls", p1).await,
        ),
    )
    .await;
    let d1 = send_webhook(
        &h,
        "issues",
        &webhook_payload("issue", "opened", github_object(&h, "issues", i1).await),
    )
    .await;
    let t1 = wait_trace(&h, &d1, "skipped").await;
    let r1 = &t1["runs"][0];
    assert_eq!(r1["outcome"], "ignored", "{r1}");
    assert_eq!(r1["label"], format!("已有在途 PR #{p1} 关联，跳过初筛"));
    let s1 = action_step_output(&h, r1["id"].as_str().unwrap());
    assert_eq!(s1["reason"], "issue_has_open_pr");
    assert_eq!(s1["pr_number"], p1);
    assert_eq!(h.env.gateway.calls.lock().unwrap().len(), 0);

    // Case B: Timeline cross-referenced PR (no closing keyword in PR body, not even in local gh_prs).
    let i2 = h.fake.add_issue(REPO, "Issue B", "Body B", &[]).unwrap();
    let p2 = h
        .fake
        .open_pr(
            REPO,
            "feat/issue-b",
            &"c".repeat(40),
            "Work on B",
            "Refers to issue without keyword",
            "contributor",
        )
        .unwrap();
    assert!(h.fake.add_cross_reference_pr(REPO, i2, p2));
    let d2 = send_webhook(
        &h,
        "issues",
        &webhook_payload("issue", "opened", github_object(&h, "issues", i2).await),
    )
    .await;
    let t2 = wait_trace(&h, &d2, "skipped").await;
    let r2 = &t2["runs"][0];
    assert_eq!(r2["outcome"], "ignored", "{r2}");
    assert_eq!(r2["label"], format!("已有在途 PR #{p2} 关联，跳过初筛"));
    let s2 = action_step_output(&h, r2["id"].as_str().unwrap());
    assert_eq!(s2["reason"], "issue_has_open_pr");
    assert_eq!(s2["pr_number"], p2);
    assert_eq!(h.env.gateway.calls.lock().unwrap().len(), 0);

    // Case C: Closed UNMERGED PR referencing an issue must NOT suppress triage.
    let i3 = h.fake.add_issue(REPO, "Issue C", "Body C", &[]).unwrap();
    let p3 = h
        .fake
        .open_pr(
            REPO,
            "abandoned/issue-c",
            &"d".repeat(40),
            "Abandoned fix",
            &format!("Closes #{i3}"),
            "contributor",
        )
        .unwrap();
    h.fake.with(|w| {
        if let Some(p) = w.pulls.iter_mut().find(|p| p.number == p3) {
            p.state = "closed".into();
            p.merged = false;
            p.merged_at = None;
        }
    });
    assert!(h.fake.add_cross_reference_pr(REPO, i3, p3));
    let d3 = send_webhook(
        &h,
        "issues",
        &webhook_payload("issue", "opened", github_object(&h, "issues", i3).await),
    )
    .await;
    let t3 = wait_trace(&h, &d3, "done").await;
    let r3 = &t3["runs"][0];
    assert_eq!(r3["outcome"], "item", "{r3}");
    assert!(r3["item_id"].is_string());
    assert_eq!(h.env.gateway.calls.lock().unwrap().len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn issue_triage_pre_save_check_catches_pr_opened_during_model_call() {
    let h = setup(Duration::ZERO).await;
    patch_settings(&h, json!({"issue_triage": true})).await;
    let base = "1".repeat(40);
    h.fake.set_branch(REPO, "main", &base);

    let issue_no = h
        .fake
        .add_issue(REPO, "Race condition issue", "Opened just before PR", &[])
        .unwrap();
    h.env
        .gateway
        .script("你是 Steve", "待判断；等待进一步确认。");

    // Simulate a PR appearing and cross-referencing the issue while the model call is in flight.
    let fake_clone = Arc::clone(&h.fake);
    h.env.gateway.on_run(move |_, _| {
        let pr_no = fake_clone
            .open_pr(
                REPO,
                "fix/race",
                &"5".repeat(40),
                "Fix race",
                &format!("Resolves #{issue_no}"),
                "contributor",
            )
            .unwrap();
        assert!(fake_clone.add_cross_reference_pr(REPO, issue_no, pr_no));
    });

    let delivery = send_webhook(
        &h,
        "issues",
        &webhook_payload(
            "issue",
            "opened",
            github_object(&h, "issues", issue_no).await,
        ),
    )
    .await;
    let tr = wait_trace(&h, &delivery, "skipped").await;
    let run = &tr["runs"][0];
    assert_eq!(run["outcome"], "ignored", "{run}");
    assert!(run["item_id"].is_null());
    assert_eq!(h.env.gateway.calls.lock().unwrap().len(), 1);
    assert_eq!(
        h.env.store().items().all(WS).unwrap().len(),
        0,
        "pre-save check must prevent creating a duplicate triage item"
    );
    let step = action_step_output(&h, run["id"].as_str().unwrap());
    assert_eq!(step["reason"], "issue_has_open_pr");
}

#[tokio::test(flavor = "multi_thread")]
async fn pr_review_single_carrier_reuses_item_updates_goal_and_supersedes_stale_draft() {
    let h = setup(Duration::ZERO).await;
    patch_settings(&h, json!({"pr_review": true})).await;

    let base = "1".repeat(40);
    let h1 = "2".repeat(40);
    let h2 = "3".repeat(40);
    h.fake.set_branch(REPO, "main", &base);
    let pr_no = h
        .fake
        .open_pr(REPO, "feat/dedupe", &h1, "Add cache", "Details", "ext-dev")
        .unwrap();
    h.fake.set_compare(
        REPO,
        &base,
        &h1,
        json!({"files":[{"filename":"src/cache.rs","patch":"+pub fn v1() {}"}]}),
    );
    h.env.gateway.reply("v1 报告：检查空指针。");
    let d1 = send_webhook(
        &h,
        "pull_request",
        &webhook_payload(
            "pull_request",
            "opened",
            github_object(&h, "pulls", pr_no).await,
        ),
    )
    .await;
    let t1 = wait_trace(&h, &d1, "done").await;
    let item1 = t1["runs"][0]["item_id"]
        .as_str()
        .expect("item1")
        .to_string();
    assert_eq!(h.env.store().items().all(WS).unwrap().len(), 1);

    // Prepare a comment draft pinned to h1.
    let (s, draft1) = call(
        &h.api,
        Some(&caller(WS, ME)),
        "POST",
        &format!("/github/analysis/{item1}/comment-draft"),
        Some(&json!({})),
    )
    .await;
    assert_eq!(s, 200, "{draft1}");
    let draft1_id = draft1["id"].as_str().unwrap().to_string();

    // Push h2 and trigger synchronize review.
    h.fake.push_to_pr(REPO, pr_no, &h2);
    h.fake.set_compare(
        REPO,
        &base,
        &h2,
        json!({"files":[{"filename":"src/cache.rs","patch":"+pub fn v2() {}"}]}),
    );
    h.env.gateway.reply("v2 报告：边界条件已修复。");
    let d2 = send_webhook(
        &h,
        "pull_request",
        &webhook_payload(
            "pull_request",
            "synchronize",
            github_object(&h, "pulls", pr_no).await,
        ),
    )
    .await;
    let t2 = wait_trace(&h, &d2, "done").await;
    let item2 = t2["runs"][0]["item_id"].as_str().expect("item2");

    assert_eq!(item2, item1, "same PR must reuse a single carrier item");
    assert_eq!(h.env.store().items().all(WS).unwrap().len(), 1);
    assert_eq!(t2["runs"][0]["publication"]["state"], "available");

    // Previous delivery must still report stale; old draft must be superseded and reject approval (409).
    let t1_after = wait_trace(&h, &d1, "done").await;
    assert_eq!(t1_after["runs"][0]["publication"]["state"], "stale");
    assert_eq!(answer(&h, &draft1_id, "yes").await.unwrap_err().0, 409);

    // Carrier item now has 2 goal versions, with the latest containing h2's report.
    let goals = h.env.store().items().goals(&item1).unwrap();
    assert_eq!(goals.len(), 2);
    assert!(goals[0].text.contains(&h1));
    assert!(goals[1].text.contains(&h2));
    assert!(goals[1].text.contains("v2 报告"));

    // Creating a new draft on the shared carrier targets h2 and publishes cleanly on approval.
    let (s, draft2) = call(
        &h.api,
        Some(&caller(WS, ME)),
        "POST",
        &format!("/github/analysis/{item1}/comment-draft"),
        Some(&json!({})),
    )
    .await;
    assert_eq!(s, 200, "{draft2}");
    let draft2_id = draft2["id"].as_str().unwrap();
    assert_ne!(draft2_id, draft1_id);
    answer(&h, draft2_id, "yes").await.unwrap();
    let comments = h.fake.comments(REPO, pr_no);
    assert_eq!(comments.len(), 1);
    assert!(comments[0].contains(&h2));
    assert!(comments[0].contains("v2 报告"));
}

#[tokio::test(flavor = "multi_thread")]
async fn pr_review_skips_release_only_pr_but_reviews_release_pr_with_code() {
    let h = setup(Duration::ZERO).await;
    patch_settings(&h, json!({"pr_review": true})).await;

    let base = "1".repeat(40);
    let rel_sha = "2".repeat(40);
    let sneaky_sha = "3".repeat(40);
    h.fake.set_branch(REPO, "main", &base);
    h.env.gateway.script("你是 Steve", "代码评审：发现变更。");

    // Pure release-notes PR -> deterministically skipped without calling model.
    let p_rel = h
        .fake
        .open_pr(
            REPO,
            "release/v0.99.0",
            &rel_sha,
            "chore(release): v0.99.0",
            "Release notes",
            "release-bot",
        )
        .unwrap();
    h.fake.set_compare(
        REPO,
        &base,
        &rel_sha,
        json!({"files":[
            {"filename":"docs/releases/0.99.0.md","patch":"+## 0.99.0"},
            {"filename":"CHANGELOG.md","patch":"+- 0.99.0"}
        ]}),
    );
    let d_rel = send_webhook(
        &h,
        "pull_request",
        &webhook_payload(
            "pull_request",
            "opened",
            github_object(&h, "pulls", p_rel).await,
        ),
    )
    .await;
    let t_rel = wait_trace(&h, &d_rel, "skipped").await;
    let r_rel = &t_rel["runs"][0];
    assert_eq!(r_rel["outcome"], "ignored", "{r_rel}");
    assert_eq!(r_rel["label"], "发版说明 PR，跳过评审");
    assert_eq!(
        action_step_output(&h, r_rel["id"].as_str().unwrap())["reason"],
        "release_pr"
    );
    assert_eq!(h.env.gateway.calls.lock().unwrap().len(), 0);

    // Release PR that also edits source code -> MUST still be reviewed!
    let p_code = h
        .fake
        .open_pr(
            REPO,
            "release/v0.99.1",
            &sneaky_sha,
            "chore(release): v0.99.1",
            "Release notes + sneaky edit",
            "release-bot",
        )
        .unwrap();
    h.fake.set_compare(
        REPO,
        &base,
        &sneaky_sha,
        json!({"files":[
            {"filename":"docs/releases/0.99.1.md","patch":"+## 0.99.1"},
            {"filename":"src/auth.rs","patch":"+fn bypass() {}"}
        ]}),
    );
    let d_code = send_webhook(
        &h,
        "pull_request",
        &webhook_payload(
            "pull_request",
            "opened",
            github_object(&h, "pulls", p_code).await,
        ),
    )
    .await;
    let t_code = wait_trace(&h, &d_code, "done").await;
    assert_eq!(t_code["runs"][0]["outcome"], "item");
    assert_eq!(h.env.gateway.calls.lock().unwrap().len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn pr_review_scope_policy_filters_linked_and_non_external_prs() {
    let h = setup(Duration::ZERO).await;
    let base = "1".repeat(40);
    h.fake.set_branch(REPO, "main", &base);
    h.env.gateway.script("你是 Steve", "评审通过。");

    let item_id = seed_item(&h, 77, Some("steve/st-77"));

    // Policy: unlinked (skip PRs linked to a Steve item).
    let res = patch_settings(
        &h,
        json!({"pr_review": true, "pr_review_scope": "unlinked"}),
    )
    .await;
    assert_eq!(res["settings"]["pr_review_scope"], "unlinked");

    let sha_linked = "a".repeat(40);
    let p_linked = h
        .fake
        .open_pr(
            REPO,
            "steve/st-77",
            &sha_linked,
            "Linked PR",
            "Done by agent",
            "steve-test[bot]",
        )
        .unwrap();
    let d_linked = send_webhook(
        &h,
        "pull_request",
        &webhook_payload(
            "pull_request",
            "opened",
            github_object(&h, "pulls", p_linked).await,
        ),
    )
    .await;
    let t_linked = wait_trace(&h, &d_linked, "skipped").await;
    let r_linked = &t_linked["runs"][0];
    assert_eq!(r_linked["outcome"], "ignored", "{r_linked}");
    assert_eq!(
        r_linked["label"],
        format!("PR 已关联事项 {item_id}，按仓库策略跳过评审")
    );
    assert_eq!(
        action_step_output(&h, r_linked["id"].as_str().unwrap())["reason"],
        "pr_linked_to_item"
    );
    assert_eq!(h.env.gateway.calls.lock().unwrap().len(), 0);

    // Policy: external (skip Steve-opened and linked PRs; review external contributor PRs).
    patch_settings(&h, json!({"pr_review_scope": "external"})).await;

    let sha_bot = "b".repeat(40);
    let p_bot = h
        .fake
        .open_pr(
            REPO,
            "chore/bot-branch",
            &sha_bot,
            "Unlinked bot PR",
            "Automated",
            "steve-test[bot]",
        )
        .unwrap();
    let d_bot = send_webhook(
        &h,
        "pull_request",
        &webhook_payload(
            "pull_request",
            "opened",
            github_object(&h, "pulls", p_bot).await,
        ),
    )
    .await;
    let t_bot = wait_trace(&h, &d_bot, "skipped").await;
    let r_bot = &t_bot["runs"][0];
    assert_eq!(r_bot["outcome"], "ignored", "{r_bot}");
    assert_eq!(r_bot["label"], "非外部 PR，按仓库策略跳过评审");
    assert_eq!(
        action_step_output(&h, r_bot["id"].as_str().unwrap())["reason"],
        "pr_not_external"
    );
    assert_eq!(h.env.gateway.calls.lock().unwrap().len(), 0);

    let sha_ext = "c".repeat(40);
    let p_ext = h
        .fake
        .open_pr(
            REPO,
            "contrib/feature",
            &sha_ext,
            "External PR",
            "Community fix",
            "external-dev",
        )
        .unwrap();
    h.fake.set_compare(
        REPO,
        &base,
        &sha_ext,
        json!({"files":[{"filename":"src/lib.rs","patch":"+fn ext() {}"}]}),
    );
    let d_ext = send_webhook(
        &h,
        "pull_request",
        &webhook_payload(
            "pull_request",
            "opened",
            github_object(&h, "pulls", p_ext).await,
        ),
    )
    .await;
    let t_ext = wait_trace(&h, &d_ext, "done").await;
    assert_eq!(t_ext["runs"][0]["outcome"], "item");
    assert_eq!(h.env.gateway.calls.lock().unwrap().len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn exact_ignored_labels_report_merged_closed_draft_head_changed_and_issue_closed() {
    let h = setup(Duration::ZERO).await;
    patch_settings(&h, json!({"pr_review": true, "issue_triage": true})).await;

    let base = "1".repeat(40);
    h.fake.set_branch(REPO, "main", &base);
    h.env.gateway.script("你是 Steve", "不应调用模型。");

    // 1. PR already merged before live check.
    let sha1 = "2".repeat(40);
    let p1 = h
        .fake
        .open_pr(REPO, "f/merged", &sha1, "Merged PR", "b", "dev")
        .unwrap();
    let payload1 = webhook_payload(
        "pull_request",
        "opened",
        github_object(&h, "pulls", p1).await,
    );
    h.fake.with(|w| {
        let p = w.pulls.iter_mut().find(|p| p.number == p1).unwrap();
        p.state = "closed".into();
        p.merged = true;
        p.merged_at = Some(p.updated + 1);
    });
    let d1 = send_webhook(&h, "pull_request", &payload1).await;
    let t1 = wait_trace(&h, &d1, "skipped").await;
    assert_eq!(t1["runs"][0]["outcome"], "ignored");
    assert_eq!(t1["runs"][0]["label"], "PR 已合并，跳过评审");
    assert_eq!(
        action_step_output(&h, t1["runs"][0]["id"].as_str().unwrap())["reason"],
        "pr_merged"
    );

    // 2. PR already closed (unmerged) before live check.
    let sha2 = "3".repeat(40);
    let p2 = h
        .fake
        .open_pr(REPO, "f/closed", &sha2, "Closed PR", "b", "dev")
        .unwrap();
    let payload2 = webhook_payload(
        "pull_request",
        "opened",
        github_object(&h, "pulls", p2).await,
    );
    h.fake.with(|w| {
        let p = w.pulls.iter_mut().find(|p| p.number == p2).unwrap();
        p.state = "closed".into();
        p.merged = false;
        p.merged_at = None;
    });
    let d2 = send_webhook(&h, "pull_request", &payload2).await;
    let t2 = wait_trace(&h, &d2, "skipped").await;
    assert_eq!(t2["runs"][0]["outcome"], "ignored");
    assert_eq!(t2["runs"][0]["label"], "PR 已关闭，跳过评审");
    assert_eq!(
        action_step_output(&h, t2["runs"][0]["id"].as_str().unwrap())["reason"],
        "pr_closed"
    );

    // 3. PR converted to draft before live check.
    let sha3 = "4".repeat(40);
    let p3 = h
        .fake
        .open_pr(REPO, "f/draft", &sha3, "Draft PR", "b", "dev")
        .unwrap();
    let payload3 = webhook_payload(
        "pull_request",
        "opened",
        github_object(&h, "pulls", p3).await,
    );
    h.fake.with(|w| {
        let p = w.pulls.iter_mut().find(|p| p.number == p3).unwrap();
        p.draft = true;
    });
    let d3 = send_webhook(&h, "pull_request", &payload3).await;
    let t3 = wait_trace(&h, &d3, "skipped").await;
    assert_eq!(t3["runs"][0]["outcome"], "ignored");
    assert_eq!(t3["runs"][0]["label"], "PR 已转为草稿，跳过评审");
    assert_eq!(
        action_step_output(&h, t3["runs"][0]["id"].as_str().unwrap())["reason"],
        "pr_draft"
    );

    // 4. PR pushed new commit before live check.
    let sha4a = "5".repeat(40);
    let sha4b = "6".repeat(40);
    let p4 = h
        .fake
        .open_pr(REPO, "f/pushed", &sha4a, "Pushed PR", "b", "dev")
        .unwrap();
    let payload4 = webhook_payload(
        "pull_request",
        "opened",
        github_object(&h, "pulls", p4).await,
    );
    h.fake.push_to_pr(REPO, p4, &sha4b);
    let d4 = send_webhook(&h, "pull_request", &payload4).await;
    let t4 = wait_trace(&h, &d4, "skipped").await;
    assert_eq!(t4["runs"][0]["outcome"], "ignored");
    assert_eq!(t4["runs"][0]["label"], "PR 已推送新提交，跳过旧版本评审");
    assert_eq!(
        action_step_output(&h, t4["runs"][0]["id"].as_str().unwrap())["reason"],
        "pr_head_changed"
    );

    // 5. Issue closed before live check.
    let i5 = h.fake.add_issue(REPO, "Closed issue", "body", &[]).unwrap();
    let payload5 = webhook_payload("issue", "opened", github_object(&h, "issues", i5).await);
    h.fake.with(|w| {
        w.issues.iter_mut().find(|i| i.number == i5).unwrap().state = "closed".into();
    });
    let d5 = send_webhook(&h, "issues", &payload5).await;
    let t5 = wait_trace(&h, &d5, "skipped").await;
    assert_eq!(t5["runs"][0]["outcome"], "ignored");
    assert_eq!(t5["runs"][0]["label"], "Issue 已关闭，跳过初筛");
    assert_eq!(
        action_step_output(&h, t5["runs"][0]["id"].as_str().unwrap())["reason"],
        "issue_closed"
    );

    assert_eq!(h.env.gateway.calls.lock().unwrap().len(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn pr_review_base_sha_change_with_same_head_supersedes_draft_and_rejects_stale_approval() {
    let h = setup(Duration::ZERO).await;
    patch_settings(&h, json!({"pr_review": true})).await;

    let base1 = "1".repeat(40);
    let base2 = "4".repeat(40);
    let head = "2".repeat(40);
    h.fake.set_branch(REPO, "main", &base1);
    let pr_no = h
        .fake
        .open_pr(REPO, "feat/retarget", &head, "Retarget base", "Body", "dev")
        .unwrap();
    h.fake.set_compare(
        REPO,
        &base1,
        &head,
        json!({"files":[{"filename":"src/lib.rs","patch":"+fn base1() {}"}]}),
    );
    h.env.gateway.reply("base1 报告");
    let d1 = send_webhook(
        &h,
        "pull_request",
        &webhook_payload(
            "pull_request",
            "opened",
            github_object(&h, "pulls", pr_no).await,
        ),
    )
    .await;
    let t1 = wait_trace(&h, &d1, "done").await;
    let item1 = t1["runs"][0]["item_id"]
        .as_str()
        .expect("item1")
        .to_string();

    // Open a draft pinned to (head, base1).
    let (s, draft1) = call(
        &h.api,
        Some(&caller(WS, ME)),
        "POST",
        &format!("/github/analysis/{item1}/comment-draft"),
        Some(&json!({})),
    )
    .await;
    assert_eq!(s, 200, "{draft1}");
    let draft1_id = draft1["id"].as_str().unwrap().to_string();

    // Keep identical head SHA, but advance/retarget base SHA to base2.
    h.fake.with(|w| {
        let p = w.pulls.iter_mut().find(|p| p.number == pr_no).unwrap();
        p.base_sha = base2.clone();
        p.updated += 1;
    });
    h.fake.set_compare(
        REPO,
        &base2,
        &head,
        json!({"files":[{"filename":"src/lib.rs","patch":"+fn base2() {}"}]}),
    );
    h.env.gateway.reply("base2 报告");
    let d2 = send_webhook(
        &h,
        "pull_request",
        &webhook_payload(
            "pull_request",
            "synchronize",
            github_object(&h, "pulls", pr_no).await,
        ),
    )
    .await;
    let t2 = wait_trace(&h, &d2, "done").await;
    assert_eq!(t2["runs"][0]["item_id"].as_str(), Some(item1.as_str()));
    assert_eq!(t2["runs"][0]["publication"]["state"], "available");

    // Old delivery is stale and old draft must be superseded and reject approval (409).
    let t1_after = wait_trace(&h, &d1, "done").await;
    assert_eq!(t1_after["runs"][0]["publication"]["state"], "stale");
    assert_eq!(answer(&h, &draft1_id, "yes").await.unwrap_err().0, 409);

    // Requesting comment-draft now creates a fresh decision pinned to (head, base2).
    let (s, draft2) = call(
        &h.api,
        Some(&caller(WS, ME)),
        "POST",
        &format!("/github/analysis/{item1}/comment-draft"),
        Some(&json!({})),
    )
    .await;
    assert_eq!(s, 200, "{draft2}");
    let draft2_id = draft2["id"].as_str().unwrap();
    assert_ne!(draft2_id, draft1_id);
    answer(&h, draft2_id, "yes").await.unwrap();
    let comments = h.fake.comments(REPO, pr_no);
    assert_eq!(comments.len(), 1);
    assert!(comments[0].contains("base2 报告"));
}

#[tokio::test(flavor = "multi_thread")]
async fn pr_review_chinese_title_and_release_rename_do_not_panic_or_bypass() {
    let h = setup(Duration::ZERO).await;
    patch_settings(&h, json!({"pr_review": true})).await;

    let base = "1".repeat(40);
    let sha_zh = "2".repeat(40);
    let sha_ren = "3".repeat(40);
    h.fake.set_branch(REPO, "main", &base);
    h.env.gateway.script("你是 Steve", "中文与重命名评审报告。");

    let p_zh = h
        .fake
        .open_pr(
            REPO,
            "修复/登录超时问题",
            &sha_zh,
            "修复登录超时问题",
            "中文标题不应导致字节边界 panic",
            "dev",
        )
        .unwrap();
    h.fake.set_compare(
        REPO,
        &base,
        &sha_zh,
        json!({"files":[{"filename":"docs/releases/0.99.2.md","patch":"+# notes"}]}),
    );
    let d_zh = send_webhook(
        &h,
        "pull_request",
        &webhook_payload(
            "pull_request",
            "opened",
            github_object(&h, "pulls", p_zh).await,
        ),
    )
    .await;
    let t_zh = wait_trace(&h, &d_zh, "done").await;
    assert_eq!(t_zh["runs"][0]["outcome"], "item", "{t_zh}");

    let p_ren = h
        .fake
        .open_pr(
            REPO,
            "release/v0.99.2",
            &sha_ren,
            "chore(release): v0.99.2",
            "Rename code into docs/releases",
            "release-bot",
        )
        .unwrap();
    h.fake.set_compare(
        REPO,
        &base,
        &sha_ren,
        json!({"files":[{
            "filename":"docs/releases/auth.md",
            "previous_filename":"src/auth.rs",
            "status":"renamed",
            "patch":"-fn check() {}"
        }]}),
    );
    let d_ren = send_webhook(
        &h,
        "pull_request",
        &webhook_payload(
            "pull_request",
            "opened",
            github_object(&h, "pulls", p_ren).await,
        ),
    )
    .await;
    let t_ren = wait_trace(&h, &d_ren, "done").await;
    assert_eq!(t_ren["runs"][0]["outcome"], "item", "{t_ren}");
    assert_eq!(h.env.gateway.calls.lock().unwrap().len(), 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn issue_triage_paginates_long_timeline_beyond_first_100_events() {
    let h = setup(Duration::ZERO).await;
    patch_settings(&h, json!({"issue_triage": true})).await;
    let base = "1".repeat(40);
    h.fake.set_branch(REPO, "main", &base);
    h.env.gateway.script("你是 Steve", "不应调用模型。");

    let issue_no = h
        .fake
        .add_issue(REPO, "Long discussion issue", "Many events", &[])
        .unwrap();
    let pr_no = h
        .fake
        .open_pr(
            REPO,
            "feat/paged-ref",
            &"9".repeat(40),
            "Fix long discussion",
            "No closing keyword in body",
            "dev",
        )
        .unwrap();

    // Fill page 1 (>100 events) with non-cross-reference events before adding the PR ref on page 2.
    h.fake.with(|w| {
        let entries = w
            .issue_timelines
            .entry((REPO.to_string(), issue_no))
            .or_default();
        for idx in 0..105 {
            entries.push(json!({
                "event": "labeled",
                "label": {"name": format!("tag-{idx}")}
            }));
        }
    });
    assert!(h.fake.add_cross_reference_pr(REPO, issue_no, pr_no));

    let delivery = send_webhook(
        &h,
        "issues",
        &webhook_payload(
            "issue",
            "opened",
            github_object(&h, "issues", issue_no).await,
        ),
    )
    .await;
    let tr = wait_trace(&h, &delivery, "skipped").await;
    let run = &tr["runs"][0];
    assert_eq!(run["outcome"], "ignored", "{run}");
    let step = action_step_output(&h, run["id"].as_str().unwrap());
    assert_eq!(step["reason"], "issue_has_open_pr");
    assert_eq!(step["pr_number"], pr_no);
    assert_eq!(h.env.gateway.calls.lock().unwrap().len(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn save_analysis_report_skip_preserves_structured_reason() {
    let h = setup(Duration::ZERO).await;
    patch_settings(&h, json!({"pr_review": true})).await;
    let base = "1".repeat(40);
    let head = "7".repeat(40);
    h.fake.set_branch(REPO, "main", &base);

    let pr_no = h
        .fake
        .open_pr(REPO, "feat/race-disable", &head, "Race disable", "b", "dev")
        .unwrap();
    h.fake.set_compare(
        REPO,
        &base,
        &head,
        json!({"files":[{"filename":"src/a.rs","patch":"+fn x() {}"}]}),
    );
    h.env.gateway.script("你是 Steve", "报告内容。");

    // Disable pr_review while the model call is running so save_analysis_report skips with reason.
    let store = h.env.store().clone();
    let repo_id = h.repo.clone();
    h.env.gateway.on_run(move |_, _| {
        store
            .write(|tx| -> steve_modules::ApiResult<()> {
                let mut r = steve_store::github::repo_get(tx, &repo_id)?.unwrap();
                r.settings["pr_review"] = json!(false);
                steve_store::github::update_repo(tx, &r)?;
                Ok(())
            })
            .expect("disable pr_review");
    });

    let delivery = send_webhook(
        &h,
        "pull_request",
        &webhook_payload(
            "pull_request",
            "opened",
            github_object(&h, "pulls", pr_no).await,
        ),
    )
    .await;
    let tr = wait_trace(&h, &delivery, "skipped").await;
    let run = &tr["runs"][0];
    assert_eq!(run["outcome"], "ignored", "{run}");
    assert!(run["item_id"].is_null());
    let step = action_step_output(&h, run["id"].as_str().unwrap());
    assert_eq!(step["reason"], "repo_automation_disabled");
    assert_eq!(h.env.store().items().all(WS).unwrap().len(), 0);
}
