//! Contract, permission, and metrics tests for `GET /api/items/{id}/workflow`,
//! `GET /api/items/{id}/git`, and `GET /api/items/{id}/git/diff`.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, OnceLock};

use axum::body::{Body, to_bytes};
use axum::extract::ConnectInfo;
use axum::http::{Method, Request, header};
use metrics_exporter_prometheus::{PrometheusBuilder, PrometheusHandle};
use serde_json::Value;
use steve_hub::api::AppState;
use steve_hub::bus::Bus;
use steve_hub::config::Config;
use steve_store::workflow_runs::{
    NewWfAttempt, NewWfCall, WfAttemptStatus, WfCallStatus, WfChildOutcome, WorkflowRuns,
};
use steve_store::{
    ItemPatch, LifecycleWrite, NewItem, NewSession, NewWorkspace, PlanStep, Store, WS,
    lifecycle_write_in,
};
use steve_types::{
    ItemGitFileDiffResponse, ItemGitFileDiffStatus, ItemGitResponse, ItemGitStatus, ItemPhase,
    ItemWorkflowAttemptStatus, ItemWorkflowCallStatus, ItemWorkflowResponse,
    ItemWorkflowReviewGate, ItemWorkflowReviewGateFailure, ItemWorkflowRunStatus,
    SessionSubtaskOrigin, SessionSubtaskStatus, SessionSubtaskSummary,
};
use tower::ServiceExt as _;

#[path = "support/local_node.rs"]
mod local_node;

fn metrics_handle() -> &'static PrometheusHandle {
    static HANDLE: OnceLock<PrometheusHandle> = OnceLock::new();
    HANDLE.get_or_init(|| {
        let recorder = PrometheusBuilder::new().build_recorder();
        let handle = recorder.handle();
        let _ = metrics::set_global_recorder(recorder);
        handle
    })
}

const LOOPBACK_PEER: ([u8; 4], u16) = ([127, 0, 0, 1], 18798);

struct Env {
    _home: tempfile::TempDir,
    local_node: Option<local_node::AttachedLocalNode>,
    workspaces: Arc<steve_hub::wire::workspaces::Workspaces>,
    app: axum::Router,
    cookie: String,
    owner_id: String,
    store: Store,
}

async fn send_req_with_body(
    app: &axum::Router,
    cookie: Option<&str>,
    method: &str,
    path: &str,
    body: Option<Value>,
) -> (u16, axum::http::HeaderMap, String) {
    let mut b = Request::builder()
        .method(Method::from_bytes(method.as_bytes()).expect("method"))
        .uri(path)
        .header(header::HOST, "127.0.0.1:18798");
    if let Some(c) = cookie {
        b = b.header(header::COOKIE, c);
    }
    let req_body = match body {
        Some(v) => {
            b = b.header(header::CONTENT_TYPE, "application/json");
            Body::from(serde_json::to_vec(&v).expect("serialize json body"))
        }
        None => Body::empty(),
    };
    let mut req = b.body(req_body).expect("request");
    req.extensions_mut()
        .insert(ConnectInfo(SocketAddr::from(LOOPBACK_PEER)));
    let resp = app.clone().oneshot(req).await.expect("oneshot");
    let status = resp.status().as_u16();
    let headers = resp.headers().clone();
    let bytes = to_bytes(resp.into_body(), 4 * 1024 * 1024)
        .await
        .expect("read body");
    (
        status,
        headers,
        String::from_utf8_lossy(&bytes).into_owned(),
    )
}

async fn send_req(
    app: &axum::Router,
    cookie: Option<&str>,
    method: &str,
    path: &str,
) -> (u16, axum::http::HeaderMap, String) {
    send_req_with_body(app, cookie, method, path, None).await
}

async fn send_json_req(
    app: &axum::Router,
    cookie: Option<&str>,
    method: &str,
    path: &str,
    body: Value,
) -> (u16, axum::http::HeaderMap, String) {
    send_req_with_body(app, cookie, method, path, Some(body)).await
}

async fn start_hub() -> Env {
    start_hub_with(false).await
}

async fn start_hub_with(with_node: bool) -> Env {
    let _ = metrics_handle();
    steve_modules::net::forbid_in_this_process();
    let home = tempfile::tempdir().expect("tmp");
    let h = home.path().to_path_buf();
    let port = LOOPBACK_PEER.1;
    assert_ne!(port, 8440);
    let mut vars: HashMap<String, String> = HashMap::new();
    for (k, v) in [
        ("HOME", h.display().to_string()),
        ("STEVE_HOME", h.join("steve").display().to_string()),
        ("STEVE_PORT", port.to_string()),
        ("STEVE_HOST", "127.0.0.1".into()),
        ("STEVE_PUBLIC_URL", format!("http://127.0.0.1:{port}")),
        ("STEVE_DEV_LOGIN", "1".into()),
        ("STEVE_REPO", "/nonexistent".into()),
        ("STEVE_VAULT_KEYSTORE", "file".into()),
        ("STEVE_FORBID_REAL_HOSTS", "1".into()),
        ("STEVE_NO_RESUME", "1".into()),
        ("CLAUDE_CODE_EXECUTABLE", "/usr/bin/false".into()),
        ("STEVE_ADAPTER_CLAUDE", "/usr/bin/false".into()),
        ("STEVE_ADAPTER_CODEX", "/usr/bin/false".into()),
        ("STEVE_WEB_DIR", h.join("no-web").display().to_string()),
    ] {
        vars.insert(k.into(), v);
    }
    if with_node {
        vars.remove("STEVE_NO_RESUME");
        vars.insert("STEVE_LOCAL_NODE_PORT".into(), "0".into());
    }
    let vars = Arc::new(vars);
    let get = {
        let vars = vars.clone();
        move |k: &str| vars.get(k).cloned()
    };
    let cfg = Arc::new(Config::from_vars(&get).expect("config"));
    for d in [&cfg.data_dir, &cfg.worktrees, &cfg.scratch] {
        std::fs::create_dir_all(d).expect("dirs");
    }
    let bus = Bus::new(Arc::new(steve_runtime::cache::Caches::new(
        Default::default(),
    )));
    let w = steve_hub::wire::wire_with(&cfg, &bus, Arc::new(get.clone())).expect("wire");
    let local_node = if with_node {
        local_node::attach(&w, &cfg, &vars).await
    } else {
        None
    };
    let workspaces = w.workspaces.clone();
    let store = w.modules.as_ref().expect("modules").store.clone();
    let st = AppState::new(cfg.clone(), w.backend, w.domain, bus)
        .with_modules(w.modules)
        .with_workspaces(Some(workspaces.clone()));
    if with_node {
        local_node::start_jobs(w.jobs, &st.jobs);
        steve_hub::app::boot(&st).await.expect("boot");
    } else {
        let b = st.backend.clone();
        tokio::task::spawn_blocking(move || b.ensure_workspace())
            .await
            .expect("join")
            .expect("ensure workspace");
        st.domain.seed().await.expect("seed");
    }
    let app = steve_hub::app::app(st, w.auth, w.mcp, w.module_routes, w.root_routes);
    let (status, headers, body) = send_req(&app, None, "GET", "/auth/dev").await;
    assert!(
        status == 200 || status == 302 || status == 303,
        "dev login failed: {status} {body}"
    );
    let owner_id = store
        .access()
        .owner()
        .expect("owner")
        .expect("seeded owner")
        .id;
    let cookie = headers
        .get_all(header::SET_COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .find(|c| c.starts_with("steve_session="))
        .map(|c| c.split(';').next().unwrap_or_default().to_string())
        .expect("session cookie");
    Env {
        _home: home,
        local_node,
        workspaces,
        app,
        cookie,
        owner_id,
        store,
    }
}

fn seed_item(store: &Store, ws: &str, title: &str, goal: &str) -> String {
    let item = store
        .items()
        .create(
            ws,
            &NewItem {
                title: title.into(),
                goal: goal.into(),
                bot_id: "steve".into(),
                project_id: None,
                kind: Some("chat".into()),
                phase: None,
                source: Some(("manual".into(), steve_types::ItemSourceKind::Manual)),
                parent: None,
                tags: vec![],
                requested_by: None,
                title_fallback: false,
                origin: steve_types::ItemOrigin::Requested {
                    by: steve_types::RequestedBy::Member { id: "me".into() },
                },
            },
        )
        .expect("create item")
        .expect("item created");
    item.id
}

fn seed_task_item(store: &Store, ws: &str, title: &str, goal: &str) -> String {
    let tag = store.tags().kinds(ws).unwrap().remove(0).id;
    let item = store
        .items()
        .create(
            ws,
            &NewItem {
                title: title.into(),
                goal: goal.into(),
                bot_id: "steve".into(),
                project_id: None,
                kind: Some("task".into()),
                phase: Some(ItemPhase::Active),
                source: Some(("manual".into(), steve_types::ItemSourceKind::Manual)),
                parent: None,
                tags: vec![tag],
                requested_by: None,
                title_fallback: false,
                origin: steve_types::ItemOrigin::Requested {
                    by: steve_types::RequestedBy::Member { id: "me".into() },
                },
            },
        )
        .expect("create task item")
        .expect("task item created");
    item.id
}

#[tokio::test]
async fn item_workflow_and_git_enforce_auth_and_workspace_isolation() {
    let e = start_hub().await;

    let other_ws = e
        .store
        .workspaces()
        .create(
            &NewWorkspace {
                name: "Other".into(),
                description: None,
                item_prefix: Some("OT".into()),
            },
            &e.owner_id,
        )
        .expect("create other workspace");
    let other_item = seed_item(
        &e.store,
        &other_ws.id,
        "Foreign item",
        "Hidden from default workspace",
    );

    for path in [
        format!("/api/items/{other_item}/workflow"),
        format!("/api/items/{other_item}/git"),
        format!("/api/items/{other_item}/git/diff?path=src/lib.rs"),
    ] {
        let (unauth, _, _) = send_req(&e.app, None, "GET", &path).await;
        assert_eq!(unauth, 401, "unauthenticated {path}");

        let (cross_ws, _, _) = send_req(&e.app, Some(&e.cookie), "GET", &path).await;
        assert_eq!(cross_ws, 404, "cross-workspace {path}");
    }

    for path in [
        "/api/items/ST-MISSING/workflow",
        "/api/items/ST-MISSING/git",
        "/api/items/ST-MISSING/git/diff?path=src/lib.rs",
    ] {
        let (missing, _, _) = send_req(&e.app, Some(&e.cookie), "GET", path).await;
        assert_eq!(missing, 404, "missing item {path}");
    }
}

#[tokio::test]
async fn item_workflow_and_git_return_strongly_typed_snapshots() {
    let e = start_hub().await;

    let item_id = seed_item(
        &e.store,
        WS,
        "Workbench read test",
        "Verify typed workflow and git snapshots",
    );

    // 1. Before any workflow exists: 200 OK with `{ "run": null }` and zero SQLite write transactions.
    let tx_before = e.store.write_tx_count();
    let (status, _, body) = send_req(
        &e.app,
        Some(&e.cookie),
        "GET",
        &format!("/api/items/{item_id}/workflow"),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(
        e.store.write_tx_count(),
        tx_before,
        "GET /workflow must be read-only"
    );
    let empty_wf: ItemWorkflowResponse = serde_json::from_str(&body).expect("typed empty wf");
    assert!(empty_wf.run.is_none());

    // 2. Seed a dynamic workflow run with one dispatched call & attempt.
    e.store
        .write(|w| {
            let mut repo = WorkflowRuns(w);
            let run = repo.create_run(
                WS,
                &item_id,
                1,
                1,
                "export default async function(ctx) { return ctx.call({ title: 'Backend queue', prompt: 'Implement queue' }); }",
                "sha256-demo",
                None,
            )?;
            let (call, _) = repo.ensure_call(&NewWfCall {
                run_id: &run.id,
                workspace_id: WS,
                identity_hash: "id-call-1",
                phase: Some("build"),
                title: Some("Backend queue"),
                prompt: "Implement queue with exponential backoff",
                options_canonical_json: "{}",
                schema_json: None,
                occurrence: 1,
                is_review: false,
                mutex_key: None,
            })?;
            repo.set_call_status(&call.id, WfCallStatus::Dispatched)?;
            repo.create_attempt(&NewWfAttempt {
                call_id: &call.id,
                run_id: &run.id,
                parent_item_id: &item_id,
                parent_cycle: 1,
                attempt_no: 1,
                child_item_id: Some("ST-WB1-1"),
                bot_id: Some("steve"),
                placement_id: None,
                harness: Some("claude-code"),
                model: Some("claude-opus-5-5"),
                status: WfAttemptStatus::Dispatched,
                dispatched_at_revision: 1,
                error_code: None,
                error_message: None,
            })?;
            Ok::<_, steve_store::StoreError>(())
        })
        .expect("seed workflow run");

    let tx_before_wf = e.store.write_tx_count();
    let (status, _, body) = send_req(
        &e.app,
        Some(&e.cookie),
        "GET",
        &format!("/api/items/{item_id}/workflow"),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(
        e.store.write_tx_count(),
        tx_before_wf,
        "GET /workflow populated must be read-only"
    );
    let wf: ItemWorkflowResponse = serde_json::from_str(&body).expect("typed populated wf");
    let run = wf.run.expect("workflow run present");
    assert_eq!(run.parent_item_id, item_id);
    assert_eq!(run.status, ItemWorkflowRunStatus::Running);
    assert_eq!(run.cycle_attempts_used, 1);
    assert_eq!(run.script_versions_used, 1);
    assert_eq!(run.calls.len(), 1);
    assert_eq!(run.calls[0].title.as_deref(), Some("Backend queue"));
    assert_eq!(run.calls[0].status, ItemWorkflowCallStatus::Dispatched);
    assert_eq!(run.attempts.len(), 1);
    assert_eq!(run.attempts[0].child_item_id.as_deref(), Some("ST-WB1-1"));
    assert_eq!(
        run.attempts[0].status,
        ItemWorkflowAttemptStatus::Dispatched
    );
    assert_eq!(
        run.review_gate,
        ItemWorkflowReviewGate::Blocked {
            reason: ItemWorkflowReviewGateFailure::ActiveWorkRemaining,
        }
    );

    // 3. `/git` without a bound workspace returns typed `no_workspace` cleanly (200 OK) with zero writes.
    let tx_before_git = e.store.write_tx_count();
    let (status, _, body) = send_req(
        &e.app,
        Some(&e.cookie),
        "GET",
        &format!("/api/items/{item_id}/git"),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(
        e.store.write_tx_count(),
        tx_before_git,
        "GET /git must be read-only"
    );
    let raw_json: Value = serde_json::from_str(&body).expect("json");
    assert_eq!(raw_json["status"], "no_workspace");
    let git: ItemGitResponse = serde_json::from_str(&body).expect("typed git response");
    assert_eq!(git.status, ItemGitStatus::NoWorkspace);
    assert!(!git.merged);
    assert_eq!(git.total_commits, 0);
    assert_eq!(git.omitted_commits, 0);
    assert_eq!(git.total_files, 0);
    assert_eq!(git.omitted_files, 0);
    assert_eq!(git.total_added, 0);
    assert_eq!(git.total_removed, 0);
    assert!(git.commits.is_empty());
    assert!(git.files.is_empty());

    // 4. `/git?refresh=1` succeeds and bypasses cache cleanly.
    let (refresh_status, _, refresh_body) = send_req(
        &e.app,
        Some(&e.cookie),
        "GET",
        &format!("/api/items/{item_id}/git?refresh=1"),
    )
    .await;
    assert_eq!(refresh_status, 200, "{refresh_body}");
    let refreshed: ItemGitResponse =
        serde_json::from_str(&refresh_body).expect("typed refresh git");
    assert_eq!(refreshed.status, ItemGitStatus::NoWorkspace);

    // 5. `/git/diff` validates relative paths strictly and returns typed `ItemGitFileDiffResponse`.
    for bad in [
        format!("/api/items/{item_id}/git/diff?path="),
        format!("/api/items/{item_id}/git/diff?path=../etc/passwd"),
        format!("/api/items/{item_id}/git/diff?path=/abs/file.rs"),
        format!("/api/items/{item_id}/git/diff?path=src/lib.rs&old_path=../escape.rs"),
    ] {
        let (bad_status, _, bad_body) = send_req(&e.app, Some(&e.cookie), "GET", &bad).await;
        assert_eq!(bad_status, 400, "invalid diff query {bad}: {bad_body}");
    }

    let (diff_status, _, diff_body) = send_req(
        &e.app,
        Some(&e.cookie),
        "GET",
        &format!("/api/items/{item_id}/git/diff?path=src/lib.rs"),
    )
    .await;
    assert_eq!(diff_status, 200, "{diff_body}");
    let diff: ItemGitFileDiffResponse =
        serde_json::from_str(&diff_body).expect("typed git diff response");
    assert_eq!(diff.status, ItemGitFileDiffStatus::NoWorkspace);
    assert_eq!(diff.path, "src/lib.rs");
    assert!(diff.patch.is_empty());

    // 6. Workbench read metrics carry `kind`, `outcome`, and `status` labels for all endpoints.
    let rendered = metrics_handle().render();
    assert!(
        rendered.contains("steve_item_workbench_read_seconds")
            && rendered.contains("kind=\"workflow\"")
            && rendered.contains("kind=\"git\"")
            && rendered.contains("kind=\"git_diff\"")
            && rendered.contains("status=\"no_workspace\""),
        "missing expected workbench histogram labels in:\n{rendered}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn item_git_and_diff_http_real_repo_cache_reuse_and_invalid_retry() {
    let git = |dir: &std::path::Path, args: &[&str]| {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@example.com")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@example.com")
            .env("GIT_AUTHOR_DATE", "2026-01-01T00:00:00Z")
            .env("GIT_COMMITTER_DATE", "2026-01-01T00:00:00Z")
            .output()
            .expect("run git");
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    };

    let tmp = tempfile::tempdir().expect("tempdir");
    let root = tmp.path().canonicalize().expect("canonicalize tempdir");
    let bare = root.join("origin.git");
    let seed = root.join("seed");
    let demo = root.join("demo");

    std::fs::create_dir_all(&bare).expect("bare dir");
    git(&bare, &["init", "--bare", "-q"]);
    git(&bare, &["symbolic-ref", "HEAD", "refs/heads/main"]);

    std::fs::create_dir_all(&seed).expect("seed dir");
    git(&seed, &["init", "-q", "-b", "main"]);
    std::fs::write(seed.join("README.md"), "# Demo\n").expect("write readme");
    git(&seed, &["add", "."]);
    git(&seed, &["commit", "-q", "-m", "init"]);
    git(&seed, &["remote", "add", "origin", &bare.to_string_lossy()]);
    git(&seed, &["push", "-q", "-u", "origin", "main"]);

    let clone = std::process::Command::new("git")
        .args([
            "clone",
            "-q",
            &bare.to_string_lossy(),
            &demo.to_string_lossy(),
        ])
        .output()
        .expect("git clone");
    assert!(clone.status.success(), "git clone failed");
    git(&demo, &["checkout", "-q", "-b", "steve/st-http"]);
    std::fs::create_dir_all(demo.join("src")).expect("src dir");
    std::fs::create_dir_all(demo.join("app/[id]")).expect("app/[id] dir");
    std::fs::create_dir_all(demo.join("app/i")).expect("app/i dir");
    std::fs::write(demo.join("src/app.rs"), "pub fn run() -> i32 { 42 }\n").expect("write app.rs");
    std::fs::write(
        demo.join("app/[id]/page.tsx"),
        "export default function DynamicPage() { return 'page-[id]'; }\n",
    )
    .expect("write dynamic page");
    std::fs::write(
        demo.join("app/i/page.tsx"),
        "export default function StaticIPage() { return 'page-i'; }\n",
    )
    .expect("write static i page");
    git(&demo, &["add", "."]);
    git(&demo, &["commit", "-q", "-m", "http feature changes"]);
    // Keep checked-out HEAD off the feature branch too? Staying on steve/st-http or main both work via ProjectRoot.
    git(&demo, &["checkout", "-q", "main"]);

    let mut e = start_hub_with(true).await;

    let (proj_status, _, proj_body) = send_json_req(
        &e.app,
        Some(&e.cookie),
        "POST",
        "/api/projects",
        serde_json::json!({ "name": "Demo", "path": demo.to_string_lossy() }),
    )
    .await;
    assert_eq!(proj_status, 200, "POST /api/projects: {proj_body}");
    let proj_json: Value = serde_json::from_str(&proj_body).expect("project json");
    let project_id = proj_json["id"].as_str().expect("project id").to_string();
    e.workspaces.refresh_roots().expect("refresh roots");

    let created = e
        .store
        .items()
        .create(
            WS,
            &NewItem {
                title: "Real repo HTTP Git test".into(),
                goal: "Verify live /git and /git/diff over HTTP".into(),
                bot_id: "steve".into(),
                project_id: Some(project_id),
                kind: Some("chat".into()),
                phase: None,
                source: Some(("manual".into(), steve_types::ItemSourceKind::Manual)),
                parent: None,
                tags: vec![],
                requested_by: None,
                title_fallback: false,
                origin: steve_types::ItemOrigin::Requested {
                    by: steve_types::RequestedBy::Member { id: "me".into() },
                },
            },
        )
        .expect("create item")
        .expect("item created");
    e.store
        .items()
        .patch(
            &created.id,
            &steve_store::ItemPatch {
                branch: Some(Some("steve/st-http".into())),
                ..Default::default()
            },
        )
        .expect("patch branch")
        .expect("patched item");

    // 1. Live GET /api/items/{id}/git populates `ITEM_GIT_SPACE` with `base = origin/main`.
    let (s1, _, b1) = send_req(
        &e.app,
        Some(&e.cookie),
        "GET",
        &format!("/api/items/{}/git", created.id),
    )
    .await;
    assert_eq!(s1, 200, "{b1}");
    let git1: ItemGitResponse = serde_json::from_str(&b1).expect("parse ItemGitResponse");
    assert_eq!(git1.status, ItemGitStatus::Ready, "{b1}");
    assert_eq!(git1.branch.as_deref(), Some("steve/st-http"));
    assert_eq!(git1.base.as_deref(), Some("origin/main"));
    assert!(!git1.merged);
    assert!(git1.files.iter().any(|f| f.path == "src/app.rs"));
    assert!(git1.files.iter().any(|f| f.path == "app/[id]/page.tsx"));
    assert!(git1.files.iter().any(|f| f.path == "app/i/page.tsx"));

    // 2. Live GET /api/items/{id}/git/diff with URL-encoded `[id]` path resolves literally via cached branch/base.
    let (ds1, _, db1) = send_req(
        &e.app,
        Some(&e.cookie),
        "GET",
        &format!(
            "/api/items/{}/git/diff?path=app/%5Bid%5D/page.tsx",
            created.id
        ),
    )
    .await;
    assert_eq!(ds1, 200, "{db1}");
    let diff1: ItemGitFileDiffResponse = serde_json::from_str(&db1).expect("parse diff1");
    assert_eq!(diff1.status, ItemGitFileDiffStatus::Ready, "{db1}");
    assert!(diff1.patch.contains("page-[id]"));
    assert!(!diff1.patch.contains("page-i"));

    // 3. Remove `origin` so cached `origin/main` becomes stale, then confirm `/git` hits cache first.
    git(&demo, &["remote", "remove", "origin"]);
    let (s2, _, b2) = send_req(
        &e.app,
        Some(&e.cookie),
        "GET",
        &format!("/api/items/{}/git", created.id),
    )
    .await;
    assert_eq!(s2, 200, "{b2}");
    let git2: ItemGitResponse = serde_json::from_str(&b2).expect("parse cached git2");
    assert_eq!(
        git2.base.as_deref(),
        Some("origin/main"),
        "expected cached entry reuse before stale diff invalidation"
    );

    // 4. `/git/diff` fails on stale `origin/main` (Code::Invalid), invalidates cache tag, and retries with `base = main`.
    let (ds2, _, db2) = send_req(
        &e.app,
        Some(&e.cookie),
        "GET",
        &format!("/api/items/{}/git/diff?path=src/app.rs", created.id),
    )
    .await;
    assert_eq!(ds2, 200, "{db2}");
    let diff2: ItemGitFileDiffResponse = serde_json::from_str(&db2).expect("parse retried diff2");
    assert_eq!(diff2.status, ItemGitFileDiffStatus::Ready, "{db2}");
    assert!(diff2.patch.contains("pub fn run() -> i32 { 42 }"));

    // 5. Subsequent `/git` without `?refresh=1` observes cache invalidation and returns `base = "main"`.
    let (s3, _, b3) = send_req(
        &e.app,
        Some(&e.cookie),
        "GET",
        &format!("/api/items/{}/git", created.id),
    )
    .await;
    assert_eq!(s3, 200, "{b3}");
    let git3: ItemGitResponse = serde_json::from_str(&b3).expect("parse invalidated git3");
    assert_eq!(git3.status, ItemGitStatus::Ready, "{b3}");
    assert_eq!(git3.base.as_deref(), Some("main"));

    if let Some(node) = e.local_node.take() {
        node.shutdown().await;
    }
}

#[tokio::test]
async fn item_workflow_enriches_child_progress_results_and_isolates_workspaces() {
    let e = start_hub().await;

    let other_ws = e
        .store
        .workspaces()
        .create(
            &NewWorkspace {
                name: "Other WS".into(),
                description: None,
                item_prefix: Some("OW".into()),
            },
            &e.owner_id,
        )
        .expect("create other workspace");
    let foreign_child = seed_task_item(
        &e.store,
        &other_ws.id,
        "Secret foreign task",
        "Must stay hidden across workspaces",
    );

    let parent_id = seed_task_item(&e.store, WS, "Parent workflow item", "Coordinate subtasks");
    let active_child = seed_task_item(&e.store, WS, "Active worker child", "Implement feature");
    let review_child = seed_task_item(&e.store, WS, "Review child", "Independent review");

    e.store
        .items()
        .patch(
            &active_child,
            &ItemPatch {
                plan: Some(vec![
                    PlanStep {
                        step: "Design".into(),
                        done: true,
                        left: false,
                    },
                    PlanStep {
                        step: "Verify".into(),
                        done: false,
                        left: false,
                    },
                ]),
                ..Default::default()
            },
        )
        .expect("patch child plan");
    e.store
        .timeline()
        .add(
            &active_child,
            "coder",
            "progress",
            "正在运行并发退避基准测试",
            None,
            &[],
        )
        .expect("add active child progress");
    e.store
        .timeline()
        .add(
            &review_child,
            "reviewer",
            "progress",
            "核对全部改动与回归测试",
            None,
            &[],
        )
        .expect("add review child progress");

    let c_rev_id = e
        .store
        .write(|w| {
            lifecycle_write_in(
                w,
                &review_child,
                &LifecycleWrite {
                    phase: ItemPhase::Closed,
                    cycle: 1,
                    delivery_revision: 1,
                    outcome: Some("completed".into()),
                    acceptance: Some("automatic".into()),
                    closing: None,
                    closed_at: Some(steve_store::now()),
                    closed_reason: None,
                },
            )?;

            let mut repo = WorkflowRuns(w);
            let run = repo.create_run(
                WS,
                &parent_id,
                1,
                1,
                "export default async function() { return { summary: 'All done' }; }",
                "sha256-enrich",
                None,
            )?;

            let (c_work, _) = repo.ensure_call(&NewWfCall {
                run_id: &run.id,
                workspace_id: WS,
                identity_hash: "id-work",
                phase: Some("build"),
                title: Some("Backend worker"),
                prompt: "Run benchmark",
                options_canonical_json: "{}",
                schema_json: None,
                occurrence: 1,
                is_review: false,
                mutex_key: None,
            })?;
            repo.set_call_status(&c_work.id, WfCallStatus::Dispatched)?;
            repo.create_attempt(&NewWfAttempt {
                call_id: &c_work.id,
                run_id: &run.id,
                parent_item_id: &parent_id,
                parent_cycle: 1,
                attempt_no: 1,
                child_item_id: Some(&active_child),
                bot_id: Some("coder"),
                placement_id: None,
                harness: Some("claude-code"),
                model: Some("claude-opus-4-6"),
                status: WfAttemptStatus::Dispatched,
                dispatched_at_revision: 1,
                error_code: None,
                error_message: None,
            })?;

            let (c_rev, _) = repo.ensure_call(&NewWfCall {
                run_id: &run.id,
                workspace_id: WS,
                identity_hash: "id-rev",
                phase: Some("review"),
                title: Some("Independent review"),
                prompt: "Review diff",
                options_canonical_json: "{}",
                schema_json: None,
                occurrence: 1,
                is_review: true,
                mutex_key: None,
            })?;
            repo.set_call_status(&c_rev.id, WfCallStatus::Dispatched)?;
            repo.create_attempt(&NewWfAttempt {
                call_id: &c_rev.id,
                run_id: &run.id,
                parent_item_id: &parent_id,
                parent_cycle: 1,
                attempt_no: 1,
                child_item_id: Some(&review_child),
                bot_id: Some("reviewer"),
                placement_id: None,
                harness: Some("codex"),
                model: Some("gpt-5.4"),
                status: WfAttemptStatus::Dispatched,
                dispatched_at_revision: 2,
                error_code: None,
                error_message: None,
            })?;
            repo.stage_attempt_closing(
                &review_child,
                1,
                r#"{"approved":true,"summary":"All checks verified"}"#,
                "[]",
            )?;
            repo.finalize_attempt(&review_child, 1, WfChildOutcome::Completed, None, None)?;

            let (c_foreign, _) = repo.ensure_call(&NewWfCall {
                run_id: &run.id,
                workspace_id: WS,
                identity_hash: "id-foreign",
                phase: Some("build"),
                title: Some("Cross-ws check"),
                prompt: "Should omit cross-workspace child metadata",
                options_canonical_json: "{}",
                schema_json: None,
                occurrence: 1,
                is_review: false,
                mutex_key: None,
            })?;
            repo.set_call_status(&c_foreign.id, WfCallStatus::Dispatched)?;
            repo.create_attempt(&NewWfAttempt {
                call_id: &c_foreign.id,
                run_id: &run.id,
                parent_item_id: &parent_id,
                parent_cycle: 1,
                attempt_no: 1,
                child_item_id: Some(&foreign_child),
                bot_id: Some("coder"),
                placement_id: None,
                harness: None,
                model: None,
                status: WfAttemptStatus::Dispatched,
                dispatched_at_revision: 3,
                error_code: None,
                error_message: None,
            })?;

            Ok::<_, steve_store::StoreError>(c_rev.id)
        })
        .expect("seed enriched workflow");

    // While workflow run is Running, parent ItemView projects ItemWait::Workflow.
    let (v_status, _, v_body) = send_req(
        &e.app,
        Some(&e.cookie),
        "GET",
        &format!("/api/views?kind=item&ids={parent_id}"),
    )
    .await;
    assert_eq!(v_status, 200, "{v_body}");
    let v_json: Value = serde_json::from_str(&v_body).expect("parse item views while running");
    let waits_running = v_json["views"][0]["waits"]
        .as_array()
        .unwrap_or_else(|| panic!("expected waits array while running: {v_json}"));
    assert!(
        waits_running.iter().any(|w| w == "workflow"),
        "expected ItemWait::Workflow while run is running: {v_json}"
    );

    e.store
        .write(|w| {
            let run = WorkflowRuns(w)
                .latest_run_for_cycle(&parent_id, 1)?
                .unwrap();
            WorkflowRuns(w).complete_run(
                &run.id,
                r#"{"summary":"Parallel implementation and review finished"}"#,
                Some(&c_rev_id),
            )
        })
        .expect("complete workflow run");

    let (v2_status, _, v2_body) = send_req(
        &e.app,
        Some(&e.cookie),
        "GET",
        &format!("/api/views?kind=item&ids={parent_id}"),
    )
    .await;
    assert_eq!(v2_status, 200, "{v2_body}");
    let v2_json: Value = serde_json::from_str(&v2_body).expect("parse item views after complete");
    let has_wf_wait_done = v2_json["views"][0]
        .get("waits")
        .and_then(|v| v.as_array())
        .is_some_and(|waits| waits.iter().any(|w| w == "workflow"));
    assert!(
        !has_wf_wait_done,
        "ItemWait::Workflow must clear once run completes: {v2_json}"
    );

    let tx_before = e.store.write_tx_count();
    let (status, _, body) = send_req(
        &e.app,
        Some(&e.cookie),
        "GET",
        &format!("/api/items/{parent_id}/workflow"),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(
        e.store.write_tx_count(),
        tx_before,
        "GET /workflow enrichment must execute 0 SQLite write transactions"
    );

    let resp: ItemWorkflowResponse = serde_json::from_str(&body).expect("typed enriched response");
    let run = resp.run.expect("run present");
    assert_eq!(
        run.result_preview.as_deref(),
        Some("Parallel implementation and review finished")
    );
    assert_eq!(run.calls.len(), 3);
    let call_work = run
        .calls
        .iter()
        .find(|c| c.title.as_deref() == Some("Backend worker"))
        .expect("work call");
    assert_eq!(call_work.result_preview, None);
    assert_eq!(call_work.review_approved, None);

    let call_rev = run
        .calls
        .iter()
        .find(|c| c.title.as_deref() == Some("Independent review"))
        .expect("review call");
    assert_eq!(
        call_rev.result_preview.as_deref(),
        Some("All checks verified")
    );
    assert_eq!(call_rev.review_approved, Some(true));

    assert_eq!(run.attempts.len(), 3);
    let att_work = run
        .attempts
        .iter()
        .find(|a| a.child_item_id.as_deref() == Some(active_child.as_str()))
        .expect("work attempt");
    assert_eq!(att_work.child_title.as_deref(), Some("Active worker child"));
    assert_eq!(
        att_work.child_progress.as_deref(),
        Some("正在运行并发退避基准测试")
    );
    assert_eq!(att_work.child_plan_done, Some(1));
    assert_eq!(att_work.child_plan_total, Some(2));

    let att_rev = run
        .attempts
        .iter()
        .find(|a| a.child_item_id.as_deref() == Some(review_child.as_str()))
        .expect("review attempt");
    assert_eq!(att_rev.child_title.as_deref(), Some("Review child"));
    assert_eq!(
        att_rev.child_progress.as_deref(),
        Some("核对全部改动与回归测试")
    );
    assert_eq!(att_rev.child_plan_done, None);
    assert_eq!(att_rev.child_plan_total, None);

    let att_foreign = run
        .attempts
        .iter()
        .find(|a| a.child_item_id.as_deref() == Some(foreign_child.as_str()))
        .expect("foreign attempt");
    assert_eq!(att_foreign.child_title, None);
    assert_eq!(att_foreign.child_progress, None);
    assert!(!body.contains("Secret foreign task"));
}

#[tokio::test]
async fn item_workflow_batched_summaries_and_typed_result_envelope_handle_fallbacks_and_truncation()
{
    let e = start_hub().await;
    let parent_id = seed_task_item(&e.store, WS, "Batch parent", "Check batched summary");
    let closed_fallback_child = seed_task_item(
        &e.store,
        WS,
        "Closed fallback child",
        "Closed without progress",
    );
    let heavy_tl_child = seed_task_item(
        &e.store,
        WS,
        "Heavy timeline child",
        "Over 100 timeline rows",
    );

    // Seed >100 timeline rows (mix of non-progress and progress + whitespace) on one child.
    for i in 0..105 {
        e.store
            .timeline()
            .add(
                &heavy_tl_child,
                "coder",
                "sys",
                &format!("sys noise #{i}"),
                None,
                &[],
            )
            .expect("sys noise");
    }
    e.store
        .timeline()
        .add(
            &heavy_tl_child,
            "coder",
            "progress",
            "阶段进度 1：完成基础校验",
            None,
            &[],
        )
        .expect("progress 1");
    e.store
        .timeline()
        .add(
            &heavy_tl_child,
            "coder",
            "progress",
            "最新进度：已完成全部单元测试",
            None,
            &[],
        )
        .expect("progress latest");
    e.store
        .timeline()
        .add(&heavy_tl_child, "coder", "progress", "   ", None, &[])
        .expect("blank progress must be ignored");

    // Closed child with no progress timeline falls back to trimmed closed_reason.
    e.store
        .write(|w| {
            lifecycle_write_in(
                w,
                &closed_fallback_child,
                &LifecycleWrite {
                    phase: ItemPhase::Closed,
                    cycle: 1,
                    delivery_revision: 1,
                    outcome: Some("completed".into()),
                    acceptance: Some("automatic".into()),
                    closing: None,
                    closed_at: Some(steve_store::now()),
                    closed_reason: Some("  交付理由：所有检查通过  ".into()),
                },
            )?;

            let mut repo = WorkflowRuns(w);
            let run = repo.create_run(
                WS,
                &parent_id,
                1,
                1,
                "export default async function() { return 1; }",
                "sha256-batch",
                None,
            )?;

            // Call 1: plain string result, closed_reason fallback on attempt child.
            let (c1, _) = repo.ensure_call(&NewWfCall {
                run_id: &run.id,
                workspace_id: WS,
                identity_hash: "c-str",
                phase: Some("work"),
                title: Some("String result call"),
                prompt: "Run string check",
                options_canonical_json: "{}",
                schema_json: None,
                occurrence: 1,
                is_review: false,
                mutex_key: None,
            })?;
            repo.set_call_status(&c1.id, WfCallStatus::Dispatched)?;
            repo.create_attempt(&NewWfAttempt {
                call_id: &c1.id,
                run_id: &run.id,
                parent_item_id: &parent_id,
                parent_cycle: 1,
                attempt_no: 1,
                child_item_id: Some(&closed_fallback_child),
                bot_id: Some("coder"),
                placement_id: None,
                harness: None,
                model: None,
                status: WfAttemptStatus::Dispatched,
                dispatched_at_revision: 1,
                error_code: None,
                error_message: None,
            })?;
            repo.stage_attempt_closing(&closed_fallback_child, 1, r#""纯字符串返回值摘要""#, "[]")?;
            repo.finalize_attempt(
                &closed_fallback_child,
                1,
                WfChildOutcome::Completed,
                None,
                None,
            )?;

            // Call 2: long Unicode JSON object without `summary` -> compact JSON truncated on char boundary.
            let long_val = "汉".repeat(360);
            let obj_json = format!(r#"{{"details":"{long_val}"}}"#);
            let (c2, _) = repo.ensure_call(&NewWfCall {
                run_id: &run.id,
                workspace_id: WS,
                identity_hash: "c-obj",
                phase: Some("work"),
                title: Some("Long JSON call"),
                prompt: "Run obj check",
                options_canonical_json: "{}",
                schema_json: None,
                occurrence: 1,
                is_review: false,
                mutex_key: None,
            })?;
            repo.set_call_status(&c2.id, WfCallStatus::Dispatched)?;
            repo.create_attempt(&NewWfAttempt {
                call_id: &c2.id,
                run_id: &run.id,
                parent_item_id: &parent_id,
                parent_cycle: 1,
                attempt_no: 1,
                child_item_id: Some(&heavy_tl_child),
                bot_id: Some("coder"),
                placement_id: None,
                harness: None,
                model: None,
                status: WfAttemptStatus::Dispatched,
                dispatched_at_revision: 2,
                error_code: None,
                error_message: None,
            })?;
            repo.stage_attempt_closing(&heavy_tl_child, 1, &obj_json, "[]")?;
            repo.finalize_attempt(&heavy_tl_child, 1, WfChildOutcome::Completed, None, None)?;

            // Call 3: missing child item -> empty child fields; non-JSON result_json on completed run.
            let (c3, _) = repo.ensure_call(&NewWfCall {
                run_id: &run.id,
                workspace_id: WS,
                identity_hash: "c-missing",
                phase: Some("review"),
                title: Some("Review call"),
                prompt: "Review",
                options_canonical_json: "{}",
                schema_json: None,
                occurrence: 1,
                is_review: true,
                mutex_key: None,
            })?;
            repo.set_call_status(&c3.id, WfCallStatus::Dispatched)?;
            repo.create_attempt(&NewWfAttempt {
                call_id: &c3.id,
                run_id: &run.id,
                parent_item_id: &parent_id,
                parent_cycle: 1,
                attempt_no: 1,
                child_item_id: Some("ST-DOES-NOT-EXIST"),
                bot_id: Some("reviewer"),
                placement_id: None,
                harness: None,
                model: None,
                status: WfAttemptStatus::Dispatched,
                dispatched_at_revision: 3,
                error_code: None,
                error_message: None,
            })?;
            repo.stage_attempt_closing(
                "ST-DOES-NOT-EXIST",
                1,
                &format!(r#"{{"approved":false,"summary":"{}"}}"#, "评".repeat(360)),
                "[]",
            )?;
            repo.finalize_attempt(
                "ST-DOES-NOT-EXIST",
                1,
                WfChildOutcome::Completed,
                None,
                None,
            )?;

            repo.complete_run(&run.id, "plain-text-final-result", None)?;
            Ok::<_, steve_store::StoreError>(())
        })
        .expect("seed batch fallback workflow");

    let tx_before = e.store.write_tx_count();
    let (status, _, body) = send_req(
        &e.app,
        Some(&e.cookie),
        "GET",
        &format!("/api/items/{parent_id}/workflow"),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(e.store.write_tx_count(), tx_before);

    let resp: ItemWorkflowResponse = serde_json::from_str(&body).expect("typed response");
    let run = resp.run.expect("run present");
    assert_eq!(
        run.result_preview.as_deref(),
        Some("plain-text-final-result")
    );

    let call_str = run
        .calls
        .iter()
        .find(|c| c.title.as_deref() == Some("String result call"))
        .expect("string call");
    assert_eq!(
        call_str.result_preview.as_deref(),
        Some("纯字符串返回值摘要")
    );

    let call_obj = run
        .calls
        .iter()
        .find(|c| c.title.as_deref() == Some("Long JSON call"))
        .expect("obj call");
    let obj_preview = call_obj.result_preview.as_deref().expect("truncated json");
    assert!(obj_preview.ends_with('…'));
    assert_eq!(obj_preview.chars().count(), 320);

    let call_rev = run
        .calls
        .iter()
        .find(|c| c.title.as_deref() == Some("Review call"))
        .expect("rev call");
    assert_eq!(call_rev.review_approved, Some(false));
    let rev_preview = call_rev.result_preview.as_deref().expect("truncated rev");
    assert!(rev_preview.ends_with('…'));
    assert_eq!(rev_preview.chars().count(), 320);

    let att_closed = run
        .attempts
        .iter()
        .find(|a| a.child_item_id.as_deref() == Some(closed_fallback_child.as_str()))
        .expect("closed fallback attempt");
    assert_eq!(
        att_closed.child_progress.as_deref(),
        Some("交付理由：所有检查通过")
    );

    let att_heavy = run
        .attempts
        .iter()
        .find(|a| a.child_item_id.as_deref() == Some(heavy_tl_child.as_str()))
        .expect("heavy tl attempt");
    assert_eq!(
        att_heavy.child_progress.as_deref(),
        Some("最新进度：已完成全部单元测试")
    );

    let att_missing = run
        .attempts
        .iter()
        .find(|a| a.child_item_id.as_deref() == Some("ST-DOES-NOT-EXIST"))
        .expect("missing attempt");
    assert_eq!(att_missing.child_title, None);
    assert_eq!(att_missing.child_progress, None);
    assert_eq!(att_missing.child_plan_done, None);
    assert_eq!(att_missing.child_plan_total, None);
    assert!(att_missing.child_sessions.is_empty());
}

#[tokio::test]
async fn item_and_workflow_subtasks_preserve_usage_and_child_session_nesting() {
    let e = start_hub().await;
    let parent_id = seed_task_item(
        &e.store,
        WS,
        "Parent two-layer item",
        "coordinate child work",
    );
    let child_id = seed_task_item(&e.store, WS, "Child item", "run child subagents");

    let parent_sess = e
        .store
        .sessions()
        .create(&NewSession {
            workspace_id: WS.into(),
            item_id: Some(parent_id.clone()),
            cycle: 1,
            bot_id: Some("steve".into()),
            harness: "test-harness".into(),
            model: Some("test-model".into()),
            reasoning_effort: Default::default(),
            cwd: "/tmp/parent".into(),
            title: "Parent session".into(),
            token: "tok-parent".into(),
        })
        .expect("parent session");
    let child_sess = e
        .store
        .sessions()
        .create(&NewSession {
            workspace_id: WS.into(),
            item_id: Some(child_id.clone()),
            cycle: 1,
            bot_id: Some("steve".into()),
            harness: "test-harness".into(),
            model: Some("test-model".into()),
            reasoning_effort: Default::default(),
            cwd: "/tmp/child".into(),
            title: "Child session".into(),
            token: "tok-child".into(),
        })
        .expect("child session");

    // Parent session: one subtask reports UsageScope::Subtask early then settles later; another omits usage.
    e.store
        .events()
        .add(
            &parent_sess.id,
            "subtask",
            serde_json::json!({
                "subtask": {
                    "id": "sub_parent_usage",
                    "origin": "subagent",
                    "status": "running",
                    "title": "Audit security",
                    "actor": "reviewer",
                    "usage": {
                        "input": 1200,
                        "output": 350,
                        "cache_read": 400,
                        "cost": { "decimal": "0.0125", "currency": "USD" }
                    }
                }
            }),
        )
        .expect("sub_parent_usage running");
    e.store
        .events()
        .add(
            &parent_sess.id,
            "subtask",
            serde_json::json!({
                "subtask": {
                    "id": "sub_parent_usage",
                    "origin": "subagent",
                    "status": "done",
                    "title": "Audit security",
                    "actor": "reviewer",
                    "summary": "No issues found",
                    "duration_ms": 1400
                }
            }),
        )
        .expect("sub_parent_usage done");
    // A trailing sparse Turn-2 settlement snapshot must NOT clobber rich title/actor/duration.
    e.store
        .events()
        .add(
            &parent_sess.id,
            "subtask",
            serde_json::json!({
                "subtask": {
                    "id": "sub_parent_usage",
                    "origin": "subagent",
                    "status": "done",
                    "title": "Subagent",
                    "duration_ms": 0,
                    "usage": {
                        "reasoning": 75,
                        "cost": { "decimal": "   ", "currency": "USD" }
                    }
                }
            }),
        )
        .expect("sub_parent_usage sparse repeat");
    e.store
        .events()
        .add(
            &parent_sess.id,
            "subtask",
            serde_json::json!({
                "subtask": {
                    "id": "sub_parent_context_only",
                    "origin": "subagent",
                    "status": "done",
                    "title": "Context meter only",
                    "usage": { "context_used": 4096, "context_limit": 128000 }
                }
            }),
        )
        .expect("sub_parent_context_only");
    e.store
        .events()
        .add(
            &parent_sess.id,
            "subtask",
            serde_json::json!({
                "subtask": {
                    "id": "sub_parent_no_usage",
                    "origin": "background_task",
                    "status": "done",
                    "title": "Run lint",
                    "summary": "ok"
                }
            }),
        )
        .expect("sub_parent_no_usage");

    // Child item session: nested subtasks + workflow linking parent attempt -> child item.
    e.store
        .events()
        .add(
            &child_sess.id,
            "subtask",
            serde_json::json!({
                "subtask": {
                    "id": "sub_child_1",
                    "origin": "subagent",
                    "status": "running",
                    "title": "Inspect migrations",
                    "actor": "explorer",
                    "can_cancel": false
                }
            }),
        )
        .expect("child subtask");

    e.store
        .write(|w| {
            let mut repo = WorkflowRuns(w);
            let run = repo.create_run(WS, &parent_id, 1, 1, "script-1", "src-1", None)?;
            let (call, _) = repo.ensure_call(&NewWfCall {
                run_id: &run.id,
                workspace_id: WS,
                identity_hash: "c-nested",
                phase: Some("work"),
                title: Some("Child work unit"),
                prompt: "Inspect migrations",
                options_canonical_json: "{}",
                schema_json: None,
                occurrence: 1,
                is_review: false,
                mutex_key: None,
            })?;
            repo.set_call_status(&call.id, WfCallStatus::Dispatched)?;
            repo.create_attempt(&NewWfAttempt {
                call_id: &call.id,
                run_id: &run.id,
                parent_item_id: &parent_id,
                parent_cycle: 1,
                attempt_no: 1,
                child_item_id: Some(&child_id),
                bot_id: Some("steve"),
                placement_id: None,
                harness: Some("test-harness"),
                model: Some("test-model"),
                status: WfAttemptStatus::Dispatched,
                dispatched_at_revision: 1,
                error_code: None,
                error_message: None,
            })?;
            Ok::<_, steve_store::StoreError>(())
        })
        .expect("seed workflow");

    let (status, _, item_body) = send_req(
        &e.app,
        Some(&e.cookie),
        "GET",
        &format!("/api/items/{parent_id}"),
    )
    .await;
    assert_eq!(status, 200, "{item_body}");
    let item_json: Value = serde_json::from_str(&item_body).expect("item json");
    let session_subtasks: HashMap<String, Vec<SessionSubtaskSummary>> = serde_json::from_value(
        item_json
            .get("sessionSubtasks")
            .cloned()
            .expect("sessionSubtasks field on item response"),
    )
    .expect("typed sessionSubtasks map");
    let parent_subs = session_subtasks
        .get(&parent_sess.id)
        .expect("parent session subtasks");
    assert_eq!(parent_subs.len(), 3);
    assert_eq!(parent_subs[0].id, "sub_parent_usage");
    assert_eq!(parent_subs[0].title, "Audit security");
    assert_eq!(parent_subs[0].actor.as_deref(), Some("reviewer"));
    assert_eq!(parent_subs[0].duration_ms, Some(1400));
    assert_eq!(parent_subs[0].status, SessionSubtaskStatus::Done);
    let usage = parent_subs[0]
        .usage
        .as_ref()
        .expect("explicitly reported subtask usage preserved across settled update");
    assert_eq!(usage.input, Some(1200));
    assert_eq!(usage.output, Some(350));
    assert_eq!(usage.cache_read, Some(400));
    assert_eq!(usage.reasoning, Some(75));
    assert_eq!(
        usage.cost.as_ref().map(|c| c.decimal.as_str()),
        Some("0.0125"),
        "blank cost decimal must not overwrite prior valid cost"
    );
    assert_eq!(parent_subs[1].id, "sub_parent_context_only");
    let ctx_usage = parent_subs[1]
        .usage
        .as_ref()
        .expect("context_used/context_limit alone must be retained");
    assert_eq!(ctx_usage.context_used, Some(4096));
    assert_eq!(ctx_usage.context_limit, Some(128000));
    assert!(ctx_usage.cost.is_none());
    assert_eq!(parent_subs[2].id, "sub_parent_no_usage");
    assert!(
        parent_subs[2].usage.is_none(),
        "unreported subtask usage must stay None"
    );

    // Cross-workspace isolation: querying parent_sess.id under another workspace returns empty.
    let cross_ws = e
        .store
        .read(|r| {
            steve_store::item_repo::session_subtasks_summaries(
                r,
                "other-workspace",
                std::slice::from_ref(&parent_sess.id),
            )
        })
        .expect("cross-workspace query");
    assert!(
        cross_ws.is_empty(),
        "session_subtasks_summaries must filter by sessions.workspace_id, got {cross_ws:?}"
    );

    let (wf_status, _, wf_body) = send_req(
        &e.app,
        Some(&e.cookie),
        "GET",
        &format!("/api/items/{parent_id}/workflow"),
    )
    .await;
    assert_eq!(wf_status, 200, "{wf_body}");
    let wf_resp: ItemWorkflowResponse = serde_json::from_str(&wf_body).expect("wf json");
    let run = wf_resp.run.expect("wf run");
    assert_eq!(run.attempts.len(), 1);
    assert_eq!(run.attempts[0].child_sessions.len(), 1);
    assert_eq!(run.attempts[0].child_sessions[0].session_id, child_sess.id);
    assert_eq!(run.attempts[0].child_sessions[0].subtasks.len(), 1);
    assert_eq!(
        run.attempts[0].child_sessions[0].subtasks[0].origin,
        SessionSubtaskOrigin::Subagent
    );
    assert_eq!(
        run.attempts[0].child_sessions[0].subtasks[0].title,
        "Inspect migrations"
    );
    assert!(
        run.attempts[0].child_sessions[0].subtasks[0]
            .usage
            .is_none()
    );

    let metrics_text = metrics_handle().render();
    assert!(
        metrics_text.contains("steve_item_session_subtasks_queries_total"),
        "expected item session subtasks metric in prometheus output"
    );
}
