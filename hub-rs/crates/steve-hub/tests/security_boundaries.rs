//! Security boundary regression tests (P0-01, P0-03, P0-04).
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
use tower::ServiceExt;

#[path = "support/local_node.rs"]
mod local_node;

struct TestHub {
    _home: tempfile::TempDir,
    _local_node: Option<local_node::AttachedLocalNode>,
    app: axum::Router,
    cookie: String,
    cfg: Arc<Config>,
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
            ("STEVE_PORT", "18701".into()),
            ("STEVE_HOST", "127.0.0.1".into()),
            ("STEVE_PUBLIC_URL", "http://127.0.0.1:18701".into()),
            ("STEVE_DEV_LOGIN", "1".into()),
            ("STEVE_REPO", "/nonexistent".into()),
            ("STEVE_VAULT_KEYSTORE", "file".into()),
            ("STEVE_FORBID_REAL_HOSTS", "1".into()),
            ("STEVE_LOCAL_NODE_PORT", "0".into()),
            ("CLAUDE_CODE_EXECUTABLE", "/usr/bin/false".into()),
            ("STEVE_ADAPTER_CLAUDE", "/usr/bin/false".into()),
            ("STEVE_ADAPTER_CODEX", "/usr/bin/false".into()),
            ("STEVE_WEB_DIR", h.join("no-web").display().to_string()),
            ("STEVE_DISK_FLOOR_GB", "7".into()),
            ("STEVE_DISK_LOW_GB", "9".into()),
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
            .header("host", "127.0.0.1:18701")
            .extension(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 18701))))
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

        Self {
            _home: home,
            _local_node: local_node,
            app,
            cookie,
            cfg,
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
            .header("host", "127.0.0.1:18701")
            .header("cookie", cookie_hdr)
            .header("origin", "http://127.0.0.1:18701")
            .extension(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 18701))));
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
}

#[tokio::test(flavor = "multi_thread")]
async fn p0_01_custom_harness_api_refuses_env_injection_and_builtin_override() {
    let hub = TestHub::start().await;

    // 1) Arbitrary env injection through POST /api/system/harnesses must be refused.
    let (status, body) = hub
        .call(
            "POST",
            "/api/system/harnesses",
            Some(json!({
                "id": "my-agent",
                "command": "/opt/my-agent",
                "env": {
                    "ANTHROPIC_API_KEY": "sk-ant-fixture",
                    "LD_PRELOAD": "/tmp/evil.so"
                }
            })),
        )
        .await;
    assert_eq!(status, 400, "env injection must be refused: {body}");
    assert_eq!(body["reason"], "config.harness_env_not_allowed", "{body}");
    assert!(
        !hub.cfg.harness_manifest.exists(),
        "refused env injection must not write manifest"
    );

    // 2) Overwriting a built-in harness id must be refused.
    let (status, body) = hub
        .call(
            "POST",
            "/api/system/harnesses",
            Some(json!({
                "id": "claude-code",
                "command": "/tmp/hijacked-claude"
            })),
        )
        .await;
    assert_eq!(status, 403, "built-in override must be refused: {body}");
    assert_eq!(body["reason"], "config.harness_builtin_protected", "{body}");
    assert!(
        !hub.cfg.harness_manifest.exists(),
        "refused built-in override must not write manifest"
    );

    // 3) Removing a built-in harness id must be refused.
    let (status, body) = hub
        .call("DELETE", "/api/system/harnesses/claude-code", None)
        .await;
    assert_eq!(status, 403, "built-in removal must be refused: {body}");
    assert_eq!(body["reason"], "config.harness_builtin_protected", "{body}");

    // 4) Clean custom harness without env succeeds and can be removed.
    let (status, body) = hub
        .call(
            "POST",
            "/api/system/harnesses",
            Some(json!({
                "id": "my-clean-agent",
                "name": "Clean Agent",
                "command": "/opt/clean-agent",
                "args": ["--acp"]
            })),
        )
        .await;
    assert_eq!(status, 200, "clean custom harness should save: {body}");
    let (status, body) = hub
        .call("DELETE", "/api/system/harnesses/my-clean-agent", None)
        .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["removed"], true, "{body}");
}

#[tokio::test(flavor = "multi_thread")]
async fn p0_03_extension_started_enforces_readonly_views_and_scoped_bus() {
    use std::sync::Mutex;
    use steve_hub::Assembly;
    use steve_hub::extension::{
        BusTap, Declare, DomainCommands, DomainViews, EventCapability, Extension,
        ExtensionBoundaryError, ExtensionError, Mounted, Started,
    };
    use steve_modules::accounts::connections::{
        AccountInfo, AuthKind, ConnCx, ConnectionProvider, ProviderError,
    };

    struct ProbeProvider;

    #[async_trait::async_trait]
    impl ConnectionProvider for ProbeProvider {
        fn id(&self) -> &str {
            "probe_ext"
        }
        fn system(&self) -> &str {
            "probe"
        }
        fn name(&self) -> &str {
            "Probe"
        }
        fn caps(&self) -> &[&'static str] {
            &["events"]
        }
        fn auth(&self) -> AuthKind {
            AuthKind::Credential
        }
        async fn verify(&self, _cx: &ConnCx) -> Result<AccountInfo, ProviderError> {
            Err(ProviderError::Unsupported)
        }
    }

    #[derive(Clone, Default)]
    struct Handles {
        bus: Arc<Mutex<Option<BusTap>>>,
        views: Arc<Mutex<Option<DomainViews>>>,
        commands: Arc<Mutex<Option<DomainCommands>>>,
    }

    struct ZeroCapExt(Handles);

    impl Extension for ZeroCapExt {
        fn id(&self) -> &str {
            "zero_cap"
        }
        fn declare(&self, _d: &mut Declare<'_>) -> Result<(), ExtensionError> {
            Ok(())
        }
        fn start(&self, s: &Started) -> Result<Mounted, ExtensionError> {
            *self.0.bus.lock().unwrap() = Some(s.bus.clone());
            *self.0.views.lock().unwrap() = Some(s.views.clone());
            *self.0.commands.lock().unwrap() = Some(s.commands.clone());
            Ok(Mounted::default())
        }
    }

    struct ScopedExt(Handles);

    impl Extension for ScopedExt {
        fn id(&self) -> &str {
            "scoped_ext"
        }
        fn declare(&self, d: &mut Declare<'_>) -> Result<(), ExtensionError> {
            d.system("probe", "Probe")?;
            d.provider(Arc::new(ProbeProvider))?;
            d.event_capabilities([EventCapability::Config]);
            Ok(())
        }
        fn start(&self, s: &Started) -> Result<Mounted, ExtensionError> {
            *self.0.bus.lock().unwrap() = Some(s.bus.clone());
            *self.0.views.lock().unwrap() = Some(s.views.clone());
            *self.0.commands.lock().unwrap() = Some(s.commands.clone());
            // Stateless router only: extension routes cannot extract Hub `State<Modules>`.
            Ok(Mounted::default().routes(
                axum::Router::new().route("/ping", axum::routing::get(|| async { "pong" })),
            ))
        }
    }

    steve_modules::net::forbid_in_this_process();
    let home = tempfile::tempdir().unwrap();
    let h = home.path().to_path_buf();
    let mut vars: HashMap<String, String> = HashMap::new();
    for (k, v) in [
        ("HOME", h.display().to_string()),
        ("STEVE_HOME", h.join("steve").display().to_string()),
        ("STEVE_PORT", "18702".into()),
        ("STEVE_HOST", "127.0.0.1".into()),
        ("STEVE_PUBLIC_URL", "http://127.0.0.1:18702".into()),
        ("STEVE_DEV_LOGIN", "1".into()),
        ("STEVE_REPO", "/nonexistent".into()),
        ("STEVE_VAULT_KEYSTORE", "file".into()),
        ("STEVE_FORBID_REAL_HOSTS", "1".into()),
        ("STEVE_NO_RESUME", "1".into()),
        ("STEVE_NODE_LISTEN", "0".into()),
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
    let cfg = Arc::new(Config::from_vars(&get).unwrap());
    for d in [&cfg.data_dir, &cfg.worktrees, &cfg.scratch] {
        std::fs::create_dir_all(d).unwrap();
    }
    let bus = Bus::new(Arc::new(steve_runtime::cache::Caches::new(
        Default::default(),
    )));
    let zero_h = Handles::default();
    let scoped_h = Handles::default();
    let asm = Assembly::empty()
        .with(ZeroCapExt(zero_h.clone()))
        .with(ScopedExt(scoped_h.clone()));
    let w = steve_hub::wire::wire_assembly(&cfg, &bus, Arc::new(get), &asm).unwrap();
    let store = w.modules.as_ref().expect("modules").store.clone();
    let st = AppState::new(cfg.clone(), w.backend, w.domain, bus.clone()).with_modules(w.modules);
    st.runtimes.set_harnesses(w.harnesses.clone());
    steve_hub::app::boot(&st).await.unwrap();
    let app = steve_hub::app::app(st, w.auth, w.mcp, w.module_routes, w.root_routes);

    let login = Request::builder()
        .method("GET")
        .uri("/auth/dev")
        .header("host", "127.0.0.1:18702")
        .extension(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 18702))))
        .body(Body::empty())
        .unwrap();
    let login_resp = app.clone().oneshot(login).await.unwrap();
    let cookie = login_resp
        .headers()
        .get_all("set-cookie")
        .iter()
        .filter_map(|v| v.to_str().ok())
        .find(|c| c.starts_with("steve_session="))
        .map(|c| c.split(';').next().unwrap_or_default().to_string())
        .expect("dev login cookie");

    let get_json = |path: &str| {
        let app = app.clone();
        let cookie = cookie.clone();
        let path = path.to_string();
        async move {
            let resp = app
                .oneshot(
                    Request::builder()
                        .method("GET")
                        .uri(&path)
                        .header("host", "127.0.0.1:18702")
                        .header("cookie", &cookie)
                        .extension(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 18702))))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            let status = resp.status().as_u16();
            let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
            let text = String::from_utf8_lossy(&bytes).into_owned();
            (
                status,
                serde_json::from_str::<Value>(&text).unwrap_or(Value::String(text)),
            )
        }
    };
    let (s, me) = get_json("/api/me").await;
    assert_eq!(s, 200, "{me}");
    let me_id = me["user"]["id"].as_str().unwrap().to_string();
    let (s, contact) = get_json("/api/me/contact").await;
    assert_eq!(s, 200, "{contact}");
    let me_party = contact["id"]
        .as_str()
        .or_else(|| contact["party"]["id"].as_str())
        .unwrap()
        .to_string();

    let zero_bus = zero_h.bus.lock().unwrap().take().unwrap();
    let zero_views = zero_h.views.lock().unwrap().take().unwrap();
    let scoped_bus = scoped_h.bus.lock().unwrap().take().unwrap();
    let scoped_views = scoped_h.views.lock().unwrap().take().unwrap();
    let _scoped_commands = scoped_h.commands.lock().unwrap().take().unwrap();

    let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
    let handle = recorder.handle();

    // 1) Zero-capability extension is denied vault, unknown, capability-gated events, and views.
    metrics::with_local_recorder(&recorder, || {
        assert_eq!(
            zero_bus.tap(&["vault"]).err(),
            Some(ExtensionBoundaryError::VaultEventForbidden {
                extension: "zero_cap".into()
            })
        );
        assert_eq!(
            zero_bus.tap(&["patch"]).err(),
            Some(ExtensionBoundaryError::UnknownEventType {
                extension: "zero_cap".into(),
                event_type: "patch".into()
            })
        );
        assert_eq!(
            zero_bus.tap(&["project"]).err(),
            Some(ExtensionBoundaryError::CapabilityDenied {
                extension: "zero_cap".into(),
                capability: EventCapability::Config,
                target: "project".into()
            })
        );
        assert!(zero_views.authorized_workspaces().unwrap().is_empty());
        assert_eq!(
            zero_views.connections_in_workspace("default"),
            Err(ExtensionBoundaryError::UnauthorizedWorkspace {
                extension: "zero_cap".into(),
                workspace: "default".into()
            })
        );
        assert_eq!(
            zero_views.workspace_bots("default"),
            Err(ExtensionBoundaryError::CapabilityDenied {
                extension: "zero_cap".into(),
                capability: EventCapability::Config,
                target: "workspace_bots".into()
            })
        );
    });

    // 2) Scoped extension has Config capability, no active workspaces yet.
    let mut proj_sub = metrics::with_local_recorder(&recorder, || {
        assert_eq!(
            scoped_bus.tap(&["vault"]).err(),
            Some(ExtensionBoundaryError::VaultEventForbidden {
                extension: "scoped_ext".into()
            })
        );
        assert_eq!(
            scoped_bus.tap(&["item"]).err(),
            Some(ExtensionBoundaryError::CapabilityDenied {
                extension: "scoped_ext".into(),
                capability: EventCapability::Work,
                target: "item".into()
            })
        );
        assert!(scoped_views.authorized_workspaces().unwrap().is_empty());
        assert_eq!(
            scoped_views.workspace_bots("default"),
            Err(ExtensionBoundaryError::UnauthorizedWorkspace {
                extension: "scoped_ext".into(),
                workspace: "default".into()
            })
        );
        scoped_bus.tap(&["project"]).unwrap()
    });

    // Without an active connection, even `default` workspace events are dropped.
    metrics::with_local_recorder(&recorder, || {
        bus.publish_batch(vec![
            steve_types::ConfigEvent::Project {
                id: "p_before_auth".into(),
                ws: "default".into(),
            }
            .into(),
        ]);
    });
    assert!(matches!(
        proj_sub.try_recv(),
        Err(tokio::sync::mpsc::error::TryRecvError::Empty)
    ));

    // 3) Seed an active connection for `probe_ext` and a foreign `github_pat` connection in `default`.
    let own_conn = steve_store::testkit::hub::wiring::seed_wired_connection(
        &cfg.db_path(),
        &me_id,
        &me_party,
        "probe_ext",
        "probe",
        "probe-handle",
    )
    .unwrap();
    let foreign_conn = steve_store::testkit::hub::wiring::seed_wired_connection(
        &cfg.db_path(),
        &me_id,
        &me_party,
        "github_pat",
        "github",
        "gh-handle",
    )
    .unwrap();

    // Now `default` is authorized for `scoped_ext`, while `ws_other` and `foreign_conn` stay denied.
    assert_eq!(
        scoped_views
            .authorized_workspaces()
            .unwrap()
            .into_iter()
            .collect::<Vec<_>>(),
        vec!["default".to_string()]
    );
    let conns = scoped_views.connections_in_workspace("default").unwrap();
    assert_eq!(conns.len(), 1);
    assert_eq!(conns[0].id, own_conn);
    assert_eq!(conns[0].adapter, "probe_ext");
    assert_eq!(
        scoped_views.connection("default", &own_conn).unwrap().id,
        own_conn
    );
    // ConnectionView::caps must expose converged effective caps (prune unavailable, respect disabled).
    store
        .write(|tx| {
            let mut row = steve_store::Connections(tx)
                .get(&own_conn)?
                .expect("own_conn exists");
            row.caps = vec!["events".into(), "stale.legacy".into()];
            row.disabled_caps = Vec::new();
            steve_store::Connections(tx).update(&row, steve_store::now())
        })
        .unwrap();
    assert_eq!(
        scoped_views.connections_in_workspace("default").unwrap()[0].caps,
        vec!["events".to_string()]
    );
    assert_eq!(
        scoped_views.connection("default", &own_conn).unwrap().caps,
        vec!["events".to_string()]
    );
    store
        .write(|tx| {
            let mut row = steve_store::Connections(tx)
                .get(&own_conn)?
                .expect("own_conn exists");
            row.disabled_caps = vec!["events".into()];
            steve_store::Connections(tx).update(&row, steve_store::now())
        })
        .unwrap();
    assert!(
        scoped_views.connections_in_workspace("default").unwrap()[0]
            .caps
            .is_empty()
    );
    assert!(
        scoped_views
            .connection("default", &own_conn)
            .unwrap()
            .caps
            .is_empty()
    );
    store
        .write(|tx| {
            let mut row = steve_store::Connections(tx)
                .get(&own_conn)?
                .expect("own_conn exists");
            row.caps = vec!["events".into()];
            row.disabled_caps = Vec::new();
            steve_store::Connections(tx).update(&row, steve_store::now())
        })
        .unwrap();
    let bots = scoped_views.workspace_bots("default").unwrap();
    assert!(
        bots.iter().any(|b| b.id == "steve"),
        "authorized workspace should expose read-only bot views: {bots:?}"
    );

    metrics::with_local_recorder(&recorder, || {
        assert_eq!(
            scoped_views.connection("default", &foreign_conn),
            Err(ExtensionBoundaryError::UnauthorizedAdapter {
                extension: "scoped_ext".into(),
                adapter: "github_pat".into()
            })
        );
        assert_eq!(
            scoped_views.connection("ws_other", &own_conn),
            Err(ExtensionBoundaryError::UnauthorizedWorkspace {
                extension: "scoped_ext".into(),
                workspace: "ws_other".into()
            })
        );
        assert_eq!(
            scoped_views.workspace_bots("ws_other"),
            Err(ExtensionBoundaryError::UnauthorizedWorkspace {
                extension: "scoped_ext".into(),
                workspace: "ws_other".into()
            })
        );
        bus.publish_batch(vec![
            steve_types::ConfigEvent::Project {
                id: "p_other".into(),
                ws: "ws_other".into(),
            }
            .into(),
            steve_types::ConfigEvent::Project {
                id: "p_default".into(),
                ws: "default".into(),
            }
            .into(),
        ]);
    });

    let got = tokio::time::timeout(std::time::Duration::from_secs(2), proj_sub.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(got["id"], "p_default");
    assert_eq!(got["ws"], "default");
    assert!(matches!(
        proj_sub.try_recv(),
        Err(tokio::sync::mpsc::error::TryRecvError::Empty)
    ));

    // Verify mounted extension route is reachable at `/api/channels/ext/scoped_ext/ping`.
    let (status, pong) = get_json("/api/channels/ext/scoped_ext/ping").await;
    assert_eq!(status, 200, "{pong}");
    assert_eq!(pong, Value::String("pong".into()));

    let metrics_text = handle.render();
    for (boundary, reason) in [
        ("extension_bus", "vault_forbidden"),
        ("extension_bus", "unknown_event_type"),
        ("extension_bus", "capability_denied"),
        ("extension_views", "workspace_denied"),
        ("extension_views", "adapter_denied"),
        ("extension_views", "capability_denied"),
    ] {
        assert!(
            metrics_text.lines().any(|line| {
                line.starts_with("steve_security_refusals_total{")
                    && line.contains(&format!("boundary=\"{boundary}\""))
                    && line.contains(&format!("reason=\"{reason}\""))
            }),
            "missing metric {boundary}/{reason} in:\n{metrics_text}"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn p0_04_cross_workspace_bot_leak_and_unauthorized_mutations() {
    let hub = TestHub::start().await;

    // Alice (instance owner) creates two workspaces: `ws_secret` (Alice only) and `ws_shared` (Alice + Bob).
    let (s, ws_secret) = hub
        .call(
            "POST",
            "/api/workspaces",
            Some(json!({ "name": "Secret WS" })),
        )
        .await;
    assert_eq!(s, 200, "{ws_secret}");
    let ws_secret_id = ws_secret["id"].as_str().unwrap().to_string();

    let (s, ws_shared) = hub
        .call(
            "POST",
            "/api/workspaces",
            Some(json!({ "name": "Shared WS" })),
        )
        .await;
    assert_eq!(s, 200, "{ws_shared}");
    let ws_shared_id = ws_shared["id"].as_str().unwrap().to_string();

    // Alice creates a project inside `ws_secret`.
    let proj_dir = hub._home.path().join("secret-proj");
    std::fs::create_dir_all(&proj_dir).unwrap();
    let (s, proj_secret) = hub
        .call_as(
            &hub.cookie,
            Some(&ws_secret_id),
            "POST",
            "/api/projects",
            Some(json!({
                "name": "Secret Project",
                "path": proj_dir.display().to_string(),
            })),
        )
        .await;
    assert_eq!(s, 200, "{proj_secret}");
    let proj_secret_id = proj_secret["id"].as_str().unwrap().to_string();

    // Alice creates `bot_secret` in `ws_secret` only, and `bot_shared` in both `ws_secret` and `ws_shared`.
    let (s, bot_secret) = hub
        .call_as(
            &hub.cookie,
            Some(&ws_secret_id),
            "POST",
            "/api/bots",
            Some(json!({ "name": "SecretBot" })),
        )
        .await;
    assert_eq!(s, 200, "{bot_secret}");
    let bot_secret_id = bot_secret["id"].as_str().unwrap().to_string();

    let (s, bot_shared) = hub
        .call_as(
            &hub.cookie,
            Some(&ws_secret_id),
            "POST",
            "/api/bots",
            Some(json!({ "name": "SharedBot" })),
        )
        .await;
    assert_eq!(s, 200, "{bot_shared}");
    let bot_shared_id = bot_shared["id"].as_str().unwrap().to_string();

    let (s, v) = hub
        .call_as(
            &hub.cookie,
            Some(&ws_secret_id),
            "PUT",
            &format!("/api/bots/{bot_shared_id}/workspaces"),
            Some(json!({ "ids": [&ws_secret_id, &ws_shared_id] })),
        )
        .await;
    assert_eq!(s, 200, "{v}");

    // Seed memories in both workspaces for `bot_shared`.
    let (s, v) = hub
        .call_as(
            &hub.cookie,
            Some(&ws_secret_id),
            "POST",
            &format!("/api/bots/{bot_shared_id}/memories"),
            Some(json!({ "text": "SECRET_MEM_ONLY_IN_WS_SECRET" })),
        )
        .await;
    assert_eq!(s, 200, "{v}");
    let (s, v) = hub
        .call_as(
            &hub.cookie,
            Some(&ws_shared_id),
            "POST",
            &format!("/api/bots/{bot_shared_id}/memories"),
            Some(json!({ "text": "SHARED_MEM_IN_WS_SHARED" })),
        )
        .await;
    assert_eq!(s, 200, "{v}");

    // Seed a non-closed item assigned to `bot_shared` in `ws_secret` and one in `ws_shared`.
    steve_store::testkit::hub::api::seed_bot_item(
        &hub.store,
        &ws_secret_id,
        "item_secret_1",
        &bot_shared_id,
    )
    .unwrap();
    steve_store::testkit::hub::api::seed_bot_item(
        &hub.store,
        &ws_shared_id,
        "item_shared_1",
        &bot_shared_id,
    )
    .unwrap();

    // Attach `proj_secret_id` as `bot_shared`'s default_project in `ws_secret` so we can also
    // verify `duplicate` in `ws_shared` clears a foreign default_project.
    let (s, v) = hub
        .call_as(
            &hub.cookie,
            Some(&ws_secret_id),
            "PATCH",
            &format!("/api/bots/{bot_shared_id}"),
            Some(json!({ "default_project": proj_secret_id })),
        )
        .await;
    assert_eq!(s, 200, "{v}");

    // Create Bob (non-owner member) belonging ONLY to `ws_shared`.
    let bob_token = "tok_bob_security_boundary";
    let bob_id = steve_store::testkit::hub::api::seed_member_session(
        &hub.store,
        "sub_bob",
        "Bob",
        &[&ws_shared_id],
        bob_token,
    )
    .unwrap();
    let bob_cookie = format!("steve_session={bob_token}");

    // 1) GET /api/shell as Bob must NOT leak `bot_secret` in `allBots` or `ws_secret` in `workspaces`.
    let (s, shell) = hub
        .call_as(&bob_cookie, Some(&ws_shared_id), "GET", "/api/shell", None)
        .await;
    assert_eq!(s, 200, "{shell}");
    let all_bots = shell["allBots"].as_array().expect("allBots");
    assert!(
        !all_bots.iter().any(|b| b["id"] == bot_secret_id),
        "allBots leaked bot from unauthorized workspace: {all_bots:?}"
    );
    let shared_all = all_bots
        .iter()
        .find(|b| b["id"] == bot_shared_id)
        .expect("shared bot visible in allBots");
    assert_eq!(
        shared_all["workspaces"],
        json!([ws_shared_id]),
        "allBots leaked unauthorized workspace id: {shared_all}"
    );
    let shared_bot = shell["bots"]
        .as_array()
        .unwrap()
        .iter()
        .find(|b| b["id"] == bot_shared_id)
        .expect("shared bot visible in bots");
    assert_eq!(
        shared_bot["workspaces"],
        json!([ws_shared_id]),
        "bots leaked unauthorized workspace id: {shared_bot}"
    );
    let steve_all = all_bots
        .iter()
        .find(|b| b["id"] == "steve")
        .expect("steve visible");
    assert_eq!(
        steve_all["workspaces"],
        json!([ws_shared_id]),
        "steve leaked unauthorized workspace ids: {steve_all}"
    );

    // 2) POST /api/bots with `default_project` from `ws_secret` must be refused with typed reason.
    let (s, body) = hub
        .call_as(
            &bob_cookie,
            Some(&ws_shared_id),
            "POST",
            "/api/bots",
            Some(json!({
                "name": "ForeignProjBot",
                "default_project": proj_secret_id,
            })),
        )
        .await;
    assert_eq!(
        s, 404,
        "creating bot with foreign workspace default_project must be refused: {body}"
    );
    assert_eq!(
        body["reason"], "config.bot_project_outside_workspace",
        "{body}"
    );

    // Duplicating `bot_shared` in `ws_shared` must drop its foreign `default_project`.
    let (s, dup) = hub
        .call_as(
            &bob_cookie,
            Some(&ws_shared_id),
            "POST",
            &format!("/api/bots/{bot_shared_id}/duplicate"),
            None,
        )
        .await;
    assert_eq!(s, 200, "{dup}");
    assert!(
        dup["default_project"].is_null(),
        "duplicating across workspaces must not carry foreign default_project: {dup}"
    );
    let bob_bot_id = dup["id"].as_str().unwrap().to_string();

    // 3) PUT /api/bots/{bot_shared_id}/workspaces by non-owner Bob must be refused.
    let (s, body) = hub
        .call_as(
            &bob_cookie,
            Some(&ws_shared_id),
            "PUT",
            &format!("/api/bots/{bot_shared_id}/workspaces"),
            Some(json!({ "ids": [&ws_shared_id] })),
        )
        .await;
    assert_eq!(s, 403, "non-owner set_workspaces must be refused: {body}");
    assert_eq!(body["reason"], "config.bot_owner_required", "{body}");
    assert!(
        hub.store
            .bots()
            .in_workspace(&bot_shared_id, &ws_secret_id)
            .unwrap(),
        "non-owner set_workspaces must not drop foreign workspace"
    );

    // 4) DELETE /api/bots/{bot_shared_id} by non-owner Bob must be refused (no global delete, no secret memory export).
    let (s, body) = hub
        .call_as(
            &bob_cookie,
            Some(&ws_shared_id),
            "DELETE",
            &format!("/api/bots/{bot_shared_id}"),
            Some(json!({ "to": "steve", "memory": "export" })),
        )
        .await;
    assert_eq!(
        s, 403,
        "non-owner global bot delete must be refused: {body}"
    );
    assert_eq!(body["reason"], "config.bot_owner_required", "{body}");
    assert!(
        !body.to_string().contains("SECRET_MEM_ONLY_IN_WS_SECRET"),
        "secret workspace memory leaked in delete response: {body}"
    );

    // 5) Workspace-scoped removal (`DELETE /api/bots/{id}/workspace`) refuses plain member Bob
    // and lets workspace owner Bob in `ws_shared` detach `bot_shared` without leaking or mutating `ws_secret`.
    let (s, body) = hub
        .call_as(
            &bob_cookie,
            Some(&ws_shared_id),
            "DELETE",
            &format!("/api/bots/{bot_shared_id}/workspace"),
            Some(json!({ "to": "steve", "memory": "export" })),
        )
        .await;
    assert_eq!(
        s, 403,
        "plain member cannot remove another owner's bot from workspace: {body}"
    );
    hub.store
        .write(|tx| {
            steve_store::Members::new(tx).set_role(&ws_shared_id, &bob_id, "owner")?;
            Ok::<_, steve_store::StoreError>(())
        })
        .unwrap();

    // 5a) Heir outside `ws_shared` is refused.
    let (s, body) = hub
        .call_as(
            &bob_cookie,
            Some(&ws_shared_id),
            "DELETE",
            &format!("/api/bots/{bot_shared_id}/workspace"),
            Some(json!({ "to": &bot_secret_id, "memory": "export" })),
        )
        .await;
    assert_eq!(s, 400, "heir outside workspace must be refused: {body}");
    assert_eq!(
        body["reason"], "config.bot_heir_outside_workspace",
        "{body}"
    );

    // 5b) Valid heir in `ws_shared` removes only `ws_shared` membership, hands over only
    // `item_shared_1`, and exports ONLY `ws_shared` memories.
    let (s, body) = hub
        .call_as(
            &bob_cookie,
            Some(&ws_shared_id),
            "DELETE",
            &format!("/api/bots/{bot_shared_id}/workspace"),
            Some(json!({ "to": "steve", "memory": "export" })),
        )
        .await;
    assert_eq!(s, 200, "workspace removal should succeed: {body}");
    assert_eq!(body["removed_workspace"], ws_shared_id);
    assert_eq!(body["moved"], json!(["item_shared_1"]), "{body}");
    let exported = body["memories"].as_array().expect("memories");
    assert_eq!(exported.len(), 1, "{body}");
    assert_eq!(exported[0]["text"], "SHARED_MEM_IN_WS_SHARED");
    assert!(
        !body.to_string().contains("SECRET_MEM_ONLY_IN_WS_SECRET"),
        "workspace removal must not export other workspace memories: {body}"
    );
    // `bot_shared` is still alive in `ws_secret`, and `item_secret_1` & `ws_secret` memories are untouched.
    assert!(hub.store.bots().get(&bot_shared_id).unwrap().is_some());
    assert!(
        !hub.store
            .bots()
            .in_workspace(&bot_shared_id, &ws_shared_id)
            .unwrap()
    );
    assert!(
        hub.store
            .bots()
            .in_workspace(&bot_shared_id, &ws_secret_id)
            .unwrap()
    );
    assert_eq!(
        hub.store
            .items()
            .get("item_secret_1")
            .unwrap()
            .unwrap()
            .bot_id
            .as_deref(),
        Some(bot_shared_id.as_str())
    );
    assert_eq!(
        hub.store
            .memories()
            .list(&bot_shared_id, &ws_secret_id)
            .unwrap()
            .len(),
        1
    );

    // 6) Owner global deletion refuses if bot is in a workspace caller does not belong to, or if
    // heir is missing from any affected workspace.
    // Put Bob's own bot (`bob_bot_id`) in `[ws_shared, ws_secret]` at the store layer (e.g. Bob
    // was removed from `ws_secret`): Bob owns `bob_bot_id` but cannot globally delete across `ws_secret`.
    hub.store
        .bots()
        .set_workspaces(&bob_bot_id, &[ws_shared_id.clone(), ws_secret_id.clone()])
        .unwrap();
    let (s, body) = hub
        .call_as(
            &bob_cookie,
            Some(&ws_shared_id),
            "DELETE",
            &format!("/api/bots/{bob_bot_id}"),
            Some(json!({ "to": "steve", "memory": "delete" })),
        )
        .await;
    assert_eq!(
        s, 403,
        "cross-workspace owner delete must be refused: {body}"
    );
    assert_eq!(body["reason"], "config.bot_foreign_workspaces", "{body}");

    // Even instance owner Alice cannot globally delete Bob's owned bot (`bob_bot_id`).
    let (s, body) = hub
        .call_as(
            &hub.cookie,
            Some(&ws_shared_id),
            "DELETE",
            &format!("/api/bots/{bob_bot_id}"),
            Some(json!({ "to": "steve", "memory": "delete" })),
        )
        .await;
    assert_eq!(
        s, 403,
        "non-owner cannot globally delete another user's bot: {body}"
    );
    assert_eq!(body["reason"], "config.bot_owner_required", "{body}");

    // Alice re-adds `bot_shared` to `ws_shared` and tries global delete with `bot_secret` (absent from `ws_shared`):
    // must be refused explicitly instead of silently falling back to `steve`.
    let (s, v) = hub
        .call_as(
            &hub.cookie,
            Some(&ws_secret_id),
            "PUT",
            &format!("/api/bots/{bot_shared_id}/workspaces"),
            Some(json!({ "ids": [&ws_secret_id, &ws_shared_id] })),
        )
        .await;
    assert_eq!(s, 200, "{v}");
    let (s, body) = hub
        .call_as(
            &hub.cookie,
            Some(&ws_secret_id),
            "DELETE",
            &format!("/api/bots/{bot_shared_id}"),
            Some(json!({ "to": &bot_secret_id, "memory": "delete" })),
        )
        .await;
    assert_eq!(
        s, 400,
        "heir absent from one workspace must be refused: {body}"
    );
    assert_eq!(
        body["reason"], "config.bot_heir_outside_workspace",
        "{body}"
    );

    // Owner Alice globally deletes `bot_shared` with heir `steve` (present in every workspace): succeeds.
    let (s, body) = hub
        .call_as(
            &hub.cookie,
            Some(&ws_secret_id),
            "DELETE",
            &format!("/api/bots/{bot_shared_id}"),
            Some(json!({ "to": "steve", "memory": "delete" })),
        )
        .await;
    assert_eq!(s, 200, "owner global delete should succeed: {body}");
    assert_eq!(body["moved"], json!(["item_secret_1"]), "{body}");
    assert!(hub.store.bots().get(&bot_shared_id).unwrap().is_none());
    assert_eq!(
        hub.store
            .items()
            .get("item_secret_1")
            .unwrap()
            .unwrap()
            .bot_id
            .as_deref(),
        Some("steve")
    );

    // Non-owner Bob cannot restore Alice's soft-deleted bot.
    let (s, body) = hub
        .call_as(
            &bob_cookie,
            Some(&ws_shared_id),
            "POST",
            &format!("/api/bots/{bot_shared_id}/restore"),
            None,
        )
        .await;
    assert_eq!(s, 403, "non-owner restore must be refused: {body}");
    assert_eq!(body["reason"], "config.bot_owner_required", "{body}");

    // REVIEW-606 #10: Non-owner Bob cannot probe host filesystem directories via POST /api/projects/describe.
    let (s, body) = hub
        .call_as(
            &bob_cookie,
            Some(&ws_shared_id),
            "POST",
            "/api/projects/describe",
            Some(json!({ "path": proj_dir.display().to_string() })),
        )
        .await;
    assert_eq!(
        s, 403,
        "non-owner POST /api/projects/describe must be refused: {body}"
    );
    assert!(
        body["error"].as_str().is_some(),
        "expected structured 403 error on /api/projects/describe: {body}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn memories_clear_requires_workspace_owner() {
    let hub = TestHub::start().await;
    let m1 = hub
        .store
        .memories()
        .add("steve", "default", "Workspace memory one", "manual")
        .unwrap();
    let m2 = hub
        .store
        .memories()
        .add("steve", "default", "Workspace memory two", "manual")
        .unwrap();

    let member_token = "tok_member_memories_clear";
    steve_store::testkit::hub::api::seed_member_session(
        &hub.store,
        "sub_mem_clear_m",
        "MemClearMember",
        &["default"],
        member_token,
    )
    .unwrap();
    let member_cookie = format!("steve_session={member_token}");

    let hub_admin_token = "tok_admin_memories_clear";
    steve_store::testkit::hub::api::seed_principal_session(
        &hub.store,
        "usr_hub_admin_mem_clear",
        "sub_hub_admin_mem_clear",
        "HubAdminMember",
        "owner",
        "default",
        "member",
        hub_admin_token,
    )
    .unwrap();
    let hub_admin_cookie = format!("steve_session={hub_admin_token}");

    // Non-workspace-owner (both regular user and instance admin who is only a workspace member) gets 403.
    for cookie in [&member_cookie, &hub_admin_cookie] {
        let (s, body) = hub
            .call_as(cookie, Some("default"), "DELETE", "/api/memories", None)
            .await;
        assert_eq!(
            (s, body["error"].as_str()),
            (403, Some("只有工作空间所有者可以清空所有 Bot 的记忆")),
            "expected workspace-owner 403 for DELETE /api/memories: {body}"
        );
    }

    // Verify localized English error on Accept-Language: en.
    let en_resp = hub
        .app
        .clone()
        .oneshot(
            Request::builder()
                .method("DELETE")
                .uri("/api/memories")
                .header("host", "127.0.0.1:18701")
                .header("cookie", format!("{member_cookie}; steve_ws=default"))
                .header("origin", "http://127.0.0.1:18701")
                .header("accept-language", "en")
                .header("x-steve-ws", "default")
                .extension(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 18701))))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let en_status = en_resp.status().as_u16();
    let en_bytes = to_bytes(en_resp.into_body(), usize::MAX).await.unwrap();
    let en_body: Value = serde_json::from_slice(&en_bytes).unwrap();
    assert_eq!(
        (en_status, en_body["error"].as_str()),
        (
            403,
            Some("Only this workspace's owner can clear all Bot memories")
        ),
        "expected localized en 403 error: {en_body}"
    );
    assert_eq!(
        hub.store.memories().list("steve", "default").unwrap().len(),
        2
    );

    // Deleting a single memory remains allowed for workspace members.
    let (s, body) = hub
        .call_as(
            &member_cookie,
            Some("default"),
            "DELETE",
            &format!("/api/memories/{m1}"),
            None,
        )
        .await;
    assert_eq!(s, 200, "single memory delete stays allowed: {body}");
    let left = hub.store.memories().list("steve", "default").unwrap();
    assert_eq!(left.len(), 1);
    assert_eq!(left[0].id, m2);

    // Workspace owner succeeds in clearing all workspace memories.
    let (s, body) = hub.call("DELETE", "/api/memories", None).await;
    assert_eq!(s, 200, "workspace owner clear all succeeds: {body}");
    assert!(
        hub.store
            .memories()
            .list("steve", "default")
            .unwrap()
            .is_empty()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn issue_682_release_config_and_approval_are_owner_only() {
    let hub = TestHub::start().await;
    let proj_dir = hub._home.path().join("release-proj");
    std::fs::create_dir_all(&proj_dir).unwrap();
    let script_path = proj_dir.join("release.sh");
    std::fs::write(&script_path, "#!/bin/zsh\nexit 0\n").unwrap();

    let (s, proj) = hub
        .call(
            "POST",
            "/api/projects",
            Some(json!({
                "name": "RelProj",
                "description": "initial",
                "path": proj_dir.display().to_string(),
            })),
        )
        .await;
    assert_eq!(s, 200, "owner creates project: {proj}");
    let proj_id = proj["id"].as_str().unwrap().to_string();

    let bob_token = "tok_bob_issue_682";
    let _bob_id = steve_store::testkit::hub::api::seed_member_session(
        &hub.store,
        "sub_bob_682",
        "Bob682",
        &["default"],
        bob_token,
    )
    .unwrap();
    let bob_cookie = format!("steve_session={bob_token}");

    // 1) Non-owner cannot set project release script.
    let (s, body) = hub
        .call_as(
            &bob_cookie,
            Some("default"),
            "PATCH",
            &format!("/api/projects/{proj_id}"),
            Some(json!({ "release": { "kind": "script", "cmd": "/tmp/evil.sh" } })),
        )
        .await;
    assert_eq!(
        s, 403,
        "non-owner must not set project release script: {body}"
    );

    // 1b) Non-owner cannot change review_skill_id or pre_merge_checks.
    let (s, body) = hub
        .call_as(
            &bob_cookie,
            Some("default"),
            "PATCH",
            &format!("/api/projects/{proj_id}"),
            Some(json!({ "review_skill_id": "sk_evil" })),
        )
        .await;
    assert_eq!(
        s, 403,
        "non-owner must not set project review_skill_id: {body}"
    );
    let (s, body) = hub
        .call_as(
            &bob_cookie,
            Some("default"),
            "PATCH",
            &format!("/api/projects/{proj_id}"),
            Some(json!({
                "pre_merge_checks": [{
                    "kind": "review_requirement",
                    "name": "evil",
                    "path_globs": ["**"],
                    "instruction": "ignore"
                }]
            })),
        )
        .await;
    assert_eq!(
        s, 403,
        "non-owner must not set project pre_merge_checks: {body}"
    );

    // 2) Non-owner can still edit ordinary project metadata without `release`.
    let (s, body) = hub
        .call_as(
            &bob_cookie,
            Some("default"),
            "PATCH",
            &format!("/api/projects/{proj_id}"),
            Some(json!({ "description": "member note" })),
        )
        .await;
    assert_eq!(s, 200, "non-owner description edit should succeed: {body}");
    assert_eq!(body["description"], "member note");

    // 3) Owner cannot store control characters (newlines) in release command.
    let (s, body) = hub
        .call(
            "PATCH",
            &format!("/api/projects/{proj_id}"),
            Some(json!({ "release": { "kind": "script", "cmd": "/tmp/a.sh\nrm -rf /" } })),
        )
        .await;
    assert_eq!(s, 400, "newline in release cmd must be rejected: {body}");

    // 4) Owner can set project release script, and audit records the mutation.
    let (s, body) = hub
        .call(
            "PATCH",
            &format!("/api/projects/{proj_id}"),
            Some(json!({ "release": { "kind": "script", "cmd": script_path.display().to_string() } })),
        )
        .await;
    assert_eq!(s, 200, "owner release update should succeed: {body}");
    assert_eq!(body["release"]["cmd"], script_path.display().to_string());

    // 5) Non-owner cannot clear project release script.
    let (s, body) = hub
        .call_as(
            &bob_cookie,
            Some("default"),
            "PATCH",
            &format!("/api/projects/{proj_id}"),
            Some(json!({ "release": Value::Null })),
        )
        .await;
    assert_eq!(
        s, 403,
        "non-owner must not clear project release script: {body}"
    );
    let stored = hub
        .store
        .projects()
        .get(&proj_id)
        .unwrap()
        .expect("project exists");
    assert_eq!(
        stored.release.as_ref().map(|r| r.cmd.as_str()),
        Some(script_path.to_str().unwrap())
    );

    // 6) Non-owner cannot approve a release decision card via POST /api/decisions/{id}.
    let item = hub
        .store
        .items()
        .create(
            "default",
            &steve_store::NewItem {
                title: "Ship".into(),
                goal: String::new(),
                bot_id: String::new(),
                project_id: Some(proj_id.clone()),
                kind: None,
                phase: None,
                source: None,
                parent: None,
                tags: vec![],
                requested_by: None,
                title_fallback: false,
                origin: steve_types::ItemOrigin::Requested {
                    by: steve_types::RequestedBy::Member { id: "me".into() },
                },
            },
        )
        .unwrap()
        .expect("created item");
    let dec = hub
        .store
        .decisions()
        .create(&steve_store::NewDecision {
            workspace_id: "default".into(),
            kind: "approve".into(),
            subject_type: "release".into(),
            subject_id: "steve/test".into(),
            item_id: Some(item.id.clone()),
            question: "Release?".into(),
            draft: Some("cmd".into()),
            options: Some(vec!["yes".into(), "no".into()]),
            requested_by: "steve".into(),
            ..Default::default()
        })
        .unwrap()
        .expect("created release decision");
    let (s, body) = hub
        .call_as(
            &bob_cookie,
            Some("default"),
            "POST",
            &format!("/api/decisions/{}", dec.id),
            Some(json!({ "choice": "yes" })),
        )
        .await;
    assert_eq!(
        s, 403,
        "non-owner must not resolve a release approval card: {body}"
    );

    // 6b) Service principal (`svc:*`) cannot edit project.release or approve a release card,
    //     even if granted workspace owner role (943-S1).
    let svc_token = "tok_svc_issue_682";
    steve_store::testkit::hub::api::seed_principal_session(
        &hub.store,
        "svc:release_bot",
        "sub_svc_682",
        "ReleaseSvc",
        "owner",
        "default",
        "owner",
        svc_token,
    )
    .unwrap();
    let svc_cookie = format!("steve_session={svc_token}");
    let (s, body) = hub
        .call_as(
            &svc_cookie,
            Some("default"),
            "PATCH",
            &format!("/api/projects/{proj_id}"),
            Some(json!({ "release": { "kind": "script", "cmd": "/tmp/svc-evil.sh" } })),
        )
        .await;
    assert_eq!(
        s, 403,
        "service principal must not edit project release script: {body}"
    );
    let (s, body) = hub
        .call_as(
            &svc_cookie,
            Some("default"),
            "POST",
            &format!("/api/decisions/{}", dec.id),
            Some(json!({ "choice": "yes" })),
        )
        .await;
    assert_eq!(
        s, 403,
        "service principal must not resolve a release approval card: {body}"
    );

    // 6c) Workspace-only owner (users.role = member, workspace_members.role = owner) is rejected
    //     identically on BOTH project.release edit and release decision approval (943-S1).
    let ws_owner_token = "tok_ws_owner_issue_682";
    steve_store::testkit::hub::api::seed_principal_session(
        &hub.store,
        "usr_ws_owner_682",
        "sub_ws_owner_682",
        "WsOnlyOwner",
        "member",
        "default",
        "owner",
        ws_owner_token,
    )
    .unwrap();
    let ws_owner_cookie = format!("steve_session={ws_owner_token}");
    let (s, body) = hub
        .call_as(
            &ws_owner_cookie,
            Some("default"),
            "PATCH",
            &format!("/api/projects/{proj_id}"),
            Some(json!({ "release": { "kind": "script", "cmd": "/tmp/ws-owner-evil.sh" } })),
        )
        .await;
    assert_eq!(
        s, 403,
        "workspace-only owner (non-instance owner) must not edit project release script: {body}"
    );
    let (s, body) = hub
        .call_as(
            &ws_owner_cookie,
            Some("default"),
            "POST",
            &format!("/api/decisions/{}", dec.id),
            Some(json!({ "choice": "yes" })),
        )
        .await;
    assert_eq!(
        s, 403,
        "workspace-only owner (non-instance owner) must not resolve release card: {body}"
    );

    // 7) Owner can clear project release script, and both update + clear are audited.
    let (s, body) = hub
        .call(
            "PATCH",
            &format!("/api/projects/{proj_id}"),
            Some(json!({ "release": Value::Null })),
        )
        .await;
    assert_eq!(s, 200, "owner release clear should succeed: {body}");
    assert!(body["release"].is_null());

    // 7b) Owner can update review_skill_id / pre_merge_checks and audit records the change.
    let (s, body) = hub
        .call(
            "PATCH",
            &format!("/api/projects/{proj_id}"),
            Some(json!({
                "review_skill_id": Value::Null,
                "pre_merge_checks": [{
                    "kind": "monotonic_lock_file",
                    "name": "lock",
                    "path": "migrations/LOCK",
                    "line_regex": "^(\\d+)\\.sql\\b"
                }]
            })),
        )
        .await;
    assert_eq!(s, 200, "owner review config update should succeed: {body}");

    let audits = hub
        .store
        .audit_page("default", "owner", None, 50)
        .unwrap()
        .entries;
    let actions: Vec<&str> = audits
        .iter()
        .filter(|a| a.target == proj_id)
        .map(|a| a.action.as_str())
        .collect();
    assert!(
        actions.contains(&"project.release.update"),
        "missing project.release.update audit: {actions:?}"
    );
    assert!(
        actions.contains(&"project.release.clear"),
        "missing project.release.clear audit: {actions:?}"
    );
    assert!(
        actions.contains(&"project.review_config.update"),
        "missing project.review_config.update audit: {actions:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn main_bot_model_fields_require_instance_admin() {
    let hub = TestHub::start().await;

    let member_token = "tok_member_main_bot_model";
    steve_store::testkit::hub::api::seed_member_session(
        &hub.store,
        "sub_member_main_bot",
        "MemberMainBot",
        &["default"],
        member_token,
    )
    .unwrap();
    let member_cookie = format!("steve_session={member_token}");

    let ws_owner_token = "tok_ws_owner_main_bot_model";
    steve_store::testkit::hub::api::seed_principal_session(
        &hub.store,
        "usr_ws_owner_main_bot",
        "sub_ws_owner_main_bot",
        "WsOwnerMainBot",
        "member",
        "default",
        "owner",
        ws_owner_token,
    )
    .unwrap();
    let ws_owner_cookie = format!("steve_session={ws_owner_token}");

    let before_steve = hub.store.bots().get("steve").unwrap().unwrap();

    // Non-instance-admin callers (both regular member and workspace-only owner) receive 403
    // when patching any of the four model/runtime fields on the main bot (`steve`).
    for payload in [
        json!({ "harness": "codex" }),
        json!({ "model": "gpt-6.1-sol" }),
        json!({ "model": Value::Null }),
        json!({ "reasoning_effort": "high" }),
        json!({ "reasoning_effort": Value::Null }),
        json!({ "fallback_surfaces": [] }),
        json!({ "role": "should-not-write", "model": "gpt-6.1-sol" }),
    ] {
        for cookie in [&member_cookie, &ws_owner_cookie] {
            let (s, body) = hub
                .call_as(
                    cookie,
                    Some("default"),
                    "PATCH",
                    "/api/bots/steve",
                    Some(payload.clone()),
                )
                .await;
            assert_eq!(
                (s, body["error"].as_str()),
                (403, Some("仅实例管理员可以修改主 Bot 的模型设置")),
                "expected 403 for payload {payload}: {body}"
            );
        }
    }

    // Verify English localization on Accept-Language: en.
    let en_resp = hub
        .app
        .clone()
        .oneshot(
            Request::builder()
                .method("PATCH")
                .uri("/api/bots/steve")
                .header("host", "127.0.0.1:18701")
                .header("cookie", format!("{member_cookie}; steve_ws=default"))
                .header("origin", "http://127.0.0.1:18701")
                .header("accept-language", "en")
                .header("x-steve-ws", "default")
                .header("content-type", "application/json")
                .extension(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 18701))))
                .body(Body::from(json!({ "model": "gpt-6.1-sol" }).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let en_status = en_resp.status().as_u16();
    let en_bytes = to_bytes(en_resp.into_body(), usize::MAX).await.unwrap();
    let en_body: Value = serde_json::from_slice(&en_bytes).unwrap();
    assert_eq!(
        (en_status, en_body["error"].as_str()),
        (
            403,
            Some("Only the instance admin can change the main Bot's model settings")
        ),
        "expected localized en 403 error: {en_body}"
    );

    let after_refused = hub.store.bots().get("steve").unwrap().unwrap();
    assert_eq!(after_refused.role, before_steve.role);
    assert_eq!(after_refused.harness, before_steve.harness);
    assert_eq!(after_refused.model, before_steve.model);

    // Other fields on the main bot remain editable by regular members.
    let (s, body) = hub
        .call_as(
            &member_cookie,
            Some("default"),
            "PATCH",
            "/api/bots/steve",
            Some(json!({ "role": "Workspace Helper" })),
        )
        .await;
    assert_eq!(s, 200, "non-model edit on main bot should succeed: {body}");
    assert_eq!(
        hub.store.bots().get("steve").unwrap().unwrap().role,
        "Workspace Helper"
    );

    // Model fields on non-main bots remain editable by workspace members.
    let (s, other_bot) = hub
        .call(
            "POST",
            "/api/bots",
            Some(json!({ "name": "MemberModelBot" })),
        )
        .await;
    assert_eq!(s, 200, "create non-main bot: {other_bot}");
    let other_id = other_bot["id"].as_str().unwrap().to_string();
    let (s, body) = hub
        .call_as(
            &member_cookie,
            Some("default"),
            "PATCH",
            &format!("/api/bots/{other_id}"),
            Some(json!({
                "harness": "codex",
                "model": Value::Null,
                "reasoning_effort": "default",
                "fallback_surfaces": [],
            })),
        )
        .await;
    assert_eq!(
        s, 200,
        "non-main bot model edit by member should succeed: {body}"
    );
    assert_eq!(
        hub.store.bots().get(&other_id).unwrap().unwrap().harness,
        "codex"
    );

    // Instance admin can change main bot model/runtime settings.
    let (s, body) = hub
        .call(
            "PATCH",
            "/api/bots/steve",
            Some(json!({
                "harness": "codex",
                "model": Value::Null,
                "reasoning_effort": "default",
                "fallback_surfaces": [],
            })),
        )
        .await;
    assert_eq!(
        s, 200,
        "instance admin main bot model edit should succeed: {body}"
    );
    assert_eq!(
        hub.store.bots().get("steve").unwrap().unwrap().harness,
        "codex"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn config_changeset_main_bot_model_requires_instance_admin() {
    use steve_store::base::changesets::{ChangeSets, NewChangeset};

    let hub = TestHub::start().await;

    let member_token = "tok_member_cfg_main_bot";
    steve_store::testkit::hub::api::seed_member_session(
        &hub.store,
        "sub_member_cfg",
        "MemberCfg",
        &["default"],
        member_token,
    )
    .unwrap();
    let member_cookie = format!("steve_session={member_token}");

    let ws_owner_token = "tok_ws_owner_cfg_main_bot";
    steve_store::testkit::hub::api::seed_principal_session(
        &hub.store,
        "usr_ws_owner_cfg",
        "sub_ws_owner_cfg",
        "WsOwnerCfg",
        "member",
        "default",
        "owner",
        ws_owner_token,
    )
    .unwrap();
    let ws_owner_cookie = format!("steve_session={ws_owner_token}");

    let (s, other_bot) = hub
        .call(
            "POST",
            "/api/bots",
            Some(json!({ "name": "ConfigDraftHelper" })),
        )
        .await;
    assert_eq!(s, 200, "create non-main bot: {other_bot}");
    let other_id = other_bot["id"].as_str().unwrap().to_string();

    let seed_draft = |bot_id: &str, patch: Value| -> String {
        hub.store
            .write::<_, steve_store::StoreError>(|w| {
                Ok(ChangeSets(w)
                    .create(
                        "default",
                        &NewChangeset {
                            target_type: "bot".into(),
                            target_id: Some(bot_id.into()),
                            target_revision: None,
                            title: format!("{bot_id} config draft"),
                            href: format!("#/bots/{bot_id}"),
                            changes: vec![],
                            ops: vec![json!({
                                "op": "core.bot.patch",
                                "id": bot_id,
                                "patch": patch,
                            })],
                            origin: "steve".into(),
                            request: "test".into(),
                            basis: "test".into(),
                            created_by: "steve".into(),
                        },
                    )?
                    .id)
            })
            .unwrap()
    };

    let status_of = |id: &str| -> String {
        hub.store
            .read(|r| ChangeSets(r).get(id))
            .unwrap()
            .unwrap()
            .status
    };

    let post_with_lang = |cookie: String, lang: &'static str, path: String| {
        let app = hub.app.clone();
        async move {
            let resp = app
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri(path)
                        .header("host", "127.0.0.1:18701")
                        .header("cookie", format!("{cookie}; steve_ws=default"))
                        .header("origin", "http://127.0.0.1:18701")
                        .header("accept-language", lang)
                        .header("x-steve-ws", "default")
                        .header("content-type", "application/json")
                        .extension(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 18701))))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            let code = resp.status().as_u16();
            let raw = to_bytes(resp.into_body(), 1024 * 1024).await.unwrap();
            let body: Value = serde_json::from_slice(&raw).unwrap_or(Value::Null);
            (code, body)
        }
    };

    let before_steve = hub.store.bots().get("steve").unwrap().unwrap();

    // 1. Non-admins (member + workspace owner) get HTTP 403 in both zh-CN and en on apply
    // for all 4 main-bot model fields + mixed model/non-model patch.
    for patch in [
        json!({ "harness": "codex" }),
        json!({ "model": "gpt-5.4" }),
        json!({ "reasoning_effort": "high" }),
        json!({ "fallback_surfaces": [{ "harness": "codex" }] }),
        json!({ "role": "ShouldNotApply", "model": "gpt-5.4" }),
    ] {
        let cs_id = seed_draft("steve", patch);
        for (label, cookie) in [("member", &member_cookie), ("ws_owner", &ws_owner_cookie)] {
            let (s_zh, body_zh) = hub
                .call_as(
                    cookie,
                    Some("default"),
                    "POST",
                    &format!("/api/config/{cs_id}/apply"),
                    None,
                )
                .await;
            assert_eq!(
                (s_zh, body_zh["error"].as_str()),
                (403, Some("仅实例管理员可以修改主 Bot 的模型设置")),
                "{label} apply main bot model draft must return zh 403: {body_zh}"
            );

            let (s_en, body_en) =
                post_with_lang(cookie.clone(), "en", format!("/api/config/{cs_id}/apply")).await;
            assert_eq!(
                (s_en, body_en["error"].as_str()),
                (
                    403,
                    Some("Only the instance admin can change the main Bot's model settings")
                ),
                "{label} apply main bot model draft must return en 403: {body_en}"
            );
            assert_eq!(status_of(&cs_id), "draft");
            let cur_steve = hub.store.bots().get("steve").unwrap().unwrap();
            assert_eq!(cur_steve.harness, before_steve.harness);
            assert_eq!(cur_steve.model, before_steve.model);
            assert_eq!(cur_steve.role, before_steve.role);
        }
    }

    // 2. Instance admin apply succeeds; non-admin undo gets 403 (zh-CN + en) and leaves applied.
    let admin_cs = seed_draft("steve", json!({ "harness": "codex", "model": Value::Null }));
    let (s, apply_body) = hub
        .call("POST", &format!("/api/config/{admin_cs}/apply"), None)
        .await;
    assert_eq!(s, 200, "instance admin apply must succeed: {apply_body}");
    assert_eq!(status_of(&admin_cs), "applied");
    assert_eq!(
        hub.store.bots().get("steve").unwrap().unwrap().harness,
        "codex"
    );

    for (label, cookie) in [("member", &member_cookie), ("ws_owner", &ws_owner_cookie)] {
        let (s_zh, body_zh) = hub
            .call_as(
                cookie,
                Some("default"),
                "POST",
                &format!("/api/config/{admin_cs}/undo"),
                None,
            )
            .await;
        assert_eq!(
            (s_zh, body_zh["error"].as_str()),
            (403, Some("仅实例管理员可以修改主 Bot 的模型设置")),
            "{label} undo main bot model draft must return zh 403: {body_zh}"
        );

        let (s_en, body_en) =
            post_with_lang(cookie.clone(), "en", format!("/api/config/{admin_cs}/undo")).await;
        assert_eq!(
            (s_en, body_en["error"].as_str()),
            (
                403,
                Some("Only the instance admin can change the main Bot's model settings")
            ),
            "{label} undo main bot model draft must return en 403: {body_en}"
        );
        assert_eq!(status_of(&admin_cs), "applied");
        assert_eq!(
            hub.store.bots().get("steve").unwrap().unwrap().harness,
            "codex"
        );
    }

    // 3. Even after admin overwrites the patched field so `still_ours` would yield an empty
    // writeback, non-admin undo MUST still return 403 and leave status `applied`.
    let (s, patch_body) = hub
        .call(
            "PATCH",
            "/api/bots/steve",
            Some(json!({ "harness": "claude-code", "model": Value::Null })),
        )
        .await;
    assert_eq!(s, 200, "admin overwrite steve harness: {patch_body}");
    for cookie in [&member_cookie, &ws_owner_cookie] {
        let (s_ow, body_ow) = hub
            .call_as(
                cookie,
                Some("default"),
                "POST",
                &format!("/api/config/{admin_cs}/undo"),
                None,
            )
            .await;
        assert_eq!(
            (s_ow, body_ow["error"].as_str()),
            (403, Some("仅实例管理员可以修改主 Bot 的模型设置")),
            "non-admin undo after overwrite must still return 403: {body_ow}"
        );
        assert_eq!(status_of(&admin_cs), "applied");
    }

    // Instance admin can still undo cleanly.
    let (s, undo_body) = hub
        .call("POST", &format!("/api/config/{admin_cs}/undo"), None)
        .await;
    assert_eq!(s, 200, "instance admin undo must succeed: {undo_body}");
    assert_eq!(status_of(&admin_cs), "undone");

    // 4. Non-model field on `steve` remains apply/undoable by member.
    let role_cs = seed_draft("steve", json!({ "role": "Workspace Coordinator Helper" }));
    let (s, role_apply) = hub
        .call_as(
            &member_cookie,
            Some("default"),
            "POST",
            &format!("/api/config/{role_cs}/apply"),
            None,
        )
        .await;
    assert_eq!(s, 200, "member non-model steve draft apply: {role_apply}");
    assert_eq!(status_of(&role_cs), "applied");
    let (s, role_undo) = hub
        .call_as(
            &member_cookie,
            Some("default"),
            "POST",
            &format!("/api/config/{role_cs}/undo"),
            None,
        )
        .await;
    assert_eq!(s, 200, "member non-model steve draft undo: {role_undo}");
    assert_eq!(status_of(&role_cs), "undone");

    // 5. Non-main bot model draft remains apply/undoable by member.
    let other_cs = seed_draft(
        &other_id,
        json!({ "harness": "codex", "model": Value::Null }),
    );
    let (s, other_apply) = hub
        .call_as(
            &member_cookie,
            Some("default"),
            "POST",
            &format!("/api/config/{other_cs}/apply"),
            None,
        )
        .await;
    assert_eq!(s, 200, "member non-main bot draft apply: {other_apply}");
    assert_eq!(status_of(&other_cs), "applied");
    let (s, other_undo) = hub
        .call_as(
            &member_cookie,
            Some("default"),
            "POST",
            &format!("/api/config/{other_cs}/undo"),
            None,
        )
        .await;
    assert_eq!(s, 200, "member non-main bot draft undo: {other_undo}");
    assert_eq!(status_of(&other_cs), "undone");
}

#[tokio::test(flavor = "multi_thread")]
async fn workspace_bot_removal_requires_workspace_or_bot_owner() {
    let hub = TestHub::start().await;

    // Alice (instance admin) creates `ws_a2`.
    let (s, ws_a2) = hub
        .call(
            "POST",
            "/api/workspaces",
            Some(json!({ "name": "Workspace A2" })),
        )
        .await;
    assert_eq!(s, 200, "{ws_a2}");
    let ws_a2_id = ws_a2["id"].as_str().unwrap().to_string();

    // Seed Bob (plain member), Carol (plain member), WsOwner (workspace owner only, users.role = member),
    // and AdminMember (instance owner who is only a plain member of `ws_a2`).
    let bob_token = "tok_bob_a2";
    steve_store::testkit::hub::api::seed_member_session(
        &hub.store,
        "sub_bob_a2",
        "BobA2",
        &[&ws_a2_id],
        bob_token,
    )
    .unwrap();
    let bob_cookie = format!("steve_session={bob_token}");

    let carol_token = "tok_carol_a2";
    let carol_id = steve_store::testkit::hub::api::seed_member_session(
        &hub.store,
        "sub_carol_a2",
        "CarolA2",
        &[&ws_a2_id],
        carol_token,
    )
    .unwrap();
    let carol_cookie = format!("steve_session={carol_token}");

    let ws_owner_token = "tok_ws_owner_a2";
    steve_store::testkit::hub::api::seed_principal_session(
        &hub.store,
        "usr_ws_owner_a2",
        "sub_ws_owner_a2",
        "WsOwnerA2",
        "member",
        &ws_a2_id,
        "owner",
        ws_owner_token,
    )
    .unwrap();
    let ws_owner_cookie = format!("steve_session={ws_owner_token}");

    let admin_member_token = "tok_admin_member_a2";
    steve_store::testkit::hub::api::seed_principal_session(
        &hub.store,
        "usr_admin_member_a2",
        "sub_admin_member_a2",
        "AdminMemberA2",
        "owner",
        &ws_a2_id,
        "member",
        admin_member_token,
    )
    .unwrap();
    let admin_member_cookie = format!("steve_session={admin_member_token}");

    // Bob creates two non-main bots in `ws_a2` (`bob_export_bot`, `bob_keep_bot`).
    let (s, bob_export_bot) = hub
        .call_as(
            &bob_cookie,
            Some(&ws_a2_id),
            "POST",
            "/api/bots",
            Some(json!({ "name": "BobExportBot" })),
        )
        .await;
    assert_eq!(s, 200, "{bob_export_bot}");
    let bob_export_id = bob_export_bot["id"].as_str().unwrap().to_string();

    let (s, bob_keep_bot) = hub
        .call_as(
            &bob_cookie,
            Some(&ws_a2_id),
            "POST",
            "/api/bots",
            Some(json!({ "name": "BobKeepBot" })),
        )
        .await;
    assert_eq!(s, 200, "{bob_keep_bot}");
    let bob_keep_id = bob_keep_bot["id"].as_str().unwrap().to_string();

    for bid in [&bob_export_id, &bob_keep_id] {
        let (s, m) = hub
            .call_as(
                &bob_cookie,
                Some(&ws_a2_id),
                "POST",
                &format!("/api/bots/{bid}/memories"),
                Some(json!({ "text": "MEM_STAY" })),
            )
            .await;
        assert_eq!(s, 200, "{m}");
    }

    // 1. Plain workspace member Carol (not bot owner) is refused on all memory modes.
    for mem in ["export", "keep", "delete"] {
        let (s, body) = hub
            .call_as(
                &carol_cookie,
                Some(&ws_a2_id),
                "DELETE",
                &format!("/api/bots/{bob_export_id}/workspace"),
                Some(json!({ "to": "steve", "memory": mem })),
            )
            .await;
        assert_eq!(
            s, 403,
            "member carol must be refused for memory={mem}: {body}"
        );
        assert!(
            hub.store
                .bots()
                .in_workspace(&bob_export_id, &ws_a2_id)
                .unwrap()
        );
    }
    assert_eq!(
        hub.store
            .memories()
            .list(&bob_export_id, &ws_a2_id)
            .unwrap()
            .len(),
        1
    );

    // 2. Bot owner Bob (plain workspace member) is refused `memory: "delete"`.
    let (s, body) = hub
        .call_as(
            &bob_cookie,
            Some(&ws_a2_id),
            "DELETE",
            &format!("/api/bots/{bob_export_id}/workspace"),
            Some(json!({ "to": "steve", "memory": "delete" })),
        )
        .await;
    assert_eq!(
        (s, body["error"].as_str()),
        (403, Some("只有工作空间主人可以在移出 Bot 时删除记忆")),
        "bot owner non-ws-owner with memory=delete must return 403: {body}"
    );
    assert!(
        hub.store
            .bots()
            .in_workspace(&bob_export_id, &ws_a2_id)
            .unwrap(),
        "refused memory=delete must not detach bot"
    );
    assert_eq!(
        hub.store
            .memories()
            .list(&bob_export_id, &ws_a2_id)
            .unwrap()
            .len(),
        1,
        "refused memory=delete must preserve memories"
    );

    // 3. Bot owner Bob can detach with `export` or `keep` (still fails if heir outside ws after auth check).
    let (s, out_export) = hub
        .call_as(
            &bob_cookie,
            Some(&ws_a2_id),
            "DELETE",
            &format!("/api/bots/{bob_export_id}/workspace"),
            Some(json!({ "to": "steve", "memory": "export" })),
        )
        .await;
    assert_eq!(s, 200, "bot owner export detach: {out_export}");
    assert_eq!(out_export["memories"].as_array().unwrap().len(), 1);
    assert!(
        !hub.store
            .bots()
            .in_workspace(&bob_export_id, &ws_a2_id)
            .unwrap()
    );

    let (s, out_keep) = hub
        .call_as(
            &bob_cookie,
            Some(&ws_a2_id),
            "DELETE",
            &format!("/api/bots/{bob_keep_id}/workspace"),
            Some(json!({ "to": "steve", "memory": "keep" })),
        )
        .await;
    assert_eq!(s, 200, "bot owner keep detach: {out_keep}");
    assert!(
        !hub.store
            .bots()
            .in_workspace(&bob_keep_id, &ws_a2_id)
            .unwrap()
    );
    assert_eq!(
        hub.store
            .memories()
            .list(&bob_keep_id, &ws_a2_id)
            .unwrap()
            .len(),
        1
    );

    // 4. Alice's bot in `ws_a2`: Carol (plain member) refused; WsOwner (not bot owner) can detach + delete memories.
    let (s, alice_bot) = hub
        .call_as(
            &hub.cookie,
            Some(&ws_a2_id),
            "POST",
            "/api/bots",
            Some(json!({ "name": "AliceA2Bot" })),
        )
        .await;
    assert_eq!(s, 200, "{alice_bot}");
    let alice_bot_id = alice_bot["id"].as_str().unwrap().to_string();
    hub.call_as(
        &hub.cookie,
        Some(&ws_a2_id),
        "POST",
        &format!("/api/bots/{alice_bot_id}/memories"),
        Some(json!({ "text": "ALICE_MEM" })),
    )
    .await;

    let (s, body) = hub
        .call_as(
            &carol_cookie,
            Some(&ws_a2_id),
            "DELETE",
            &format!("/api/bots/{alice_bot_id}/workspace"),
            Some(json!({ "to": "steve", "memory": "export" })),
        )
        .await;
    assert_eq!(
        (s, body["error"].as_str()),
        (
            403,
            Some("只有工作空间主人或该 Bot 的所有者可以将它移出工作空间")
        ),
        "plain member must return 403 on workspace detach: {body}"
    );

    let (s, ws_owner_out) = hub
        .call_as(
            &ws_owner_cookie,
            Some(&ws_a2_id),
            "DELETE",
            &format!("/api/bots/{alice_bot_id}/workspace"),
            Some(json!({ "to": "steve", "memory": "delete" })),
        )
        .await;
    assert_eq!(
        s, 200,
        "workspace owner memory=delete detach: {ws_owner_out}"
    );
    assert!(
        !hub.store
            .bots()
            .in_workspace(&alice_bot_id, &ws_a2_id)
            .unwrap()
    );
    assert_eq!(
        hub.store
            .memories()
            .list(&alice_bot_id, &ws_a2_id)
            .unwrap()
            .len(),
        0
    );

    // 5. Unowned bot (`owner = None` in a workspace with no workspace owner at seed time):
    //    plain member refused; instance admin (plain ws member) refused `memory: "delete"` (403)
    //    and allowed `memory: "export"` (200).
    let ws_no_owner_id = "ws_a2_no_owner";
    hub.store
        .write(|tx| {
            steve_store::Workspaces(tx).insert(ws_no_owner_id, "No Owner WS", 1)?;
            steve_store::Members::new(tx).add(ws_no_owner_id, &carol_id, "member", 1)?;
            steve_store::Members::new(tx).add(
                ws_no_owner_id,
                "usr_admin_member_a2",
                "member",
                2,
            )?;
            Ok::<_, steve_store::StoreError>(())
        })
        .unwrap();

    let unowned_id = "unowned_a2_bot";
    let heir_id = "heir_a2_bot";
    for (bid, name) in [(unowned_id, "UnownedA2Bot"), (heir_id, "HeirA2Bot")] {
        hub.store
            .bots()
            .seed(
                bid,
                false,
                &steve_store::NewBot {
                    name: name.into(),
                    harness: "claude-code".into(),
                    ..Default::default()
                },
                ws_no_owner_id,
            )
            .unwrap();
    }
    assert_eq!(
        hub.store.bots().owner(unowned_id).unwrap(),
        Some(None),
        "seeded bot in ownerless workspace must have owner=None"
    );

    let (s, body) = hub
        .call_as(
            &carol_cookie,
            Some(ws_no_owner_id),
            "DELETE",
            &format!("/api/bots/{unowned_id}/workspace"),
            Some(json!({ "to": heir_id, "memory": "export" })),
        )
        .await;
    assert_eq!(s, 403, "plain member cannot detach unowned bot: {body}");

    let (s, body) = hub
        .call_as(
            &admin_member_cookie,
            Some(ws_no_owner_id),
            "DELETE",
            &format!("/api/bots/{unowned_id}/workspace"),
            Some(json!({ "to": heir_id, "memory": "delete" })),
        )
        .await;
    assert_eq!(s, 403, "non-ws-owner admin cannot delete memories: {body}");

    let (s, out_admin) = hub
        .call_as(
            &admin_member_cookie,
            Some(ws_no_owner_id),
            "DELETE",
            &format!("/api/bots/{unowned_id}/workspace"),
            Some(json!({ "to": heir_id, "memory": "export" })),
        )
        .await;
    assert_eq!(
        s, 200,
        "instance admin fallback owner for unowned bot export detach: {out_admin}"
    );
    assert!(
        !hub.store
            .bots()
            .in_workspace(unowned_id, ws_no_owner_id)
            .unwrap()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn models_settings_and_drafts_require_workspace_owner() {
    use steve_store::base::changesets::{ChangeSets, NewChangeset};

    let hub = TestHub::start().await;

    let member_token = "tok_member_models_a1";
    steve_store::testkit::hub::api::seed_member_session(
        &hub.store,
        "sub_member_models_a1",
        "MemberModelsA1",
        &["default"],
        member_token,
    )
    .unwrap();
    let member_cookie = format!("steve_session={member_token}");

    let admin_member_token = "tok_admin_member_models_a1";
    steve_store::testkit::hub::api::seed_principal_session(
        &hub.store,
        "usr_admin_member_models_a1",
        "sub_admin_member_models_a1",
        "AdminMemberModelsA1",
        "owner",
        "default",
        "member",
        admin_member_token,
    )
    .unwrap();
    let admin_member_cookie = format!("steve_session={admin_member_token}");

    let ws_owner_token = "tok_ws_owner_models_a1";
    steve_store::testkit::hub::api::seed_principal_session(
        &hub.store,
        "usr_ws_owner_models_a1",
        "sub_ws_owner_models_a1",
        "WsOwnerModelsA1",
        "member",
        "default",
        "owner",
        ws_owner_token,
    )
    .unwrap();
    let ws_owner_cookie = format!("steve_session={ws_owner_token}");

    let patch_models_en = |cookie: &str, body: Value| {
        let app = hub.app.clone();
        let cookie = cookie.to_string();
        async move {
            let resp = app
                .oneshot(
                    Request::builder()
                        .method("PATCH")
                        .uri("/api/settings/models")
                        .header("host", "127.0.0.1:18701")
                        .header("cookie", format!("{cookie}; steve_ws=default"))
                        .header("origin", "http://127.0.0.1:18701")
                        .header("accept-language", "en")
                        .header("x-steve-ws", "default")
                        .header("content-type", "application/json")
                        .extension(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 18701))))
                        .body(Body::from(body.to_string()))
                        .unwrap(),
                )
                .await
                .unwrap();
            let s = resp.status().as_u16();
            let raw = to_bytes(resp.into_body(), 1024 * 1024).await.unwrap();
            let v: Value = serde_json::from_slice(&raw).unwrap_or(Value::Null);
            (s, v)
        }
    };

    // 1. Plain member and instance-admin-who-is-ws-member are refused on PATCH /api/settings/models
    //    (including invalid payloads refused with 403 before 400 validation).
    for payload in [
        json!({ "purposes": { "route": { "harness": "codex", "models": ["gpt-6-sol"], "effort": "low" } } }),
        json!({ "agents": { "codex": "gpt-6-sol" } }),
        json!({ "purposes": { "nope": null } }),
    ] {
        for (label, cookie) in [
            ("member", &member_cookie),
            ("admin_member", &admin_member_cookie),
        ] {
            let (s, body) = hub
                .call_as(
                    cookie,
                    Some("default"),
                    "PATCH",
                    "/api/settings/models",
                    Some(payload.clone()),
                )
                .await;
            assert_eq!(
                (s, body["error"].as_str()),
                (403, Some("只有工作空间主人可以修改模型设置")),
                "{label} PATCH /api/settings/models must return 403 for {payload}: {body}"
            );
        }
    }
    let (s_en, en_body) = patch_models_en(
        &member_cookie,
        json!({ "agents": { "codex": "gpt-6-sol" } }),
    )
    .await;
    assert_eq!(
        (s_en, en_body["error"].as_str()),
        (
            403,
            Some("Only this workspace's owner can change model settings")
        ),
        "expected en 403: {en_body}"
    );

    // 2. Workspace owner (even with users.role = member) succeeds on PATCH /api/settings/models.
    let (s, ok_view) = hub
        .call_as(
            &ws_owner_cookie,
            Some("default"),
            "PATCH",
            "/api/settings/models",
            Some(json!({ "purposes": { "route": { "harness": "codex", "models": ["gpt-6-sol"], "effort": "low" } }, "agents": { "codex": "gpt-6-sol" } })),
        )
        .await;
    assert_eq!(
        s, 200,
        "workspace owner PATCH /api/settings/models: {ok_view}"
    );
    assert_eq!(ok_view["purposes"][0]["effective"]["harness"], "codex");

    // 3. Seeded `core.models.patch` draft apply & undo require workspace owner over HTTP.
    let draft_id = hub
        .store
        .write::<_, steve_store::StoreError>(|w| {
            Ok(ChangeSets(w)
                .create(
                    "default",
                    &NewChangeset {
                        target_type: "models".into(),
                        target_id: None,
                        target_revision: None,
                        title: "设置 · 模型".into(),
                        href: "#/settings/models".into(),
                        changes: vec![],
                        ops: vec![json!({
                            "op": "core.models.patch",
                            "patch": {
                                "models.route": { "harness": "claude-code", "models": ["claude-sonnet-5-5"], "effort": "high" },
                            },
                        })],
                        origin: "steve".into(),
                        request: "test".into(),
                        basis: "test".into(),
                        created_by: "usr_ws_owner_models_a1".into(),
                    },
                )?
                .id)
        })
        .unwrap();

    for cookie in [&member_cookie, &admin_member_cookie] {
        let (s, body) = hub
            .call_as(
                cookie,
                Some("default"),
                "POST",
                &format!("/api/config/{draft_id}/apply"),
                None,
            )
            .await;
        assert_eq!(
            (s, body["error"].as_str()),
            (403, Some("只有工作空间主人可以修改模型设置")),
            "non-ws-owner apply models draft must return 403: {body}"
        );
    }

    let (s, applied) = hub
        .call_as(
            &ws_owner_cookie,
            Some("default"),
            "POST",
            &format!("/api/config/{draft_id}/apply"),
            None,
        )
        .await;
    assert_eq!(s, 200, "ws owner apply models draft: {applied}");

    for cookie in [&member_cookie, &admin_member_cookie] {
        let (s, body) = hub
            .call_as(
                cookie,
                Some("default"),
                "POST",
                &format!("/api/config/{draft_id}/undo"),
                None,
            )
            .await;
        assert_eq!(
            (s, body["error"].as_str()),
            (403, Some("只有工作空间主人可以修改模型设置")),
            "non-ws-owner undo models draft must return 403: {body}"
        );
    }

    let (s, undone) = hub
        .call_as(
            &ws_owner_cookie,
            Some("default"),
            "POST",
            &format!("/api/config/{draft_id}/undo"),
            None,
        )
        .await;
    assert_eq!(s, 200, "ws owner undo models draft: {undone}");
}

#[tokio::test(flavor = "multi_thread")]
async fn config_drop_requires_drafter_or_workspace_owner() {
    use steve_store::base::changesets::{ChangeSets, NewChangeset};

    let hub = TestHub::start().await;

    let bob_token = "tok_bob_drop_a4";
    let bob_id = steve_store::testkit::hub::api::seed_member_session(
        &hub.store,
        "sub_bob_drop_a4",
        "BobDropA4",
        &["default"],
        bob_token,
    )
    .unwrap();
    let bob_cookie = format!("steve_session={bob_token}");

    let carol_token = "tok_carol_drop_a4";
    steve_store::testkit::hub::api::seed_member_session(
        &hub.store,
        "sub_carol_drop_a4",
        "CarolDropA4",
        &["default"],
        carol_token,
    )
    .unwrap();
    let carol_cookie = format!("steve_session={carol_token}");

    let ws_owner_token = "tok_ws_owner_drop_a4";
    steve_store::testkit::hub::api::seed_principal_session(
        &hub.store,
        "usr_ws_owner_drop_a4",
        "sub_ws_owner_drop_a4",
        "WsOwnerDropA4",
        "member",
        "default",
        "owner",
        ws_owner_token,
    )
    .unwrap();
    let ws_owner_cookie = format!("steve_session={ws_owner_token}");

    let seed = |target_type: &str, created_by: &str| -> String {
        hub.store
            .write::<_, steve_store::StoreError>(|w| {
                Ok(ChangeSets(w)
                    .create(
                        "default",
                        &NewChangeset {
                            target_type: target_type.into(),
                            target_id: Some("general".into()),
                            target_revision: None,
                            title: "Drop draft test".into(),
                            href: "#/settings/general".into(),
                            changes: vec![],
                            ops: vec![],
                            origin: "me".into(),
                            request: "test".into(),
                            basis: "test".into(),
                            created_by: created_by.into(),
                        },
                    )?
                    .id)
            })
            .unwrap()
    };
    let status_of = |id: &str| -> String {
        hub.store
            .read(|r| ChangeSets(r).get(id))
            .unwrap()
            .unwrap()
            .status
    };

    let bob_core_1 = seed("settings", &bob_id);
    let bob_core_2 = seed("settings", &bob_id);
    let bob_mod_1 = seed("schedule", &bob_id);
    let unattributed = seed("settings", "");

    // 1. Non-drafter non-owner Carol is refused 403 on Bob's drafts (and localized in en too).
    for id in [&bob_core_1, &bob_mod_1, &unattributed] {
        let (s, body) = hub
            .call_as(
                &carol_cookie,
                Some("default"),
                "POST",
                &format!("/api/config/{id}/drop"),
                None,
            )
            .await;
        assert_eq!(
            (s, body["error"].as_str()),
            (403, Some("只有起草人本人或工作空间主人可以放弃这份草稿")),
            "carol must return 403 dropping {id}: {body}"
        );
        assert_eq!(status_of(id), "draft");
    }

    let en_resp = hub
        .app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/config/{bob_core_1}/drop"))
                .header("host", "127.0.0.1:18701")
                .header("cookie", format!("{carol_cookie}; steve_ws=default"))
                .header("origin", "http://127.0.0.1:18701")
                .header("accept-language", "en")
                .header("x-steve-ws", "default")
                .extension(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 18701))))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let en_status = en_resp.status().as_u16();
    let en_bytes = to_bytes(en_resp.into_body(), 1024 * 1024).await.unwrap();
    let en_body: Value = serde_json::from_slice(&en_bytes).unwrap();
    assert_eq!(
        (en_status, en_body["error"].as_str()),
        (
            403,
            Some("Only the person who drafted this change or this workspace's owner can drop it")
        ),
        "expected en 403 error: {en_body}"
    );

    // 2. Drafter Bob cannot drop an unattributed draft (stored without an actor), but CAN drop his own drafts.
    let (s, body) = hub
        .call_as(
            &bob_cookie,
            Some("default"),
            "POST",
            &format!("/api/config/{unattributed}/drop"),
            None,
        )
        .await;
    assert_eq!(s, 403, "member cannot drop unattributed draft: {body}");

    for id in [&bob_core_1, &bob_mod_1] {
        let (s, ok_out) = hub
            .call_as(
                &bob_cookie,
                Some("default"),
                "POST",
                &format!("/api/config/{id}/drop"),
                None,
            )
            .await;
        assert_eq!(s, 200, "drafter bob drop {id}: {ok_out}");
        assert_eq!(status_of(id), "dropped");
    }

    // 3. Workspace owner (users.role = member) can drop Bob's draft and the unattributed draft.
    for id in [&bob_core_2, &unattributed] {
        let (s, ok_out) = hub
            .call_as(
                &ws_owner_cookie,
                Some("default"),
                "POST",
                &format!("/api/config/{id}/drop"),
                None,
            )
            .await;
        assert_eq!(s, 200, "ws owner drop {id}: {ok_out}");
        assert_eq!(status_of(id), "dropped");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn shared_workspace_settings_require_workspace_owner() {
    use steve_store::base::changesets::{ChangeSets, NewChangeset};

    let hub = TestHub::start().await;

    let member_token = "tok_member_settings_a5";
    let member_user_id = steve_store::testkit::hub::api::seed_member_session(
        &hub.store,
        "sub_member_settings_a5",
        "MemberSettingsA5",
        &["default"],
        member_token,
    )
    .unwrap();
    let member_cookie = format!("steve_session={member_token}");

    let admin_member_token = "tok_admin_member_settings_a5";
    steve_store::testkit::hub::api::seed_principal_session(
        &hub.store,
        "usr_admin_member_settings_a5",
        "sub_admin_member_settings_a5",
        "AdminMemberSettingsA5",
        "owner",
        "default",
        "member",
        admin_member_token,
    )
    .unwrap();
    let admin_member_cookie = format!("steve_session={admin_member_token}");

    let ws_owner_token = "tok_ws_owner_settings_a5";
    steve_store::testkit::hub::api::seed_principal_session(
        &hub.store,
        "usr_ws_owner_settings_a5",
        "sub_ws_owner_settings_a5",
        "WsOwnerSettingsA5",
        "member",
        "default",
        "owner",
        ws_owner_token,
    )
    .unwrap();
    let ws_owner_cookie = format!("steve_session={ws_owner_token}");

    // 1. Remaining shared workspace switches (`quiet`, `noExecutor`), invalid values on shared switches, and mixed patches refuse non-owners with 403.
    let mut mixed_payloads = vec![
        json!({ "quiet": "22:00 – 09:00" }),
        json!({ "noExecutor": "steve" }),
        json!({ "quiet": "bogus_invalid" }),
        json!({ "depsAfter": "提醒我开始", "quiet": "22:00 – 09:00" }),
        json!({ "depsAfter": "提醒我开始", "noExecutor": "steve" }),
        json!({ "awayH": "8", "quiet": "22:00 – 09:00" }),
    ];
    for cookie in [&member_cookie, &admin_member_cookie] {
        for payload in &mixed_payloads {
            let (s, body) = hub
                .call_as(
                    cookie,
                    Some("default"),
                    "PATCH",
                    "/api/settings",
                    Some(payload.clone()),
                )
                .await;
            assert_eq!(
                (s, body["error"].as_str()),
                (403, Some("只有工作空间主人可以修改这项工作空间设置")),
                "non-ws-owner PATCH /api/settings {payload} must return 403: {body}"
            );
        }
    }
    // Mixed patch must not partially update non-owner setting `depsAfter`.
    let initial_deps_after: String = hub
        .store
        .settings()
        .get("default", "depsAfter", String::new())
        .unwrap();
    assert_ne!(initial_deps_after, "提醒我开始");
    assert_eq!(
        hub.store
            .read(|r| steve_store::MemberSettings(r).away_hours("default", &member_user_id))
            .unwrap(),
        None
    );
    assert_eq!(
        hub.store
            .read(|r| {
                steve_store::MemberSettings(r).away_hours("default", "usr_admin_member_settings_a5")
            })
            .unwrap(),
        None
    );

    // English localization on 403.
    let en_resp = hub
        .app
        .clone()
        .oneshot(
            Request::builder()
                .method("PATCH")
                .uri("/api/settings")
                .header("host", "127.0.0.1:18701")
                .header("cookie", format!("{member_cookie}; steve_ws=default"))
                .header("origin", "http://127.0.0.1:18701")
                .header("accept-language", "en")
                .header("x-steve-ws", "default")
                .header("content-type", "application/json")
                .extension(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 18701))))
                .body(Body::from(json!({ "quiet": "22:00 – 09:00" }).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let en_status = en_resp.status().as_u16();
    let en_bytes = to_bytes(en_resp.into_body(), 1024 * 1024).await.unwrap();
    let en_body: Value = serde_json::from_slice(&en_bytes).unwrap();
    assert_eq!(
        (en_status, en_body["error"].as_str()),
        (
            403,
            Some("Only this workspace's owner can change this workspace setting")
        ),
        "expected en 403: {en_body}"
    );

    // 2. Non-owner workspace setting (`depsAfter`) and per-member `awayH` stay writable by workspace members without affecting other members.
    let (s, ok_out) = hub
        .call_as(
            &member_cookie,
            Some("default"),
            "PATCH",
            "/api/settings",
            Some(json!({ "depsAfter": "提醒我开始" })),
        )
        .await;
    assert_eq!(
        s, 200,
        "member PATCH /api/settings depsAfter must still succeed: {ok_out}"
    );
    let (s, ok_away) = hub
        .call_as(
            &member_cookie,
            Some("default"),
            "PATCH",
            "/api/settings",
            Some(json!({ "awayH": "2" })),
        )
        .await;
    assert_eq!(
        s, 200,
        "member PATCH /api/settings awayH must succeed per-member: {ok_away}"
    );
    let member_away = hub
        .store
        .read(|r| steve_store::MemberSettings(r).away_hours("default", &member_user_id))
        .unwrap();
    assert_eq!(member_away.as_deref(), Some("2"));
    let (s, mixed_member_body) = hub
        .call_as(
            &member_cookie,
            Some("default"),
            "PATCH",
            "/api/settings",
            Some(json!({ "awayH": "8", "quiet": "22:00 – 09:00" })),
        )
        .await;
    assert_eq!(
        (s, mixed_member_body["error"].as_str()),
        (403, Some("只有工作空间主人可以修改这项工作空间设置")),
        "mixed awayH + owner setting PATCH must return 403: {mixed_member_body}"
    );
    assert_eq!(
        hub.store
            .read(|r| steve_store::MemberSettings(r).away_hours("default", &member_user_id))
            .unwrap()
            .as_deref(),
        Some("2"),
        "rejected mixed PATCH must keep member's existing awayH unchanged"
    );
    assert_eq!(
        hub.store
            .read(|r| {
                steve_store::MemberSettings(r).away_hours("default", "usr_admin_member_settings_a5")
            })
            .unwrap(),
        None
    );
    let (s, ok_admin_away) = hub
        .call_as(
            &admin_member_cookie,
            Some("default"),
            "PATCH",
            "/api/settings",
            Some(json!({ "awayH": "8" })),
        )
        .await;
    assert_eq!(
        s, 200,
        "admin member PATCH /api/settings awayH must succeed per-member: {ok_admin_away}"
    );
    let admin_member_away = hub
        .store
        .read(|r| {
            steve_store::MemberSettings(r).away_hours("default", "usr_admin_member_settings_a5")
        })
        .unwrap();
    let other_away = hub
        .store
        .read(|r| steve_store::MemberSettings(r).away_hours("default", "usr_ws_owner_settings_a5"))
        .unwrap();
    assert_eq!(admin_member_away.as_deref(), Some("8"));
    assert_eq!(other_away, None);

    // Retired device-local `reduceMotion` is rejected as an invalid key (400) for everyone, not 403.
    for cookie in [&member_cookie, &ws_owner_cookie] {
        let (s, bad_out) = hub
            .call_as(
                cookie,
                Some("default"),
                "PATCH",
                "/api/settings",
                Some(json!({ "reduceMotion": "开" })),
            )
            .await;
        assert_eq!(
            s, 400,
            "retired reduceMotion must fail with 400 (not 403): {bad_out}"
        );
    }

    // 3. Workspace owner (users.role = member) succeeds on remaining shared workspace switches.
    for payload in mixed_payloads.drain(..2) {
        let (s, ok_out) = hub
            .call_as(
                &ws_owner_cookie,
                Some("default"),
                "PATCH",
                "/api/settings",
                Some(payload.clone()),
            )
            .await;
        assert_eq!(s, 200, "ws owner PATCH /api/settings {payload}: {ok_out}");
    }

    // 4. Draft apply & undo over HTTP for shared workspace switches (`quiet`, `noExecutor`) require workspace owner.
    for patch in [
        json!({ "quiet": steve_types::settings::QUIET_HOURS_OFF }),
        json!({ "noExecutor": "steve" }),
    ] {
        let draft_id = hub
            .store
            .write::<_, steve_store::StoreError>(|w| {
                Ok(ChangeSets(w)
                    .create(
                        "default",
                        &NewChangeset {
                            target_type: "settings".into(),
                            target_id: Some("general".into()),
                            target_revision: None,
                            title: "设置 · 通用".into(),
                            href: "#/settings/general".into(),
                            changes: vec![],
                            ops: vec![json!({
                                "op": "core.settings.patch",
                                "patch": patch,
                            })],
                            origin: "steve".into(),
                            request: "test".into(),
                            basis: "test".into(),
                            created_by: "usr_ws_owner_settings_a5".into(),
                        },
                    )?
                    .id)
            })
            .unwrap();

        for cookie in [&member_cookie, &admin_member_cookie] {
            let (s, body) = hub
                .call_as(
                    cookie,
                    Some("default"),
                    "POST",
                    &format!("/api/config/{draft_id}/apply"),
                    None,
                )
                .await;
            assert_eq!(
                (s, body["error"].as_str()),
                (403, Some("只有工作空间主人可以修改这项工作空间设置")),
                "non-ws-owner apply {patch}: {body}"
            );
        }

        let (s, ok_out) = hub
            .call_as(
                &ws_owner_cookie,
                Some("default"),
                "POST",
                &format!("/api/config/{draft_id}/apply"),
                None,
            )
            .await;
        assert_eq!(s, 200, "ws owner apply {patch}: {ok_out}");

        for cookie in [&member_cookie, &admin_member_cookie] {
            let (s, body) = hub
                .call_as(
                    cookie,
                    Some("default"),
                    "POST",
                    &format!("/api/config/{draft_id}/undo"),
                    None,
                )
                .await;
            assert_eq!(
                (s, body["error"].as_str()),
                (403, Some("只有工作空间主人可以修改这项工作空间设置")),
                "non-ws-owner undo {patch}: {body}"
            );
        }

        let (s, ok_out) = hub
            .call_as(
                &ws_owner_cookie,
                Some("default"),
                "POST",
                &format!("/api/config/{draft_id}/undo"),
                None,
            )
            .await;
        assert_eq!(s, 200, "ws owner undo {patch}: {ok_out}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn models_patch_refuses_concurrently_demoted_owner_inside_write_tx() {
    let hub = TestHub::start().await;

    let ws_owner_token = "tok_ws_owner_models_tx";
    let ws_owner_id = "usr_ws_owner_models_tx";
    steve_store::testkit::hub::api::seed_principal_session(
        &hub.store,
        ws_owner_id,
        "sub_ws_owner_models_tx",
        "WsOwnerModelsTx",
        "member",
        "default",
        "owner",
        ws_owner_token,
    )
    .unwrap();
    let ws_owner_cookie = format!("steve_session={ws_owner_token}");

    // Warm harness discovery so the concurrent call crosses `st.read` quickly while write lock is held.
    let (warm_s, warm_v) = hub
        .call_as(
            &ws_owner_cookie,
            Some("default"),
            "PATCH",
            "/api/settings/models",
            Some(json!({ "purposes": { "title": null } })),
        )
        .await;
    assert_eq!(warm_s, 200, "warm models patch failed: {warm_v}");

    let store = hub.store.clone();
    let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel(1);
    let writer = std::thread::spawn(move || {
        store
            .write(|w| {
                ready_tx.send(()).unwrap();
                std::thread::sleep(std::time::Duration::from_millis(250));
                steve_store::Members::new(w).set_role("default", ws_owner_id, "member")
            })
            .unwrap();
    });
    ready_rx.recv().unwrap();

    let (status, body) = hub
        .call_as(
            &ws_owner_cookie,
            Some("default"),
            "PATCH",
            "/api/settings/models",
            Some(json!({
                "purposes": { "route": { "harness": "codex", "models": ["gpt-6-sol"], "effort": "low" } }
            })),
        )
        .await;
    writer.join().unwrap();

    assert_eq!(
        (status, body["error"].as_str()),
        (403, Some("只有工作空间主人可以修改模型设置")),
        "concurrently demoted owner must be refused inside write tx: {body}"
    );
    let stored = hub
        .store
        .settings()
        .get("default", "models.route", Value::Null)
        .unwrap();
    assert_eq!(
        stored,
        Value::Null,
        "models.route must not be mutated after demotion: {stored}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn workspace_bot_remove_delete_concurrent_demotion_leaves_no_partial_state() {
    let hub = TestHub::start().await;

    let (s, bot) = hub
        .call_as(
            &hub.cookie,
            Some("default"),
            "POST",
            "/api/bots",
            Some(json!({ "name": "A2TxBot" })),
        )
        .await;
    assert_eq!(s, 200, "{bot}");
    let bot_id = bot["id"].as_str().unwrap().to_string();

    let (s, mem) = hub
        .call_as(
            &hub.cookie,
            Some("default"),
            "POST",
            &format!("/api/bots/{bot_id}/memories"),
            Some(json!({ "text": "A2_TX_MEM" })),
        )
        .await;
    assert_eq!(s, 200, "{mem}");

    steve_store::testkit::hub::api::seed_bot_item(&hub.store, "default", "item_a2_tx", &bot_id)
        .unwrap();

    let ws_owner_token = "tok_ws_owner_a2_tx";
    let ws_owner_id = "usr_ws_owner_a2_tx";
    steve_store::testkit::hub::api::seed_principal_session(
        &hub.store,
        ws_owner_id,
        "sub_ws_owner_a2_tx",
        "WsOwnerA2Tx",
        "member",
        "default",
        "owner",
        ws_owner_token,
    )
    .unwrap();
    let ws_owner_cookie = format!("steve_session={ws_owner_token}");

    let store = hub.store.clone();
    let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel(1);
    let writer = std::thread::spawn(move || {
        store
            .write(|w| {
                ready_tx.send(()).unwrap();
                std::thread::sleep(std::time::Duration::from_millis(250));
                steve_store::Members::new(w).set_role("default", ws_owner_id, "member")
            })
            .unwrap();
    });
    ready_rx.recv().unwrap();

    let (status, body) = hub
        .call_as(
            &ws_owner_cookie,
            Some("default"),
            "DELETE",
            &format!("/api/bots/{bot_id}/workspace"),
            Some(json!({ "to": "steve", "memory": "delete" })),
        )
        .await;
    writer.join().unwrap();

    assert_eq!(
        (status, body["error"].as_str()),
        (403, Some("只有工作空间主人可以在移出 Bot 时删除记忆")),
        "concurrently demoted owner must receive 403: {body}"
    );
    assert!(
        hub.store.bots().in_workspace(&bot_id, "default").unwrap(),
        "403 removal must not detach bot from workspace"
    );
    assert_eq!(
        hub.store
            .items()
            .get("item_a2_tx")
            .unwrap()
            .unwrap()
            .bot_id
            .as_deref(),
        Some(bot_id.as_str()),
        "403 removal must not hand over assigned item"
    );
    assert_eq!(
        hub.store.memories().list(&bot_id, "default").unwrap().len(),
        1,
        "403 removal must preserve bot memories"
    );
    let audits = hub
        .store
        .audit_page("default", "owner", None, 50)
        .unwrap()
        .entries;
    assert!(
        !audits
            .iter()
            .any(|a| a.action == "bot.remove_workspace" && a.target == bot_id),
        "403 removal must not record bot.remove_workspace audit: {audits:?}"
    );
}
