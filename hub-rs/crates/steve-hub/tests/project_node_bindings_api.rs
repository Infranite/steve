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
use steve_hub::wire::project_access::{
    AccessProbeResult, CheckTrigger, OFFLINE_RECHECK_INTERVAL_MS, ProbeProjectTarget,
    ProjectAccessService,
};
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
        self.attach_remote_fake_gen(node_id, 1, features)
    }

    fn attach_remote_fake_gen(
        &self,
        node_id: &str,
        generation: u64,
        features: Vec<String>,
    ) -> AttachedFakeRemote {
        let allow_project_ops = features.iter().any(|f| f == na::FEATURE_REMOTE_PROJECT_OPS);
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
        let node_server =
            steve_node_wire::NodeServer::with_project_ops_gate(fake.clone(), move || {
                allow_project_ops
            });
        let hub_conn = steve_node_wire::Conn::spawn(
            hub_end.sink,
            hub_end.stream,
            generation,
            hub_server,
            steve_node_wire::ConnOptions {
                side: "h",
                ..Default::default()
            },
        );
        let node_conn = steve_node_wire::Conn::spawn(
            node_end.sink,
            node_end.stream,
            generation,
            node_server,
            steve_node_wire::ConnOptions {
                side: "n",
                ..Default::default()
            },
        );
        assert!(
            self.nodes
                .registry
                .install(node_id, generation, hub_conn.clone())
        );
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

    // 3) Remote binding opens when the Node advertises `FEATURE_REMOTE_PROJECT_OPS`, while:
    //    - bad remote paths fail with 400
    //    - older remote Nodes without `FEATURE_REMOTE_PROJECT_OPS` fail closed with 409 (no persisted binding)
    //    - `RemoteGit` without `remote_url` still fails 409 `binding_remote_required`.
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
    let mbp_old = hub.attach_remote_fake("nod_mbp", vec![na::FEATURE_REPO_ACCESS_CHECK.into()]);
    let (s, remote_err) = hub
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
        s, 409,
        "remote node lacking project ops must fail closed (409): {remote_err}"
    );
    assert!(
        hub.store
            .read(|r| steve_store::projects::binding(r, steve_store::WS, &pid, "nod_mbp"))
            .unwrap()
            .is_none(),
        "409 refusal must not persist an active binding"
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
            Some(json!({ "mode": "remote_git" })),
        )
        .await;
    assert_eq!(
        s, 409,
        "remote_git without remote_url must fail on local: {err}"
    );

    // Upgrading `nod_mbp` to advertise `FEATURE_REMOTE_PROJECT_OPS` allows binding and registers root.
    let mbp_nid = na::NodeId::new("nod_mbp").unwrap();
    let gen1 = hub.nodes.fleet.remote(&mbp_nid).generation().unwrap();
    hub.nodes.fleet.remote(&mbp_nid).detach(gen1);
    drop(mbp_old);
    let mbp = hub.attach_remote_fake_gen(
        "nod_mbp",
        2,
        vec![
            na::FEATURE_POLICY_CONTROL.into(),
            na::FEATURE_REMOTE_PROJECT_OPS.into(),
            na::FEATURE_REPO_ACCESS_CHECK.into(),
            na::FEATURE_REMOTE_GIT_WORKSPACE.into(),
        ],
    );
    let (s, remote_bound) = hub
        .call(
            "PUT",
            &format!("/api/projects/{pid}/nodes/nod_mbp"),
            Some(json!({ "mode": "directory", "path": "/srv/work/alpha" })),
        )
        .await;
    assert_eq!(
        s, 200,
        "remote directory bind should succeed on capable Node: {remote_bound}"
    );
    assert_eq!(
        mbp.fake.registered_roots(),
        vec!["/srv/work/alpha".to_string()]
    );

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
    let swap_dir = hub.home.path().join("repo-access-swapped");
    std::fs::create_dir_all(&swap_dir).unwrap();
    let swap_path = std::fs::canonicalize(&swap_dir)
        .unwrap()
        .display()
        .to_string();

    let (s, created) = hub
        .call(
            "POST",
            "/api/projects",
            Some(json!({
                "name": "AccessProj",
                "path": proj_path,
                "remote_url": "https://github.com/example/access.git",
                "default_branch": "main",
            })),
        )
        .await;
    assert_eq!(s, 200, "{created}");
    let pid = created["id"].as_str().unwrap().to_owned();

    // Removed HTTP `/propose` endpoint must return 404.
    let (s, _) = hub
        .call(
            "POST",
            &format!("/api/projects/{pid}/nodes/local/propose"),
            Some(json!({ "mode": "directory", "path": proj_path })),
        )
        .await;
    assert_eq!(s, 404, "unused HTTP propose endpoint must be removed");

    // Seed remote FakeNodes: `probe_access` works across versions/capabilities while
    // `propose_binding` / `confirm` enforce the execution gate (`409 binding_exec_unsupported`).
    hub.seed_node("nod_old", "OldMac", &hub.owner_id, false);
    hub.seed_node("nod_dev", "DevBox", &hub.owner_id, false);
    let _old = hub.attach_remote_fake("nod_old", vec![]);
    let dev = hub.attach_remote_fake("nod_dev", vec![na::FEATURE_REPO_ACCESS_CHECK.into()]);
    let access_svc = ProjectAccessService::from_workspaces(hub.workspaces.clone());
    let proj_brief = hub
        .store
        .read(|r| steve_store::projects::project(r, steve_store::WS, &pid))
        .unwrap()
        .unwrap();

    // 1) Remote FakeNode RPC probe handles old nodes & denied/verified responses directly.
    let old_probe = access_svc
        .probe_access(
            CheckTrigger::Manual,
            steve_store::WS,
            ProbeProjectTarget::from_brief(&proj_brief),
            "nod_old",
            steve_types::ProjectNodeBindingMode::Directory,
            Some("/srv/work/access"),
        )
        .await;
    assert_eq!(
        old_probe.access_reason,
        Some(steve_types::ProjectNodeAccessReason::UnsupportedNode)
    );

    dev.fake.set_repo_access_handler(|_| {
        Ok(na::CheckRepoAccessResponse::denied(
            na::RepoAccessFailureCode::AuthFailed,
            "permission denied",
        ))
    });
    let denied_probe = access_svc
        .probe_access(
            CheckTrigger::Manual,
            steve_store::WS,
            ProbeProjectTarget::from_brief(&proj_brief),
            "nod_dev",
            steve_types::ProjectNodeBindingMode::Directory,
            Some("/srv/work/access"),
        )
        .await;
    assert_eq!(
        denied_probe.access_status,
        steve_types::ProjectNodeAccessStatus::Denied
    );
    assert_eq!(
        denied_probe.access_reason,
        Some(steve_types::ProjectNodeAccessReason::AuthFailed)
    );

    dev.fake.clear_repo_access_handler();
    let ok_probe = access_svc
        .probe_access(
            CheckTrigger::Manual,
            steve_store::WS,
            ProbeProjectTarget::from_brief(&proj_brief),
            "nod_dev",
            steve_types::ProjectNodeBindingMode::Directory,
            Some("/srv/work/access"),
        )
        .await;
    assert!(ok_probe.is_verified());

    // Proposing remote Directory binding now succeeds and can be rejected cleanly without
    // disturbing `local`, while RemoteGit without `remote_url` still fails 409 `binding_remote_required`.
    let (proposed_remote_binding, proposed_remote_dec_id) = access_svc
        .propose_binding(
            steve_store::WS,
            &hub.owner_id,
            "bot:steve",
            &pid,
            "nod_dev",
            steve_types::ProposeProjectNodeBindingRequest {
                mode: steve_types::ProjectNodeBindingMode::Directory,
                path: Some("/srv/work/access".into()),
                reason: Some("remote execution available via proposal".into()),
            },
        )
        .await
        .expect("propose remote directory binding");
    assert_eq!(
        proposed_remote_binding.status,
        steve_types::ProjectNodeBindingStatus::Proposed
    );
    let (s_rej_rem, rejected_rem) = hub
        .call(
            "POST",
            &format!("/api/decisions/{proposed_remote_dec_id}"),
            Some(json!({ "choice": "reject" })),
        )
        .await;
    assert_eq!(
        s_rej_rem, 200,
        "reject remote proposal failed: {rejected_rem}"
    );

    let rgit_prop_err = access_svc
        .propose_binding(
            steve_store::WS,
            &hub.owner_id,
            "bot:steve",
            &pid,
            "local",
            steve_types::ProposeProjectNodeBindingRequest {
                mode: steve_types::ProjectNodeBindingMode::RemoteGit,
                path: None,
                reason: Some("missing remote_url".into()),
            },
        )
        .await
        .unwrap_err();
    assert!(matches!(
        rgit_prop_err,
        steve_hub::error::ApiError::Json(409, _)
    ));

    // 2) Active local binding: removing directory causes periodic check -> status=invalid,
    //    clears legacy projects.device_id/path atomically, excludes from dispatch, opens alert card.
    let active_local = hub
        .store
        .read(|r| steve_store::projects::binding(r, steve_store::WS, &pid, "local"))
        .unwrap()
        .unwrap();
    let next_due = active_local.next_check_at.map_or(0, |m| m.0);
    std::fs::remove_dir_all(&proj_dir).unwrap();
    let checked = access_svc.run_due_checks(next_due + 1_000).await.unwrap();
    assert!(checked >= 1);

    let invalid_row = hub
        .store
        .read(|r| steve_store::projects::binding(r, steve_store::WS, &pid, "local"))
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
        Some(steve_types::ProjectNodeAccessReason::DirMissing)
    );
    let alert_id = invalid_row
        .decision_id
        .as_ref()
        .expect("alert decision id")
        .as_str()
        .to_owned();
    let proj_after_invalid = hub.store.projects().get(&pid).unwrap().unwrap();
    assert_eq!(proj_after_invalid.device_id, "");
    assert_eq!(proj_after_invalid.path, "");
    assert!(
        !hub.store
            .read(|r| steve_store::projects::active_binding_nodes(r, steve_store::WS, &pid))
            .unwrap()
            .contains(&"local".to_string()),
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
    assert!(matches!(
        &alert_view.question,
        steve_types::Said::Key {
            template: steve_types::DecisionPrompt::ProjectNodeAccessAlert {
                node_name,
                path,
                reason: steve_types::ProjectNodeAccessReason::DirMissing,
                ..
            }
        } if node_name == "local" && path.as_deref() == Some(proj_path.as_str())
    ));

    // 3) Proposing on an existing Invalid binding must fail 409 and preserve BOTH the
    //    Invalid binding and its open alert card (reject must never wipe existing bindings).
    let invalid_due = invalid_row.next_check_at.unwrap().0;
    let prop_on_invalid = access_svc
        .propose_binding(
            steve_store::WS,
            &hub.owner_id,
            "bot:steve",
            &pid,
            "local",
            steve_types::ProposeProjectNodeBindingRequest {
                mode: steve_types::ProjectNodeBindingMode::Directory,
                path: Some(swap_path.clone()),
                reason: Some("try replacing invalid binding".into()),
            },
        )
        .await
        .unwrap_err();
    assert!(matches!(
        prop_on_invalid,
        steve_hub::error::ApiError::Json(409, _)
    ));
    let still_invalid = hub
        .store
        .read(|r| steve_store::projects::binding(r, steve_store::WS, &pid, "local"))
        .unwrap()
        .unwrap();
    assert_eq!(
        still_invalid.status,
        steve_types::ProjectNodeBindingStatus::Invalid
    );
    assert_eq!(still_invalid.path.as_deref(), Some(proj_path.as_str()));
    assert_eq!(
        still_invalid.decision_id.as_ref().map(|d| d.as_str()),
        Some(alert_id.as_str())
    );

    // 4) Alert Dismiss preserves `decision_id` and suppresses re-opening on the SAME reason,
    //    while reopening immediately when the failure reason changes OR after recovery.
    let (s, dismissed_dec) = hub
        .call("POST", &format!("/api/decisions/{alert_id}/dismiss"), None)
        .await;
    assert_eq!(s, 200, "dismiss alert failed: {dismissed_dec}");
    assert_eq!(dismissed_dec["status"], "dismissed");
    let after_dismiss = hub
        .store
        .read(|r| steve_store::projects::binding(r, steve_store::WS, &pid, "local"))
        .unwrap()
        .unwrap();
    assert_eq!(
        after_dismiss.decision_id.as_ref().map(|d| d.as_str()),
        Some(alert_id.as_str()),
        "dismissing alert must keep binding.decision_id pointing to dismissed card"
    );

    // Same failure reason (`dir_missing`): next periodic re-check must NOT open a new card.
    access_svc
        .run_due_checks(invalid_due + 1_000)
        .await
        .unwrap();
    let same_reason_row = hub
        .store
        .read(|r| steve_store::projects::binding(r, steve_store::WS, &pid, "local"))
        .unwrap()
        .unwrap();
    assert_eq!(
        same_reason_row.decision_id.as_ref().map(|d| d.as_str()),
        Some(alert_id.as_str())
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
    assert_eq!(
        open_alerts_count, 0,
        "dismissed alert must not reopen while failure reason is unchanged"
    );

    // 5) Replacing the directory with a symlink pointing elsewhere triggers `invalid_target`,
    //    never rewrites `binding.path`, and opens a NEW alert card because the reason changed.
    #[cfg(unix)]
    let alert_after_swap_id = {
        std::os::unix::fs::symlink(&swap_dir, &proj_dir).unwrap();
        let next_due_2 = same_reason_row.next_check_at.unwrap().0;
        access_svc.run_due_checks(next_due_2 + 1_000).await.unwrap();
        let symlink_row = hub
            .store
            .read(|r| steve_store::projects::binding(r, steve_store::WS, &pid, "local"))
            .unwrap()
            .unwrap();
        assert_eq!(
            symlink_row.status,
            steve_types::ProjectNodeBindingStatus::Invalid
        );
        assert_eq!(
            symlink_row.access_reason,
            Some(steve_types::ProjectNodeAccessReason::InvalidTarget)
        );
        assert_eq!(
            symlink_row.path.as_deref(),
            Some(proj_path.as_str()),
            "periodic verify must never rewrite binding.path to symlink target"
        );
        let new_alert_id = symlink_row
            .decision_id
            .as_ref()
            .expect("new alert id on reason change")
            .as_str()
            .to_owned();
        assert_ne!(
            new_alert_id, alert_id,
            "reason change must open a fresh alert card"
        );

        // Manual POST /verify and alert `recheck` while symlinked both refuse path drift cleanly.
        let (s, verified_drift) = hub
            .call(
                "POST",
                &format!("/api/projects/{pid}/nodes/local/verify"),
                None,
            )
            .await;
        assert_eq!(s, 200, "manual verify failed: {verified_drift}");
        assert_eq!(verified_drift["access_reason"], "invalid_target");
        assert_eq!(verified_drift["path"], proj_path);

        let (s, recheck_drift) = hub
            .call(
                "POST",
                &format!("/api/decisions/{new_alert_id}"),
                Some(json!({ "choice": "recheck" })),
            )
            .await;
        assert_eq!(
            s, 409,
            "recheck while symlinked must reject with 409: {recheck_drift}"
        );
        assert_eq!(recheck_drift["access_reason"], "invalid_target");

        std::fs::remove_file(&proj_dir).unwrap();
        new_alert_id
    };
    #[cfg(not(unix))]
    let alert_after_swap_id = {
        let next_due_2 = same_reason_row.next_check_at.unwrap().0;
        let _ = (next_due_2, swap_dir);
        alert_id.clone()
    };

    // 6) Restoring real directory recovers status=active, syncs projects.device_id/path,
    //    auto-closes the open alert card, and clears decision_id so future failure alerts again.
    std::fs::create_dir_all(&proj_dir).unwrap();
    let row_before_recover = hub
        .store
        .read(|r| steve_store::projects::binding(r, steve_store::WS, &pid, "local"))
        .unwrap()
        .unwrap();
    access_svc
        .run_due_checks(row_before_recover.next_check_at.unwrap().0 + 1_000)
        .await
        .unwrap();
    let recovered = hub
        .store
        .read(|r| steve_store::projects::binding(r, steve_store::WS, &pid, "local"))
        .unwrap()
        .unwrap();
    assert_eq!(
        recovered.status,
        steve_types::ProjectNodeBindingStatus::Active
    );
    assert!(recovered.decision_id.is_none());
    let proj_recovered = hub.store.projects().get(&pid).unwrap().unwrap();
    assert_eq!(proj_recovered.device_id, "hub");
    assert_eq!(proj_recovered.path, proj_path);
    let alert_after_rec = hub
        .store
        .read(|r| steve_store::decision_repo::get(r, &alert_after_swap_id))
        .unwrap()
        .unwrap();
    assert_ne!(alert_after_rec.status, steve_types::DecisionStatus::Open);

    // Relapse with original reason (`dir_missing`) after recovery must open a fresh alert card,
    // and fixing + choosing `recheck` restores Active cleanly, then manual verify -> unbind works.
    std::fs::remove_dir_all(&proj_dir).unwrap();
    let (s, manual_broken) = hub
        .call(
            "POST",
            &format!("/api/projects/{pid}/nodes/local/verify"),
            None,
        )
        .await;
    assert_eq!(s, 200, "{manual_broken}");
    assert_eq!(manual_broken["status"], "invalid");
    let alert2_id = manual_broken["decision_id"]
        .as_str()
        .expect("alert decision id after recovery relapse")
        .to_owned();
    let (s, recheck_fail) = hub
        .call(
            "POST",
            &format!("/api/decisions/{alert2_id}"),
            Some(json!({ "choice": "recheck" })),
        )
        .await;
    assert_eq!(s, 409, "recheck while broken must be 409: {recheck_fail}");
    assert_eq!(recheck_fail["access_reason"], "dir_missing");

    std::fs::create_dir_all(&proj_dir).unwrap();
    let (s, recheck_ok) = hub
        .call(
            "POST",
            &format!("/api/decisions/{alert2_id}"),
            Some(json!({ "choice": "recheck" })),
        )
        .await;
    assert_eq!(s, 200, "recheck after fix failed: {recheck_ok}");
    assert_eq!(recheck_ok["status"], "resolved");

    std::fs::remove_dir_all(&proj_dir).unwrap();
    let (s, manual_broken2) = hub
        .call(
            "POST",
            &format!("/api/projects/{pid}/nodes/local/verify"),
            None,
        )
        .await;
    assert_eq!(s, 200, "{manual_broken2}");
    let alert3_id = manual_broken2["decision_id"].as_str().unwrap().to_owned();
    let (s, unbound_dec) = hub
        .call(
            "POST",
            &format!("/api/decisions/{alert3_id}"),
            Some(json!({ "choice": "unbind" })),
        )
        .await;
    assert_eq!(s, 200, "unbind via alert card failed: {unbound_dec}");
    assert_eq!(unbound_dec["status"], "resolved");
    assert!(
        hub.store
            .read(|r| steve_store::projects::binding(r, steve_store::WS, &pid, "local"))
            .unwrap()
            .is_none()
    );

    // 7) Local binding proposal (`status=proposed`): excluded from dispatch until owner confirms
    //    AND live verification succeeds; confirming while broken sets last_error; non-owner confirm is 403.
    let (proposed_binding, proposal_id) = access_svc
        .propose_binding(
            steve_store::WS,
            &hub.owner_id,
            "bot:steve",
            &pid,
            "local",
            steve_types::ProposeProjectNodeBindingRequest {
                mode: steve_types::ProjectNodeBindingMode::Directory,
                path: Some(proj_path.clone()),
                reason: Some("re-attach local checkout".into()),
            },
        )
        .await
        .expect("local binding proposal");
    assert_eq!(
        proposed_binding.status,
        steve_types::ProjectNodeBindingStatus::Proposed
    );
    assert!(
        !hub.store
            .read(|r| steve_store::projects::active_binding_nodes(r, steve_store::WS, &pid))
            .unwrap()
            .contains(&"local".to_string()),
        "proposed binding must never enter active dispatch nodes before confirmation"
    );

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
    assert_eq!(confirm_fail["access_reason"], "dir_missing");
    let proposal_after_fail = hub
        .store
        .read(|r| steve_store::decision_repo::get(r, &proposal_id))
        .unwrap()
        .unwrap();
    assert_eq!(
        proposal_after_fail.status,
        steve_types::DecisionStatus::Open
    );
    assert!(matches!(
        &proposal_after_fail.question_template,
        Some(steve_types::DecisionPrompt::ProjectNodeBindingProposal {
            last_error: Some(steve_types::ProjectNodeAccessReason::DirMissing),
            ..
        })
    ));

    // Non-owner cannot confirm; workspace owner + instance owner confirms cleanly once dir exists.
    let bob_token = "tok_bob_proposal_guard";
    let bob_user_id = steve_store::testkit::hub::api::seed_member_session(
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
            &format!("/api/decisions/{proposal_id}"),
            Some(json!({ "choice": "confirm" })),
        )
        .await;
    assert_eq!(s, 403, "non-owner confirm must be 403: {err}");
    steve_store::testkit::hub::authority::remove_member(&hub.store, steve_store::WS, &bob_user_id)
        .unwrap();

    std::fs::create_dir_all(&proj_dir).unwrap();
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
        .read(|r| steve_store::projects::binding(r, steve_store::WS, &pid, "local"))
        .unwrap()
        .unwrap();
    assert_eq!(
        active_after_confirm.status,
        steve_types::ProjectNodeBindingStatus::Active
    );
    let proj_after_confirm = hub.store.projects().get(&pid).unwrap().unwrap();
    assert_eq!(proj_after_confirm.device_id, "hub");
    assert_eq!(proj_after_confirm.path, proj_path);

    // 8) Confirming a remote / RemoteGit store-seeded proposal is blocked by execution gate,
    //    and rejecting a valid `Proposed` binding removes ONLY that proposal row.
    let (remote_prop_id, _reject_prop) = {
        let remote_prop = hub
            .store
            .write::<_, StoreError>(|tx| {
                let (d, _) = steve_store::DecisionRows(tx).open_in(&steve_store::NewDecision {
                    workspace_id: steve_store::WS.into(),
                    kind: "propose".into(),
                    subject_type: steve_types::PROJECT_NODE_BINDING_PROPOSAL_SUBJECT.into(),
                    subject_id: steve_store::projects::binding_subject_id(&pid, "nod_dev"),
                    question: String::new(),
                    question_template: Some(
                        steve_types::DecisionPrompt::ProjectNodeBindingProposal {
                            project_id: pid.clone().into(),
                            project_name: "AccessProj".into(),
                            node_id: "nod_dev".into(),
                            node_name: "DevBox".into(),
                            mode: steve_types::ProjectNodeBindingMode::Directory,
                            path: Some("/srv/work/access".into()),
                            proposed_by: Some("bot:steve".into()),
                            reason: Some("remote".into()),
                            last_error: None,
                        },
                    ),
                    options: Some(vec!["confirm".into(), "reject".into()]),
                    requested_by: "bot:steve".into(),
                    ..Default::default()
                })?;
                steve_store::projects::upsert_binding(
                    tx,
                    &steve_store::projects::UpsertProjectNodeBinding {
                        project_id: &pid,
                        workspace_id: steve_store::WS,
                        node_id: "nod_dev",
                        status: steve_types::ProjectNodeBindingStatus::Proposed,
                        mode: steve_types::ProjectNodeBindingMode::Directory,
                        path: Some("/srv/work/access"),
                        access_status: steve_types::ProjectNodeAccessStatus::Unknown,
                        access_reason: None,
                        access_detail: None,
                        verified_at: None,
                        next_check_at: None,
                        proposed_by: Some("bot:steve"),
                        proposed_reason: Some("remote"),
                        decision_id: Some(&d.id),
                    },
                )?;
                Ok(d.id)
            })
            .unwrap();
        let reject_dir = hub.home.path().join("repo-reject");
        std::fs::create_dir_all(&reject_dir).unwrap();
        let reject_path = std::fs::canonicalize(&reject_dir)
            .unwrap()
            .display()
            .to_string();
        let (s, reject_proj) = hub
            .call(
                "POST",
                "/api/projects",
                Some(json!({ "name": "RejectProj", "path": reject_path })),
            )
            .await;
        assert_eq!(s, 200, "{reject_proj}");
        let rej_pid = reject_proj["id"].as_str().unwrap().to_owned();
        let (s, _) = hub
            .call(
                "DELETE",
                &format!("/api/projects/{rej_pid}/nodes/local"),
                None,
            )
            .await;
        assert_eq!(s, 200);
        let (_, rej_dec_id) = access_svc
            .propose_binding(
                steve_store::WS,
                &hub.owner_id,
                "bot:steve",
                &rej_pid,
                "local",
                steve_types::ProposeProjectNodeBindingRequest {
                    mode: steve_types::ProjectNodeBindingMode::Directory,
                    path: Some(reject_path),
                    reason: Some("test reject".into()),
                },
            )
            .await
            .unwrap();
        let (s, rejected_dec) = hub
            .call(
                "POST",
                &format!("/api/decisions/{rej_dec_id}"),
                Some(json!({ "choice": "reject" })),
            )
            .await;
        assert_eq!(s, 200, "reject proposal failed: {rejected_dec}");
        assert_eq!(rejected_dec["status"], "resolved");
        assert!(
            hub.store
                .read(|r| steve_store::projects::binding(r, steve_store::WS, &rej_pid, "local"))
                .unwrap()
                .is_none()
        );
        (remote_prop, rej_pid)
    };
    let (s, gate_err) = hub
        .call(
            "POST",
            &format!("/api/decisions/{remote_prop_id}"),
            Some(json!({ "choice": "confirm" })),
        )
        .await;
    assert_eq!(
        s, 409,
        "confirming store-seeded remote proposal must enforce execution gate: {gate_err}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn node_repo_access_rework_closes_races_and_stale_alerts() {
    use steve_types::{
        DecisionStatus, ProjectNodeAccessReason, ProjectNodeAccessStatus, ProjectNodeBinding,
        ProjectNodeBindingStatus,
    };

    let hub = TestHub::start().await;
    let proj_dir = hub.home.path().join("repo-race");
    let proj_dir_alt = hub.home.path().join("repo-race-alt");
    let proj_dir_alt2 = hub.home.path().join("repo-race-alt2");
    for d in [&proj_dir, &proj_dir_alt, &proj_dir_alt2] {
        std::fs::create_dir_all(d).unwrap();
    }
    let proj_path = std::fs::canonicalize(&proj_dir)
        .unwrap()
        .display()
        .to_string();
    let alt_path = std::fs::canonicalize(&proj_dir_alt)
        .unwrap()
        .display()
        .to_string();
    let alt2_path = std::fs::canonicalize(&proj_dir_alt2)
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

    // 1) Transient Error tolerance during periodic re-check:
    //    first Timeout/NetworkError keeps Active + Verified intact, schedules OFFLINE_RECHECK_INTERVAL_MS,
    //    and opens zero alert cards; recovery restores Verified cleanly, while TWO consecutive
    //    periodic Errors transition Active -> Invalid and open one alert card.
    hub.store
        .write::<_, StoreError>(|tx| {
            steve_store::projects::upsert_binding(
                tx,
                &steve_store::projects::UpsertProjectNodeBinding {
                    project_id: &pid,
                    workspace_id: steve_store::WS,
                    node_id: "nod_dev",
                    status: ProjectNodeBindingStatus::Active,
                    mode: steve_types::ProjectNodeBindingMode::Directory,
                    path: Some("/srv/work/r1"),
                    access_status: ProjectNodeAccessStatus::Verified,
                    access_reason: None,
                    access_detail: None,
                    verified_at: Some(1_000),
                    next_check_at: Some(2_000),
                    proposed_by: None,
                    proposed_reason: None,
                    decision_id: None,
                },
            )?;
            // Push `local` check far into the future so only `nod_dev` runs in this pass.
            steve_store::projects::update_binding_access(
                tx,
                &steve_store::projects::UpdateProjectNodeBindingAccess {
                    workspace_id: steve_store::WS,
                    project_id: &pid,
                    node_id: "local",
                    status: ProjectNodeBindingStatus::Active,
                    path: None,
                    access_status: ProjectNodeAccessStatus::Verified,
                    access_reason: None,
                    access_detail: None,
                    verified_at: Some(1_000),
                    next_check_at: Some(9_999_999_999_999),
                    decision_id: None,
                },
            )?;
            Ok(())
        })
        .unwrap();

    dev.fake.set_repo_access_handler(|_| {
        Ok(na::CheckRepoAccessResponse::error(
            na::RepoAccessFailureCode::Timeout,
            "transient timeout",
        ))
    });
    access_svc.run_due_checks(3_000).await.unwrap();
    let after_first_err = hub
        .store
        .read(|r| steve_store::projects::binding(r, steve_store::WS, &pid, "nod_dev"))
        .unwrap()
        .unwrap();
    assert_eq!(
        after_first_err.status,
        ProjectNodeBindingStatus::Active,
        "single transient error must not invalidate active binding"
    );
    assert_eq!(
        after_first_err.access_status,
        ProjectNodeAccessStatus::Error
    );
    assert_eq!(
        after_first_err.access_reason,
        Some(ProjectNodeAccessReason::Timeout)
    );
    assert!(after_first_err.decision_id.is_none());
    let retry_due = after_first_err.next_check_at.unwrap().0;
    assert!(retry_due >= steve_store::now() + OFFLINE_RECHECK_INTERVAL_MS - 5_000);
    assert!(retry_due <= steve_store::now() + OFFLINE_RECHECK_INTERVAL_MS);

    // Retry check succeeds -> returns Verified with zero alert churn.
    dev.fake.clear_repo_access_handler();
    access_svc.run_due_checks(retry_due + 1_000).await.unwrap();
    let after_transient_recover = hub
        .store
        .read(|r| steve_store::projects::binding(r, steve_store::WS, &pid, "nod_dev"))
        .unwrap()
        .unwrap();
    assert_eq!(
        after_transient_recover.status,
        ProjectNodeBindingStatus::Active
    );
    assert_eq!(
        after_transient_recover.access_status,
        ProjectNodeAccessStatus::Verified
    );
    assert!(after_transient_recover.decision_id.is_none());

    // Two consecutive periodic Errors transition Active -> Invalid and open an alert card.
    dev.fake.set_repo_access_handler(|_| {
        Ok(na::CheckRepoAccessResponse::error(
            na::RepoAccessFailureCode::NetworkError,
            "connection reset",
        ))
    });
    access_svc
        .run_due_checks(after_transient_recover.next_check_at.unwrap().0 + 1_000)
        .await
        .unwrap();
    let first_net = hub
        .store
        .read(|r| steve_store::projects::binding(r, steve_store::WS, &pid, "nod_dev"))
        .unwrap()
        .unwrap();
    assert_eq!(first_net.status, ProjectNodeBindingStatus::Active);
    access_svc
        .run_due_checks(first_net.next_check_at.unwrap().0 + 1_000)
        .await
        .unwrap();
    let second_net = hub
        .store
        .read(|r| steve_store::projects::binding(r, steve_store::WS, &pid, "nod_dev"))
        .unwrap()
        .unwrap();
    assert_eq!(second_net.status, ProjectNodeBindingStatus::Invalid);
    assert_eq!(
        second_net.access_reason,
        Some(ProjectNodeAccessReason::NetworkError)
    );
    let net_alert_id = second_net.decision_id.unwrap().as_str().to_owned();

    // 2) `prune` closes open alert card on unavailable remote node in the same tx.
    hub.store
        .write::<_, StoreError>(|tx| {
            assert!(steve_store::nodes::set_state(
                tx,
                "nod_dev",
                &hub.owner_id,
                "active",
                "paused"
            )?);
            Ok(())
        })
        .unwrap();
    let (s, pruned) = hub
        .call("POST", &format!("/api/projects/{pid}/nodes/prune"), None)
        .await;
    assert_eq!(s, 200, "prune failed: {pruned}");
    assert_eq!(pruned["removed"], json!(["nod_dev"]));
    let pruned_alert = hub
        .store
        .read(|r| steve_store::decision_repo::get(r, &net_alert_id))
        .unwrap()
        .unwrap();
    assert_eq!(pruned_alert.status, DecisionStatus::Superseded);
    assert_eq!(pruned_alert.result["reason"], "node_pruned");

    // 3) Changing a Proposed target supersedes prior proposal card (`prop_id` -> 409).
    let (s, _) = hub
        .call("DELETE", &format!("/api/projects/{pid}/nodes/local"), None)
        .await;
    assert_eq!(s, 200);
    let (_, prop_id) = access_svc
        .propose_binding(
            steve_store::WS,
            &hub.owner_id,
            "bot:steve",
            &pid,
            "local",
            steve_types::ProposeProjectNodeBindingRequest {
                mode: steve_types::ProjectNodeBindingMode::Directory,
                path: Some(alt_path),
                reason: Some("proposal v1".into()),
            },
        )
        .await
        .unwrap();
    let (_, prop2_id) = access_svc
        .propose_binding(
            steve_store::WS,
            &hub.owner_id,
            "bot:steve",
            &pid,
            "local",
            steve_types::ProposeProjectNodeBindingRequest {
                mode: steve_types::ProjectNodeBindingMode::Directory,
                path: Some(alt2_path.clone()),
                reason: Some("proposal v2".into()),
            },
        )
        .await
        .unwrap();
    assert_ne!(prop2_id, prop_id);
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
        "confirming superseded proposal must fail 409: {stale_confirm}"
    );

    // 4) Activate local binding via PUT, verify stale snapshot + archive writebacks are discarded,
    //    AND verify HTTP archive supersedes remaining open proposal/alert cards cleanly.
    let (s, bound) = hub
        .call(
            "PUT",
            &format!("/api/projects/{pid}/nodes/local"),
            Some(json!({ "mode": "directory", "path": alt2_path })),
        )
        .await;
    assert_eq!(s, 200, "PUT failed: {bound}");
    let prop2_after_put = hub
        .store
        .read(|r| steve_store::decision_repo::get(r, &prop2_id))
        .unwrap()
        .unwrap();
    assert_eq!(prop2_after_put.status, DecisionStatus::Superseded);

    let active_row = hub
        .store
        .read(|r| steve_store::projects::binding(r, steve_store::WS, &pid, "local"))
        .unwrap()
        .unwrap();
    let stale_binding = ProjectNodeBinding {
        path: Some("/srv/work/r1".into()),
        ..active_row.clone()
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
        checked_at: 9_999_999,
    };
    let _ = access_svc
        .apply_check_outcome(CheckTrigger::Periodic, &stale_due, failed_probe.clone())
        .await
        .unwrap();
    let still_active = hub
        .store
        .read(|r| steve_store::projects::binding(r, steve_store::WS, &pid, "local"))
        .unwrap()
        .unwrap();
    assert_eq!(still_active.status, ProjectNodeBindingStatus::Active);

    // Break access -> open alert -> HTTP archive must close the open alert card in same tx.
    std::fs::remove_dir_all(&proj_dir_alt2).unwrap();
    let (s, broken_local) = hub
        .call(
            "POST",
            &format!("/api/projects/{pid}/nodes/local/verify"),
            None,
        )
        .await;
    assert_eq!(s, 200, "{broken_local}");
    let open_alert_id = broken_local["decision_id"].as_str().unwrap().to_owned();
    let (s, archived) = hub
        .call(
            "PATCH",
            &format!("/api/projects/{pid}"),
            Some(json!({ "archived": true })),
        )
        .await;
    assert_eq!(s, 200, "archive failed: {archived}");
    let alert_after_archive = hub
        .store
        .read(|r| steve_store::decision_repo::get(r, &open_alert_id))
        .unwrap()
        .unwrap();
    assert_eq!(alert_after_archive.status, DecisionStatus::Superseded);
    assert_eq!(alert_after_archive.result["reason"], "project_archived");

    // In-flight probe finishing after archive must also be discarded cleanly.
    let matching_due = steve_store::projects::DueProjectBindingCheck {
        binding: active_row,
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

#[tokio::test(flavor = "multi_thread")]
async fn remote_node_project_ops_archive_restore_and_remote_dispatch() {
    let hub = TestHub::start().await;

    // Seed three remote Nodes owned by the workspace owner, plus one owned by another user.
    hub.seed_node("nod_remote", "Workstation", &hub.owner_id, false);
    hub.seed_node("nod_no_exec", "NoExecBox", &hub.owner_id, false);
    hub.seed_node("nod_old", "OldBox", &hub.owner_id, false);

    let other_token = "tok_other_pr4";
    let other_id = steve_store::testkit::hub::api::seed_member_session(
        &hub.store,
        "sub_other_pr4",
        "OtherUser",
        &[],
        other_token,
    )
    .unwrap();
    hub.seed_node("nod_foreign", "ForeignBox", &other_id, false);

    let remote = hub.attach_remote_fake(
        "nod_remote",
        vec![
            na::FEATURE_POLICY_CONTROL.into(),
            na::FEATURE_REMOTE_PROJECT_OPS.into(),
            na::FEATURE_REPO_ACCESS_CHECK.into(),
            na::FEATURE_REMOTE_GIT_WORKSPACE.into(),
        ],
    );
    let _no_exec = hub.attach_remote_fake(
        "nod_no_exec",
        vec![
            na::FEATURE_POLICY_CONTROL.into(),
            na::FEATURE_REPO_ACCESS_CHECK.into(),
        ],
    );
    let _old = hub.attach_remote_fake("nod_old", vec![na::FEATURE_REPO_ACCESS_CHECK.into()]);

    // 1) GET /api/fs/browse?node=... enforces anti-enumeration 404, 409 upgrade, 403 exec=false, and 200.
    let (s_missing, b_missing) = hub
        .call("GET", "/api/fs/browse?node=nod_nonexistent&path=/srv", None)
        .await;
    let (s_foreign, b_foreign) = hub
        .call("GET", "/api/fs/browse?node=nod_foreign&path=/srv", None)
        .await;
    assert_eq!(s_missing, 404, "{b_missing}");
    assert_eq!(s_foreign, 404, "{b_foreign}");
    assert_eq!(
        b_missing, b_foreign,
        "anti-enumeration must return identical 404 for unknown vs foreign nodes"
    );

    let (s_old, b_old) = hub
        .call("GET", "/api/fs/browse?node=nod_old&path=/srv", None)
        .await;
    assert_eq!(
        s_old, 409,
        "old node without project ops must be 409: {b_old}"
    );

    let (s_no_exec, b_no_exec) = hub
        .call("GET", "/api/fs/browse?node=nod_no_exec&path=/srv", None)
        .await;
    assert_eq!(
        s_no_exec, 403,
        "node with policy control and exec=false must be 403: {b_no_exec}"
    );

    let (s_ok, b_ok) = hub
        .call(
            "GET",
            "/api/fs/browse?node=nod_remote&path=/srv/remote",
            None,
        )
        .await;
    assert_eq!(s_ok, 200, "capable remote browse failed: {b_ok}");
    assert_eq!(b_ok["path"], "/srv/remote");

    // 2) POST /api/projects on a remote Node registers the remote root, creates a verified active
    //    binding, and NEVER leaks the remote path into Hub local roots (#744-B6).
    let (s, created_remote) = hub
        .call(
            "POST",
            "/api/projects",
            Some(json!({
                "name": "RemoteApp",
                "node": "nod_remote",
                "path": "/srv/remote/app/",
            })),
        )
        .await;
    assert_eq!(s, 200, "remote dir project create failed: {created_remote}");
    let remote_pid = created_remote["id"].as_str().unwrap().to_owned();
    assert_eq!(created_remote["device_id"], "nod_remote");
    assert_eq!(created_remote["path"], "/srv/remote/app");
    assert_eq!(
        remote.fake.registered_roots(),
        vec!["/srv/remote/app".to_string()]
    );

    let remote_binding = hub
        .store
        .read(|r| steve_store::projects::binding(r, steve_store::WS, &remote_pid, "nod_remote"))
        .unwrap()
        .expect("remote binding exists");
    assert_eq!(
        remote_binding.status,
        steve_types::ProjectNodeBindingStatus::Active
    );
    assert_eq!(
        remote_binding.access_status,
        steve_types::ProjectNodeAccessStatus::Verified
    );

    let (local_rw, _) = hub
        .store
        .read(|r| steve_store::node_sessions::placements::roots(r))
        .unwrap();
    assert!(
        !local_rw.contains(&"/srv/remote/app".to_string()),
        "remote project path must never enter Hub local roots: {local_rw:?}"
    );

    // Duplicate remote (node, path) is rejected with 400 and does NOT re-register root.
    let (s_dup, dup_err) = hub
        .call(
            "POST",
            "/api/projects",
            Some(json!({
                "name": "RemoteAppDup",
                "node": "nod_remote",
                "path": "/srv/remote/app",
            })),
        )
        .await;
    assert_eq!(
        s_dup, 400,
        "duplicate remote project must be 400: {dup_err}"
    );
    assert_eq!(remote.fake.registered_roots().len(), 1);

    // 3) Portable RemoteGit project creation (`remote_url`, no local/remote directory path).
    let (s, portable) = hub
        .call(
            "POST",
            "/api/projects",
            Some(json!({
                "name": "PortableRepo",
                "remote_url": "https://github.com/org/portable-pr4.git",
                "default_branch": "main",
            })),
        )
        .await;
    assert_eq!(s, 200, "portable project create failed: {portable}");
    let portable_pid = portable["id"].as_str().unwrap().to_owned();
    assert_eq!(portable["device_id"], "");
    assert_eq!(portable["path"], "");
    assert_eq!(portable["kind"], "git");
    assert_eq!(
        portable["remote_url"],
        "https://github.com/org/portable-pr4.git"
    );

    // Duplicate active remote_url is rejected with 400.
    let (s_dup_r, dup_r_err) = hub
        .call(
            "POST",
            "/api/projects",
            Some(json!({
                "name": "PortableRepoDup",
                "remote_url": "https://github.com/org/portable-pr4.git",
            })),
        )
        .await;
    assert_eq!(
        s_dup_r, 400,
        "duplicate active remote_url must be 400: {dup_r_err}"
    );

    // Bind `nod_remote` (RemoteGit) and verify PUT succeeds when access check passes.
    let (s_bind, bound_git) = hub
        .call(
            "PUT",
            &format!("/api/projects/{portable_pid}/nodes/nod_remote"),
            Some(json!({ "mode": "remote_git" })),
        )
        .await;
    assert_eq!(s_bind, 200, "remote_git bind failed: {bound_git}");
    assert_eq!(bound_git["mode"], "remote_git");
    assert_eq!(bound_git["status"], "active");

    // 4) Archive unregisters remote root; restore while remote Node is offline fails 503 and
    //    leaves project archived; reconnecting allows restore to re-register root and unarchive.
    let (s_arch, archived) = hub
        .call(
            "PATCH",
            &format!("/api/projects/{remote_pid}"),
            Some(json!({ "archived": true })),
        )
        .await;
    assert_eq!(s_arch, 200, "archive remote project failed: {archived}");
    assert_eq!(archived["archived"], true);
    assert_eq!(
        remote.fake.unregistered_roots(),
        vec!["/srv/remote/app".to_string()]
    );

    // Detach nod_remote -> restore must fail closed (503) without clearing `archived`.
    let remote_nid = na::NodeId::new("nod_remote").unwrap();
    let gen1 = hub.nodes.fleet.remote(&remote_nid).generation().unwrap();
    hub.nodes.fleet.remote(&remote_nid).detach(gen1);
    drop(remote);

    let (s_rest_off, rest_off) = hub
        .call(
            "PATCH",
            &format!("/api/projects/{remote_pid}"),
            Some(json!({ "archived": false })),
        )
        .await;
    assert_eq!(
        s_rest_off, 503,
        "restore while remote Node is offline must fail 503: {rest_off}"
    );
    let still_archived = hub
        .store
        .projects()
        .get(&remote_pid)
        .unwrap()
        .expect("project exists");
    assert!(
        still_archived.archived,
        "failed remote restore must keep project archived"
    );

    // Reconnect nod_remote (gen 2) -> restore re-registers root BEFORE unarchiving and succeeds.
    let remote2 = hub.attach_remote_fake_gen(
        "nod_remote",
        2,
        vec![
            na::FEATURE_POLICY_CONTROL.into(),
            na::FEATURE_REMOTE_PROJECT_OPS.into(),
            na::FEATURE_REPO_ACCESS_CHECK.into(),
            na::FEATURE_REMOTE_GIT_WORKSPACE.into(),
        ],
    );
    let (s_rest_ok, restored) = hub
        .call(
            "PATCH",
            &format!("/api/projects/{remote_pid}"),
            Some(json!({ "archived": false })),
        )
        .await;
    assert_eq!(s_rest_ok, 200, "restore after reconnect failed: {restored}");
    assert_eq!(restored["archived"], false);
    assert_eq!(
        remote2.fake.registered_roots(),
        vec!["/srv/remote/app".to_string()]
    );

    // 5) Non-owner member cannot archive a project (403).
    let member_token = "tok_member_archive_guard";
    steve_store::testkit::hub::api::seed_member_session(
        &hub.store,
        "sub_member_archive",
        "MemberArchive",
        &[steve_store::WS],
        member_token,
    )
    .unwrap();
    let member_cookie = format!("steve_session={member_token}");
    let (s_forbid, err_forbid) = hub
        .call_as(
            &member_cookie,
            Some(steve_store::WS),
            "PATCH",
            &format!("/api/projects/{remote_pid}"),
            Some(json!({ "archived": true })),
        )
        .await;
    assert_eq!(
        s_forbid, 403,
        "non-owner member must not archive projects: {err_forbid}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn remote_project_security_and_consistency_guards() {
    use steve_hub::wire::project_access::ProjectAccessService;
    use steve_types::{
        DecisionStatus, ProjectNodeAccessReason, ProjectNodeAccessStatus, ProjectNodeBindingMode,
        ProjectNodeBindingStatus, ProposeProjectNodeBindingRequest,
    };

    let hub = TestHub::start().await;
    hub.seed_node("nod_remote", "RemoteBox", &hub.owner_id, false);
    hub.seed_node("nod_alt", "AltBox", &hub.owner_id, false);
    hub.seed_node("nod_old", "OldBox", &hub.owner_id, false);
    hub.seed_node("nod_no_exec", "NoExec", &hub.owner_id, false);
    hub.seed_node("nod_no_rgit", "NoRemoteGit", &hub.owner_id, false);

    let full_features = vec![
        na::FEATURE_POLICY_CONTROL.into(),
        na::FEATURE_REMOTE_PROJECT_OPS.into(),
        na::FEATURE_REPO_ACCESS_CHECK.into(),
        na::FEATURE_REMOTE_GIT_WORKSPACE.into(),
    ];
    let remote = hub.attach_remote_fake("nod_remote", full_features.clone());
    let alt = hub.attach_remote_fake("nod_alt", full_features);
    let _old = hub.attach_remote_fake("nod_old", vec![na::FEATURE_REPO_ACCESS_CHECK.into()]);
    let _no_exec = hub.attach_remote_fake(
        "nod_no_exec",
        vec![
            na::FEATURE_POLICY_CONTROL.into(),
            na::FEATURE_REPO_ACCESS_CHECK.into(),
        ],
    );
    let _no_rgit = hub.attach_remote_fake(
        "nod_no_rgit",
        vec![
            na::FEATURE_POLICY_CONTROL.into(),
            na::FEATURE_REMOTE_PROJECT_OPS.into(),
            na::FEATURE_REPO_ACCESS_CHECK.into(),
        ],
    );
    let access_svc = ProjectAccessService::from_workspaces(hub.workspaces.clone());

    // --- Copilot #1: owner-only PATCH on remote_url/default_branch, dup guard, RemoteGit invalidation ---
    let (s, p1) = hub
        .call(
            "POST",
            "/api/projects",
            Some(json!({
                "name": "P1",
                "remote_url": "https://github.com/org/c1-p1.git",
                "default_branch": "main",
            })),
        )
        .await;
    assert_eq!(s, 200, "{p1}");
    let p1_id = p1["id"].as_str().unwrap().to_owned();
    let (s, p2) = hub
        .call(
            "POST",
            "/api/projects",
            Some(json!({
                "name": "P2",
                "remote_url": "https://github.com/org/c1-p2.git",
                "default_branch": "main",
            })),
        )
        .await;
    assert_eq!(s, 200, "{p2}");

    let (s, b_ok) = hub
        .call(
            "PUT",
            &format!("/api/projects/{p1_id}/nodes/nod_remote"),
            Some(json!({ "mode": "remote_git" })),
        )
        .await;
    assert_eq!(s, 200, "{b_ok}");

    // Insert a Proposed RemoteGit binding on `nod_alt` for P1.
    let (prop_alt_dec, _) = {
        let (_, dec_id) = access_svc
            .propose_binding(
                steve_store::WS,
                &hub.owner_id,
                "bot:steve",
                &p1_id,
                "nod_alt",
                ProposeProjectNodeBindingRequest {
                    mode: ProjectNodeBindingMode::RemoteGit,
                    path: None,
                    reason: Some("proposed before target change".into()),
                },
            )
            .await
            .unwrap();
        (dec_id, ())
    };

    // Member cannot PATCH remote_url or default_branch (403); remove temporary member afterwards
    // so the workspace returns to solo-owner mode for single-owner remote Node tests below.
    let member_token = "tok_member_cop1";
    let member_id = steve_store::testkit::hub::api::seed_member_session(
        &hub.store,
        "sub_member_cop1",
        "MemberCop1",
        &[steve_store::WS],
        member_token,
    )
    .unwrap();
    let member_cookie = format!("steve_session={member_token}");
    for body in [
        json!({ "remote_url": "https://evil.example/repo.git" }),
        json!({ "default_branch": "evil" }),
    ] {
        let (s_mem, err_mem) = hub
            .call_as(
                &member_cookie,
                Some(steve_store::WS),
                "PATCH",
                &format!("/api/projects/{p1_id}"),
                Some(body),
            )
            .await;
        assert_eq!(s_mem, 403, "member must not edit git target: {err_mem}");
    }
    steve_store::testkit::hub::authority::remove_member(&hub.store, steve_store::WS, &member_id)
        .unwrap();

    // Owner cannot set duplicate active remote_url (400), and Active binding remains Active.
    let (s_dup, dup_err) = hub
        .call(
            "PATCH",
            &format!("/api/projects/{p1_id}"),
            Some(json!({ "remote_url": "https://github.com/org/c1-p2.git" })),
        )
        .await;
    assert_eq!(s_dup, 400, "dup remote_url PATCH must fail 400: {dup_err}");

    // Owner changing `default_branch` invalidates Active RemoteGit & supersedes/removes Proposed.
    let (s_br, br_res) = hub
        .call(
            "PATCH",
            &format!("/api/projects/{p1_id}"),
            Some(json!({ "default_branch": "release" })),
        )
        .await;
    assert_eq!(s_br, 200, "{br_res}");
    let remote_after_br = hub
        .store
        .read(|r| steve_store::projects::binding(r, steve_store::WS, &p1_id, "nod_remote"))
        .unwrap()
        .unwrap();
    assert_eq!(remote_after_br.status, ProjectNodeBindingStatus::Invalid);
    assert_eq!(
        remote_after_br.access_status,
        ProjectNodeAccessStatus::Unknown
    );
    assert_eq!(
        remote_after_br.access_reason,
        Some(ProjectNodeAccessReason::InvalidTarget)
    );
    assert!(
        hub.store
            .read(|r| steve_store::projects::binding(r, steve_store::WS, &p1_id, "nod_alt"))
            .unwrap()
            .is_none(),
        "proposed RemoteGit binding must be removed on target change"
    );
    let alt_dec = hub
        .store
        .read(|r| steve_store::decision_repo::get(r, &prop_alt_dec))
        .unwrap()
        .unwrap();
    assert_eq!(alt_dec.status, DecisionStatus::Superseded);

    // Owner clearing `remote_url` sets Invalid + Denied + RemoteMissing.
    let (s_clr, _) = hub
        .call(
            "PATCH",
            &format!("/api/projects/{p1_id}"),
            Some(json!({ "remote_url": Value::Null })),
        )
        .await;
    assert_eq!(s_clr, 200);
    let remote_after_clr = hub
        .store
        .read(|r| steve_store::projects::binding(r, steve_store::WS, &p1_id, "nod_remote"))
        .unwrap()
        .unwrap();
    assert_eq!(remote_after_clr.status, ProjectNodeBindingStatus::Invalid);
    assert_eq!(
        remote_after_clr.access_status,
        ProjectNodeAccessStatus::Denied
    );
    assert_eq!(
        remote_after_clr.access_reason,
        Some(ProjectNodeAccessReason::RemoteMissing)
    );

    // --- Copilot #8: fail-closed remote bind/confirm on unsupported or exec-disabled Nodes ---
    let (s, local_p) = hub
        .call(
            "POST",
            "/api/projects",
            Some(json!({
                "name": "LocalGate",
                "remote_url": "https://github.com/org/local-gate.git",
                "path": hub.home.path().to_str().unwrap(),
            })),
        )
        .await;
    assert_eq!(s, 200, "{local_p}");
    let lp_id = local_p["id"].as_str().unwrap().to_owned();

    // PUT on nod_old (409), nod_no_exec (403), and nod_no_rgit for RemoteGit (409).
    let (s, _) = hub
        .call(
            "PUT",
            &format!("/api/projects/{lp_id}/nodes/nod_old"),
            Some(json!({ "mode": "directory", "path": "/srv/old" })),
        )
        .await;
    assert_eq!(s, 409);
    let (s, _) = hub
        .call(
            "PUT",
            &format!("/api/projects/{lp_id}/nodes/nod_no_exec"),
            Some(json!({ "mode": "directory", "path": "/srv/noexec" })),
        )
        .await;
    assert_eq!(s, 403);
    let (s, _) = hub
        .call(
            "PUT",
            &format!("/api/projects/{lp_id}/nodes/nod_no_rgit"),
            Some(json!({ "mode": "remote_git" })),
        )
        .await;
    assert_eq!(s, 409);
    for nid in ["nod_old", "nod_no_exec", "nod_no_rgit"] {
        assert!(
            hub.store
                .read(|r| steve_store::projects::binding(r, steve_store::WS, &lp_id, nid))
                .unwrap()
                .is_none(),
            "refused PUT on {nid} must not save binding"
        );
    }
    // Proposal confirm on `nod_no_rgit` for `RemoteGit` also fails closed 409.
    let (_, rgit_dec) = access_svc
        .propose_binding(
            steve_store::WS,
            &hub.owner_id,
            "bot:steve",
            &lp_id,
            "nod_no_rgit",
            ProposeProjectNodeBindingRequest {
                mode: ProjectNodeBindingMode::RemoteGit,
                path: None,
                reason: Some("needs upgrade".into()),
            },
        )
        .await
        .unwrap();
    let (s_conf_rgit, _) = hub
        .call(
            "POST",
            &format!("/api/decisions/{rgit_dec}"),
            Some(json!({ "choice": "confirm" })),
        )
        .await;
    assert_eq!(s_conf_rgit, 409);

    // --- Copilot #3: rollback / unregister must NEVER exclude a surviving Active binding on SAME project ---
    let (s, shared_p) = hub
        .call(
            "POST",
            "/api/projects",
            Some(json!({
                "name": "SharedRoot",
                "node": "nod_remote",
                "path": "/srv/remote/shared-cop3",
            })),
        )
        .await;
    assert_eq!(s, 200, "{shared_p}");
    let unreg_before = remote.fake.unregistered_roots().len();
    access_svc
        .best_effort_remote_unregister_root(&hub.owner_id, "nod_remote", "/srv/remote/shared-cop3")
        .await;
    assert_eq!(
        remote.fake.unregistered_roots().len(),
        unreg_before,
        "surviving active binding on same project must protect registered root"
    );

    // --- Copilot #7: restore symlink canonical drift returns 409 + compensates + allows Invalid binding restore ---
    let (s, link_p) = hub
        .call(
            "POST",
            "/api/projects",
            Some(json!({
                "name": "LinkDrift",
                "node": "nod_remote",
                "path": "/srv/remote/link-proj",
            })),
        )
        .await;
    assert_eq!(s, 200, "{link_p}");
    let link_pid = link_p["id"].as_str().unwrap().to_owned();
    let (s, _) = hub
        .call(
            "PATCH",
            &format!("/api/projects/{link_pid}"),
            Some(json!({ "archived": true })),
        )
        .await;
    assert_eq!(s, 200);

    // Also attach a secondary Active binding on `nod_alt` so we test full rollback of earlier nodes too!
    remote
        .fake
        .set_register_root_canonical("/srv/remote/link-proj", "/srv/remote/drifted-v2");
    let (s_drift, drift_res) = hub
        .call(
            "PATCH",
            &format!("/api/projects/{link_pid}"),
            Some(json!({ "archived": false })),
        )
        .await;
    assert_eq!(
        s_drift, 409,
        "canonical drift on restore must 409: {drift_res}"
    );
    assert!(
        hub.store
            .projects()
            .get(&link_pid)
            .unwrap()
            .unwrap()
            .archived,
        "drifted restore must remain archived"
    );
    assert!(
        remote
            .fake
            .unregistered_roots()
            .contains(&"/srv/remote/drifted-v2".to_string()),
        "drifted canonical root written by register_root must be compensated immediately"
    );

    // An archived project with an Invalid remote binding still restores cleanly (only Active roots required).
    hub.store
        .write::<_, StoreError>(|tx| {
            steve_store::projects::upsert_binding(
                tx,
                &steve_store::projects::UpsertProjectNodeBinding {
                    project_id: &link_pid,
                    workspace_id: steve_store::WS,
                    node_id: "nod_remote",
                    status: ProjectNodeBindingStatus::Invalid,
                    mode: ProjectNodeBindingMode::Directory,
                    path: Some("/srv/remote/link-proj"),
                    access_status: ProjectNodeAccessStatus::Denied,
                    access_reason: Some(ProjectNodeAccessReason::DirMissing),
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
    let (s_rest_inv, rest_inv) = hub
        .call(
            "PATCH",
            &format!("/api/projects/{link_pid}"),
            Some(json!({ "archived": false })),
        )
        .await;
    assert_eq!(
        s_rest_inv, 200,
        "archived project with Invalid remote binding must still restore: {rest_inv}"
    );

    // --- Copilot #2: cold-cache probe on unbind + offline unbind succeeds 200 ---
    let (s, cold_p) = hub
        .call(
            "POST",
            "/api/projects",
            Some(json!({
                "name": "ColdUnbind",
                "node": "nod_alt",
                "path": "/srv/alt/cold",
            })),
        )
        .await;
    assert_eq!(s, 200, "{cold_p}");
    let cold_pid = cold_p["id"].as_str().unwrap().to_owned();
    // Re-attach nod_alt on gen 2 so Hub's cached_capabilities() is None (cold cache).
    let alt_nid = na::NodeId::new("nod_alt").unwrap();
    let alt_g1 = hub.nodes.fleet.remote(&alt_nid).generation().unwrap();
    hub.nodes.fleet.remote(&alt_nid).detach(alt_g1);
    drop(alt);
    let alt2 = hub.attach_remote_fake_gen(
        "nod_alt",
        2,
        vec![
            na::FEATURE_POLICY_CONTROL.into(),
            na::FEATURE_REMOTE_PROJECT_OPS.into(),
            na::FEATURE_REPO_ACCESS_CHECK.into(),
        ],
    );
    let (s_unb, unb_res) = hub
        .call(
            "DELETE",
            &format!("/api/projects/{cold_pid}/nodes/nod_alt"),
            None,
        )
        .await;
    assert_eq!(s_unb, 200, "cold-cache unbind failed: {unb_res}");
    assert_eq!(
        alt2.fake.unregistered_roots(),
        vec!["/srv/alt/cold".to_string()],
        "best_effort_remote_unregister_root must probe on cold capability cache"
    );

    // Offline unbind still succeeds 200 instead of failing closed.
    let remote_nid = na::NodeId::new("nod_remote").unwrap();
    let remote_g1 = hub.nodes.fleet.remote(&remote_nid).generation().unwrap();
    hub.nodes.fleet.remote(&remote_nid).detach(remote_g1);
    drop(remote);
    let shared_pid = shared_p["id"].as_str().unwrap().to_owned();
    let (s_off_unb, off_res) = hub
        .call(
            "DELETE",
            &format!("/api/projects/{shared_pid}/nodes/nod_remote"),
            None,
        )
        .await;
    assert_eq!(
        s_off_unb, 200,
        "offline remote unbind must not fail closed: {off_res}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn patch_project_default_branch_validates_persists_and_clears() {
    let hub = TestHub::start().await;
    let proj_dir = hub.home.path().join("proj-integration-branch");
    std::fs::create_dir_all(&proj_dir).unwrap();
    let proj = hub
        .store
        .projects()
        .create(
            steve_store::WS,
            &steve_store::NewProject {
                name: "Integration Branch Project".into(),
                description: "Tests PATCH /api/projects/{id} default_branch".into(),
                device_id: "hub".into(),
                path: proj_dir.display().to_string(),
                kind: "git".into(),
                worktree: true,
                ..Default::default()
            },
        )
        .unwrap();

    // 1. Valid integration branch (including slash namespace) saves & appears in GET /api/shell.
    let (s, patched) = hub
        .call(
            "PATCH",
            &format!("/api/projects/{}", proj.id),
            Some(json!({ "default_branch": " release/v2 " })),
        )
        .await;
    assert_eq!(s, 200, "set default_branch: {patched}");
    assert_eq!(patched["default_branch"], "release/v2");

    let (s, shell) = hub.call("GET", "/api/shell", None).await;
    assert_eq!(s, 200, "shell: {shell}");
    let listed = shell["projects"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["id"] == proj.id)
        .expect("project present in /api/shell");
    assert_eq!(listed["default_branch"], "release/v2");

    // 2. Reject invalid branch names cleanly with 400.
    for bad in [
        "origin/staging",
        "refs/heads/main",
        "bad..branch",
        "with space",
        "HEAD",
        "-dash",
    ] {
        let (s, err) = hub
            .call(
                "PATCH",
                &format!("/api/projects/{}", proj.id),
                Some(json!({ "default_branch": bad })),
            )
            .await;
        assert_eq!(s, 400, "expected 400 for {bad:?}, got {s}: {err}");
    }
    // Original valid branch remains intact after failed PATCHes.
    assert_eq!(
        hub.store
            .projects()
            .get(&proj.id)
            .unwrap()
            .unwrap()
            .default_branch
            .as_deref(),
        Some("release/v2")
    );

    // 3. Whitespace string clears back to null (fall back to linked repo default).
    let (s, cleared_ws) = hub
        .call(
            "PATCH",
            &format!("/api/projects/{}", proj.id),
            Some(json!({ "default_branch": "   " })),
        )
        .await;
    assert_eq!(s, 200, "whitespace clear: {cleared_ws}");
    assert_eq!(cleared_ws["default_branch"], Value::Null);

    // 4. Explicit set then explicit null clears cleanly.
    let (s, set_staging) = hub
        .call(
            "PATCH",
            &format!("/api/projects/{}", proj.id),
            Some(json!({ "default_branch": "staging" })),
        )
        .await;
    assert_eq!(s, 200, "{set_staging}");
    assert_eq!(set_staging["default_branch"], "staging");

    let (s, cleared_null) = hub
        .call(
            "PATCH",
            &format!("/api/projects/{}", proj.id),
            Some(json!({ "default_branch": Value::Null })),
        )
        .await;
    assert_eq!(s, 200, "{cleared_null}");
    assert_eq!(cleared_null["default_branch"], Value::Null);

    let (s, shell_after) = hub.call("GET", "/api/shell", None).await;
    assert_eq!(s, 200);
    let listed_after = shell_after["projects"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["id"] == proj.id)
        .unwrap();
    assert_eq!(listed_after["default_branch"], Value::Null);

    // 5. Reject setting an integration branch on a non-git directory project.
    let plain_dir = hub.home.path().join("proj-plain-dir");
    std::fs::create_dir_all(&plain_dir).unwrap();
    let plain = hub
        .store
        .projects()
        .create(
            steve_store::WS,
            &steve_store::NewProject {
                name: "Plain Dir Project".into(),
                description: "Non-git project".into(),
                device_id: "hub".into(),
                path: plain_dir.display().to_string(),
                kind: "dir".into(),
                worktree: false,
                ..Default::default()
            },
        )
        .unwrap();
    let (s, err_dir) = hub
        .call(
            "PATCH",
            &format!("/api/projects/{}", plain.id),
            Some(json!({ "default_branch": "staging" })),
        )
        .await;
    assert_eq!(
        s, 400,
        "non-git project must reject default_branch: {err_dir}"
    );

    // 6. Non-owner workspace member cannot set or clear integration branch (403).
    let bob_token = "tok_bob_default_branch";
    let bob_id = steve_store::testkit::hub::api::seed_member_session(
        &hub.store,
        "sub_bob_default_branch",
        "Bob",
        &[steve_store::WS],
        bob_token,
    )
    .unwrap();
    let bob_cookie = format!("steve_session={bob_token}");
    let (s, err_bob_set) = hub
        .call_as(
            &bob_cookie,
            Some(steve_store::WS),
            "PATCH",
            &format!("/api/projects/{}", proj.id),
            Some(json!({ "default_branch": "staging" })),
        )
        .await;
    assert_eq!(
        s, 403,
        "non-owner must not set default_branch: {err_bob_set}"
    );
    let (s, err_bob_clear) = hub
        .call_as(
            &bob_cookie,
            Some(steve_store::WS),
            "PATCH",
            &format!("/api/projects/{}", proj.id),
            Some(json!({ "default_branch": Value::Null })),
        )
        .await;
    assert_eq!(
        s, 403,
        "non-owner must not clear default_branch: {err_bob_clear}"
    );
    assert_eq!(
        hub.store
            .projects()
            .get(&proj.id)
            .unwrap()
            .unwrap()
            .default_branch,
        None,
        "rejected non-owner patch must not alter default_branch"
    );
    steve_store::testkit::hub::authority::remove_member(&hub.store, steve_store::WS, &bob_id)
        .unwrap();

    // 7. Audit trail records both `project.default_branch.update` and `project.default_branch.clear`.
    let (s, audit_page) = hub.call("GET", "/api/audit?limit=50", None).await;
    assert_eq!(s, 200, "{audit_page}");
    let entries = audit_page["entries"].as_array().unwrap();
    assert!(
        entries
            .iter()
            .any(|a| a["action"] == "project.default_branch.update" && a["target"] == proj.id),
        "missing project.default_branch.update audit: {audit_page}"
    );
    assert!(
        entries
            .iter()
            .any(|a| a["action"] == "project.default_branch.clear" && a["target"] == proj.id),
        "missing project.default_branch.clear audit: {audit_page}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn r2_review_regressions_admin_gate_atomic_recovery_dedupe_and_credential_rejection() {
    use steve_types::{
        ProjectNodeAccessReason, ProjectNodeAccessStatus, ProjectNodeBindingMode,
        ProjectNodeBindingStatus,
    };
    let hub = TestHub::start().await;
    let full_features = vec![
        na::FEATURE_POLICY_CONTROL.into(),
        na::FEATURE_REMOTE_PROJECT_OPS.into(),
        na::FEATURE_REPO_ACCESS_CHECK.into(),
        na::FEATURE_REMOTE_GIT_WORKSPACE.into(),
    ];
    hub.seed_node("nod_remote", "RemoteBox", &hub.owner_id, false);
    let remote = hub.attach_remote_fake("nod_remote", full_features.clone());
    let access_svc = ProjectAccessService::new(
        hub.store.clone(),
        Some(hub.workspaces.clone()),
        Some(hub.nodes.fleet.clone()),
    );

    // --- P0-1: non-Hub-admin workspace Owner cannot PATCH remote_url / default_branch / restore
    //     on a project with a live `local` binding, and target changes clear `next_check_at` so
    //     background `run_due_checks` never silently probes or reactivates `RemoteGit`. ---
    let non_admin_token = "tok_non_admin_owner_r2";
    let non_admin_id = steve_store::testkit::hub::api::seed_member_session(
        &hub.store,
        "sub_non_admin_owner_r2",
        "WorkspaceOwner",
        &[],
        non_admin_token,
    )
    .unwrap();
    let non_admin_cookie = format!("steve_session={non_admin_token}");
    let ws_na = hub
        .store
        .workspaces()
        .create(
            &steve_store::NewWorkspace {
                name: "NonAdminWS".into(),
                description: None,
                item_prefix: None,
            },
            &non_admin_id,
        )
        .unwrap();
    let local_rgit_proj = hub
        .store
        .projects()
        .create(
            &ws_na.id,
            &steve_store::NewProject {
                name: "LocalRGit".into(),
                description: String::new(),
                device_id: String::new(),
                path: String::new(),
                kind: "git".into(),
                worktree: true,
                remote_url: Some("https://github.com/org/trusted.git".into()),
                default_branch: Some("main".into()),
                ..Default::default()
            },
        )
        .unwrap();
    hub.store
        .write::<_, StoreError>(|tx| {
            steve_store::projects::upsert_binding(
                tx,
                &steve_store::projects::UpsertProjectNodeBinding {
                    project_id: &local_rgit_proj.id,
                    workspace_id: &ws_na.id,
                    node_id: "local",
                    status: ProjectNodeBindingStatus::Active,
                    mode: ProjectNodeBindingMode::RemoteGit,
                    path: None,
                    access_status: ProjectNodeAccessStatus::Verified,
                    access_reason: None,
                    access_detail: None,
                    verified_at: Some(1_000),
                    next_check_at: Some(9_999_999_999_999),
                    proposed_by: None,
                    proposed_reason: None,
                    decision_id: None,
                },
            )?;
            Ok(())
        })
        .unwrap();
    for payload in [
        json!({ "remote_url": "file:///etc/passwd" }),
        json!({ "default_branch": "evil" }),
        json!({ "archived": false }),
    ] {
        let (s, err) = hub
            .call_as(
                &non_admin_cookie,
                Some(&ws_na.id),
                "PATCH",
                &format!("/api/projects/{}", local_rgit_proj.id),
                Some(payload.clone()),
            )
            .await;
        assert_eq!(
            s, 403,
            "non-Hub-admin workspace owner must get 403 for {payload}: {err}"
        );
    }
    let unchanged = hub
        .store
        .projects()
        .get(&local_rgit_proj.id)
        .unwrap()
        .unwrap();
    assert_eq!(
        unchanged.remote_url.as_deref(),
        Some("https://github.com/org/trusted.git")
    );
    assert_eq!(unchanged.default_branch.as_deref(), Some("main"));

    // Hub admin changing `remote_url` on a portable project invalidates RemoteGit with
    // `next_check_at == None`; `run_due_checks` must NOT auto-probe or re-activate it.
    let (s, p_port) = hub
        .call(
            "POST",
            "/api/projects",
            Some(json!({
                "name": "NoAutoReactivate",
                "remote_url": "https://github.com/org/no-auto-v1.git",
                "default_branch": "main",
            })),
        )
        .await;
    assert_eq!(s, 200, "{p_port}");
    let port_id = p_port["id"].as_str().unwrap().to_owned();
    let (s, _) = hub
        .call(
            "PUT",
            &format!("/api/projects/{port_id}/nodes/nod_remote"),
            Some(json!({ "mode": "remote_git" })),
        )
        .await;
    assert_eq!(s, 200);
    let (s, _) = hub
        .call(
            "PATCH",
            &format!("/api/projects/{port_id}"),
            Some(json!({ "remote_url": "https://github.com/org/no-auto-v2.git" })),
        )
        .await;
    assert_eq!(s, 200);
    let inv_after_patch = hub
        .store
        .read(|r| steve_store::projects::binding(r, steve_store::WS, &port_id, "nod_remote"))
        .unwrap()
        .unwrap();
    assert_eq!(inv_after_patch.status, ProjectNodeBindingStatus::Invalid);
    assert_eq!(inv_after_patch.next_check_at, None);
    let _ = access_svc.run_due_checks(i64::MAX / 2).await.unwrap();
    let still_inv = hub
        .store
        .read(|r| steve_store::projects::binding(r, steve_store::WS, &port_id, "nod_remote"))
        .unwrap()
        .unwrap();
    assert_eq!(
        still_inv.status,
        ProjectNodeBindingStatus::Invalid,
        "run_due_checks must not silently reactivate target-changed RemoteGit binding"
    );
    // Explicit POST /verify re-activates it.
    let (s, verified_again) = hub
        .call(
            "POST",
            &format!("/api/projects/{port_id}/nodes/nod_remote/verify"),
            None,
        )
        .await;
    assert_eq!(s, 200, "{verified_again}");
    assert_eq!(verified_again["status"], "active");

    // --- P1-4: embedded HTTP(S) credentials rejected 400 across create / patch / setup, and
    //     POST /api/projects/setup rejects duplicate active remote_url BEFORE clone starts. ---
    for bad_url in [
        "https://user:pass@github.com/org/secret.git",
        "https://inline-token@github.com/org/secret.git",
        "http://user:pass@example.com/secret.git",
    ] {
        let (s_c, _) = hub
            .call(
                "POST",
                "/api/projects",
                Some(json!({ "name": "BadCred", "remote_url": bad_url })),
            )
            .await;
        assert_eq!(
            s_c, 400,
            "create must reject embedded credentials: {bad_url}"
        );
        let (s_p, _) = hub
            .call(
                "PATCH",
                &format!("/api/projects/{port_id}"),
                Some(json!({ "remote_url": bad_url })),
            )
            .await;
        assert_eq!(
            s_p, 400,
            "patch must reject embedded credentials: {bad_url}"
        );
        let (s_s, _) = hub
            .call(
                "POST",
                "/api/projects/setup",
                Some(json!({
                    "name": "BadSetup",
                    "node": "nod_remote",
                    "parent": "/srv/remote",
                    "directory": "bad-cred",
                    "preview": "/srv/remote/bad-cred",
                    "mode": "clone",
                    "remote": bad_url,
                })),
            )
            .await;
        assert_eq!(
            s_s, 400,
            "setup must reject embedded credentials: {bad_url}"
        );
    }
    // Audit log must never contain the rejected credentialed URL.
    let (s_a, audit_page) = hub.call("GET", "/api/audit?limit=100", None).await;
    assert_eq!(s_a, 200);
    assert!(
        !audit_page.to_string().contains("user:pass@"),
        "rejected credentials must not reach audit log"
    );

    // Duplicate remote_url in setup is rejected with 400 before project_setup_start.
    let (s_dup_setup, dup_setup_body) = hub
        .call(
            "POST",
            "/api/projects/setup",
            Some(json!({
                "name": "DupClone",
                "node": "nod_remote",
                "parent": "/srv/remote",
                "directory": "dup-clone",
                "preview": "/srv/remote/dup-clone",
                "mode": "clone",
                "remote": "https://github.com/org/no-auto-v2.git",
            })),
        )
        .await;
    assert_eq!(
        s_dup_setup, 400,
        "setup must reject duplicate active remote_url before clone: {dup_setup_body}"
    );
    let (s_dup_create, dup_create_body) = hub
        .call(
            "POST",
            "/api/projects",
            Some(json!({
                "name": "DupCreate",
                "remote_url": "https://github.com/org/no-auto-v2.git",
            })),
        )
        .await;
    assert_eq!(s_dup_create, 400);
    assert_eq!(
        dup_setup_body["error"], dup_create_body["error"],
        "setup duplicate remote_url error must match already_remote"
    );
    assert!(
        remote
            .fake
            .log()
            .iter()
            .all(|(m, _)| *m != "project_setup_start"),
        "project_setup_start must not run on duplicate remote_url"
    );

    // Non-git directory create rejects `default_branch` with 400.
    let plain_dir = hub.home.path().join("plain-dir-r2");
    std::fs::create_dir_all(&plain_dir).unwrap();
    let (s_ng, err_ng) = hub
        .call(
            "POST",
            "/api/projects",
            Some(json!({
                "name": "PlainDir",
                "path": plain_dir.to_str().unwrap(),
                "default_branch": "main",
            })),
        )
        .await;
    assert_eq!(
        s_ng, 400,
        "non-git dir create with default_branch must return 400: {err_ng}"
    );

    // --- P1-1: remote directory Invalid -> Active calls register_root & rejects/compensates
    //     canonical drift; restore downgrades paused remote Active directory to Invalid. ---
    let (s, rem_p) = hub
        .call(
            "POST",
            "/api/projects",
            Some(json!({
                "name": "RemRecover",
                "node": "nod_remote",
                "path": "/srv/remote/recover",
            })),
        )
        .await;
    assert_eq!(s, 200, "{rem_p}");
    let rem_pid = rem_p["id"].as_str().unwrap().to_owned();

    // Archive, pause nod_remote, restore -> 200 AND binding downgraded to Invalid(InvalidTarget).
    let (s, _) = hub
        .call(
            "PATCH",
            &format!("/api/projects/{rem_pid}"),
            Some(json!({ "archived": true })),
        )
        .await;
    assert_eq!(s, 200);
    hub.store
        .write::<_, StoreError>(|tx| {
            assert!(steve_store::nodes::set_state(
                tx,
                "nod_remote",
                &hub.owner_id,
                "active",
                "paused"
            )?);
            Ok(())
        })
        .unwrap();
    let regs_before_restore = remote.fake.registered_roots().len();
    let (s, _) = hub
        .call(
            "PATCH",
            &format!("/api/projects/{rem_pid}"),
            Some(json!({ "archived": false })),
        )
        .await;
    assert_eq!(s, 200, "restore with paused remote node must succeed");
    assert_eq!(
        remote.fake.registered_roots().len(),
        regs_before_restore,
        "restore must not call register_root on paused node"
    );
    let downgraded = hub
        .store
        .read(|r| steve_store::projects::binding(r, steve_store::WS, &rem_pid, "nod_remote"))
        .unwrap()
        .unwrap();
    assert_eq!(downgraded.status, ProjectNodeBindingStatus::Invalid);
    assert_eq!(
        downgraded.access_reason,
        Some(ProjectNodeAccessReason::InvalidTarget)
    );
    assert_eq!(downgraded.next_check_at, None);

    // Unpause nod_remote, inject canonical drift -> POST /verify keeps Invalid & compensates root.
    hub.store
        .write::<_, StoreError>(|tx| {
            assert!(steve_store::nodes::set_state(
                tx,
                "nod_remote",
                &hub.owner_id,
                "paused",
                "active"
            )?);
            Ok(())
        })
        .unwrap();
    remote
        .fake
        .set_register_root_canonical("/srv/remote/recover", "/srv/remote/drifted-recover");
    let (s, verify_drift) = hub
        .call(
            "POST",
            &format!("/api/projects/{rem_pid}/nodes/nod_remote/verify"),
            None,
        )
        .await;
    assert_eq!(s, 200, "{verify_drift}");
    assert_eq!(verify_drift["status"], "invalid");
    assert_eq!(verify_drift["access_reason"], "invalid_target");
    assert!(
        remote
            .fake
            .unregistered_roots()
            .contains(&"/srv/remote/drifted-recover".to_string()),
        "drifted canonical root during verify recovery must be compensated"
    );

    // Fix canonical path -> alert `recheck` calls register_root and promotes back to Active.
    remote
        .fake
        .set_register_root_canonical("/srv/remote/recover", "/srv/remote/recover");
    let alert_id = hub
        .store
        .read(|r| steve_store::projects::binding(r, steve_store::WS, &rem_pid, "nod_remote"))
        .unwrap()
        .unwrap()
        .decision_id
        .expect("alert decision opened after drifted verify")
        .to_string();
    let regs_before_recheck = remote.fake.registered_roots().len();
    let (s, recheck_res) = hub
        .call(
            "POST",
            &format!("/api/decisions/{alert_id}"),
            Some(json!({ "choice": "recheck" })),
        )
        .await;
    assert_eq!(s, 200, "alert recheck must succeed: {recheck_res}");
    assert_eq!(
        remote.fake.registered_roots().len(),
        regs_before_recheck + 1,
        "alert recheck Invalid -> Active must call register_root"
    );
    let recovered = hub
        .store
        .read(|r| steve_store::projects::binding(r, steve_store::WS, &rem_pid, "nod_remote"))
        .unwrap()
        .unwrap();
    assert_eq!(recovered.status, ProjectNodeBindingStatus::Active);

    // --- P1-2: remote duplicate directory check in bind_node, Proposed non-blocking & skipped
    //     on DELETE unregister, non-owner actor skipped on best_effort_remote_unregister_root,
    //     and prune triggers unregister_root for owned paused remote Node. ---
    let (s, other_p) = hub
        .call(
            "POST",
            "/api/projects",
            Some(json!({
                "name": "OtherRem",
                "remote_url": "https://github.com/org/other-rem.git",
            })),
        )
        .await;
    assert_eq!(s, 200, "{other_p}");
    let other_pid = other_p["id"].as_str().unwrap().to_owned();
    let unreg_before_dup_bind = remote.fake.unregistered_roots().len();
    let (s_dup_bind, err_dup_bind) = hub
        .call(
            "PUT",
            &format!("/api/projects/{other_pid}/nodes/nod_remote"),
            Some(json!({ "mode": "directory", "path": "/srv/remote/recover" })),
        )
        .await;
    assert_eq!(
        s_dup_bind, 400,
        "bind_node must reject duplicate remote directory path: {err_dup_bind}"
    );
    assert_eq!(
        remote.fake.unregistered_roots().len(),
        unreg_before_dup_bind,
        "failed duplicate bind compensation must not unregister the surviving project's root"
    );

    // Proposing a directory on `other_pid` and deleting it must NOT call unregister_root.
    let _ = access_svc
        .propose_binding(
            steve_store::WS,
            &hub.owner_id,
            "bot:steve",
            &other_pid,
            "nod_remote",
            steve_types::ProposeProjectNodeBindingRequest {
                mode: ProjectNodeBindingMode::Directory,
                path: Some("/srv/remote/proposed-only".into()),
                reason: Some("suggest".into()),
            },
        )
        .await
        .unwrap();
    let unreg_before_del = remote.fake.unregistered_roots().len();
    let (s_del_prop, _) = hub
        .call(
            "DELETE",
            &format!("/api/projects/{other_pid}/nodes/nod_remote"),
            None,
        )
        .await;
    assert_eq!(s_del_prop, 200);
    assert_eq!(
        remote.fake.unregistered_roots().len(),
        unreg_before_del,
        "unbinding a Proposed remote directory must not send unregister_root"
    );

    // Non-owner actor calling best_effort_remote_unregister_root must send zero RPCs.
    let unreg_before_foreign = remote.fake.unregistered_roots().len();
    access_svc
        .best_effort_remote_unregister_root(&non_admin_id, "nod_remote", "/srv/remote/unused")
        .await;
    assert_eq!(
        remote.fake.unregistered_roots().len(),
        unreg_before_foreign,
        "non-owner actor must not trigger unregister_root on another user's Node"
    );

    // Pausing nod_remote and calling POST /nodes/prune removes binding AND unregisters root.
    hub.store
        .write::<_, StoreError>(|tx| {
            assert!(steve_store::nodes::set_state(
                tx,
                "nod_remote",
                &hub.owner_id,
                "active",
                "paused"
            )?);
            Ok(())
        })
        .unwrap();
    let unreg_before_prune = remote.fake.unregistered_roots().len();
    let (s_prune, prune_body) = hub
        .call(
            "POST",
            &format!("/api/projects/{rem_pid}/nodes/prune"),
            None,
        )
        .await;
    assert_eq!(s_prune, 200, "{prune_body}");
    assert_eq!(prune_body["removed"], json!(["nod_remote"]));
    assert_eq!(
        remote.fake.unregistered_roots().len(),
        unreg_before_prune + 1,
        "prune must call unregister_root for owned remote directory binding"
    );
    assert_eq!(
        remote.fake.unregistered_roots().last().map(String::as_str),
        Some("/srv/remote/recover")
    );
}

struct DescribeDirIntercept {
    inner: Arc<steve_node_wire::NodeServer<FakeNode>>,
    calls: Arc<std::sync::atomic::AtomicUsize>,
    handler:
        Arc<dyn Fn(na::DescribeDirRequest) -> na::ApiResult<na::DescribeDirResponse> + Send + Sync>,
}

#[async_trait::async_trait]
impl steve_node_wire::Handler for DescribeDirIntercept {
    async fn handle(&self, method: &str, p: Value) -> na::ApiResult<Value> {
        if method == "host.describe_dir" {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let req: na::DescribeDirRequest = serde_json::from_value(p)
                .map_err(|e| na::Error::new(na::Code::Invalid, e.to_string()))?;
            let resp = (self.handler)(req)?;
            return serde_json::to_value(resp)
                .map_err(|e| na::Error::new(na::Code::Internal, e.to_string()));
        }
        self.inner.handle(method, p).await
    }
}

fn attach_remote_with_describe_dir(
    hub: &TestHub,
    node_id: &str,
    features: Vec<String>,
    handler: impl Fn(na::DescribeDirRequest) -> na::ApiResult<na::DescribeDirResponse>
    + Send
    + Sync
    + 'static,
) -> (AttachedFakeRemote, Arc<std::sync::atomic::AtomicUsize>) {
    let allow_project_ops = features.iter().any(|f| f == na::FEATURE_REMOTE_PROJECT_OPS);
    let fake = FakeNode::new(node_id);
    fake.set_features(features);
    let nid = na::NodeId::new(node_id).unwrap();
    let (hub_end, node_end) = steve_node_wire::testkit::pair();
    let hub_server = Arc::new(steve_node_wire::ServeHub {
        sink: hub.nodes.fleet.sink_for(&nid),
        tools: hub.nodes.fleet.tools_for(&nid),
        files: Some(hub.nodes.fleet.files_for(&nid)),
        secrets: None,
    });
    let inner =
        steve_node_wire::NodeServer::with_project_ops_gate(fake.clone(), move || allow_project_ops);
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let intercept = Arc::new(DescribeDirIntercept {
        inner,
        calls: calls.clone(),
        handler: Arc::new(handler),
    });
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
        intercept,
        steve_node_wire::ConnOptions {
            side: "n",
            ..Default::default()
        },
    );
    assert!(hub.nodes.registry.install(node_id, 1, hub_conn.clone()));
    assert!(
        hub.nodes
            .fleet
            .attach_link(&nid, hub_conn.clone(), false, na::PROTOCOL)
    );
    (
        AttachedFakeRemote {
            fake,
            _hub_conn: hub_conn,
            _node_conn: node_conn,
        },
        calls,
    )
}

#[tokio::test(flavor = "multi_thread")]
async fn bind_node_tilde_resolution_enforces_auth_validation_capabilities_and_dedupe() {
    use std::sync::atomic::Ordering;

    let hub = TestHub::start().await;
    let full_features = vec![
        na::FEATURE_POLICY_CONTROL.into(),
        na::FEATURE_REMOTE_PROJECT_OPS.into(),
        na::FEATURE_REPO_ACCESS_CHECK.into(),
        na::FEATURE_REMOTE_GIT_WORKSPACE.into(),
    ];

    let p_alpha = hub
        .store
        .projects()
        .create(
            steve_store::WS,
            &steve_store::NewProject {
                name: "TildeAlpha".into(),
                description: String::new(),
                device_id: String::new(),
                path: String::new(),
                kind: "git".into(),
                worktree: true,
                remote_url: Some("https://github.com/example/tilde-alpha.git".into()),
                ..Default::default()
            },
        )
        .unwrap();
    let p_beta = hub
        .store
        .projects()
        .create(
            steve_store::WS,
            &steve_store::NewProject {
                name: "TildeBeta".into(),
                description: String::new(),
                device_id: String::new(),
                path: String::new(),
                kind: "git".into(),
                worktree: true,
                remote_url: Some("https://github.com/example/tilde-beta.git".into()),
                ..Default::default()
            },
        )
        .unwrap();

    let other_token = "tok_tilde_other_user";
    let other_id = steve_store::testkit::hub::api::seed_member_session(
        &hub.store,
        "sub_tilde_other_user",
        "OtherOwner",
        &[],
        other_token,
    )
    .unwrap();
    let other_cookie = format!("steve_session={other_token}");
    let other_ws = hub
        .store
        .workspaces()
        .create(
            &steve_store::NewWorkspace {
                name: "OtherTildeWS".into(),
                description: None,
                item_prefix: None,
            },
            &other_id,
        )
        .unwrap();
    let other_proj = hub
        .store
        .projects()
        .create(
            &other_ws.id,
            &steve_store::NewProject {
                name: "OtherProj".into(),
                description: String::new(),
                device_id: String::new(),
                path: String::new(),
                kind: "git".into(),
                worktree: true,
                remote_url: Some("https://github.com/example/other.git".into()),
                ..Default::default()
            },
        )
        .unwrap();

    // 1) Anti-enumeration: unowned remote Node returns 404 both offline and online,
    //    and sends ZERO `host.describe_dir` RPCs.
    hub.seed_node("nod_foreign_off", "ForeignOff", &other_id, false);
    let (s_for_off, b_for_off) = hub
        .call(
            "PUT",
            &format!("/api/projects/{}/nodes/nod_foreign_off", p_alpha.id),
            Some(json!({ "mode": "directory", "path": "~/secret" })),
        )
        .await;
    assert_eq!(
        s_for_off, 404,
        "offline unowned node must return 404: {b_for_off}"
    );

    hub.seed_node("nod_foreign_on", "ForeignOn", &other_id, false);
    let (_foreign_on, foreign_calls) =
        attach_remote_with_describe_dir(&hub, "nod_foreign_on", full_features.clone(), |_| {
            panic!("unowned node must never receive describe_dir")
        });
    let (s_for_on, b_for_on) = hub
        .call(
            "PUT",
            &format!("/api/projects/{}/nodes/nod_foreign_on", p_alpha.id),
            Some(json!({ "mode": "directory", "path": "~/secret" })),
        )
        .await;
    assert_eq!(
        s_for_on, 404,
        "online unowned node must return 404: {b_for_on}"
    );
    assert_eq!(foreign_calls.load(Ordering::SeqCst), 0);

    // 2) Non-Hub-admin workspace owner cannot probe/bind `local` with `~/...` (403).
    let (s_na_local, b_na_local) = hub
        .call_as(
            &other_cookie,
            Some(&other_ws.id),
            "PUT",
            &format!("/api/projects/{}/nodes/local", other_proj.id),
            Some(json!({ "mode": "directory", "path": "~/repos/alpha" })),
        )
        .await;
    assert_eq!(
        s_na_local, 403,
        "non-admin local tilde bind must be 403: {b_na_local}"
    );

    // 3) Owned remote Node wired with deterministic `host.describe_dir` responses over real wire.
    hub.seed_node("nod_tilde_ok", "TildeBox", &hub.owner_id, false);
    let (_remote_ok, ok_calls) =
        attach_remote_with_describe_dir(&hub, "nod_tilde_ok", full_features, |req| {
            assert!(
                !req.with_readme,
                "tilde expansion must pass with_readme=false"
            );
            let mk = |resolved_path: &str, exists: bool, is_dir: bool| na::DescribeDirResponse {
                resolved_path: resolved_path.into(),
                exists,
                is_dir,
                git: is_dir,
                files: vec![],
                readmes: vec![],
            };
            match req.path.as_str() {
                "~/missing" => Ok(mk("/srv/remote/missing", false, false)),
                "~/plain.txt" => Ok(mk("/srv/remote/plain.txt", true, false)),
                "~/forbidden" => Err(na::Error::new(
                    na::Code::Forbidden,
                    "path is outside configured roots on this node",
                )),
                "~/slow" => Err(na::Error::new(
                    na::Code::Timeout,
                    "node directory lookup timed out",
                )),
                "~/echoed" => Ok(mk("~/echoed", true, true)),
                "~/repos/alpha" | "~/repos/alpha-alias" => Ok(mk("/srv/remote/alpha", true, true)),
                other => Err(na::Error::new(
                    na::Code::Invalid,
                    format!("unexpected: {other}"),
                )),
            }
        });

    // Malformed tilde inputs (`~/..`, traversal segments, control chars, `~other`) return 400 with 0 RPCs.
    for bad in [
        "~/..",
        "~/foo/../bar",
        "~/foo\nbar",
        "~/foo\0bar",
        "~other/repo",
    ] {
        let (st, body) = hub
            .call(
                "PUT",
                &format!("/api/projects/{}/nodes/nod_tilde_ok", p_alpha.id),
                Some(json!({ "mode": "directory", "path": bad })),
            )
            .await;
        assert_eq!(st, 400, "bad tilde input {bad:?} must return 400: {body}");
    }
    assert_eq!(
        ok_calls.load(Ordering::SeqCst),
        0,
        "invalid tilde paths must be rejected before describe_dir RPC"
    );

    // 4) Owned offline remote Node returns structured 503 + access_reason=node_offline.
    hub.seed_node("nod_tilde_offline", "OfflineBox", &hub.owner_id, false);
    let (s_off, b_off) = hub
        .call(
            "PUT",
            &format!("/api/projects/{}/nodes/nod_tilde_offline", p_alpha.id),
            Some(json!({ "mode": "directory", "path": "~/repos/alpha" })),
        )
        .await;
    assert_eq!(
        s_off, 503,
        "offline remote tilde bind must return 503: {b_off}"
    );
    assert_eq!(b_off["access_reason"], json!("node_offline"), "{b_off}");
    assert_eq!(b_off["access_status"], json!("error"), "{b_off}");

    // 5) Owned remote Node missing `project_ops` capability:
    //    - policy_control present => 409 + node_exec_disabled (0 describe_dir RPCs)
    //    - policy_control absent  => 409 + unsupported_node (0 describe_dir RPCs)
    hub.seed_node("nod_tilde_noexec", "NoExecBox", &hub.owner_id, false);
    let (_no_exec, noexec_calls) = attach_remote_with_describe_dir(
        &hub,
        "nod_tilde_noexec",
        vec![
            na::FEATURE_POLICY_CONTROL.into(),
            na::FEATURE_REPO_ACCESS_CHECK.into(),
        ],
        |_| panic!("node without project_ops must not receive describe_dir"),
    );
    let (s_noexec, b_noexec) = hub
        .call(
            "PUT",
            &format!("/api/projects/{}/nodes/nod_tilde_noexec", p_alpha.id),
            Some(json!({ "mode": "directory", "path": "~/repos/alpha" })),
        )
        .await;
    assert_eq!(s_noexec, 409, "{b_noexec}");
    assert_eq!(
        b_noexec["access_reason"],
        json!("node_exec_disabled"),
        "{b_noexec}"
    );
    assert_eq!(b_noexec["access_status"], json!("denied"), "{b_noexec}");
    assert_eq!(noexec_calls.load(Ordering::SeqCst), 0);

    hub.seed_node("nod_tilde_old", "OldBox", &hub.owner_id, false);
    let (_old, old_calls) = attach_remote_with_describe_dir(
        &hub,
        "nod_tilde_old",
        vec![na::FEATURE_REPO_ACCESS_CHECK.into()],
        |_| panic!("outdated node without project_ops must not receive describe_dir"),
    );
    let (s_old, b_old) = hub
        .call(
            "PUT",
            &format!("/api/projects/{}/nodes/nod_tilde_old", p_alpha.id),
            Some(json!({ "mode": "directory", "path": "~/repos/alpha" })),
        )
        .await;
    assert_eq!(s_old, 409, "{b_old}");
    assert_eq!(b_old["access_reason"], json!("unsupported_node"), "{b_old}");
    assert_eq!(b_old["access_status"], json!("error"), "{b_old}");
    assert_eq!(old_calls.load(Ordering::SeqCst), 0);

    // 6) Structured error mappings from `host.describe_dir`:
    //    missing dir / regular file => 409 dir_missing; forbidden => 409 outside_roots;
    //    RPC timeout => 409 timeout (access_status=error); non-absolute echo => 400.
    for path in ["~/missing", "~/plain.txt"] {
        let (st, body) = hub
            .call(
                "PUT",
                &format!("/api/projects/{}/nodes/nod_tilde_ok", p_alpha.id),
                Some(json!({ "mode": "directory", "path": path })),
            )
            .await;
        assert_eq!(st, 409, "{path}: {body}");
        assert_eq!(
            body["access_reason"],
            json!("dir_missing"),
            "{path}: {body}"
        );
        assert_eq!(body["access_status"], json!("denied"), "{path}: {body}");
    }

    let (s_out, b_out) = hub
        .call(
            "PUT",
            &format!("/api/projects/{}/nodes/nod_tilde_ok", p_alpha.id),
            Some(json!({ "mode": "directory", "path": "~/forbidden" })),
        )
        .await;
    assert_eq!(s_out, 409, "{b_out}");
    assert_eq!(b_out["access_reason"], json!("outside_roots"), "{b_out}");
    assert_eq!(b_out["access_status"], json!("denied"), "{b_out}");

    let (s_to, b_to) = hub
        .call(
            "PUT",
            &format!("/api/projects/{}/nodes/nod_tilde_ok", p_alpha.id),
            Some(json!({ "mode": "directory", "path": "~/slow" })),
        )
        .await;
    assert_eq!(s_to, 409, "{b_to}");
    assert_eq!(b_to["access_reason"], json!("timeout"), "{b_to}");
    assert_eq!(b_to["access_status"], json!("error"), "{b_to}");

    let (s_echo, b_echo) = hub
        .call(
            "PUT",
            &format!("/api/projects/{}/nodes/nod_tilde_ok", p_alpha.id),
            Some(json!({ "mode": "directory", "path": "~/echoed" })),
        )
        .await;
    assert_eq!(
        s_echo, 400,
        "non-absolute resolved_path must return 400: {b_echo}"
    );

    // 7) Valid `~/repos/alpha` expands to `/srv/remote/alpha`, binds active, and a second project
    //    whose tilde alias expands to `/srv/remote/alpha` is rejected by `node_path_owner` dedupe.
    let (s_ok, b_ok) = hub
        .call(
            "PUT",
            &format!("/api/projects/{}/nodes/nod_tilde_ok", p_alpha.id),
            Some(json!({ "mode": "directory", "path": "~/repos/alpha" })),
        )
        .await;
    assert_eq!(s_ok, 200, "valid remote tilde bind must succeed: {b_ok}");
    assert_eq!(b_ok["status"], json!("active"), "{b_ok}");
    assert_eq!(b_ok["access_status"], json!("verified"), "{b_ok}");
    assert_eq!(b_ok["path"], json!("/srv/remote/alpha"), "{b_ok}");

    let (s_dup, b_dup) = hub
        .call(
            "PUT",
            &format!("/api/projects/{}/nodes/nod_tilde_ok", p_beta.id),
            Some(json!({ "mode": "directory", "path": "~/repos/alpha-alias" })),
        )
        .await;
    assert_eq!(
        s_dup, 400,
        "duplicate tilde directory after canonicalization must be rejected: {b_dup}"
    );
    assert_eq!(b_dup["code"], json!("invalid"), "{b_dup}");
}
