//! End-to-end tests for platform-neutral PR/CR review, bounded rework, and gated merge via
//! the `steve-github` hosting plugin (`GitHubHost`) + `FakeGitHub`.

mod support_git_nodes;

use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use serde_json::{Value, json};
use steve_flow::change_request::{
    ChangeRequestHost as _, FOLLOWUP_SOURCE_LABEL, MAX_REWORK_ROUNDS, REVIEW_SOURCE_LABEL,
    REWORK_SOURCE_LABEL,
};
use steve_flow::testkit::{CoreCall as FlowCall, FakeCore};
use steve_flow::{EventSink, FlowCx, FlowSetup, GraphEngine, RawEvent};
use steve_github::change_request::GitHubHost;
use steve_github::fake::{FakeGitHub, defaults};
use steve_github::{GitHub, GitHubEnv, accept, flow, hooks, manifest, repos};
use steve_modules::accounts::connections::{self, Connections, ConnectionsConfig};
use steve_modules::testkit::{ME, TestEnv, WS, call, caller};
use steve_modules::vault::Vault;
use steve_modules::vault::keystore::FileKeyStore;
use steve_store::change_requests::{ChangeRequestStateRow, ChangeRequests};
use steve_store::github::fixtures::{Inspect, Seed};
use steve_store::github::pr_by_number;
use steve_store::{LifecycleWrite, NewBot, NewItem, lifecycle_write_in};
use steve_types::{ChangeRequestStage, ItemPhase, ItemSourceKind};
use tempfile::TempDir;

const ORIGIN: &str = "http://hub.test:8440";
const REPO: &str = defaults::REPO;
const PROJECT: &str = "prj_g";

struct H {
    env: TestEnv,
    _keys: TempDir,
    _work: TempDir,
    gh: GitHub,
    api: Router,
    fake: FakeGitHub,
    flow: Arc<FlowCx>,
    flow_core: Arc<FakeCore>,
    repo_id: String,
    reviewer_bot_id: String,
    main_sha: String,
}

async fn setup(add_reviewer: bool) -> H {
    let fake = FakeGitHub::start().await.expect("fake github");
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

    let keys = tempfile::tempdir().expect("keys");
    let vault = Vault::new(
        env.store().clone(),
        Arc::new(FileKeyStore::open(keys.path()).expect("file keystore")),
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
    let flow = setup
        .change_request_host(Arc::new(GitHubHost::new(gh.clone())))
        .connections(conns.clone())
        .build(env.modules.clone(), Arc::new(GraphEngine));
    slot.expect("slot").bind(&gh);
    gh.set_flow(flow.clone());
    gh.set_event_sink(Arc::new(flow::FlowSink(Arc::new(flow.clone()))));
    gh.set_git_nodes(support_git_nodes::TestGitNodes::new(env.store().clone()));

    let api = manifest::routes(gh.clone())
        .merge(repos::routes(gh.clone()))
        .merge(connections::routes(conns.clone()))
        .merge(steve_flow::api::routes(flow.clone()))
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
            Seed::InsertProjects2.apply(c, &[&PROJECT, &WS, &work.path().display().to_string()])?;
            Seed::InsertBots.apply(c, &[])?;
            Ok(())
        })
        .expect("seed");

    let reviewer_bot_id = if add_reviewer {
        env.store()
            .bots()
            .create(
                WS,
                &NewBot {
                    name: "Reviewer".into(),
                    harness: "codex".into(),
                    role: Some("Independent reviewer".into()),
                    specialties: Some(vec!["pr-review".into()]),
                    enabled: Some(true),
                    ..Default::default()
                },
                ME,
            )
            .expect("create reviewer")
            .expect("reviewer created")
            .id
    } else {
        String::new()
    };

    let me = caller(WS, ME);
    let app = install(&api, &fake).await;
    let (s, v) = call(
        &api,
        Some(&me),
        "POST",
        "/github/repos",
        Some(&json!({
            "connection_id": app,
            "gh_id": defaults::REPO_ID,
            "project_id": PROJECT,
        })),
    )
    .await;
    assert_eq!(s, 200, "{v}");
    gh.settle().await;
    let repo_id = v["id"].as_str().expect("repo_id").to_string();
    assert_eq!(v["settings"]["auto_review_merge"], false);

    let main_sha = fake
        .branches(REPO)
        .get("main")
        .cloned()
        .expect("default main branch");
    fake.set_check(REPO, &main_sha, "CI gate", Some("success"));

    H {
        env,
        _keys: keys,
        _work: work,
        gh,
        api,
        fake,
        flow,
        flow_core,
        repo_id,
        reviewer_bot_id,
        main_sha,
    }
}

async fn nav(r: &Router, who: &steve_modules::Caller, uri: &str) -> (u16, String) {
    use axum::body::Body;
    use axum::http::{Request, header};
    use tower::ServiceExt;

    let mut req = Request::builder()
        .method("GET")
        .uri(uri)
        .body(Body::empty())
        .expect("req");
    req.extensions_mut().insert(who.clone());
    let res = r.clone().oneshot(req).await.expect("oneshot");
    let loc = res
        .headers()
        .get(header::LOCATION)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_string();
    (res.status().as_u16(), loc)
}

async fn install(api: &Router, fake: &FakeGitHub) -> String {
    let me = caller(WS, ME);
    let (s, v) = call(
        api,
        Some(&me),
        "POST",
        "/github/app/manifest",
        Some(&json!({})),
    )
    .await;
    assert_eq!(s, 200, "{v}");
    let state = v["state"].as_str().expect("state");
    let code = fake.manifest_code();
    let (s, _) = nav(
        api,
        &me,
        &format!("/github/app/manifest/callback?code={code}&state={state}"),
    )
    .await;
    assert_eq!(s, 302);
    let (s, _) = nav(
        api,
        &me,
        &format!(
            "/github/app/installed?installation_id={}&setup_action=install",
            defaults::INSTALLATION_ID
        ),
    )
    .await;
    assert_eq!(s, 302);
    let (s, v) = call(api, Some(&me), "GET", "/github", None).await;
    assert_eq!(s, 200, "{v}");
    v["connections"][0]["id"]
        .as_str()
        .expect("conn_id")
        .to_string()
}

async fn enable_auto_review_merge(h: &H, enabled: bool) {
    let me = caller(WS, ME);
    let (s, v) = call(
        &h.api,
        Some(&me),
        "PATCH",
        &format!("/github/repos/{}", h.repo_id),
        Some(&json!({ "settings": { "auto_review_merge": enabled } })),
    )
    .await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(v["settings"]["auto_review_merge"], enabled);
}

fn create_author_item(h: &H, title: &str, branch: &str) -> String {
    let item = h
        .env
        .store()
        .items()
        .create(
            WS,
            &NewItem {
                title: title.into(),
                goal: "Implement feature".into(),
                bot_id: "steve".into(),
                project_id: Some(PROJECT.into()),
                kind: Some("task".into()),
                phase: None,
                source: Some(("对话".into(), ItemSourceKind::Chat)),
                parent: None,
                tags: Vec::new(),
                requested_by: Some(ME.into()),
                title_fallback: false,
                origin: steve_types::ItemOrigin::Requested {
                    by: steve_types::RequestedBy::Member { id: ME.into() },
                },
            },
        )
        .expect("create item")
        .expect("item");
    h.env
        .store()
        .items()
        .patch(
            &item.id,
            &steve_store::ItemPatch {
                branch: Some(Some(branch.into())),
                ..Default::default()
            },
        )
        .expect("patch branch");
    item.id
}

async fn emit_pr_webhook(h: &H, n: u64, action: &str) {
    let conn_id = Inspect::ConnectionsId2
        .read(h.env.store(), &[])
        .expect("conn_id")
        .as_str()
        .expect("id")
        .to_string();
    let conn = h.gh.conn(WS, &conn_id).expect("conn");
    let pr = conn
        .get_if_changed(&format!("/repos/{REPO}/pulls/{n}"), None)
        .await
        .expect("get pull")
        .body;
    let payload = json!({
        "action": action,
        "number": n,
        "pull_request": pr,
        "repository": { "id": defaults::REPO_ID, "full_name": REPO },
        "installation": { "id": defaults::INSTALLATION_ID },
        "sender": { "login": defaults::USER, "type": "User" },
    });
    let d = h
        .fake
        .emit("pull_request", &payload)
        .await
        .expect("emit pr");
    assert_eq!(d.status, 202);
    h.gh.settle().await;
}

async fn emit_check_run_webhook(h: &H, sha: &str, head_branch: &str, name: &str, conclusion: &str) {
    let check_id = h.fake.set_check(REPO, sha, name, Some(conclusion));
    let payload = json!({
        "action": "completed",
        "check_run": {
            "id": check_id,
            "name": name,
            "head_sha": sha,
            "status": "completed",
            "conclusion": conclusion,
            "html_url": format!("https://github.com/{REPO}/runs/{check_id}"),
            "details_url": format!("https://github.com/{REPO}/runs/{check_id}"),
            "started_at": "2026-11-30T00:00:00Z",
            "completed_at": "2026-11-30T00:01:00Z",
            "app": { "slug": "github-actions" },
            "output": { "title": conclusion },
            "check_suite": { "head_branch": head_branch }
        },
        "repository": { "id": defaults::REPO_ID, "full_name": REPO },
        "installation": { "id": defaults::INSTALLATION_ID },
        "sender": { "login": "github-actions[bot]", "type": "Bot" },
    });
    let d = h
        .fake
        .emit("check_run", &payload)
        .await
        .expect("emit check");
    assert_eq!(d.status, 202);
    h.gh.settle().await;
}

fn pr_id(h: &H, n: u64) -> String {
    h.env
        .store()
        .read(|r| pr_by_number(r, &h.repo_id, n as i64))
        .expect("read pr")
        .expect("pr row exists")
        .id
}

fn cr_state(h: &H, cr_id: &str) -> Option<ChangeRequestStateRow> {
    h.env
        .store()
        .read(|r| ChangeRequests(r).get(WS, cr_id))
        .expect("read cr state")
}

async fn wait_cr_state(
    h: &H,
    cr_id: &str,
    label: &str,
    mut pred: impl FnMut(&ChangeRequestStateRow) -> bool,
) -> ChangeRequestStateRow {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(12);
    loop {
        if let Some(st) = cr_state(h, cr_id)
            && pred(&st)
        {
            return st;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for CR {cr_id} -> {label}; last={:?}",
            cr_state(h, cr_id)
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

async fn complete_review_item(h: &H, review_item_id: &str, verdict: Value) {
    let wait_deadline = tokio::time::Instant::now() + Duration::from_secs(12);
    loop {
        let armed = h
            .env
            .store()
            .read(|r| {
                for w in steve_store::FlowWaits(r).matching_event(WS)? {
                    if w.node == "wait_rev"
                        && let Some(run) = steve_store::RunRows(r).get(&w.run)?
                        && run.context["steps"]["start_rev"]["review_item_id"].as_str()
                            == Some(review_item_id)
                    {
                        return Ok::<_, steve_store::StoreError>(true);
                    }
                }
                Ok(false)
            })
            .expect("check wait_rev armed");
        if armed {
            break;
        }
        assert!(
            tokio::time::Instant::now() < wait_deadline,
            "timed out waiting for wait_rev on review item {review_item_id}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    let now = steve_store::now();
    h.env
        .store()
        .write(|w| {
            steve_store::item_delivery::record_payload(
                w,
                review_item_id,
                1,
                "Review finished cleanly.",
                Some(&verdict),
                now,
            )?;
            lifecycle_write_in(
                w,
                review_item_id,
                &LifecycleWrite {
                    phase: ItemPhase::Closed,
                    cycle: 1,
                    delivery_revision: 1,
                    outcome: Some("completed".into()),
                    acceptance: Some("auto".into()),
                    closing: None,
                    closed_at: Some(now),
                    closed_reason: None,
                },
            )?;
            Ok::<_, steve_store::StoreError>(())
        })
        .expect("record review completion");

    let mut ev = RawEvent::new(
        "item",
        "item.done",
        format!("{review_item_id}:done:{now}"),
        now,
        format!("{review_item_id} completed"),
    );
    ev.payload = json!({
        "item_id": review_item_id,
        "status": "done",
    });
    h.flow.ingest(WS, None, ev).await.expect("ingest item.done");
}

#[tokio::test(flavor = "multi_thread")]
async fn pass_merges_head_pinned_and_creates_followup_items_while_should_fix_nonblocking() {
    let h = setup(true).await;
    enable_auto_review_merge(&h, true).await;

    let branch = "steve/st-pass";
    let sha = "1111111111111111111111111111111111111111";
    let origin_item = create_author_item(&h, "Implement feature A", branch);

    let n = h
        .fake
        .open_pr(REPO, branch, sha, "feat: A", &origin_item, defaults::USER)
        .expect("open pr");
    emit_pr_webhook(&h, n, "opened").await;
    let id = pr_id(&h, n);

    emit_check_run_webhook(&h, sha, branch, "CI gate", "success").await;

    let st = wait_cr_state(&h, &id, "Reviewing", |s| {
        s.stage == ChangeRequestStage::Reviewing && s.review_item_id.is_some()
    })
    .await;
    let rev_item_id = st.review_item_id.expect("review item id");
    assert_eq!(
        st.reviewer_bot_id.as_deref(),
        Some(h.reviewer_bot_id.as_str())
    );
    assert_ne!(st.reviewer_bot_id.as_deref(), Some("steve"));
    let rev_item = h.env.store().items().get(&rev_item_id).unwrap().unwrap();
    assert_eq!(rev_item.source.0, REVIEW_SOURCE_LABEL);
    assert_eq!(rev_item.source.1, ItemSourceKind::Workflow);
    assert!(
        h.env
            .store()
            .read(|r| ChangeRequests(r).is_review_item(WS, &rev_item_id))
            .unwrap()
    );
    assert_eq!(rev_item.bot_id.as_deref(), Some(h.reviewer_bot_id.as_str()));

    complete_review_item(
        &h,
        &rev_item_id,
        json!({
            "head_sha": sha,
            "summary": "Core logic looks solid; two non-blocking notes.",
            "findings": [
                { "severity": "should_fix", "title": "Rename helper", "detail": "Clarify name" },
                { "severity": "followup", "title": "Add benchmark", "detail": "Track p95 latency" }
            ],
            "reproduced_checks": ["cargo test"],
            "ui_checked": false
        }),
    )
    .await;

    let merged = wait_cr_state(&h, &id, "Merged", |s| s.stage == ChangeRequestStage::Merged).await;
    assert_eq!(merged.reviewed_head_sha.as_deref(), Some(sha));

    // Verify PR comment + head-pinned merge commit on FakeGitHub.
    let comments = h.fake.comments(REPO, n);
    assert_eq!(comments.len(), 1);
    assert!(comments[0].contains("Review passed"));
    let merge_calls = h
        .fake
        .calls_to("PUT", &format!("/repos/{REPO}/pulls/{n}/merge"));
    assert_eq!(merge_calls.len(), 1);
    assert_eq!(merge_calls[0].body["merge_method"], "merge");
    assert_eq!(merge_calls[0].body["sha"], sha);
    assert!(h.fake.pull(REPO, n).unwrap().merged);

    // Follow-up Steve item automatically created for `followup` finding (and NOT for `should_fix`).
    let all_items = h.env.store().items().all(WS).unwrap();
    let followups: Vec<_> = all_items
        .into_iter()
        .filter(|it| {
            it.source.1 == ItemSourceKind::Workflow && it.source.0 == FOLLOWUP_SOURCE_LABEL
        })
        .collect();
    assert_eq!(followups.len(), 1);
    assert!(followups[0].title.contains("Add benchmark"));

    // Verify HTTP visibility API (`/github/prs/{id}/timeline` + `/github/prs`) exposes stage + timeline.
    let me = caller(WS, ME);
    let (s, tl) = call(
        &h.api,
        Some(&me),
        "GET",
        &format!("/github/prs/{id}/timeline"),
        None,
    )
    .await;
    assert_eq!(s, 200, "{tl}");
    assert_eq!(tl["state"]["stage"], "merged");
    let codes: Vec<&str> = tl["timeline"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|e| e["event_code"].as_str())
        .collect();
    assert!(codes.contains(&"checks_passed_admitted"), "{codes:?}");
    assert!(codes.contains(&"merged"), "{codes:?}");
    assert!(codes.contains(&"followup_items_created"), "{codes:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn fail_reworks_open_origin_item_then_passes_on_new_push() {
    let h = setup(true).await;
    enable_auto_review_merge(&h, true).await;

    let branch = "steve/st-rework-open";
    let sha1 = "2222222222222222222222222222222222222221";
    let origin_item = create_author_item(&h, "Feature B", branch);

    let n = h
        .fake
        .open_pr(REPO, branch, sha1, "feat: B", &origin_item, defaults::USER)
        .unwrap();
    emit_pr_webhook(&h, n, "opened").await;
    let id = pr_id(&h, n);

    emit_check_run_webhook(&h, sha1, branch, "CI gate", "success").await;
    let st1 = wait_cr_state(&h, &id, "Reviewing R1", |s| {
        s.stage == ChangeRequestStage::Reviewing && s.review_item_id.is_some()
    })
    .await;
    let rev1 = st1.review_item_id.clone().unwrap();

    complete_review_item(
        &h,
        &rev1,
        json!({
            "head_sha": sha1,
            "summary": "Found blocking edge case.",
            "findings": [{
                "severity": "blocking",
                "title": "Null panic",
                "detail": "Panics when input empty",
                "reproduced": true
            }]
        }),
    )
    .await;

    let st_rework = wait_cr_state(&h, &id, "Reworking R1", |s| {
        s.stage == ChangeRequestStage::Reworking && s.rework_rounds == 1
    })
    .await;
    assert_eq!(
        st_rework.active_rework_item_id.as_deref(),
        Some(origin_item.as_str())
    );
    assert!(!h.fake.pull(REPO, n).unwrap().merged);

    // Original open item received a supplement round.
    let calls = h.flow_core.calls.lock().unwrap().clone();
    assert!(calls.iter().any(|c| matches!(c, FlowCall::Supplement { item, text } if item == &origin_item && text.contains("Null panic"))));

    // Author pushes new commit -> resets stage -> CI passes -> Round 2 review sees prior comment & approves -> merges!
    let sha2 = "2222222222222222222222222222222222222222";
    h.fake.push_to_pr(REPO, n, sha2);
    emit_pr_webhook(&h, n, "synchronize").await;
    wait_cr_state(&h, &id, "WaitingCi after push", |s| {
        s.stage == ChangeRequestStage::WaitingCi && s.head_sha == sha2
    })
    .await;

    emit_check_run_webhook(&h, sha2, branch, "CI gate", "success").await;
    let st2 = wait_cr_state(&h, &id, "Reviewing R2", |s| {
        s.stage == ChangeRequestStage::Reviewing
            && s.head_sha == sha2
            && s.review_item_id
                .as_deref()
                .is_some_and(|r| r != rev1.as_str())
    })
    .await;
    let rev2 = st2.review_item_id.unwrap();
    let rev2_goals: Vec<String> = h
        .flow_core
        .calls
        .lock()
        .unwrap()
        .iter()
        .filter_map(|c| match c {
            FlowCall::Create(req)
                if req.title.contains(&format!("Review #{n}"))
                    && req.source.1 == ItemSourceKind::Workflow
                    && req.source.0 == REVIEW_SOURCE_LABEL =>
            {
                Some(req.goal.clone())
            }
            _ => None,
        })
        .collect();
    assert_eq!(
        rev2_goals.len(),
        2,
        "expected 2 review dispatches: {rev2_goals:?}"
    );
    assert!(
        rev2_goals[1].contains("Null panic"),
        "Round 2 prompt must include prior PR comment for item-by-item check: {}",
        rev2_goals[1]
    );

    complete_review_item(
        &h,
        &rev2,
        json!({
            "head_sha": sha2,
            "summary": "Fixed verified.",
            "findings": [],
            "prior_items": [{ "item": "Null panic", "status": "fixed", "note": "Verified" }]
        }),
    )
    .await;

    wait_cr_state(&h, &id, "Merged R2", |s| {
        s.stage == ChangeRequestStage::Merged
    })
    .await;
    assert!(h.fake.pull(REPO, n).unwrap().merged);
}

#[tokio::test(flavor = "multi_thread")]
async fn fail_reworks_closed_origin_item_on_same_pr_branch() {
    let h = setup(true).await;
    enable_auto_review_merge(&h, true).await;

    let branch = "steve/st-rework-closed";
    let sha1 = "3333333333333333333333333333333333333331";
    let origin_item = create_author_item(&h, "Feature C", branch);
    let now = steve_store::now();
    h.env
        .store()
        .write(|w| {
            lifecycle_write_in(
                w,
                &origin_item,
                &LifecycleWrite {
                    phase: ItemPhase::Closed,
                    cycle: 1,
                    delivery_revision: 1,
                    outcome: Some("completed".into()),
                    acceptance: Some("auto".into()),
                    closing: None,
                    closed_at: Some(now),
                    closed_reason: None,
                },
            )?;
            Ok::<_, steve_store::StoreError>(())
        })
        .unwrap();

    let n = h
        .fake
        .open_pr(REPO, branch, sha1, "feat: C", &origin_item, defaults::USER)
        .unwrap();
    emit_pr_webhook(&h, n, "opened").await;
    let id = pr_id(&h, n);

    emit_check_run_webhook(&h, sha1, branch, "CI gate", "success").await;
    let st1 = wait_cr_state(&h, &id, "Reviewing closed origin", |s| {
        s.stage == ChangeRequestStage::Reviewing && s.review_item_id.is_some()
    })
    .await;
    complete_review_item(
        &h,
        &st1.review_item_id.unwrap(),
        json!({
            "head_sha": sha1,
            "summary": "Need fix on closed origin",
            "findings": [{ "severity": "blocking", "title": "Fix race", "detail": "Atomic update needed" }]
        }),
    )
    .await;

    let st_rw = wait_cr_state(&h, &id, "Reworking closed origin", |s| {
        s.stage == ChangeRequestStage::Reworking && s.rework_rounds == 1
    })
    .await;
    let rw_id = st_rw.active_rework_item_id.expect("new rework item");
    assert_ne!(rw_id, origin_item);
    let rw_item = h.env.store().items().get(&rw_id).unwrap().unwrap();
    assert_eq!(rw_item.source.0, REWORK_SOURCE_LABEL);
    assert_eq!(rw_item.source.1, ItemSourceKind::Workflow);
    assert_eq!(rw_item.branch.as_deref(), Some(branch));
    assert_eq!(rw_item.bot_id.as_deref(), Some("steve"));
}

#[tokio::test(flavor = "multi_thread")]
async fn rework_exceeding_3_rounds_escalates_with_owner_decision_card() {
    let h = setup(true).await;
    enable_auto_review_merge(&h, true).await;

    let branch = "steve/st-cap";
    let origin_item = create_author_item(&h, "Complex PR", branch);
    let sha0 = "4444444444444444444444444444444444444440";
    let n = h
        .fake
        .open_pr(REPO, branch, sha0, "feat: D", &origin_item, defaults::USER)
        .unwrap();
    emit_pr_webhook(&h, n, "opened").await;
    let id = pr_id(&h, n);

    for round in 1..=(MAX_REWORK_ROUNDS + 1) {
        let sha = format!("444444444444444444444444444444444444444{round}");
        h.fake.push_to_pr(REPO, n, &sha);
        emit_pr_webhook(&h, n, "synchronize").await;
        emit_check_run_webhook(&h, &sha, branch, "CI gate", "success").await;

        let st = wait_cr_state(&h, &id, &format!("Reviewing head {round}"), |s| {
            s.stage == ChangeRequestStage::Reviewing
                && s.head_sha == sha
                && s.review_item_id.is_some()
        })
        .await;
        complete_review_item(
            &h,
            &st.review_item_id.unwrap(),
            json!({
                "head_sha": sha,
                "summary": format!("Round {round} blocking"),
                "findings": [{ "severity": "blocking", "title": "Still failing", "detail": "Fix incomplete" }]
            }),
        )
        .await;

        if round <= MAX_REWORK_ROUNDS {
            wait_cr_state(&h, &id, &format!("Reworking {round}"), |s| {
                s.stage == ChangeRequestStage::Reworking && s.rework_rounds == round
            })
            .await;
        } else {
            wait_cr_state(&h, &id, "Escalated >=3", |s| {
                s.stage == ChangeRequestStage::Escalated && s.rework_rounds == MAX_REWORK_ROUNDS
            })
            .await;
        }
    }

    let open = h.env.store().decisions().open(WS).unwrap();
    assert!(
        open.iter()
            .any(|d| d.subject_type == "change_request" && d.subject_id.contains(&id)),
        "expected owner escalation decision card, got: {open:?}"
    );
    assert!(!h.fake.pull(REPO, n).unwrap().merged);
}

#[tokio::test(flavor = "multi_thread")]
async fn dedupes_same_head_and_enforces_independent_reviewer() {
    // 1. Same (cr_id, head_sha) dedupe across repeated check events.
    let h = setup(true).await;
    enable_auto_review_merge(&h, true).await;
    let branch = "steve/st-dedupe";
    let sha = "5555555555555555555555555555555555555555";
    let origin = create_author_item(&h, "Dedupe check", branch);
    let n = h
        .fake
        .open_pr(REPO, branch, sha, "feat: dedupe", &origin, defaults::USER)
        .unwrap();
    emit_pr_webhook(&h, n, "opened").await;
    let id = pr_id(&h, n);

    emit_check_run_webhook(&h, sha, branch, "CI gate", "success").await;
    wait_cr_state(&h, &id, "Reviewing once", |s| {
        s.stage == ChangeRequestStage::Reviewing && s.review_item_id.is_some()
    })
    .await;
    // Second green check on same head (e.g. second workflow check run): must NOT spawn another review item.
    emit_check_run_webhook(&h, sha, branch, "Lint gate", "success").await;
    tokio::time::sleep(Duration::from_millis(120)).await;
    let review_items: Vec<_> = h
        .env
        .store()
        .items()
        .all(WS)
        .unwrap()
        .into_iter()
        .filter(|it| it.source.1 == ItemSourceKind::Workflow && it.source.0 == REVIEW_SOURCE_LABEL)
        .collect();
    assert_eq!(review_items.len(), 1);

    // 2. When no independent Bot exists (only author "steve"), escalate without self-review!
    let h2 = setup(false).await;
    enable_auto_review_merge(&h2, true).await;
    let origin2 = create_author_item(&h2, "Single bot PR", branch);
    let n2 = h2
        .fake
        .open_pr(
            REPO,
            branch,
            sha,
            "feat: only author",
            &origin2,
            defaults::USER,
        )
        .unwrap();
    emit_pr_webhook(&h2, n2, "opened").await;
    let id2 = pr_id(&h2, n2);
    emit_check_run_webhook(&h2, sha, branch, "CI gate", "success").await;
    wait_cr_state(&h2, &id2, "Escalated no independent reviewer", |s| {
        s.stage == ChangeRequestStage::Escalated
    })
    .await;
    let reviews2: Vec<_> = h2
        .env
        .store()
        .items()
        .all(WS)
        .unwrap()
        .into_iter()
        .filter(|it| it.source.1 == ItemSourceKind::Workflow && it.source.0 == REVIEW_SOURCE_LABEL)
        .collect();
    assert!(reviews2.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn external_non_steve_pr_comments_only_without_merging_or_reworking() {
    let h = setup(true).await;
    enable_auto_review_merge(&h, true).await;

    // 1. Default fail-closed: fork PR and external non-Steve PR (even when spoofing `<item-id>` in
    //    PR title) must never be admitted for review or merged when `allow_external_pr_review` is off.
    let origin = create_author_item(&h, "Target item", "steve/real-branch");
    let fork_sha = "6666666666666666666666666666666666666661";
    let n_fork = h
        .fake
        .open_fork_pr(
            REPO,
            "steve/real-branch",
            fork_sha,
            &format!("Hijack {origin}"),
            &origin,
            "external-contributor",
            "NONE",
        )
        .unwrap();
    emit_pr_webhook(&h, n_fork, "opened").await;
    emit_check_run_webhook(&h, fork_sha, "steve/real-branch", "CI gate", "success").await;

    let ref_sha = "6666666666666666666666666666666666666662";
    let n_ref = h
        .fake
        .open_pr(
            REPO,
            "contrib/ref-spoof",
            ref_sha,
            &format!("Ref spoof {origin}"),
            &origin,
            "external-contributor",
        )
        .unwrap();
    h.fake.set_author_association(REPO, n_ref, "MEMBER");
    emit_pr_webhook(&h, n_ref, "opened").await;
    emit_check_run_webhook(&h, ref_sha, "contrib/ref-spoof", "CI gate", "success").await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    let id_fork = pr_id(&h, n_fork);
    let id_ref = pr_id(&h, n_ref);
    assert!(
        cr_state(&h, &id_fork).is_none_or(|s| s.stage == ChangeRequestStage::WaitingCi),
        "fork PR must not start review by default"
    );
    assert!(
        cr_state(&h, &id_ref).is_none_or(|s| s.stage == ChangeRequestStage::WaitingCi),
        "ref-spoofed external PR must not start review by default"
    );

    // 2. Opt in `allow_external_pr_review`: untrusted CONTRIBUTOR still skipped, while same-repo
    //    MEMBER external PR receives comment-only review (never merged or reworked).
    let me = caller(WS, ME);
    let (s_allow, v_allow) = call(
        &h.api,
        Some(&me),
        "PATCH",
        &format!("/github/repos/{}", h.repo_id),
        Some(&json!({ "settings": { "allow_external_pr_review": true } })),
    )
    .await;
    assert_eq!(s_allow, 200, "{v_allow}");

    let contrib_sha = "6666666666666666666666666666666666666663";
    let n_contrib = h
        .fake
        .open_pr(
            REPO,
            "contrib/untrusted",
            contrib_sha,
            "External contributor PR",
            "Change",
            "random-user",
        )
        .unwrap();
    h.fake
        .set_author_association(REPO, n_contrib, "CONTRIBUTOR");
    emit_pr_webhook(&h, n_contrib, "opened").await;
    emit_check_run_webhook(&h, contrib_sha, "contrib/untrusted", "CI gate", "success").await;
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert!(
        cr_state(&h, &pr_id(&h, n_contrib))
            .is_none_or(|s| s.stage == ChangeRequestStage::WaitingCi),
        "non-maintainer external PR must be skipped even when allow_external_pr_review=true"
    );

    let sha = "6666666666666666666666666666666666666666";
    let n = h
        .fake
        .open_pr(
            REPO,
            "contrib/fix",
            sha,
            "External PR",
            "Clean fix",
            "repo-maintainer",
        )
        .unwrap();
    h.fake.set_author_association(REPO, n, "MEMBER");
    emit_pr_webhook(&h, n, "opened").await;
    let id = pr_id(&h, n);
    emit_check_run_webhook(&h, sha, "contrib/fix", "CI gate", "success").await;

    let st = wait_cr_state(&h, &id, "Reviewing external PR", |s| {
        s.stage == ChangeRequestStage::Reviewing && s.review_item_id.is_some()
    })
    .await;
    // Even if `change_request_states.origin_item_id` were pre-populated, `CollectVerdictAction`
    // must recompute `is_steve_pr` from live PR + trusted link source instead of trusting the cache.
    h.env
        .store()
        .write::<_, steve_store::StoreError>(|w| {
            steve_store::change_requests::ChangeRequests(w).ensure_waiting_ci(
                WS,
                "github",
                &h.repo_id,
                &id,
                n as i64,
                sha,
                Some("ST-poisoned"),
                steve_store::now(),
            )
        })
        .unwrap();
    assert_eq!(
        cr_state(&h, &id).unwrap().origin_item_id.as_deref(),
        Some("ST-poisoned")
    );
    complete_review_item(
        &h,
        &st.review_item_id.unwrap(),
        json!({ "head_sha": sha, "summary": "Looks good!", "findings": [] }),
    )
    .await;

    wait_cr_state(&h, &id, "Commented external PR", |s| {
        s.stage == ChangeRequestStage::Commented
    })
    .await;
    assert_eq!(h.fake.comments(REPO, n).len(), 1);
    assert!(h.fake.comments(REPO, n)[0].contains("external PR: comment-only"));
    assert!(
        h.fake
            .calls_to("PUT", &format!("/repos/{REPO}/pulls/{n}/merge"))
            .is_empty()
    );
    assert!(!h.fake.pull(REPO, n).unwrap().merged);
    assert!(
        h.env
            .store()
            .items()
            .all(WS)
            .unwrap()
            .into_iter()
            .all(|it| it.source.0 != REWORK_SOURCE_LABEL)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn behind_main_updates_branch_and_waits_before_merging() {
    let h = setup(true).await;
    enable_auto_review_merge(&h, true).await;

    let branch = "steve/st-behind";
    let sha1 = "7777777777777777777777777777777777777771";
    let origin = create_author_item(&h, "Behind main", branch);
    let n = h
        .fake
        .open_pr(REPO, branch, sha1, "feat: behind", &origin, defaults::USER)
        .unwrap();
    h.fake.set_behind_by(REPO, "main", sha1, 2, &["src/lib.rs"]);
    emit_pr_webhook(&h, n, "opened").await;
    let id = pr_id(&h, n);

    emit_check_run_webhook(&h, sha1, branch, "CI gate", "success").await;
    let st1 = wait_cr_state(&h, &id, "Reviewing stale head", |s| {
        s.stage == ChangeRequestStage::Reviewing && s.review_item_id.is_some()
    })
    .await;
    let rev1_id = st1.review_item_id.unwrap();
    complete_review_item(
        &h,
        &rev1_id,
        json!({ "head_sha": sha1, "summary": "LGTM", "findings": [] }),
    )
    .await;

    wait_cr_state(&h, &id, "UpdatingBranch", |s| {
        s.stage == ChangeRequestStage::UpdatingBranch
    })
    .await;
    assert!(
        h.fake
            .calls_to("PUT", &format!("/repos/{REPO}/pulls/{n}/update-branch"))
            .len()
            == 1
    );
    assert!(
        h.fake
            .calls_to("PUT", &format!("/repos/{REPO}/pulls/{n}/merge"))
            .is_empty()
    );

    // FakeGitHub moved PR head to the new merge commit on `update-branch`; emit synchronize + green CI.
    let updated_sha = h.fake.pull(REPO, n).unwrap().head_sha;
    assert_ne!(updated_sha, sha1);
    emit_pr_webhook(&h, n, "synchronize").await;
    emit_check_run_webhook(&h, &updated_sha, branch, "CI gate", "success").await;

    let st2 = wait_cr_state(&h, &id, "Reviewing updated head", |s| {
        s.stage == ChangeRequestStage::Reviewing
            && s.head_sha == updated_sha
            && s.review_item_id.as_deref().is_some_and(|r| r != rev1_id)
    })
    .await;
    complete_review_item(
        &h,
        &st2.review_item_id.unwrap(),
        json!({ "head_sha": updated_sha, "summary": "Verified after main merge", "findings": [] }),
    )
    .await;

    wait_cr_state(&h, &id, "Merged after update", |s| {
        s.stage == ChangeRequestStage::Merged
    })
    .await;
    assert!(h.fake.pull(REPO, n).unwrap().merged);
}

#[tokio::test(flavor = "multi_thread")]
async fn blocks_merge_on_unhealthy_main_ci_and_migration_lock_collision() {
    // 1. Unhealthy main CI blocks merge -> Escalated.
    let h = setup(true).await;
    enable_auto_review_merge(&h, true).await;
    h.fake
        .set_check(REPO, &h.main_sha, "CI gate", Some("failure"));

    let branch = "steve/st-main-red";
    let sha = "8888888888888888888888888888888888888881";
    let origin = create_author_item(&h, "Main red gate", branch);
    let n = h
        .fake
        .open_pr(REPO, branch, sha, "feat: main red", &origin, defaults::USER)
        .unwrap();
    emit_pr_webhook(&h, n, "opened").await;
    let id = pr_id(&h, n);
    emit_check_run_webhook(&h, sha, branch, "CI gate", "success").await;
    let st = wait_cr_state(&h, &id, "Reviewing main red", |s| {
        s.stage == ChangeRequestStage::Reviewing && s.review_item_id.is_some()
    })
    .await;
    complete_review_item(
        &h,
        &st.review_item_id.unwrap(),
        json!({ "head_sha": sha, "summary": "PR clean", "findings": [] }),
    )
    .await;
    wait_cr_state(&h, &id, "Escalated main red", |s| {
        s.stage == ChangeRequestStage::Escalated
    })
    .await;
    assert!(
        h.fake
            .calls_to("PUT", &format!("/repos/{REPO}/pulls/{n}/merge"))
            .is_empty()
    );

    // 2. Migration LOCK collision -> blocks merge & dispatches rework!
    let h2 = setup(true).await;
    enable_auto_review_merge(&h2, true).await;
    let lock_sha = "8888888888888888888888888888888888888882";
    let lock_branch = "steve/st-lock";
    let origin2 = create_author_item(&h2, "LOCK collision", lock_branch);
    let n2 = h2
        .fake
        .open_pr(
            REPO,
            lock_branch,
            lock_sha,
            "feat: migration",
            &origin2,
            defaults::USER,
        )
        .unwrap();
    let agents_md = "```steve-pre-merge\n[{\"kind\":\"monotonic_lock_file\",\"name\":\"migration_lock\",\"path\":\"migrations/LOCK\",\"line_regex\":\"^(\\\\d+)\\\\.sql\\\\b\"}]\n```\n";
    h2.fake.set_repo_file(REPO, "main", "AGENTS.md", agents_md);
    // PR modifying/deleting AGENTS.md at its head must not bypass target-branch pre-merge gates (P0-2).
    h2.fake.set_repo_file(REPO, lock_sha, "AGENTS.md", "");
    h2.fake.set_repo_file(
        REPO,
        "main",
        "migrations/LOCK",
        "153.sql a\n154.sql merged_other\n",
    );
    h2.fake.set_repo_file(
        REPO,
        lock_sha,
        "migrations/LOCK",
        "153.sql a\n154.sql my_branch\n",
    );
    h2.fake
        .set_behind_by(REPO, "main", lock_sha, 0, &["migrations/LOCK"]);
    emit_pr_webhook(&h2, n2, "opened").await;
    let id2 = pr_id(&h2, n2);
    emit_check_run_webhook(&h2, lock_sha, lock_branch, "CI gate", "success").await;
    let st2 = wait_cr_state(&h2, &id2, "Reviewing LOCK collision", |s| {
        s.stage == ChangeRequestStage::Reviewing && s.review_item_id.is_some()
    })
    .await;
    complete_review_item(
        &h2,
        &st2.review_item_id.unwrap(),
        json!({ "head_sha": lock_sha, "summary": "Code ok", "findings": [] }),
    )
    .await;
    let rw = wait_cr_state(&h2, &id2, "Reworking LOCK collision", |s| {
        s.stage == ChangeRequestStage::Reworking && s.rework_rounds == 1
    })
    .await;
    assert!(rw.active_rework_item_id.is_some());
    assert!(
        h2.fake
            .calls_to("PUT", &format!("/repos/{REPO}/pulls/{n2}/merge"))
            .is_empty()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn switches_off_and_draft_to_ready_gates() {
    let h = setup(true).await;
    // Pre-create author items before FakeCore dispatches review items (FakeCore fixture omits counter bump).
    let origin = create_author_item(&h, "Switch off PR", "steve/st-off");
    let origin2 = create_author_item(&h, "Draft PR", "steve/st-draft");
    let origin3 = create_author_item(&h, "Flow off PR", "steve/st-flow-off");

    // Switch OFF: CI passes on ready PR -> no CR tracking / review dispatched.
    let sha_off = "9999999999999999999999999999999999999991";
    let n1 = h
        .fake
        .open_pr(
            REPO,
            "steve/st-off",
            sha_off,
            "feat: off",
            &origin,
            defaults::USER,
        )
        .unwrap();
    emit_pr_webhook(&h, n1, "opened").await;
    let id1 = pr_id(&h, n1);
    emit_check_run_webhook(&h, sha_off, "steve/st-off", "CI gate", "success").await;
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert!(cr_state(&h, &id1).is_none());

    // Switch ON, Draft PR with green CI -> ignored until marked ready!
    enable_auto_review_merge(&h, true).await;
    let sha_draft = "9999999999999999999999999999999999999992";
    let n2 = h
        .fake
        .open_pr(
            REPO,
            "steve/st-draft",
            sha_draft,
            "feat: draft",
            &origin2,
            defaults::USER,
        )
        .unwrap();
    h.fake.with(|w| {
        if let Some(p) = w
            .pulls
            .iter_mut()
            .find(|p| p.repo == REPO && p.number == n2)
        {
            p.draft = true;
        }
    });
    emit_pr_webhook(&h, n2, "opened").await;
    let id2 = pr_id(&h, n2);
    emit_check_run_webhook(&h, sha_draft, "steve/st-draft", "CI gate", "success").await;
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert!(cr_state(&h, &id2).is_none());

    // Mark ready_for_review (`draft = false`) -> existing green CI triggers review immediately!
    h.fake.with(|w| {
        if let Some(p) = w
            .pulls
            .iter_mut()
            .find(|p| p.repo == REPO && p.number == n2)
        {
            p.draft = false;
        }
    });
    emit_pr_webhook(&h, n2, "ready_for_review").await;
    wait_cr_state(&h, &id2, "Reviewing after ready_for_review", |s| {
        s.stage == ChangeRequestStage::Reviewing && s.head_sha == sha_draft
    })
    .await;

    // Toggle global flow (`PR 自动评审与合并`) OFF via `/flows/{id}` -> third PR does not trigger!
    let me = caller(WS, ME);
    let (s, flows) = call(&h.api, Some(&me), "GET", "/flows?kind=flow", None).await;
    assert_eq!(s, 200);
    let flow_id = flows
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["origin"] == flow::REVIEW_MERGE_FLOW)
        .expect("installed plugin review merge flow")["id"]
        .as_str()
        .unwrap()
        .to_string();
    let (s, _) = call(
        &h.api,
        Some(&me),
        "PATCH",
        &format!("/flows/{flow_id}"),
        Some(&json!({ "enabled": false })),
    )
    .await;
    assert_eq!(s, 200);

    let sha3 = "9999999999999999999999999999999999999993";
    let n3 = h
        .fake
        .open_pr(
            REPO,
            "steve/st-flow-off",
            sha3,
            "feat: flow off",
            &origin3,
            defaults::USER,
        )
        .unwrap();
    emit_pr_webhook(&h, n3, "opened").await;
    let id3 = pr_id(&h, n3);
    emit_check_run_webhook(&h, sha3, "steve/st-flow-off", "CI gate", "success").await;
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert!(cr_state(&h, &id3).is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn collect_verdict_transient_error_releases_in_flight_head_and_allows_retry() {
    let h = setup(true).await;
    enable_auto_review_merge(&h, true).await;

    let branch = "steve/st-collect-retry";
    let sha = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let origin = create_author_item(&h, "Retry collect verdict", branch);
    let n = h
        .fake
        .open_pr(
            REPO,
            branch,
            sha,
            "feat: retry collect",
            &origin,
            defaults::USER,
        )
        .unwrap();
    emit_pr_webhook(&h, n, "opened").await;
    let id = pr_id(&h, n);
    emit_check_run_webhook(&h, sha, branch, "CI gate", "success").await;

    let st = wait_cr_state(&h, &id, "Reviewing before transient error", |s| {
        s.stage == ChangeRequestStage::Reviewing && s.review_item_id.is_some()
    })
    .await;
    let rev1 = st.review_item_id.unwrap();

    // Inject transient 500 on live PR fetch during `CollectVerdictAction`.
    h.fake.fail_next_on(
        &format!("/repos/{REPO}/pulls/{n}"),
        steve_github::fake::Fault::Status {
            status: 500,
            message: "transient".into(),
        },
    );
    complete_review_item(
        &h,
        &rev1,
        json!({ "head_sha": sha, "summary": "LGTM", "findings": [] }),
    )
    .await;

    let released = wait_cr_state(&h, &id, "WaitingCi released after transient fail", |s| {
        s.stage == ChangeRequestStage::WaitingCi
            && s.in_flight_head_sha.is_none()
            && s.last_error.is_some()
    })
    .await;
    assert_eq!(released.in_flight_head_sha, None);

    // Confirm the same commit SHA can be re-admitted cleanly once checks report again.
    let mut retry_ev = RawEvent::new(
        "github",
        "github.check_passed",
        format!("retry-check:{id}:{sha}"),
        steve_store::now(),
        format!("PR #{n} retry checks"),
    );
    retry_ev.also = vec![steve_flow::change_request::CHECKS_PASSED.into()];
    retry_ev.payload = json!({
        "platform": "github",
        "cr_id": id,
        "repo_id": h.repo_id,
        "repo_name": REPO,
        "number": n as i64,
        "title": "feat: retry collect",
        "url": format!("https://github.com/{REPO}/pull/{n}"),
        "head_sha": sha,
        "head_branch": branch,
        "base_branch": "main",
        "default_branch": "main",
        "is_draft": false,
        "ci_state": "passed",
        "origin_item_id": origin,
    });
    h.flow
        .ingest(WS, None, retry_ev)
        .await
        .expect("re-ingest checks passed");

    let readmitted = wait_cr_state(&h, &id, "Re-admitted after transient failure", |s| {
        s.stage == ChangeRequestStage::Reviewing
            && s.review_item_id
                .as_deref()
                .is_some_and(|r| r != rev1.as_str())
    })
    .await;
    assert_eq!(readmitted.in_flight_head_sha.as_deref(), Some(sha));
}

#[tokio::test(flavor = "multi_thread")]
async fn rework_action_falls_back_to_new_item_when_supplement_returns_item_closed() {
    struct RaceCloseCore(Arc<FakeCore>);

    #[async_trait::async_trait]
    impl steve_flow::Core for RaceCloseCore {
        fn can_run(
            &self,
            store: &steve_store::Store,
            ws: &str,
            requester: Option<&str>,
            bot: &str,
        ) -> Result<(), String> {
            self.0.can_run(store, ws, requester, bot)
        }
        async fn create_item(&self, req: steve_flow::ItemRequest) -> Result<String, String> {
            self.0.create_item(req).await
        }
        async fn submit_item_candidate(
            &self,
            req: steve_flow::ItemCandidateRequest,
        ) -> Result<steve_types::IntakeOutcome, String> {
            self.0.submit_item_candidate(req).await
        }
        async fn pause_item(&self, ws: &str, item_id: &str) -> Result<(), String> {
            self.0.pause_item(ws, item_id).await
        }
        async fn resume_item(&self, ws: &str, item_id: &str) -> Result<(), String> {
            self.0.resume_item(ws, item_id).await
        }
        async fn digest_text(&self, ws: &str) -> Result<String, String> {
            self.0.digest_text(ws).await
        }
        async fn supplement(
            &self,
            _ws: &str,
            _item_id: &str,
            _text: &str,
            _mode: &str,
        ) -> Result<(), steve_flow::SupplementError> {
            Err(steve_flow::SupplementError::ItemClosed(
                "item closed concurrently".into(),
            ))
        }
        async fn item_info(
            &self,
            ws: &str,
            item_id: &str,
        ) -> Result<Option<steve_flow::ItemSummary>, String> {
            self.0.item_info(ws, item_id).await
        }
        async fn open_escalation_decision(
            &self,
            req: steve_flow::EscalationDecisionRequest,
        ) -> Result<String, String> {
            self.0.open_escalation_decision(req).await
        }
        async fn start_scope_session(
            &self,
            req: steve_flow::ScopeSessionRequest,
        ) -> Result<String, steve_flow::ScopeSessionError> {
            self.0.start_scope_session(req).await
        }
        async fn send_scope_session_message(
            &self,
            ws: &str,
            session_id: &str,
            text: &str,
            actor: &str,
        ) -> Result<(), steve_flow::ScopeSessionError> {
            self.0
                .send_scope_session_message(ws, session_id, text, actor)
                .await
        }
        async fn end_scope_session(
            &self,
            ws: &str,
            session_id: &str,
        ) -> Result<(), steve_flow::ScopeSessionError> {
            self.0.end_scope_session(ws, session_id).await
        }
        async fn spawn_scope_item_task(
            &self,
            req: steve_flow::SpawnScopeItemTask,
        ) -> Result<steve_flow::ScopeTaskCreated, steve_types::ScopeTaskError> {
            self.0.spawn_scope_item_task(req).await
        }
        async fn drop_item(
            &self,
            ws: &str,
            item_id: &str,
            actor: &str,
        ) -> Result<(), steve_types::ScopeTaskError> {
            self.0.drop_item(ws, item_id, actor).await
        }
        async fn route_scope_turn(
            &self,
            req: steve_flow::ScopeRouteRequest,
        ) -> Result<steve_flow::ScopeRouteOutcome, steve_flow::ScopeRouteError> {
            self.0.route_scope_turn(req).await
        }
    }

    let fake = FakeGitHub::start().await.expect("fake github");
    let work = tempfile::tempdir().expect("work");
    let fake_core = Arc::new(FakeCore::default());
    let race_core: Arc<dyn steve_flow::Core> = Arc::new(RaceCloseCore(fake_core.clone()));
    let flow_setup = FlowSetup::new(race_core)
        .item_finder(flow::BY, Arc::new(flow::GhPrFinder))
        .action(Arc::new(flow::GhItemLink));
    let mut slot = None;
    let env = TestEnv::new(|r| {
        connections::register(r);
        flow_setup.register(r);
        slot = Some(accept::register(r));
    });
    *fake_core.store.lock().expect("lock") = Some(env.store().clone());

    let keys = tempfile::tempdir().expect("keys");
    let vault = Vault::new(
        env.store().clone(),
        Arc::new(FileKeyStore::open(keys.path()).expect("file keystore")),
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
    let flow_cx = flow_setup
        .change_request_host(Arc::new(GitHubHost::new(gh.clone())))
        .connections(conns.clone())
        .build(env.modules.clone(), Arc::new(GraphEngine));
    slot.expect("slot").bind(&gh);
    gh.set_flow(flow_cx.clone());
    gh.set_event_sink(Arc::new(flow::FlowSink(Arc::new(flow_cx.clone()))));
    gh.set_git_nodes(support_git_nodes::TestGitNodes::new(env.store().clone()));

    let api = manifest::routes(gh.clone())
        .merge(repos::routes(gh.clone()))
        .merge(connections::routes(conns.clone()))
        .merge(steve_flow::api::routes(flow_cx.clone()))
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
            Seed::InsertProjects2.apply(c, &[&PROJECT, &WS, &work.path().display().to_string()])?;
            Seed::InsertBots.apply(c, &[])?;
            Ok(())
        })
        .expect("seed");
    let reviewer_bot_id = env
        .store()
        .bots()
        .create(
            WS,
            &NewBot {
                name: "Reviewer".into(),
                harness: "codex".into(),
                role: Some("Independent reviewer".into()),
                specialties: Some(vec!["pr-review".into()]),
                enabled: Some(true),
                ..Default::default()
            },
            ME,
        )
        .unwrap()
        .unwrap()
        .id;

    let me = caller(WS, ME);
    let app = install(&api, &fake).await;
    let (s, v) = call(
        &api,
        Some(&me),
        "POST",
        "/github/repos",
        Some(&json!({ "connection_id": app, "gh_id": defaults::REPO_ID, "project_id": PROJECT })),
    )
    .await;
    assert_eq!(s, 200, "{v}");
    gh.settle().await;
    let repo_id = v["id"].as_str().unwrap().to_string();
    let main_sha = fake.branches(REPO).get("main").cloned().unwrap();
    fake.set_check(REPO, &main_sha, "CI gate", Some("success"));

    let h = H {
        env,
        _keys: keys,
        _work: work,
        gh,
        api,
        fake,
        flow: flow_cx,
        flow_core: fake_core,
        repo_id,
        reviewer_bot_id,
        main_sha,
    };
    enable_auto_review_merge(&h, true).await;

    let branch = "steve/st-race-close";
    let sha = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    let origin_item = create_author_item(&h, "Race close item", branch);
    let n = h
        .fake
        .open_pr(
            REPO,
            branch,
            sha,
            "feat: race close",
            &origin_item,
            defaults::USER,
        )
        .unwrap();
    emit_pr_webhook(&h, n, "opened").await;
    let id = pr_id(&h, n);
    emit_check_run_webhook(&h, sha, branch, "CI gate", "success").await;

    let st = wait_cr_state(&h, &id, "Reviewing race", |s| {
        s.stage == ChangeRequestStage::Reviewing && s.review_item_id.is_some()
    })
    .await;
    complete_review_item(
        &h,
        &st.review_item_id.unwrap(),
        json!({
            "head_sha": sha,
            "summary": "Needs fix",
            "findings": [{ "severity": "blocking", "title": "Fix bug", "detail": "Race bug" }]
        }),
    )
    .await;

    let st_rw = wait_cr_state(&h, &id, "Reworking via fallback item", |s| {
        s.stage == ChangeRequestStage::Reworking && s.rework_rounds == 1
    })
    .await;
    let rw_id = st_rw.active_rework_item_id.expect("new rework item");
    assert_ne!(rw_id, origin_item);
    let rw_item = h.env.store().items().get(&rw_id).unwrap().unwrap();
    assert_eq!(rw_item.source.0, REWORK_SOURCE_LABEL);
    assert_eq!(rw_item.source.1, ItemSourceKind::Workflow);
    assert_eq!(rw_item.branch.as_deref(), Some(branch));
}

#[tokio::test(flavor = "multi_thread")]
async fn escalation_decision_retry_resets_state_to_waiting_ci() {
    let h = setup(false).await;
    enable_auto_review_merge(&h, true).await;

    let branch = "steve/st-dec-retry";
    let sha = "cccccccccccccccccccccccccccccccccccccccc";
    let origin = create_author_item(&h, "Decision retry PR", branch);
    let n = h
        .fake
        .open_pr(
            REPO,
            branch,
            sha,
            "feat: retry decision",
            &origin,
            defaults::USER,
        )
        .unwrap();
    emit_pr_webhook(&h, n, "opened").await;
    let id = pr_id(&h, n);
    emit_check_run_webhook(&h, sha, branch, "CI gate", "success").await;

    wait_cr_state(&h, &id, "Escalated no reviewer", |s| {
        s.stage == ChangeRequestStage::Escalated
    })
    .await;

    let dec = {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(12);
        loop {
            let open = h.env.store().decisions().open(WS).unwrap();
            if let Some(d) = open
                .into_iter()
                .find(|d| d.subject_type == "change_request" && d.subject_id.starts_with(&id))
            {
                break d;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for change_request escalation decision"
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    };
    let me = caller(WS, ME);
    // Stale-SHA change_request card must conflict cleanly (409) without resetting newer head.
    let d_stale = h
        .env
        .store()
        .write::<_, steve_store::StoreError>(|tx| {
            steve_store::DecisionRows(tx).open(&steve_store::NewDecision {
                workspace_id: WS.into(),
                kind: "confirm".into(),
                subject_type: "change_request".into(),
                subject_id: format!("{id}:old_deadbeef"),
                question: "Stale card".into(),
                options: Some(vec!["retry".into(), "close".into()]),
                requested_by: "steve".into(),
                ..Default::default()
            })
        })
        .unwrap();
    let stale_err = steve_modules::decisions::resolve(
        &h.env.modules,
        &me,
        &d_stale.id,
        d_stale.revision,
        "retry",
        "",
    )
    .unwrap_err();
    assert_eq!(stale_err.status(), 409, "{stale_err}");

    steve_modules::decisions::resolve(&h.env.modules, &me, &dec.id, dec.revision, "retry", "")
        .expect("resolve retry decision");
    let undo_err = steve_modules::decisions::undo(&h.env.modules, &dec.id, ME, |_| true)
        .expect("change_request handler registered")
        .unwrap_err();
    assert_eq!(undo_err.status(), 400, "undo must be refused: {undo_err}");

    let reset = cr_state(&h, &id).expect("cr state");
    assert_eq!(reset.stage, ChangeRequestStage::WaitingCi);
    assert_eq!(reset.rework_rounds, 0);
    assert_eq!(reset.in_flight_head_sha, None);

    // Resolving "retry" queues a RetryChangeRequest followup; add a reviewer and drain followups
    // to verify the pipeline actually re-triggers review on the current head.
    h.env
        .store()
        .bots()
        .create(
            WS,
            &NewBot {
                name: "ReviewerAfterRetry".into(),
                harness: "codex".into(),
                specialties: Some(vec!["code_review".into()]),
                ..Default::default()
            },
            ME,
        )
        .unwrap()
        .unwrap();
    h.flow.run_followups().await;
    let retried = wait_cr_state(&h, &id, "Re-admitted after manual retry", |s| {
        s.stage == ChangeRequestStage::Reviewing && s.review_item_id.is_some()
    })
    .await;
    assert_eq!(retried.head_sha, sha);

    let (s, tl) = call(
        &h.api,
        Some(&me),
        "GET",
        &format!("/github/prs/{id}/timeline"),
        None,
    )
    .await;
    assert_eq!(s, 200, "{tl}");
    let codes: Vec<&str> = tl["timeline"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|e| e["event_code"].as_str())
        .collect();
    assert!(codes.contains(&"manual_retry"), "{codes:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn required_checks_plural_gating_and_cancelled_check_parity() {
    let h = setup(true).await;
    let disabled_bot = h
        .env
        .store()
        .bots()
        .create(
            WS,
            &NewBot {
                name: "DisabledBot".into(),
                harness: "codex".into(),
                enabled: Some(false),
                ..Default::default()
            },
            ME,
        )
        .unwrap()
        .unwrap();

    let me = caller(WS, ME);
    let (s_dis, _) = call(
        &h.api,
        Some(&me),
        "PATCH",
        &format!("/github/repos/{}", h.repo_id),
        Some(&json!({ "settings": { "reviewer_bot_id": disabled_bot.id } })),
    )
    .await;
    assert_eq!(s_dis, 400);

    let (s_missing, _) = call(
        &h.api,
        Some(&me),
        "PATCH",
        &format!("/github/repos/{}", h.repo_id),
        Some(&json!({ "settings": { "reviewer_bot_id": "nonexistent_bot" } })),
    )
    .await;
    assert_eq!(s_missing, 400);

    let (s_ok, v_ok) = call(
        &h.api,
        Some(&me),
        "PATCH",
        &format!("/github/repos/{}", h.repo_id),
        Some(&json!({
            "settings": {
                "auto_review_merge": true,
                "required_checks": ["ci", "lint"],
                "reviewer_bot_id": h.reviewer_bot_id,
            }
        })),
    )
    .await;
    assert_eq!(s_ok, 200, "{v_ok}");
    assert_eq!(v_ok["settings"]["required_checks"], json!(["ci", "lint"]));

    let branch = "steve/st-req-plural";
    let sha = "dddddddddddddddddddddddddddddddddddddddd";
    let origin = create_author_item(&h, "Plural req checks", branch);
    let n = h
        .fake
        .open_pr(
            REPO,
            branch,
            sha,
            "feat: req checks",
            &origin,
            defaults::USER,
        )
        .unwrap();
    emit_pr_webhook(&h, n, "opened").await;
    let id = pr_id(&h, n);

    h.fake.set_check(REPO, sha, "ci", Some("success"));
    h.fake.set_check(REPO, sha, "lint", Some("success"));
    h.fake
        .set_check(REPO, sha, "optional-job", Some("cancelled"));

    let host = GitHubHost::new(h.gh.clone());
    // Cancelled check prevents overall "passed" (fail-closed, parity with sync checks_state).
    let cancelled_live = host.get_live_cr(WS, &id).await.unwrap();
    assert_ne!(cancelled_live.ci_state, "passed");
    assert_eq!(cancelled_live.required_check_detail, None);

    // Explicitly passing/skipped optional job yields "passed" when all required checks pass.
    h.fake.set_check(REPO, sha, "optional-job", Some("skipped"));
    let live = host.get_live_cr(WS, &id).await.unwrap();
    assert_eq!(live.ci_state, "passed");
    assert_eq!(live.required_check_detail, None);

    // An explicitly required check that is `cancelled` (not passing) must block Gate 2.
    h.fake.set_check(REPO, sha, "lint", Some("cancelled"));
    let blocked = host.get_live_cr(WS, &id).await.unwrap();
    assert!(
        blocked
            .required_check_detail
            .as_deref()
            .is_some_and(|d| d.contains("lint")),
        "expected lint in required_check_detail: {:?}",
        blocked.required_check_detail
    );

    // A missing required check also blocks Gate 2.
    let (s_add, _) = call(
        &h.api,
        Some(&me),
        "PATCH",
        &format!("/github/repos/{}", h.repo_id),
        Some(&json!({ "settings": { "required_checks": ["ci", "lint", "docs"] } })),
    )
    .await;
    assert_eq!(s_add, 200);
    h.fake.set_check(REPO, sha, "lint", Some("success"));
    let missing_req = host.get_live_cr(WS, &id).await.unwrap();
    assert!(
        missing_req
            .required_check_detail
            .as_deref()
            .is_some_and(|d| d.contains("docs")),
        "expected docs in required_check_detail: {:?}",
        missing_req.required_check_detail
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn non_owner_cannot_mutate_review_settings_or_manual_pr_link() {
    let h = setup(true).await;
    let member_id = "usr_non_owner";
    h.env
        .store()
        .write::<_, steve_store::StoreError>(|w| {
            steve_store::UserRows(w).insert(member_id, WS, "bob", "Bob", "member", 1)?;
            w.members().add(WS, member_id, "member", 1)?;
            Ok(())
        })
        .unwrap();
    let bob = caller(WS, member_id);

    for patch in [
        json!({ "settings": { "auto_review_merge": true } }),
        json!({ "settings": { "required_checks": ["ci"] } }),
        json!({ "settings": { "reviewer_bot_id": h.reviewer_bot_id } }),
        json!({ "settings": { "allow_external_pr_review": true } }),
    ] {
        let (s, v) = call(
            &h.api,
            Some(&bob),
            "PATCH",
            &format!("/github/repos/{}", h.repo_id),
            Some(&patch),
        )
        .await;
        assert_eq!(s, 403, "non-owner PATCH {patch} must return 403, got {v}");
    }

    let sha = "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee";
    let origin = create_author_item(&h, "Authz PR", "steve/authz-pr");
    let n = h
        .fake
        .open_pr(
            REPO,
            "steve/authz-pr",
            sha,
            "feat: authz",
            &origin,
            defaults::USER,
        )
        .unwrap();
    emit_pr_webhook(&h, n, "opened").await;
    let id = pr_id(&h, n);

    let (s_link, v_link) = call(
        &h.api,
        Some(&bob),
        "POST",
        &format!("/github/prs/{id}/link"),
        Some(&json!({ "item_id": null })),
    )
    .await;
    assert_eq!(
        s_link, 403,
        "non-owner link_pr must return 403, got {v_link}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn mismatched_verdict_head_sha_escalates_and_head_push_expires_cr_decisions() {
    let h = setup(true).await;
    enable_auto_review_merge(&h, true).await;

    let branch = "steve/st-bad-verdict-sha";
    let sha1 = "fffffffffffffffffffffffffffffffffffffff1";
    let origin = create_author_item(&h, "Bad verdict SHA", branch);
    let n = h
        .fake
        .open_pr(
            REPO,
            branch,
            sha1,
            "feat: sha guard",
            &origin,
            defaults::USER,
        )
        .unwrap();
    emit_pr_webhook(&h, n, "opened").await;
    let id = pr_id(&h, n);
    emit_check_run_webhook(&h, sha1, branch, "CI gate", "success").await;

    let st = wait_cr_state(&h, &id, "Reviewing sha1", |s| {
        s.stage == ChangeRequestStage::Reviewing && s.review_item_id.is_some()
    })
    .await;
    complete_review_item(
        &h,
        &st.review_item_id.unwrap(),
        json!({ "head_sha": "stale_wrong_sha", "summary": "ok", "findings": [] }),
    )
    .await;

    wait_cr_state(&h, &id, "Escalated on mismatched verdict head_sha", |s| {
        s.stage == ChangeRequestStage::Escalated
    })
    .await;
    assert!(
        h.fake
            .calls_to("PUT", &format!("/repos/{REPO}/pulls/{n}/merge"))
            .is_empty()
    );

    let dec = {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(12);
        loop {
            if let Some(d) = h
                .env
                .store()
                .decisions()
                .open(WS)
                .unwrap()
                .into_iter()
                .find(|d| d.subject_type == "change_request" && d.subject_id.starts_with(&id))
            {
                break d;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "expected open change_request escalation card"
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    };

    // Pushing a new commit must expire the open change_request escalation card and reset to WaitingCi.
    let sha2 = "fffffffffffffffffffffffffffffffffffffff2";
    h.fake.push_to_pr(REPO, n, sha2);
    emit_pr_webhook(&h, n, "synchronize").await;
    wait_cr_state(&h, &id, "Reset to WaitingCi after push", |s| {
        s.stage == ChangeRequestStage::WaitingCi && s.head_sha == sha2
    })
    .await;

    let expired = h.env.store().decisions().get(&dec.id).unwrap().unwrap();
    assert_eq!(expired.status, steve_types::DecisionStatus::Expired);
    assert_eq!(
        expired.result.get("expire_reason").and_then(Value::as_str),
        Some("head_updated")
    );
}
