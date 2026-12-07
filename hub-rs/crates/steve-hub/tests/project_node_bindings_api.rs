//! Project <-> Node binding API contract and security boundary tests.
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
use steve_hub::nodes::NodeService;
use steve_hub::wire::project_access::ProjectAccessService;
use steve_hub::wire::workspaces::Workspaces;
use steve_node_api as na;
use steve_node_api::testkit::FakeNode;
use steve_store::StoreError;
use tower::ServiceExt;

#[path = "support/local_node.rs"]
mod local_node;

struct AttachedFakeRemote {
    fake: Arc<FakeNode>,
    _hub_conn: Arc<steve_node_wire::Conn>,
    _node_conn: Arc<steve_node_wire::Conn>,
}

struct TestHub {
    home: tempfile::TempDir,
    _local_node: Option<local_node::AttachedLocalNode>,
    app: axum::Router,
    cookie: String,
    owner_id: String,
    workspaces: Arc<Workspaces>,
    nodes: Arc<NodeService>,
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
        let nodes = w.nodes.clone().expect("nodes service");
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
            nodes,
            store,
        }
    }

    fn attach_remote_fake(&self, node_id: &str, features: Vec<String>) -> AttachedFakeRemote {
        let fake = FakeNode::new(node_id);
        fake.set_features(features);
        let nid = na::NodeId::new(node_id).unwrap();
        let (hub_end, node_end) = steve_node_wire::testkit::pair();
        let hub_server = Arc::new(steve_node_wire::ServeHub {
            sink: self.nodes.fleet.sink_for(&nid),
            tools: self.nodes.fleet.tools_for(&nid),
            files: Some(self.nodes.fleet.files_for(&nid)),
            secrets: None,
        });
        let node_server = steve_node_wire::NodeServer::new(fake.clone());
        let hub_conn = steve_node_wire::Conn::spawn(
            hub_end.sink,
            hub_end.stream,
            1,
            hub_server,
            steve_node_wire::ConnOptions {
                side: "h",
                ..Default::default()
            },
        );
        let node_conn = steve_node_wire::Conn::spawn(
            node_end.sink,
            node_end.stream,
            1,
            node_server,
            steve_node_wire::ConnOptions {
                side: "n",
                ..Default::default()
            },
        );
        assert!(self.nodes.registry.install(node_id, 1, hub_conn.clone()));
        assert!(
            self.nodes
                .fleet
                .attach_link(&nid, hub_conn.clone(), false, na::PROTOCOL)
        );
        AttachedFakeRemote {
            fake,
            _hub_conn: hub_conn,
            _node_conn: node_conn,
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
    assert_eq!(s, 409, "missing local dir must fail verification: {err}");
    assert_eq!(err["access_reason"], "dir_missing");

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
        assert!(
            matches!(s, 400 | 409),
            "symlink pointing to `/` must be canonicalized and rejected: ({s}) {err}"
        );
    }

    // 3) Pre-bind mandatory verification: offline remote Node fails closed with 503;
    //    bad remote paths fail with 400; once linked with repo-access-check, PUT verifies and activates.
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
    let (s, offline_err) = hub
        .call(
            "PUT",
            &format!("/api/projects/{pid}/nodes/nod_mbp"),
            Some(json!({
                "mode": "directory",
                "path": "/srv/work/alpha",
            })),
        )
        .await;
    assert_eq!(
        s, 503,
        "offline remote node must refuse bind: {offline_err}"
    );
    assert_eq!(offline_err["access_reason"], "node_offline");

    let _mbp = hub.attach_remote_fake("nod_mbp", vec![na::FEATURE_REPO_ACCESS_CHECK.into()]);
    let (s, bound) = hub
        .call(
            "PUT",
            &format!("/api/projects/{pid}/nodes/nod_mbp"),
            Some(json!({
                "mode": "directory",
                "path": "/srv/work/alpha",
            })),
        )
        .await;
    assert_eq!(s, 200, "remote node bind failed: {bound}");
    assert_eq!(bound["node_id"], "nod_mbp");
    assert_eq!(bound["status"], "active");
    assert_eq!(bound["mode"], "directory");
    assert_eq!(bound["path"], "/srv/work/alpha");
    assert_eq!(bound["access_status"], "verified");
    assert!(bound["verified_at"].is_i64());
    assert!(bound["next_check_at"].is_i64());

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

    // 4) DELETE /api/projects/{id}/nodes/local unbinds local and removes it from local Node roots;
    //    because `nod_mbp` is still an active directory binding, projects.device_id/path falls over cleanly.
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
    assert_eq!(proj_after_unbind.device_id, "nod_mbp");
    assert_eq!(proj_after_unbind.path, "/srv/work/alpha");

    // 5) Pausing the remote Node hides it behind `unavailable_bindings` and refuses re-binding.
    hub.store
        .write::<_, StoreError>(|tx| {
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

    // 3) Anti-enumeration: probing another user's active Node, paused Node, and a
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

#[tokio::test(flavor = "multi_thread")]
async fn node_repo_access_verification_periodic_alerts_and_proposals() {
    let hub = TestHub::start().await;
    let proj_dir = hub.home.path().join("repo-access");
    std::fs::create_dir_all(&proj_dir).unwrap();
    let proj_path = std::fs::canonicalize(&proj_dir)
        .unwrap()
        .display()
        .to_string();

    let (s, created) = hub
        .call(
            "POST",
            "/api/projects",
            Some(json!({ "name": "AccessProj", "path": proj_path })),
        )
        .await;
    assert_eq!(s, 200, "{created}");
    let pid = created["id"].as_str().unwrap().to_owned();

    // Seed three remote Nodes owned by the workspace owner:
    // - nod_old: does not advertise FEATURE_REPO_ACCESS_CHECK
    // - nod_dev: capable, dynamically controlled in test
    // - nod_reject: capable, used to test proposal rejection
    hub.seed_node("nod_old", "OldMac", &hub.owner_id, false);
    hub.seed_node("nod_dev", "DevBox", &hub.owner_id, false);
    hub.seed_node("nod_reject", "RejectBox", &hub.owner_id, false);
    let _old = hub.attach_remote_fake("nod_old", vec![]);
    let dev = hub.attach_remote_fake("nod_dev", vec![na::FEATURE_REPO_ACCESS_CHECK.into()]);
    let _rej = hub.attach_remote_fake("nod_reject", vec![na::FEATURE_REPO_ACCESS_CHECK.into()]);

    // 1) Older Node without capability fails closed with unsupported_node.
    let (s, err) = hub
        .call(
            "PUT",
            &format!("/api/projects/{pid}/nodes/nod_old"),
            Some(json!({ "mode": "directory", "path": "/srv/work/access" })),
        )
        .await;
    assert_eq!(
        s, 409,
        "older node without capability must fail closed: {err}"
    );
    assert_eq!(err["access_reason"], "unsupported_node");
    assert!(
        hub.store
            .read(|r| steve_store::projects::binding(r, steve_store::WS, &pid, "nod_old"))
            .unwrap()
            .is_none(),
        "failed pre-bind check must not persist a binding"
    );

    // 2) Pre-bind mandatory check fails closed when Node reports Denied(AuthFailed).
    dev.fake.set_repo_access_handler(|_| {
        Ok(na::CheckRepoAccessResponse::denied(
            na::RepoAccessFailureCode::AuthFailed,
            "permission denied",
        ))
    });
    let (s, err) = hub
        .call(
            "PUT",
            &format!("/api/projects/{pid}/nodes/nod_dev"),
            Some(json!({ "mode": "directory", "path": "/srv/work/access" })),
        )
        .await;
    assert_eq!(s, 409, "denied bind must fail closed: {err}");
    assert_eq!(err["access_status"], "denied");
    assert_eq!(err["access_reason"], "auth_failed");
    assert!(
        hub.store
            .read(|r| steve_store::projects::binding(r, steve_store::WS, &pid, "nod_dev"))
            .unwrap()
            .is_none()
    );

    // 3) Once access is verified, bind activates with deterministic facts.
    dev.fake.clear_repo_access_handler();
    let (s, bound) = hub
        .call(
            "PUT",
            &format!("/api/projects/{pid}/nodes/nod_dev"),
            Some(json!({ "mode": "directory", "path": "/srv/work/access" })),
        )
        .await;
    assert_eq!(s, 200, "verified bind failed: {bound}");
    assert_eq!(bound["status"], "active");
    assert_eq!(bound["access_status"], "verified");
    assert!(bound["verified_at"].is_i64());
    let next_due = bound["next_check_at"].as_i64().unwrap();

    // 4) Periodic background re-check: access breaks -> status=invalid, excluded from dispatch,
    //    alert decision card opened in DecisionTier::Decide.
    let access_svc = ProjectAccessService::from_workspaces(hub.workspaces.clone());
    dev.fake.set_repo_access_handler(|_| {
        Ok(na::CheckRepoAccessResponse::denied(
            na::RepoAccessFailureCode::AuthFailed,
            "ssh key revoked",
        ))
    });
    let checked = access_svc.run_due_checks(next_due + 1_000).await.unwrap();
    assert!(checked >= 1);

    let invalid_row = hub
        .store
        .read(|r| steve_store::projects::binding(r, steve_store::WS, &pid, "nod_dev"))
        .unwrap()
        .expect("binding exists");
    assert_eq!(
        invalid_row.status,
        steve_types::ProjectNodeBindingStatus::Invalid
    );
    assert_eq!(
        invalid_row.access_status,
        steve_types::ProjectNodeAccessStatus::Denied
    );
    assert_eq!(
        invalid_row.access_reason,
        Some(steve_types::ProjectNodeAccessReason::AuthFailed)
    );
    let alert_id = invalid_row
        .decision_id
        .as_ref()
        .expect("alert decision id")
        .as_str()
        .to_owned();
    assert!(
        !hub.store
            .read(|r| steve_store::projects::active_binding_nodes(r, steve_store::WS, &pid))
            .unwrap()
            .contains(&"nod_dev".to_string()),
        "invalid binding must be excluded from active dispatch nodes"
    );

    let open_views = hub
        .store
        .read(|r| {
            use steve_store::views::Views;
            r.decision_views().open()
        })
        .unwrap();
    let alert_view = open_views
        .iter()
        .find(|d| d.id.as_str() == alert_id)
        .expect("alert card in open views");
    assert_eq!(alert_view.tier, steve_types::DecisionTier::Decide);
    assert_eq!(
        alert_view.subject_type,
        steve_types::PROJECT_NODE_ACCESS_ALERT_SUBJECT
    );
    assert_eq!(alert_view.options, vec!["recheck", "unbind"]);

    // 5) Subsequent failure updates the SAME open alert card in place (no duplicate cards).
    let invalid_due = invalid_row.next_check_at.unwrap().0;
    dev.fake.set_repo_access_handler(|_| {
        Ok(na::CheckRepoAccessResponse::denied(
            na::RepoAccessFailureCode::DirMissing,
            "directory removed",
        ))
    });
    access_svc
        .run_due_checks(invalid_due + 1_000)
        .await
        .unwrap();
    let updated_row = hub
        .store
        .read(|r| steve_store::projects::binding(r, steve_store::WS, &pid, "nod_dev"))
        .unwrap()
        .unwrap();
    assert_eq!(
        updated_row.decision_id.as_ref().map(|d| d.as_str()),
        Some(alert_id.as_str()),
        "alert card must be updated in place rather than duplicated"
    );
    assert_eq!(
        updated_row.access_reason,
        Some(steve_types::ProjectNodeAccessReason::DirMissing)
    );
    let open_alerts_count = hub
        .store
        .read(|r| {
            use steve_store::views::Views;
            r.decision_views().open()
        })
        .unwrap()
        .iter()
        .filter(|d| d.subject_type == steve_types::PROJECT_NODE_ACCESS_ALERT_SUBJECT)
        .count();
    assert_eq!(open_alerts_count, 1);

    // 6) Periodic recovery restores status=active and auto-closes the alert card.
    let updated_due = updated_row.next_check_at.unwrap().0;
    dev.fake.clear_repo_access_handler();
    access_svc
        .run_due_checks(updated_due + 1_000)
        .await
        .unwrap();
    let recovered = hub
        .store
        .read(|r| steve_store::projects::binding(r, steve_store::WS, &pid, "nod_dev"))
        .unwrap()
        .unwrap();
    assert_eq!(
        recovered.status,
        steve_types::ProjectNodeBindingStatus::Active
    );
    assert_eq!(
        recovered.access_status,
        steve_types::ProjectNodeAccessStatus::Verified
    );
    assert!(recovered.decision_id.is_none());
    let alert_after = hub
        .store
        .read(|r| steve_store::decision_repo::get(r, &alert_id))
        .unwrap()
        .unwrap();
    assert_eq!(alert_after.status, steve_types::DecisionStatus::Superseded);

    // 7) Alert card owner actions: manual verify opens alert -> recheck while broken returns 409
    //    -> unbind removes binding & resolves card.
    dev.fake.set_repo_access_handler(|_| {
        Ok(na::CheckRepoAccessResponse::denied(
            na::RepoAccessFailureCode::OutsideRoots,
            "outside roots",
        ))
    });
    let (s, verified_broken) = hub
        .call(
            "POST",
            &format!("/api/projects/{pid}/nodes/nod_dev/verify"),
            None,
        )
        .await;
    assert_eq!(s, 200, "manual verify failed: {verified_broken}");
    assert_eq!(verified_broken["status"], "invalid");
    let alert2_id = verified_broken["decision_id"]
        .as_str()
        .expect("new alert decision id")
        .to_owned();
    let (s, recheck_fail) = hub
        .call(
            "POST",
            &format!("/api/decisions/{alert2_id}"),
            Some(json!({ "choice": "recheck" })),
        )
        .await;
    assert_eq!(
        s, 409,
        "recheck while still broken must return 409: {recheck_fail}"
    );
    assert_eq!(recheck_fail["access_reason"], "outside_roots");

    let (s, unbound_dec) = hub
        .call(
            "POST",
            &format!("/api/decisions/{alert2_id}"),
            Some(json!({ "choice": "unbind" })),
        )
        .await;
    assert_eq!(s, 200, "unbind via alert card failed: {unbound_dec}");
    assert_eq!(unbound_dec["status"], "resolved");
    assert!(
        hub.store
            .read(|r| steve_store::projects::binding(r, steve_store::WS, &pid, "nod_dev"))
            .unwrap()
            .is_none()
    );

    // 8) Steve binding proposal (`status=proposed`): excluded from dispatch until owner confirms
    //    AND live verification succeeds; non-owner confirmation is 403.
    let (proposed_binding, proposal_id) = access_svc
        .propose_binding(
            steve_store::WS,
            &hub.owner_id,
            "bot:steve",
            &pid,
            "nod_dev",
            steve_types::ProposeProjectNodeBindingRequest {
                mode: steve_types::ProjectNodeBindingMode::Directory,
                path: Some("/srv/work/access".into()),
                reason: Some("offload heavy builds to DevBox".into()),
            },
            false,
        )
        .await
        .expect("steve proposal");
    assert_eq!(
        proposed_binding.status,
        steve_types::ProjectNodeBindingStatus::Proposed
    );
    assert!(
        !hub.store
            .read(|r| steve_store::projects::active_binding_nodes(r, steve_store::WS, &pid))
            .unwrap()
            .contains(&"nod_dev".to_string()),
        "proposed binding must never enter active dispatch nodes before confirmation"
    );

    // Owner confirmation while Node still refuses access fails closed and keeps status=proposed.
    let (s, confirm_fail) = hub
        .call(
            "POST",
            &format!("/api/decisions/{proposal_id}"),
            Some(json!({ "choice": "confirm" })),
        )
        .await;
    assert_eq!(
        s, 409,
        "confirm with failed access must return 409: {confirm_fail}"
    );
    assert_eq!(confirm_fail["access_reason"], "outside_roots");
    let still_proposed = hub
        .store
        .read(|r| steve_store::projects::binding(r, steve_store::WS, &pid, "nod_dev"))
        .unwrap()
        .unwrap();
    assert_eq!(
        still_proposed.status,
        steve_types::ProjectNodeBindingStatus::Proposed
    );
    let proposal_still_open = hub
        .store
        .read(|r| steve_store::decision_repo::get(r, &proposal_id))
        .unwrap()
        .unwrap();
    assert_eq!(
        proposal_still_open.status,
        steve_types::DecisionStatus::Open
    );

    // Once access passes, owner confirmation verifies and activates the binding atomically.
    dev.fake.clear_repo_access_handler();
    let (s, confirmed_dec) = hub
        .call(
            "POST",
            &format!("/api/decisions/{proposal_id}"),
            Some(json!({ "choice": "confirm" })),
        )
        .await;
    assert_eq!(s, 200, "owner confirm failed: {confirmed_dec}");
    assert_eq!(confirmed_dec["status"], "resolved");
    let active_after_confirm = hub
        .store
        .read(|r| steve_store::projects::binding(r, steve_store::WS, &pid, "nod_dev"))
        .unwrap()
        .unwrap();
    assert_eq!(
        active_after_confirm.status,
        steve_types::ProjectNodeBindingStatus::Active
    );
    assert_eq!(
        active_after_confirm.access_status,
        steve_types::ProjectNodeAccessStatus::Verified
    );
    assert!(active_after_confirm.verified_at.is_some());
    assert!(active_after_confirm.decision_id.is_none());
    assert!(
        hub.store
            .read(|r| steve_store::projects::active_binding_nodes(r, steve_store::WS, &pid))
            .unwrap()
            .contains(&"nod_dev".to_string())
    );

    // 9) HTTP propose + non-owner/shared-workspace guards + owner reject removes the proposed row.
    let (s, proposed_http) = hub
        .call(
            "POST",
            &format!("/api/projects/{pid}/nodes/nod_reject/propose"),
            Some(json!({
                "mode": "directory",
                "path": "/srv/work/reject-me",
                "reason": "test reject path",
            })),
        )
        .await;
    assert_eq!(s, 200, "propose HTTP failed: {proposed_http}");
    assert_eq!(proposed_http["status"], "proposed");
    let reject_dec_id = proposed_http["decision_id"].as_str().unwrap().to_owned();

    // Non-owner cannot confirm; once a second member joins the workspace, remote Node confirm is also 403.
    let bob_token = "tok_bob_proposal_guard";
    steve_store::testkit::hub::api::seed_member_session(
        &hub.store,
        "sub_bob_proposal",
        "Bob",
        &[steve_store::WS],
        bob_token,
    )
    .unwrap();
    let bob_cookie = format!("steve_session={bob_token}");
    let (s, err) = hub
        .call_as(
            &bob_cookie,
            Some(steve_store::WS),
            "POST",
            &format!("/api/decisions/{reject_dec_id}"),
            Some(json!({ "choice": "confirm" })),
        )
        .await;
    assert_eq!(s, 403, "non-owner confirm must be 403: {err}");
    let (s, shared_err) = hub
        .call(
            "POST",
            &format!("/api/decisions/{reject_dec_id}"),
            Some(json!({ "choice": "confirm" })),
        )
        .await;
    assert_eq!(
        s, 403,
        "confirming a remote Node proposal in a shared workspace must be 403: {shared_err}"
    );

    let (s, rejected_dec) = hub
        .call(
            "POST",
            &format!("/api/decisions/{reject_dec_id}"),
            Some(json!({ "choice": "reject" })),
        )
        .await;
    assert_eq!(s, 200, "reject proposal failed: {rejected_dec}");
    assert_eq!(rejected_dec["status"], "resolved");
    assert!(
        hub.store
            .read(|r| steve_store::projects::binding(r, steve_store::WS, &pid, "nod_reject"))
            .unwrap()
            .is_none()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn node_repo_access_rework_closes_races_and_stale_alerts() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use steve_hub::wire::project_access::{AccessProbeResult, CheckTrigger};
    use steve_types::{
        DecisionStatus, ProjectNodeAccessReason, ProjectNodeAccessStatus, ProjectNodeBinding,
        ProjectNodeBindingStatus,
    };

    let hub = TestHub::start().await;
    let proj_dir = hub.home.path().join("repo-race");
    std::fs::create_dir_all(&proj_dir).unwrap();
    let proj_path = std::fs::canonicalize(&proj_dir)
        .unwrap()
        .display()
        .to_string();

    let (s, created) = hub
        .call(
            "POST",
            "/api/projects",
            Some(json!({ "name": "RaceProj", "path": proj_path })),
        )
        .await;
    assert_eq!(s, 200, "{created}");
    let pid = created["id"].as_str().unwrap().to_owned();

    hub.seed_node("nod_dev", "DevBox", &hub.owner_id, false);
    let dev = hub.attach_remote_fake("nod_dev", vec![na::FEATURE_REPO_ACCESS_CHECK.into()]);
    let access_svc = ProjectAccessService::from_workspaces(hub.workspaces.clone());

    // 1) Activate binding -> break access via run_due_checks -> open alert card (`alert_id`).
    let (s, bound) = hub
        .call(
            "PUT",
            &format!("/api/projects/{pid}/nodes/nod_dev"),
            Some(json!({ "mode": "directory", "path": "/srv/work/r1" })),
        )
        .await;
    assert_eq!(s, 200, "{bound}");
    let next_due = bound["next_check_at"].as_i64().unwrap();
    dev.fake.set_repo_access_handler(|_| {
        Ok(na::CheckRepoAccessResponse::denied(
            na::RepoAccessFailureCode::DirMissing,
            "missing",
        ))
    });
    access_svc.run_due_checks(next_due + 1_000).await.unwrap();
    let invalid_binding = hub
        .store
        .read(|r| steve_store::projects::binding(r, steve_store::WS, &pid, "nod_dev"))
        .unwrap()
        .unwrap();
    let alert_id = invalid_binding.decision_id.unwrap().as_str().to_owned();

    // 2) Proposing a replacement target must supersede the stale alert card
    //    so neither `recheck` nor `unbind` on `alert_id` can activate or delete the replacement.
    let (s, proposed) = hub
        .call(
            "POST",
            &format!("/api/projects/{pid}/nodes/nod_dev/propose"),
            Some(json!({
                "mode": "directory",
                "path": "/srv/work/r2",
                "reason": "replace broken checkout path",
            })),
        )
        .await;
    assert_eq!(s, 200, "propose failed: {proposed}");
    let prop_id = proposed["decision_id"].as_str().unwrap().to_owned();

    let alert_after_propose = hub
        .store
        .read(|r| steve_store::decision_repo::get(r, &alert_id))
        .unwrap()
        .unwrap();
    assert_eq!(
        alert_after_propose.status,
        DecisionStatus::Superseded,
        "proposing replacement must supersede existing open alert card"
    );

    dev.fake.clear_repo_access_handler();
    for choice in ["recheck", "unbind"] {
        let (s, err) = hub
            .call(
                "POST",
                &format!("/api/decisions/{alert_id}"),
                Some(json!({ "choice": choice })),
            )
            .await;
        assert_eq!(
            s, 409,
            "superseded alert `{choice}` must return 409 and never touch replacement proposal: {err}"
        );
    }
    let still_prop = hub
        .store
        .read(|r| steve_store::projects::binding(r, steve_store::WS, &pid, "nod_dev"))
        .unwrap()
        .unwrap();
    assert_eq!(still_prop.status, ProjectNodeBindingStatus::Proposed);
    assert_eq!(
        still_prop.decision_id.as_ref().map(|d| d.as_str()),
        Some(prop_id.as_str())
    );

    // 3) Changing the proposed target must supersede `prop_id` and issue
    //    a brand-new decision ID so confirming the superseded card cannot approve the new path.
    let (s, proposed2) = hub
        .call(
            "POST",
            &format!("/api/projects/{pid}/nodes/nod_dev/propose"),
            Some(json!({
                "mode": "directory",
                "path": "/srv/work/r3",
                "reason": "switch to updated checkout",
            })),
        )
        .await;
    assert_eq!(s, 200, "re-propose failed: {proposed2}");
    let prop2_id = proposed2["decision_id"].as_str().unwrap().to_owned();
    assert_ne!(
        prop2_id, prop_id,
        "changed proposal target must open a new decision_id"
    );
    let old_prop_dec = hub
        .store
        .read(|r| steve_store::decision_repo::get(r, &prop_id))
        .unwrap()
        .unwrap();
    assert_eq!(old_prop_dec.status, DecisionStatus::Superseded);

    let (s, stale_confirm) = hub
        .call(
            "POST",
            &format!("/api/decisions/{prop_id}"),
            Some(json!({ "choice": "confirm" })),
        )
        .await;
    assert_eq!(
        s, 409,
        "confirming old proposal decision ID must fail 409: {stale_confirm}"
    );

    // 4) A failing `confirm` whose probe finishes after a concurrent `PUT`
    //    activation must NOT overwrite the active binding back to `proposed`.
    let (entered_tx, entered_rx) = std::sync::mpsc::channel::<()>();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let release_rx = std::sync::Arc::new(std::sync::Mutex::new(release_rx));
    let call_num = Arc::new(AtomicUsize::new(0));
    dev.fake.set_repo_access_handler(move |q| {
        let n = call_num.fetch_add(1, Ordering::SeqCst);
        if n == 0 {
            let _ = entered_tx.send(());
            let _ = release_rx
                .lock()
                .unwrap()
                .recv_timeout(std::time::Duration::from_secs(5));
            Ok(na::CheckRepoAccessResponse::denied(
                na::RepoAccessFailureCode::AuthFailed,
                "delayed failure",
            ))
        } else {
            let path = match &q.target {
                na::RepoAccessTarget::Directory { path, .. } => path.clone(),
                na::RepoAccessTarget::RemoteGit { .. } => "/srv/work/r3".into(),
            };
            Ok(na::CheckRepoAccessResponse::verified_dir(path, true))
        }
    });

    let prop2_confirm_path = format!("/api/decisions/{prop2_id}");
    let confirm_fut = hub.call(
        "POST",
        &prop2_confirm_path,
        Some(json!({ "choice": "confirm" })),
    );
    let racer_fut = async {
        tokio::task::spawn_blocking(move || {
            entered_rx
                .recv_timeout(std::time::Duration::from_secs(5))
                .expect("confirm entered probe");
        })
        .await
        .unwrap();
        let (put_status, put_body) = hub
            .call(
                "PUT",
                &format!("/api/projects/{pid}/nodes/nod_dev"),
                Some(json!({ "mode": "directory", "path": "/srv/work/r3" })),
            )
            .await;
        assert_eq!(put_status, 200, "concurrent PUT failed: {put_body}");
        let _ = release_tx.send(());
    };
    let ((confirm_status, confirm_body), ()) = tokio::join!(confirm_fut, racer_fut);
    assert_eq!(
        confirm_status, 409,
        "delayed failing confirm returns 409: {confirm_body}"
    );
    let active_after_race = hub
        .store
        .read(|r| steve_store::projects::binding(r, steve_store::WS, &pid, "nod_dev"))
        .unwrap()
        .unwrap();
    assert_eq!(
        active_after_race.status,
        ProjectNodeBindingStatus::Active,
        "late failed confirm must not reset concurrently activated binding to proposed"
    );
    assert_eq!(
        active_after_race.access_status,
        ProjectNodeAccessStatus::Verified
    );
    assert!(active_after_race.decision_id.is_none());

    // 5) `apply_check_outcome` discards stale binding snapshots
    //    AND refuses to create orphan alert cards after the project is archived.
    let stale_binding = ProjectNodeBinding {
        path: Some("/srv/work/r1".into()),
        ..active_after_race.clone()
    };
    let proj_brief = hub
        .store
        .read(|r| steve_store::projects::project(r, steve_store::WS, &pid))
        .unwrap()
        .unwrap();
    let stale_due = steve_store::projects::DueProjectBindingCheck {
        binding: stale_binding,
        project_name: proj_brief.name.clone(),
        project_kind: proj_brief.kind.clone(),
        remote_url: proj_brief.remote_url.clone(),
        default_branch: proj_brief.default_branch.clone(),
    };
    let failed_probe = AccessProbeResult {
        access_status: ProjectNodeAccessStatus::Denied,
        access_reason: Some(ProjectNodeAccessReason::AuthFailed),
        access_detail: Some("stale check".into()),
        resolved_path: None,
        is_git: false,
        default_branch: None,
        checked_at: 9_999_999,
    };
    let _ = access_svc
        .apply_check_outcome(CheckTrigger::Periodic, &stale_due, failed_probe.clone())
        .await
        .unwrap();
    let still_active = hub
        .store
        .read(|r| steve_store::projects::binding(r, steve_store::WS, &pid, "nod_dev"))
        .unwrap()
        .unwrap();
    assert_eq!(still_active.status, ProjectNodeBindingStatus::Active);

    // Archive project, then deliver an in-flight probe matching the pre-archive binding.
    let (s, archived) = hub
        .call(
            "PATCH",
            &format!("/api/projects/{pid}"),
            Some(json!({ "archived": true })),
        )
        .await;
    assert_eq!(s, 200, "archive failed: {archived}");
    let matching_due = steve_store::projects::DueProjectBindingCheck {
        binding: active_after_race,
        project_name: proj_brief.name,
        project_kind: proj_brief.kind,
        remote_url: proj_brief.remote_url,
        default_branch: proj_brief.default_branch,
    };
    let archive_apply = access_svc
        .apply_check_outcome(CheckTrigger::Periodic, &matching_due, failed_probe)
        .await
        .unwrap();
    assert!(
        archive_apply.is_none(),
        "probe completing after project archive must be discarded"
    );
    let open_alerts = hub
        .store
        .read(|r| {
            use steve_store::views::Views;
            r.decision_views().open()
        })
        .unwrap()
        .into_iter()
        .filter(|d| d.subject_type == steve_types::PROJECT_NODE_ACCESS_ALERT_SUBJECT)
        .count();
    assert_eq!(
        open_alerts, 0,
        "archived project must never receive an orphan alert card"
    );
}
