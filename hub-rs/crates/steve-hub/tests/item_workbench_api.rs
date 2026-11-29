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
    NewWfAttempt, NewWfCall, WfAttemptStatus, WfCallStatus, WorkflowRuns,
};
use steve_store::{NewItem, NewWorkspace, Store, WS};
use steve_types::{
    ItemGitFileDiffResponse, ItemGitFileDiffStatus, ItemGitResponse, ItemGitStatus,
    ItemWorkflowAttemptStatus, ItemWorkflowCallStatus, ItemWorkflowResponse,
    ItemWorkflowReviewGate, ItemWorkflowReviewGateFailure, ItemWorkflowRunStatus,
};
use tower::ServiceExt as _;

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
    app: axum::Router,
    cookie: String,
    owner_id: String,
    store: Store,
}

async fn send_req(
    app: &axum::Router,
    cookie: Option<&str>,
    method: &str,
    path: &str,
) -> (u16, axum::http::HeaderMap, String) {
    let mut b = Request::builder()
        .method(Method::from_bytes(method.as_bytes()).expect("method"))
        .uri(path)
        .header(header::HOST, "127.0.0.1:18798");
    if let Some(c) = cookie {
        b = b.header(header::COOKIE, c);
    }
    let mut req = b.body(Body::empty()).expect("request");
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

async fn start_hub() -> Env {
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
    let store = w.modules.as_ref().expect("modules").store.clone();
    let st = AppState::new(cfg.clone(), w.backend, w.domain, bus)
        .with_modules(w.modules)
        .with_workspaces(Some(w.workspaces));
    let b = st.backend.clone();
    tokio::task::spawn_blocking(move || b.ensure_workspace())
        .await
        .expect("join")
        .expect("ensure workspace");
    st.domain.seed().await.expect("seed");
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
                source: Some(("manual".into(), "manual".into())),
                parent: None,
                tags: vec![],
                requested_by: None,
            },
        )
        .expect("create item")
        .expect("item created");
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
