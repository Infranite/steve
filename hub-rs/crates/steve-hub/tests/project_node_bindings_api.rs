//! Project <-> Node binding API contract and security boundary tests (#744-B7).
//! Runs the full Axum Hub router in-process via `tower::ServiceExt::oneshot` with no sockets.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;

use axum::body::{Body, to_bytes};
use axum::extract::ConnectInfo;
use axum::http::Request;
use serde_json::{Value, json};
use steve_hub::api::AppState;
use steve_hub::bus::Bus;
use steve_hub::config::Config;
use steve_hub::wire::workspaces::Workspaces;
use steve_store::StoreError;
use tower::ServiceExt;

#[path = "support/local_node.rs"]
mod local_node;

struct TestHub {
    home: tempfile::TempDir,
    _local_node: Option<local_node::AttachedLocalNode>,
    app: axum::Router,
    cookie: String,
    owner_id: String,
    workspaces: Arc<Workspaces>,
    store: steve_store::Store,
}

impl TestHub {
    async fn start() -> Self {
        steve_modules::net::forbid_in_this_process();
        let home = tempfile::tempdir().expect("tmp");
        let h = home.path().to_path_buf();
        let mut vars: HashMap<String, String> = HashMap::new();
        for (k, v) in [
            ("HOME", h.display().to_string()),
            ("STEVE_HOME", h.join("steve").display().to_string()),
            ("STEVE_PORT", "18705".into()),
            ("STEVE_HOST", "127.0.0.1".into()),
            ("STEVE_PUBLIC_URL", "http://127.0.0.1:18705".into()),
            ("STEVE_DEV_LOGIN", "1".into()),
            ("STEVE_REPO", "/nonexistent".into()),
            ("STEVE_VAULT_KEYSTORE", "file".into()),
            ("STEVE_FORBID_REAL_HOSTS", "1".into()),
            ("STEVE_LOCAL_NODE_PORT", "0".into()),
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
        let local_node = local_node::attach(&w, &cfg, &vars).await;
        let store = w.modules.as_ref().expect("modules").store.clone();
        let workspaces = w.workspaces.clone();
        let st = AppState::new(cfg.clone(), w.backend, w.domain, bus)
            .with_nodes(w.nodes.clone())
            .with_workspaces(Some(w.workspaces.clone()))
            .with_modules(w.modules);
        st.runtimes.set_harnesses(w.harnesses.clone());
        steve_hub::app::boot(&st).await.expect("boot");
        local_node::start_jobs(w.jobs, &st.jobs);
        let app = steve_hub::app::app(st, w.auth, w.mcp, w.module_routes, w.root_routes);

        let login = Request::builder()
            .method("GET")
            .uri("/auth/dev")
            .header("host", "127.0.0.1:18705")
            .extension(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 18705))))
            .body(Body::empty())
            .unwrap();
        let resp = app.clone().oneshot(login).await.unwrap();
        let status = resp.status();
        let cookie = resp
            .headers()
            .get_all("set-cookie")
            .iter()
            .filter_map(|v| v.to_str().ok())
            .find(|c| c.starts_with("steve_session="))
            .map(|c| c.split(';').next().unwrap_or_default().to_string())
            .unwrap_or_else(|| panic!("dev login failed ({status})"));

        let owner_id = store
            .read::<_, StoreError>(|r| steve_store::UserRows(r).first_owner())
            .expect("owner lookup")
            .expect("owner user id");
        Self {
            home,
            _local_node: local_node,
            app,
            cookie,
            owner_id,
            workspaces,
            store,
        }
    }

    async fn call_as(
        &self,
        cookie: &str,
        ws: Option<&str>,
        method: &str,
        path: &str,
        body: Option<Value>,
    ) -> (u16, Value) {
        let mut cookie_hdr = cookie.to_string();
        if let Some(ws) = ws {
            cookie_hdr.push_str(&format!("; steve_ws={ws}"));
        }
        let mut req = Request::builder()
            .method(method)
            .uri(path)
            .header("host", "127.0.0.1:18705")
            .header("cookie", cookie_hdr)
            .header("origin", "http://127.0.0.1:18705")
            .extension(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 18705))));
        if let Some(ws) = ws {
            req = req.header("x-steve-ws", ws);
        }
        let body = match body {
            Some(v) => {
                req = req.header("content-type", "application/json");
                Body::from(v.to_string())
            }
            None => Body::empty(),
        };
        let resp = self
            .app
            .clone()
            .oneshot(req.body(body).unwrap())
            .await
            .unwrap();
        let status = resp.status().as_u16();
        let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        let text = String::from_utf8_lossy(&bytes).into_owned();
        let val = serde_json::from_str(&text).unwrap_or(Value::String(text));
        (status, val)
    }

    async fn call(&self, method: &str, path: &str, body: Option<Value>) -> (u16, Value) {
        self.call_as(&self.cookie, None, method, path, body).await
    }

    fn seed_node(&self, node_id: &str, name: &str, owner: &str, paused: bool) {
        self.store
            .write::<_, StoreError>(|tx| {
                let code = format!("pair-{node_id}");
                steve_store::nodes::create_pairing_as(tx, &code, owner, 1, 9999, true)?;
                steve_store::nodes::claim_pairing(
                    tx,
                    &code,
                    &steve_store::nodes::NewNode {
                        node_id,
                        name,
                        pubkey: &[3u8; 32],
                        fingerprint: node_id,
                    },
                    2,
                )?;
                if paused {
                    assert!(steve_store::nodes::set_state(
                        tx, node_id, owner, "active", "paused"
                    )?);
                }
                Ok(())
            })
            .unwrap();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn project_node_bindings_crud_and_local_root_sync() {
    let hub = TestHub::start().await;
    let proj_dir = hub.home.path().join("repo-alpha");
    std::fs::create_dir_all(&proj_dir).unwrap();
    let proj_path = std::fs::canonicalize(&proj_dir)
        .unwrap()
        .display()
        .to_string();

    // 1) POST /api/projects creates the project and atomically seeds an active `local` binding.
    let (s, created) = hub
        .call(
            "POST",
            "/api/projects",
            Some(json!({
                "name": "Alpha",
                "description": "alpha repo",
                "path": proj_path,
            })),
        )
        .await;
    assert_eq!(s, 200, "project create failed: {created}");
    let pid = created["id"].as_str().expect("project id").to_owned();

    let (s, listed) = hub
        .call("GET", &format!("/api/projects/{pid}/nodes"), None)
        .await;
    assert_eq!(s, 200, "{listed}");
    assert_eq!(listed["editable"], true);
    assert_eq!(listed["unavailable_bindings"], 0);
    assert_eq!(listed["bindings"].as_array().unwrap().len(), 1);
    assert_eq!(listed["bindings"][0]["node_id"], "local");
    assert_eq!(listed["bindings"][0]["status"], "active");
    assert_eq!(listed["bindings"][0]["mode"], "directory");

    // 2) Move `local` binding to a new existing directory with a trailing slash:
    //    must strip trailing slash, sync projects.path + local roots + Subject::Project placement,
    //    and reject missing paths and symlinks pointing to `/`.
    let proj_beta_dir = hub.home.path().join("repo-beta");
    std::fs::create_dir_all(&proj_beta_dir).unwrap();
    let proj_beta_path = std::fs::canonicalize(&proj_beta_dir)
        .unwrap()
        .display()
        .to_string();
    let (s, moved) = hub
        .call(
            "PUT",
            &format!("/api/projects/{pid}/nodes/local"),
            Some(json!({
                "mode": "directory",
                "path": format!("{proj_beta_path}/"),
            })),
        )
        .await;
    assert_eq!(s, 200, "local directory move failed: {moved}");
    assert_eq!(
        moved["path"], proj_beta_path,
        "trailing slash must be stripped on store"
    );
    let proj_row = hub.store.projects().get(&pid).unwrap().unwrap();
    assert_eq!(
        proj_row.path, proj_beta_path,
        "projects.path must stay in single-truth sync with local binding"
    );
    assert_eq!(proj_row.device_id, "hub");
    assert!(
        hub.workspaces
            .local_roots()
            .unwrap()
            .iter()
            .any(|r| r.path == std::path::Path::new(&proj_beta_path)),
        "new local binding path must appear in local Node roots"
    );
    assert!(
        hub.workspaces
            .placement_of(steve_hub::wire::workspaces::Subject::Project(&pid))
            .is_ok(),
        "Subject::Project placement must succeed after moving local binding"
    );

    let (s, err) = hub
        .call(
            "PUT",
            &format!("/api/projects/{pid}/nodes/local"),
            Some(json!({ "mode": "directory", "path": "/nonexistent/steve/dir" })),
        )
        .await;
    assert_eq!(s, 400, "missing local dir must return 400: {err}");

    #[cfg(unix)]
    {
        let root_link = hub.home.path().join("symlink-to-root");
        std::os::unix::fs::symlink("/", &root_link).unwrap();
        let (s, err) = hub
            .call(
                "PUT",
                &format!("/api/projects/{pid}/nodes/local"),
                Some(json!({
                    "mode": "directory",
                    "path": root_link.display().to_string(),
                })),
            )
            .await;
        assert_eq!(
            s, 400,
            "symlink pointing to `/` must be canonicalized and rejected: {err}"
        );
    }

    // 3) Remote Node binding & RemoteGit fail closed in PR 1 (preventing LLM dispatch deadlock),
    //    while still enforcing path traversal, degenerate root, remote_url, and paused-node checks.
    hub.seed_node("nod_mbp", "Studio-Mac", &hub.owner_id, false);
    for bad_remote_path in ["/srv/../etc", "work/../etc", "//", "/.", "/.."] {
        let (s, err) = hub
            .call(
                "PUT",
                &format!("/api/projects/{pid}/nodes/nod_mbp"),
                Some(json!({ "mode": "directory", "path": bad_remote_path })),
            )
            .await;
        assert_eq!(
            s, 400,
            "remote path `{bad_remote_path}` must fail validation: {err}"
        );
    }
    let (s, err) = hub
        .call(
            "PUT",
            &format!("/api/projects/{pid}/nodes/nod_mbp"),
            Some(json!({ "mode": "directory", "path": "/srv/work/alpha" })),
        )
        .await;
    assert_eq!(
        s, 409,
        "PR 1 must fail closed instead of storing unexecutable active remote binding: {err}"
    );
    let (s, err) = hub
        .call(
            "PUT",
            &format!("/api/projects/{pid}/nodes/nod_mbp"),
            Some(json!({ "mode": "remote_git" })),
        )
        .await;
    assert_eq!(s, 409, "remote_git without remote_url must fail: {err}");

    let (s, err) = hub
        .call(
            "PUT",
            &format!("/api/projects/{pid}/nodes/local"),
            Some(json!({ "mode": "directory", "path": "/.." })),
        )
        .await;
    assert_eq!(s, 400, "root path traversal must fail: {err}");

    // Duplicate local path check: re-binding the same project to its own path is idempotent,
    // while binding a second project in the same workspace to that path is rejected with 400.
    let (s, rebound) = hub
        .call(
            "PUT",
            &format!("/api/projects/{pid}/nodes/local"),
            Some(json!({ "mode": "directory", "path": proj_beta_path })),
        )
        .await;
    assert_eq!(s, 200, "idempotent local re-bind must succeed: {rebound}");
    let proj_gamma = hub.home.path().join("repo-gamma");
    std::fs::create_dir_all(&proj_gamma).unwrap();
    let proj_gamma_path = std::fs::canonicalize(&proj_gamma)
        .unwrap()
        .display()
        .to_string();
    let (s, created_gamma) = hub
        .call(
            "POST",
            "/api/projects",
            Some(json!({ "name": "Gamma", "path": proj_gamma_path })),
        )
        .await;
    assert_eq!(s, 200, "{created_gamma}");
    let pid_gamma = created_gamma["id"].as_str().expect("gamma id").to_owned();
    let (s, dup_err) = hub
        .call(
            "PUT",
            &format!("/api/projects/{pid_gamma}/nodes/local"),
            Some(json!({ "mode": "directory", "path": proj_beta_path })),
        )
        .await;
    assert_eq!(
        s, 400,
        "binding another project's local path must fail with 400: {dup_err}"
    );

    // 4) DELETE /api/projects/{id}/nodes/local unbinds local, removes it from local Node roots,
    //    and clears legacy projects.device_id/path atomically.
    let (s, deleted) = hub
        .call("DELETE", &format!("/api/projects/{pid}/nodes/local"), None)
        .await;
    assert_eq!(s, 200, "local unbind failed: {deleted}");
    assert!(
        !hub.workspaces
            .local_roots()
            .unwrap()
            .iter()
            .any(|r| r.path == std::path::Path::new(&proj_beta_path)),
        "unbinding local must remove project path from local roots"
    );
    let proj_after_unbind = hub.store.projects().get(&pid).unwrap().unwrap();
    assert_eq!(proj_after_unbind.device_id, "");
    assert_eq!(proj_after_unbind.path, "");

    // Seed a remote binding row directly (e.g. from migration backfill) to verify pausing hides it
    // behind `unavailable_bindings`, and re-binding a paused remote Node returns 409.
    hub.store
        .write::<_, StoreError>(|tx| {
            steve_store::projects::upsert_binding(
                tx,
                &steve_store::projects::UpsertProjectNodeBinding {
                    project_id: &pid,
                    workspace_id: steve_store::WS,
                    node_id: "nod_mbp",
                    status: steve_types::ProjectNodeBindingStatus::Active,
                    mode: steve_types::ProjectNodeBindingMode::Directory,
                    path: Some("/srv/work/alpha"),
                    access_status: steve_types::ProjectNodeAccessStatus::Unknown,
                    access_reason: None,
                    access_detail: None,
                    verified_at: None,
                    next_check_at: None,
                    proposed_by: None,
                    proposed_reason: None,
                    decision_id: None,
                },
            )?;
            assert!(steve_store::nodes::set_state(
                tx,
                "nod_mbp",
                &hub.owner_id,
                "active",
                "paused"
            )?);
            Ok(())
        })
        .unwrap();
    let (s, listed) = hub
        .call("GET", &format!("/api/projects/{pid}/nodes"), None)
        .await;
    assert_eq!(s, 200, "{listed}");
    assert!(listed["bindings"].as_array().unwrap().is_empty());
    assert_eq!(listed["unavailable_bindings"], 1);
    let stale = listed["stale_bindings"].as_array().unwrap();
    assert_eq!(stale.len(), 1, "owner should see stale binding details");
    assert_eq!(stale[0]["node_id"], "nod_mbp");

    let (s, err) = hub
        .call(
            "PUT",
            &format!("/api/projects/{pid}/nodes/nod_mbp"),
            Some(json!({ "mode": "directory", "path": "/srv/work/alpha" })),
        )
        .await;
    assert_eq!(s, 409, "paused remote node must return 409: {err}");

    // 6) Archived projects reject bind (PUT), unbind (DELETE), and prune (POST) with 409.
    let (s, archived) = hub
        .call(
            "PATCH",
            &format!("/api/projects/{pid}"),
            Some(json!({ "archived": true })),
        )
        .await;
    assert_eq!(s, 200, "{archived}");
    let (s, err) = hub
        .call(
            "PUT",
            &format!("/api/projects/{pid}/nodes/local"),
            Some(json!({ "mode": "directory", "path": proj_path })),
        )
        .await;
    assert_eq!(s, 409, "archived project must reject bind: {err}");
    let (s, err) = hub
        .call(
            "DELETE",
            &format!("/api/projects/{pid}/nodes/nod_mbp"),
            None,
        )
        .await;
    assert_eq!(s, 409, "archived project must reject unbind: {err}");
    let (s, err) = hub
        .call("POST", &format!("/api/projects/{pid}/nodes/prune"), None)
        .await;
    assert_eq!(s, 409, "archived project must reject prune: {err}");

    // 7) Unarchiving and pruning removes stale remote bindings while preserving local bindings,
    //    writes a `project.node.prune` audit event, and is idempotent on repeat calls.
    let (s, unarchived) = hub
        .call(
            "PATCH",
            &format!("/api/projects/{pid}"),
            Some(json!({ "archived": false })),
        )
        .await;
    assert_eq!(s, 200, "{unarchived}");
    let (s, bound_local) = hub
        .call(
            "PUT",
            &format!("/api/projects/{pid}/nodes/local"),
            Some(json!({ "mode": "directory", "path": proj_path })),
        )
        .await;
    assert_eq!(s, 200, "{bound_local}");
    let (s, pruned) = hub
        .call("POST", &format!("/api/projects/{pid}/nodes/prune"), None)
        .await;
    assert_eq!(s, 200, "prune failed: {pruned}");
    assert_eq!(pruned["project_id"], pid);
    assert_eq!(pruned["removed"], json!(["nod_mbp"]));
    let (s, after_prune) = hub
        .call("GET", &format!("/api/projects/{pid}/nodes"), None)
        .await;
    assert_eq!(s, 200, "{after_prune}");
    assert_eq!(after_prune["unavailable_bindings"], 0);
    assert!(after_prune["stale_bindings"].as_array().unwrap().is_empty());
    assert_eq!(after_prune["bindings"].as_array().unwrap().len(), 1);
    assert_eq!(after_prune["bindings"][0]["node_id"], "local");
    let (s, pruned_again) = hub
        .call("POST", &format!("/api/projects/{pid}/nodes/prune"), None)
        .await;
    assert_eq!(s, 200, "{pruned_again}");
    assert!(pruned_again["removed"].as_array().unwrap().is_empty());
    let (s, audit_page) = hub.call("GET", "/api/audit?limit=50", None).await;
    assert_eq!(s, 200, "{audit_page}");
    let has_prune_audit = audit_page["entries"]
        .as_array()
        .unwrap()
        .iter()
        .any(|a| a["action"] == "project.node.prune" && a["target"] == pid);
    assert!(
        has_prune_audit,
        "expected project.node.prune audit entry: {audit_page}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn project_endpoints_enforce_owner_and_anti_enumeration_boundaries() {
    let hub = TestHub::start().await;
    let proj_dir = hub.home.path().join("repo-sec");
    std::fs::create_dir_all(&proj_dir).unwrap();
    let proj_path = std::fs::canonicalize(&proj_dir)
        .unwrap()
        .display()
        .to_string();

    // Instance owner creates a project in default workspace + two remote Nodes (active & paused).
    let (s, created) = hub
        .call(
            "POST",
            "/api/projects",
            Some(json!({ "name": "SecProj", "path": proj_path })),
        )
        .await;
    assert_eq!(s, 200, "{created}");
    let default_pid = created["id"].as_str().expect("project id").to_owned();

    hub.seed_node("nod_owner_active", "OwnerActive", &hub.owner_id, false);
    hub.seed_node("nod_owner_paused", "OwnerPaused", &hub.owner_id, true);
    hub.store
        .write::<_, StoreError>(|tx| {
            steve_store::projects::upsert_binding(
                tx,
                &steve_store::projects::UpsertProjectNodeBinding {
                    project_id: &default_pid,
                    workspace_id: steve_store::WS,
                    node_id: "nod_owner_paused",
                    status: steve_types::ProjectNodeBindingStatus::Active,
                    mode: steve_types::ProjectNodeBindingMode::Directory,
                    path: Some("/srv/private/sec"),
                    access_status: steve_types::ProjectNodeAccessStatus::Unknown,
                    access_reason: None,
                    access_detail: None,
                    verified_at: None,
                    next_check_at: None,
                    proposed_by: None,
                    proposed_reason: None,
                    decision_id: None,
                },
            )?;
            Ok(())
        })
        .unwrap();

    // Seed Bob: non-instance-owner member in `default`, and workspace owner of a separate workspace.
    let bob_token = "tok_bob_project_bindings";
    let bob_id = steve_store::testkit::hub::api::seed_member_session(
        &hub.store,
        "sub_bob_bindings",
        "Bob",
        &[steve_store::WS],
        bob_token,
    )
    .unwrap();
    let bob_cookie = format!("steve_session={bob_token}");

    // 1) Non-owner member cannot POST /api/projects or mutate bindings in `default`.
    let (s, err) = hub
        .call_as(
            &bob_cookie,
            Some(steve_store::WS),
            "POST",
            "/api/projects",
            Some(json!({ "name": "Sneaky", "path": proj_path })),
        )
        .await;
    assert_eq!(s, 403, "non-owner POST /api/projects must be 403: {err}");

    let (s, err) = hub
        .call_as(
            &bob_cookie,
            Some(steve_store::WS),
            "PUT",
            &format!("/api/projects/{default_pid}/nodes/nod_owner_active"),
            Some(json!({ "mode": "directory", "path": "/tmp/x" })),
        )
        .await;
    assert_eq!(s, 403, "non-owner PUT binding must be 403: {err}");

    let (s, err) = hub
        .call_as(
            &bob_cookie,
            Some(steve_store::WS),
            "DELETE",
            &format!("/api/projects/{default_pid}/nodes/local"),
            None,
        )
        .await;
    assert_eq!(s, 403, "non-owner DELETE binding must be 403: {err}");

    let (s, err) = hub
        .call_as(
            &bob_cookie,
            Some(steve_store::WS),
            "POST",
            &format!("/api/projects/{default_pid}/nodes/prune"),
            None,
        )
        .await;
    assert_eq!(s, 403, "non-owner POST prune must be 403: {err}");

    let (s, listed) = hub
        .call_as(
            &bob_cookie,
            Some(steve_store::WS),
            "GET",
            &format!("/api/projects/{default_pid}/nodes"),
            None,
        )
        .await;
    assert_eq!(s, 200, "{listed}");
    assert_eq!(listed["editable"], false);
    assert_eq!(listed["unavailable_bindings"], 1);
    assert!(
        listed["stale_bindings"].as_array().unwrap().is_empty(),
        "non-owner must not receive stale remote binding details: {listed}"
    );

    // 2) Give Bob his own workspace where Bob is workspace owner (still NOT instance owner)
    //    and a project inside it.
    let ws_bob = hub
        .store
        .workspaces()
        .create(
            &steve_store::NewWorkspace {
                name: "Bob WS".into(),
                description: None,
                item_prefix: None,
            },
            &bob_id,
        )
        .unwrap();
    let bob_proj = hub
        .store
        .projects()
        .create(
            &ws_bob.id,
            &steve_store::NewProject {
                name: "BobProj".into(),
                path: "/srv/work/bob-proj".into(),
                kind: "git".into(),
                device_id: "nod_bob".into(),
                worktree: true,
                ..Default::default()
            },
        )
        .unwrap();

    // Workspace owner without instance owner role still cannot bind or unbind Hub host filesystem (`local`).
    let (s, err) = hub
        .call_as(
            &bob_cookie,
            Some(&ws_bob.id),
            "PUT",
            &format!("/api/projects/{}/nodes/local", bob_proj.id),
            Some(json!({ "mode": "directory", "path": proj_path })),
        )
        .await;
    assert_eq!(
        s, 403,
        "non-instance-owner workspace owner must not bind local host paths: {err}"
    );
    let (s, err) = hub
        .call_as(
            &bob_cookie,
            Some(&ws_bob.id),
            "DELETE",
            &format!("/api/projects/{}/nodes/local", bob_proj.id),
            None,
        )
        .await;
    assert_eq!(
        s, 403,
        "non-instance-owner workspace owner must not unbind local host paths: {err}"
    );

    // 3) Anti-enumeration (#744-B7): probing another user's active Node, paused Node, and a
    //    nonexistent Node must return identical 404 responses.
    let (s_active, b_active) = hub
        .call_as(
            &bob_cookie,
            Some(&ws_bob.id),
            "PUT",
            &format!("/api/projects/{}/nodes/nod_owner_active", bob_proj.id),
            Some(json!({ "mode": "directory", "path": "/tmp/a" })),
        )
        .await;
    let (s_paused, b_paused) = hub
        .call_as(
            &bob_cookie,
            Some(&ws_bob.id),
            "PUT",
            &format!("/api/projects/{}/nodes/nod_owner_paused", bob_proj.id),
            Some(json!({ "mode": "directory", "path": "/tmp/b" })),
        )
        .await;
    let (s_missing, b_missing) = hub
        .call_as(
            &bob_cookie,
            Some(&ws_bob.id),
            "PUT",
            &format!("/api/projects/{}/nodes/nod_does_not_exist", bob_proj.id),
            Some(json!({ "mode": "directory", "path": "/tmp/c" })),
        )
        .await;
    assert_eq!(s_active, 404, "other user active node: {b_active}");
    assert_eq!(s_paused, 404, "other user paused node: {b_paused}");
    assert_eq!(s_missing, 404, "missing node: {b_missing}");
    assert_eq!(b_active, b_missing, "active node must not leak existence");
    assert_eq!(b_paused, b_missing, "paused node must not leak state");
}

#[tokio::test(flavor = "multi_thread")]
async fn offline_node_project_outputs_report_device_offline() {
    let hub = TestHub::start().await;
    let proj_dir = hub.home.path().join("repo-offline-output");
    std::fs::create_dir_all(proj_dir.join("docs")).unwrap();
    std::fs::write(proj_dir.join("docs/说明.md"), "# 标题\n\n正文").unwrap();
    let proj_path = std::fs::canonicalize(&proj_dir)
        .unwrap()
        .display()
        .to_string();

    let (s, created) = hub
        .call(
            "POST",
            "/api/projects",
            Some(json!({ "name": "OfflineOutputProj", "path": proj_path })),
        )
        .await;
    assert_eq!(s, 200, "{created}");
    let pid = created["id"].as_str().expect("project id").to_owned();

    let db = hub.home.path().join("steve/data/steve.sqlite3");
    steve_store::testkit::hub::api::seed_output_item(&db, &pid).unwrap();
    steve_store::testkit::hub::api::seed_output_artifact(
        &db,
        "doc",
        "document",
        "说明",
        "docs/说明.md",
    )
    .unwrap();
    steve_store::testkit::hub::api::seed_output_artifact(
        &db,
        "clip",
        "file",
        "视频",
        "media/clip.mp4",
    )
    .unwrap();
    steve_store::testkit::hub::api::put_project_on_offline_node(&db).unwrap();

    let (s, v) = hub
        .call("GET", "/api/items/i1/artifacts/doc/preview", None)
        .await;
    assert_eq!(
        (s, v),
        (
            503,
            json!({
                "error": "设备离线",
                "code": "unavailable",
                "retry": {"kind": "later", "after_ms": null},
                "reason": null,
                "params": {}
            })
        )
    );
    let (s_raw, v_raw) = hub
        .call("GET", "/api/items/i1/artifacts/clip/raw", None)
        .await;
    assert_eq!(s_raw, 503, "{v_raw}");
    assert_eq!(v_raw["error"], "设备离线");
}
