//! End-to-end Hub regression tests for #942: a hanging Node link on housekeeping, git-gather,
//! or knowledge folder-probe RPCs must never hold `Core::lock`, never stall `GET /api/snapshot`,
//! never drop live Node WebSocket heartbeats on a constrained 2-worker Tokio runtime, and always
//! terminate within the configured bounded RPC timeouts.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use serde_json::{Value, json};
use steve_core::workspace::NodeHousekeeping;
use steve_hub::api::AppState;
use steve_hub::bus::Bus;
use steve_hub::config::Config;
use steve_hub::nodes::{NodeFleet, NodeService};
use steve_hub::wire::core::CoreDomain;
use steve_hub::wire::item_git::ItemGit;
use steve_hub::wire::node_runtime::{Binding, NodeDomain};
use steve_hub::wire::workspaces::Workspaces;
use steve_knowledge::sources::folder::FolderPolicy;
use steve_knowledge::sources::folder_node::{FolderPlace, FolderPlaces, Unplaced};
use steve_knowledge::{Knowledge, drafts as kb_drafts};
use steve_modules::gateway::{Gateway, GatewayError, GatewayOut, Tier};
use steve_modules::{Modules, Registry};
use steve_node_api::testkit::{FakeNode, build};
use steve_node_api::*;
use steve_node_wire::handshake::{self, NodeIntro};
use steve_node_wire::tls::{self, Trust};
use steve_node_wire::{Conn, ConnOptions, Handler, Identity, NodeServer, identity};
use steve_runtime::testkit::eventually_sync;

/// Hold window long enough to exercise multiple concurrent `/api/snapshot` + WS round-trips.
const HOLD_WINDOW: Duration = Duration::from_millis(550);

struct NoopNodeDomain;
impl NodeDomain for NoopNodeDomain {
    fn turn_ended(&self, _session: &str, _: Option<&str>, _stop: &str, _: Option<String>) {}
}

struct HubEnv {
    _home: tempfile::TempDir,
    home_dir: PathBuf,
    base: String,
    ws_url: String,
    http: reqwest::Client,
    cookie: String,
    domain: Arc<CoreDomain>,
    nodes: Arc<NodeService>,
    store: steve_store::Store,
    server: tokio::task::JoinHandle<()>,
}

impl Drop for HubEnv {
    fn drop(&mut self) {
        self.server.abort();
    }
}

impl HubEnv {
    async fn start(custom_modules: Option<Box<dyn FnOnce(steve_store::Store) -> Modules>>) -> Self {
        steve_modules::net::forbid_in_this_process();
        let home = tempfile::tempdir().expect("tempdir");
        let h = std::fs::canonicalize(home.path()).expect("canonicalize tempdir");
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let port = listener.local_addr().expect("local_addr").port();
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
            ("STEVE_NODE_LISTEN", "1".into()),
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
            std::fs::create_dir_all(d).expect("create dirs");
        }
        let bus = Bus::new(Arc::new(steve_runtime::cache::Caches::new(
            Default::default(),
        )));
        let w = steve_hub::wire::wire_with(&cfg, &bus, Arc::new(get.clone())).expect("wire");
        let domain = w.domain.clone();
        let store = w.domain.core.store().store().clone();
        // `STEVE_NO_RESUME=1` leaves local_node/remote_nodes unset so tests can wire deterministic
        // housekeeping and real loopback WebSocket Nodes cleanly without spawning subprocesses.
        let fleet = NodeFleet::new(
            store.clone(),
            cfg.data_dir.clone(),
            Some(Arc::new(NoopNodeDomain)),
            None,
        );
        let nodes = NodeService::new(store.clone(), fleet.clone(), None).expect("node service");
        let workspaces = Workspaces::new(store.clone(), None, Some(fleet), vec![]);
        domain.core.set_node_git(Arc::new(ItemGit::new(workspaces)));
        let modules = match custom_modules {
            Some(build_fn) => Some(build_fn(store.clone())),
            None => w.modules,
        };
        let st = AppState::new(cfg.clone(), w.backend, w.domain, bus)
            .with_modules(modules)
            .with_nodes(Some(nodes.clone()))
            .with_node(w.node);
        steve_hub::app::boot(&st).await.expect("boot");
        for job in w.jobs {
            job.start(&st.jobs);
        }
        let app = steve_hub::app::app(st, w.auth, w.mcp, w.module_routes, w.root_routes);
        let server = tokio::spawn(async move {
            let _ = axum::serve(
                listener,
                app.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await;
        });

        let base = format!("http://127.0.0.1:{port}");
        let ws_url = format!("ws://127.0.0.1:{port}/node/ws");
        let http = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("http client");
        let r = http
            .get(format!("{base}/auth/dev"))
            .send()
            .await
            .expect("dev login");
        let status = r.status();
        let headers = r.headers().clone();
        let cookie = headers
            .get_all("set-cookie")
            .iter()
            .filter_map(|v| v.to_str().ok())
            .find(|c| c.starts_with("steve_session="))
            .map(|c| c.split(';').next().unwrap_or_default().to_string())
            .unwrap_or_else(|| {
                panic!("missing steve_session cookie: status={status} headers={headers:?}")
            });

        Self {
            _home: home,
            home_dir: h,
            base,
            ws_url,
            http,
            cookie,
            domain,
            nodes,
            store,
            server,
        }
    }

    async fn call(&self, method: &str, path: &str, body: Option<Value>) -> (u16, Value) {
        let m = reqwest::Method::from_bytes(method.as_bytes()).expect("method");
        let mut req = self
            .http
            .request(m, format!("{}{path}", self.base))
            .header("cookie", &self.cookie);
        if let Some(b) = body {
            req = req.json(&b);
        }
        let r = req.send().await.expect("http request");
        let status = r.status().as_u16();
        let text = r.text().await.unwrap_or_default();
        (
            status,
            serde_json::from_str(&text).unwrap_or(Value::String(text)),
        )
    }

    async fn pair_and_dial(
        &self,
        name: &str,
        handler: Arc<dyn Handler>,
    ) -> (NodeId, Arc<Conn>, u64) {
        let (s, v) = self
            .call("POST", "/api/nodes/pairings", Some(json!({})))
            .await;
        assert_eq!(s, 200, "create pairing: {v}");
        let code = v["code"].as_str().expect("pairing code").to_string();

        let id = Identity::generate().expect("identity");
        let pk = id.public();
        let sig = id.sign(&identity::pair_message(&code, &pk));
        let (s, v) = self
            .call(
                "POST",
                "/node/pair",
                Some(json!({
                    "code": code,
                    "pubkey": hex::encode(pk),
                    "name": name,
                    "sig": hex::encode(sig),
                })),
            )
            .await;
        assert_eq!(s, 200, "claim pairing: {v}");
        let node_id_str = v["node_id"].as_str().expect("node_id").to_string();
        let (s, v) = self
            .call(
                "POST",
                &format!("/api/nodes/{node_id_str}/confirm"),
                Some(json!({})),
            )
            .await;
        assert_eq!(s, 200, "confirm node: {v}");
        let node_id = NodeId::new(node_id_str).expect("valid node id");

        let (mut sink, mut stream) = tls::connect(&self.ws_url, &Trust::LoopbackPlaintext)
            .await
            .expect("ws connect");
        let (_, welcome) = handshake::dial_as(
            &mut sink,
            &mut stream,
            NodeIntro {
                node: &node_id,
                identity: &id,
                incarnation: 1,
                hub_id: Some(&self.nodes.hub_id),
                hub_key: None,
            },
            steve_node_api::PROTOCOL,
        )
        .await
        .expect("handshake");

        let conn = Conn::spawn(
            sink,
            stream,
            welcome.generation,
            handler,
            ConnOptions {
                side: "n",
                mode: steve_node_api::upgrade_v1::Mode::Normal,
                ..Default::default()
            },
        );
        let remote = self.nodes.fleet.remote(&node_id);
        eventually_sync("paired node attached", || {
            remote.generation() == Some(welcome.generation)
        })
        .await;
        (node_id, conn, welcome.generation)
    }

    /// Continuously verifies `/api/snapshot` AND live Hub↔Node WebSocket RPC/heartbeat framing
    /// stay fast and alive across `window` while an unrelated Node RPC is hung.
    async fn assert_responsive_during(
        &self,
        label: &str,
        ws_node: &NodeId,
        ws_conn: &Conn,
        ws_gen: u64,
        window: Duration,
    ) {
        let start = Instant::now();
        let mut ticks = 0usize;
        let remote = self.nodes.fleet.remote(ws_node);
        while start.elapsed() < window {
            let req_start = Instant::now();
            let (status, body) = tokio::time::timeout(
                Duration::from_millis(500),
                self.call("GET", "/api/snapshot?kinds=item,decision,session", None),
            )
            .await
            .unwrap_or_else(|_| panic!("{label}: /api/snapshot timed out while Node RPC hung"));
            assert_eq!(
                status, 200,
                "{label}: /api/snapshot returned {status}: {body}"
            );
            assert!(
                req_start.elapsed() < Duration::from_millis(300),
                "{label}: /api/snapshot stalled for {:?}",
                req_start.elapsed()
            );
            assert!(
                !ws_conn.is_closed(),
                "{label}: Node WebSocket closed during hung RPC"
            );
            assert_eq!(
                remote.generation(),
                Some(ws_gen),
                "{label}: Node link generation dropped during hung RPC"
            );
            // Exercise both Hub→Node write and Node→Hub read over the real WebSocket link on every
            // tick to prove the Hub's async WebSocket heartbeat/frame loop is completely unblocked.
            let ws_start = Instant::now();
            let ws_rpc = tokio::time::timeout(Duration::from_millis(300), remote.streams())
                .await
                .unwrap_or_else(|_| panic!("{label}: healthy Node WS round-trip stalled"));
            assert!(
                ws_rpc.is_ok(),
                "{label}: healthy Node WS streams RPC failed: {ws_rpc:?}"
            );
            assert!(
                ws_start.elapsed() < Duration::from_millis(250),
                "{label}: healthy Node WS round-trip delayed {:?}",
                ws_start.elapsed()
            );
            ticks += 1;
            tokio::time::sleep(Duration::from_millis(90)).await;
        }
        assert!(
            ticks >= 4,
            "{label}: expected multiple responsive snapshot + WS ticks, got {ticks}"
        );
    }
}

struct ControlledHousekeeping {
    inspect_entered: tokio::sync::Notify,
    inspect_release: tokio::sync::Notify,
    reclaim_entered: tokio::sync::Notify,
    reclaim_release: tokio::sync::Notify,
}

impl ControlledHousekeeping {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            inspect_entered: tokio::sync::Notify::new(),
            inspect_release: tokio::sync::Notify::new(),
            reclaim_entered: tokio::sync::Notify::new(),
            reclaim_release: tokio::sync::Notify::new(),
        })
    }
}

#[async_trait]
impl NodeHousekeeping for ControlledHousekeeping {
    async fn disk_inspect(&self, _req: DiskInspectRequest) -> ApiResult<DiskInspectResponse> {
        self.inspect_entered.notify_waiters();
        self.inspect_release.notified().await;
        Ok(DiskInspectResponse {
            free: Some(100 << 30),
            total: Some(200 << 30),
            git: None,
            trash: 0,
            entries: vec![],
            scratch: vec![],
            orphans: vec![],
            volume_id: None,
            mount_point: None,
            volume_name: None,
            volumes: vec![],
        })
    }

    async fn disk_reclaim(&self, _req: DiskReclaimRequest) -> ApiResult<DiskReclaimResponse> {
        self.reclaim_entered.notify_waiters();
        self.reclaim_release.notified().await;
        Ok(DiskReclaimResponse {
            free_before: Some(100 << 30),
            free_after: Some(100 << 30),
            freed: vec![],
            removed: vec![],
            kept: vec![],
            deleted_branches: vec![],
            kept_branches: vec![],
            branch_delete_failed: vec![],
            absent_deleted_branches: vec![],
            absent_branch_delete_failed: vec![],
        })
    }
}

fn seed_closed_worktree_item(env: &HubEnv, title: &str, branch: &str) -> String {
    let repo_dir = env.home_dir.join(format!("repo-{title}"));
    std::fs::create_dir_all(&repo_dir).expect("repo dir");
    let db = env.domain.core.store();
    let project = db
        .project_create(
            "default",
            &format!("proj-{title}"),
            "",
            &repo_dir.to_string_lossy(),
            "git",
            true,
            None,
            None,
        )
        .expect("project");
    let item = db
        .item_create(
            "default",
            &steve_store::NewItem {
                title: title.into(),
                goal: title.into(),
                bot_id: String::new(),
                project_id: Some(project.id),
                kind: None,
                phase: Some(steve_core::cycle::ItemPhase::Closed),
                source: None,
                parent: None,
                tags: vec![],
                requested_by: Some("me".into()),
                title_fallback: false,
                origin: steve_types::ItemOrigin::Requested {
                    by: steve_types::RequestedBy::Member { id: "me".into() },
                },
            },
        )
        .expect("item");
    let wt = env.domain.core.config().worktrees.join(&item.id);
    let patch = json!({
        "cwd": wt.to_string_lossy().to_string(),
        "branch": branch,
        "status": "done",
        "stage": "收尾",
    })
    .as_object()
    .expect("patch map")
    .clone();
    db.item_patch(&item.id, patch).expect("patch item");
    item.id
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hanging_housekeeping_rpcs_do_not_stall_snapshot_or_ws_heartbeat() {
    let env = HubEnv::start(None).await;
    let hk = ControlledHousekeeping::new();
    env.domain.core.set_housekeeping(hk.clone());

    let healthy = FakeNode::new("healthy");
    let (ws_node, ws_conn, ws_gen) = env.pair_and_dial("healthy", NodeServer::new(healthy)).await;

    let item_reclaim = seed_closed_worktree_item(&env, "tidy reclaim", "steve/reclaim");
    let item_tidied = seed_closed_worktree_item(&env, "workspace tidied", "steve/tidied");

    // 1. Core::tidy_branch (blocking/outbox path) hangs on disk_reclaim without holding Core::lock.
    {
        let entered = hk.reclaim_entered.notified();
        let core = env.domain.core.clone();
        let id = item_reclaim.clone();
        let task = tokio::task::spawn_blocking(move || core.tidy_branch(&id));
        tokio::time::timeout(Duration::from_secs(2), entered)
            .await
            .expect("tidy_branch entered disk_reclaim");
        env.assert_responsive_during("tidy_branch", &ws_node, &ws_conn, ws_gen, HOLD_WINDOW)
            .await;
        hk.reclaim_release.notify_waiters();
        tokio::time::timeout(Duration::from_secs(2), task)
            .await
            .expect("tidy_branch joined")
            .expect("task ok")
            .expect("tidy_branch ok");
    }

    // 2. Core::workspace_tidied_async (production HubHost::workspace_changed Tidied path) hangs
    //    on inspect_branch natively off lock and off blocking threads.
    {
        let entered = hk.inspect_entered.notified();
        let core = env.domain.core.clone();
        let id = item_tidied.clone();
        let task = tokio::spawn(async move { core.workspace_tidied_async(&id, true, None).await });
        tokio::time::timeout(Duration::from_secs(2), entered)
            .await
            .expect("workspace_tidied_async entered disk_inspect");
        env.assert_responsive_during(
            "workspace_tidied_async",
            &ws_node,
            &ws_conn,
            ws_gen,
            HOLD_WINDOW,
        )
        .await;
        hk.inspect_release.notify_waiters();
        tokio::time::timeout(Duration::from_secs(2), task)
            .await
            .expect("workspace_tidied_async joined")
            .expect("task ok")
            .expect("workspace_tidied_async ok");
    }

    // 3. GET /api/system/workspaces (disk_report) hangs without stalling snapshot or WS heartbeats.
    {
        let entered = hk.inspect_entered.notified();
        let http = env.http.clone();
        let url = format!("{}/api/system/workspaces", env.base);
        let cookie = env.cookie.clone();
        let req = tokio::spawn(async move {
            http.get(url)
                .header("cookie", cookie)
                .send()
                .await
                .expect("disk_report req")
                .status()
                .as_u16()
        });
        tokio::time::timeout(Duration::from_secs(2), entered)
            .await
            .expect("GET /api/system/workspaces entered disk_inspect");
        env.assert_responsive_during(
            "GET /api/system/workspaces",
            &ws_node,
            &ws_conn,
            ws_gen,
            HOLD_WINDOW,
        )
        .await;
        hk.inspect_release.notify_waiters();
        let status = tokio::time::timeout(Duration::from_secs(2), req)
            .await
            .expect("disk_report finished")
            .expect("task ok");
        assert_eq!(status, 200);
    }

    // 4. POST /api/system/workspaces/reclaim hangs without stalling snapshot or WS heartbeats.
    {
        let entered = hk.reclaim_entered.notified();
        let http = env.http.clone();
        let url = format!("{}/api/system/workspaces/reclaim", env.base);
        let cookie = env.cookie.clone();
        let req = tokio::spawn(async move {
            http.post(url)
                .header("cookie", cookie)
                .send()
                .await
                .expect("reclaim req")
                .status()
                .as_u16()
        });
        tokio::time::timeout(Duration::from_secs(2), entered)
            .await
            .expect("POST /api/system/workspaces/reclaim entered disk_reclaim");
        env.assert_responsive_during(
            "POST /api/system/workspaces/reclaim",
            &ws_node,
            &ws_conn,
            ws_gen,
            HOLD_WINDOW,
        )
        .await;
        hk.reclaim_release.notify_waiters();
        let status = tokio::time::timeout(Duration::from_secs(2), req)
            .await
            .expect("reclaim finished")
            .expect("task ok");
        assert_eq!(status, 200);
    }

    // 5. Permanently hung Node housekeeping RPCs time out cleanly at the configured bound (503).
    let short = Duration::from_millis(200);
    env.domain.core.set_rpc_timeouts(short, short, short);
    let started = Instant::now();
    let (status, body) = env.call("GET", "/api/system/workspaces", None).await;
    assert_eq!(status, 503, "expected 503 on disk_inspect timeout: {body}");
    assert!(started.elapsed() < Duration::from_secs(2));

    let started = Instant::now();
    let (status, body) = env
        .call("POST", "/api/system/workspaces/reclaim", None)
        .await;
    assert_eq!(status, 503, "expected 503 on disk_reclaim timeout: {body}");
    assert!(started.elapsed() < Duration::from_secs(2));
}

struct HangingMethodHandler<N: Node + ?Sized> {
    inner: Arc<NodeServer<N>>,
    method: &'static str,
    entered: Arc<tokio::sync::Notify>,
}

#[async_trait]
impl<N: Node + ?Sized + 'static> Handler for HangingMethodHandler<N> {
    async fn handle(&self, method: &str, p: Value) -> ApiResult<Value> {
        if method == self.method {
            self.entered.notify_waiters();
            std::future::pending::<()>().await;
        }
        self.inner.handle(method, p).await
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hanging_remote_node_git_rpc_over_ws_does_not_stall_snapshot_or_ws_heartbeat() {
    let env = HubEnv::start(None).await;

    let healthy = FakeNode::new("healthy");
    let (healthy_id, healthy_conn, healthy_gen) =
        env.pair_and_dial("healthy", NodeServer::new(healthy)).await;

    let git_entered = Arc::new(tokio::sync::Notify::new());
    let hung_fake = FakeNode::new("hung-git");
    let hung_handler = Arc::new(HangingMethodHandler {
        inner: NodeServer::new(hung_fake.clone()),
        method: steve_node_wire::methods::GIT_INSPECT,
        entered: git_entered.clone(),
    });
    let (hung_id, _hung_conn, _hung_gen) = env.pair_and_dial("hung-git", hung_handler).await;

    // Seed an item + session and bind it to `hung_id` so ItemGit routes `git_facts` over WS.
    let db = env.domain.core.store();
    let item = db
        .item_create(
            "default",
            &steve_store::NewItem {
                title: "git hang item".into(),
                goal: "git hang item".into(),
                bot_id: String::new(),
                project_id: None,
                kind: None,
                phase: Some(steve_core::cycle::ItemPhase::Active),
                source: None,
                parent: None,
                tags: vec![],
                requested_by: Some("me".into()),
                title_fallback: false,
                origin: steve_types::ItemOrigin::Requested {
                    by: steve_types::RequestedBy::Member { id: "me".into() },
                },
            },
        )
        .expect("item");
    let session = db
        .session_create(&steve_store::NewSession {
            workspace_id: "default".into(),
            item_id: Some(item.id.clone()),
            cycle: 0,
            bot_id: None,
            harness: "claude-code".into(),
            model: None,
            reasoning_effort: Default::default(),
            cwd: env.home_dir.to_string_lossy().into_owned(),
            title: "s".into(),
            token: "tok".into(),
        })
        .expect("session");
    let rt = env.nodes.fleet.start(&hung_id).expect("start node runtime");
    rt.bind(&Binding {
        session: session.id.clone(),
        resource: format!("item:{}", item.id),
        prepare: PrepareKind::Scratch,
        choice: build::choice(),
        policy: build::policy(),
    })
    .expect("bind session to hung node");
    rt.prompt(&session.id, "prepare workspace", "me", &[])
        .expect("prompt to trigger workspace prepare");
    eventually_sync(
        "session workspace bound and prompt settled on hung node",
        || {
            let bound = env
                .store
                .read(|r| steve_store::node_sessions::placements::latest_bound(r, &item.id))
                .ok()
                .flatten()
                .is_some();
            let settled = db
                .item(&item.id)
                .ok()
                .flatten()
                .is_some_and(|i| i.cas_revision >= 2);
            bound && settled
        },
    )
    .await;

    // Configure git_gather_timeout slightly above HOLD_WINDOW so we verify BOTH responsiveness
    // across >DEAD_AFTER AND bounded timeout termination (far below the 180s rebase deadline).
    let git_timeout = Duration::from_millis(750);
    env.domain.core.set_rpc_timeouts(
        Duration::from_millis(250),
        Duration::from_millis(250),
        git_timeout,
    );

    // Send a real HTTP POST /api/items/{id}/lifecycle (command = "finish") so the full production
    // request path (`api/items.rs` -> `wire/core.rs::lifecycle_command` -> `Core::git_before_async`
    // -> remote Node WS `GIT_INSPECT`) is exercised while the Node link hangs.
    let live_item = db.item(&item.id).expect("read item").expect("item exists");
    let entered = git_entered.notified();
    let http = env.http.clone();
    let url = format!("{}/api/items/{}/lifecycle", env.base, item.id);
    let cookie = env.cookie.clone();
    let body = json!({
        "command": "finish",
        "expected_cycle": live_item.cycle,
        "expected_revision": live_item.cas_revision,
    });
    let started = Instant::now();
    let git_req = tokio::spawn(async move {
        let r = http
            .post(url)
            .header("cookie", cookie)
            .json(&body)
            .send()
            .await
            .expect("lifecycle finish req");
        let status = r.status().as_u16();
        let text = r.text().await.unwrap_or_default();
        (status, text)
    });

    tokio::time::timeout(Duration::from_secs(3), entered)
        .await
        .expect("POST /api/items/:id/lifecycle sent real GIT_INSPECT over WebSocket");

    env.assert_responsive_during(
        "POST /api/items/:id/lifecycle (git_before_async over WS)",
        &healthy_id,
        &healthy_conn,
        healthy_gen,
        HOLD_WINDOW,
    )
    .await;

    let (status, resp_body) = tokio::time::timeout(Duration::from_secs(2), git_req)
        .await
        .expect("lifecycle finish timed out cleanly at git_gather_timeout")
        .expect("task ok");
    assert_eq!(
        status, 200,
        "expected 200 after bounded git timeout on finish: {resp_body}"
    );
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "POST /api/items/:id/lifecycle took {:?}",
        started.elapsed()
    );
}

struct ScriptedDraftGateway {
    reply: Mutex<String>,
}

#[async_trait]
impl Gateway for ScriptedDraftGateway {
    async fn run(
        &self,
        _tier: Tier,
        _prompt: &str,
        _timeout: Duration,
    ) -> Result<GatewayOut, GatewayError> {
        let text = self.reply.lock().expect("reply lock").clone();
        Ok(GatewayOut {
            text,
            model: "fake-model".into(),
            ..Default::default()
        })
    }
}

struct ControlledFolderPlaces {
    hang: AtomicBool,
    entered: tokio::sync::Notify,
    release: tokio::sync::Notify,
}

impl ControlledFolderPlaces {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            hang: AtomicBool::new(true),
            entered: tokio::sync::Notify::new(),
            release: tokio::sync::Notify::new(),
        })
    }
}

#[async_trait]
impl FolderPlaces for ControlledFolderPlaces {
    async fn place(&self, _source: &str, _scanning: bool) -> Result<Option<FolderPlace>, Unplaced> {
        Ok(None)
    }

    async fn check_path(&self, path: &str) -> Result<Option<PathCheckResponse>, Unplaced> {
        if self.hang.load(Ordering::SeqCst) {
            self.entered.notify_waiters();
            self.release.notified().await;
        }
        Ok(Some(PathCheckResponse {
            canonical: Some(path.to_string()),
            exists: true,
            is_dir: true,
            writable: true,
        }))
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hanging_config_draft_and_apply_folder_probe_do_not_stall_snapshot_or_ws_heartbeat() {
    let kb = Knowledge::new(|_| {});
    let places = ControlledFolderPlaces::new();
    assert!(kb.set_folder_places(places.clone()));
    let gateway = Arc::new(ScriptedDraftGateway {
        reply: Mutex::new(String::new()),
    });

    let kb_for_modules = kb.clone();
    let gw_for_modules = gateway.clone();
    let env = HubEnv::start(Some(Box::new(move |store| {
        let mut reg = Registry::default();
        kb_drafts::register(&mut reg, kb_for_modules);
        Modules::new(store, gw_for_modules, reg)
    })))
    .await;

    let wiki = env.home_dir.join("wiki-docs");
    std::fs::create_dir_all(&wiki).expect("wiki dir");
    assert!(kb.set_folder_policy(FolderPolicy::new(&env.home_dir, env.home_dir.join("steve"))));
    *gateway.reply.lock().expect("reply") = json!({
        "ops": [{
            "op": "kb_source.create",
            "path": wiki.to_string_lossy(),
            "name": "Docs"
        }]
    })
    .to_string();

    let healthy = FakeNode::new("healthy");
    let (ws_node, ws_conn, ws_gen) = env.pair_and_dial("healthy", NodeServer::new(healthy)).await;

    // 1. POST /api/config/draft (pre_plan async folder probe) hangs without stalling snapshot/WS.
    let entered = places.entered.notified();
    let http = env.http.clone();
    let draft_url = format!("{}/api/config/draft", env.base);
    let cookie = env.cookie.clone();
    let draft_req = tokio::spawn(async move {
        let r = http
            .post(draft_url)
            .header("cookie", cookie)
            .json(&json!({
                "target": { "kind": "kb_source" },
                "text": "把 Docs 目录加入知识库"
            }))
            .send()
            .await
            .expect("draft request");
        let s = r.status().as_u16();
        let v: Value = r.json().await.unwrap_or(Value::Null);
        (s, v)
    });
    tokio::time::timeout(Duration::from_secs(2), entered)
        .await
        .expect("POST /api/config/draft entered FolderPlaces::check_path");
    env.assert_responsive_during(
        "POST /api/config/draft",
        &ws_node,
        &ws_conn,
        ws_gen,
        HOLD_WINDOW,
    )
    .await;
    places.release.notify_waiters();
    let (status, body) = tokio::time::timeout(Duration::from_secs(2), draft_req)
        .await
        .expect("draft finished")
        .expect("task ok");
    assert_eq!(status, 200, "draft failed: {body}");
    let proposal_id = body["id"].as_str().expect("proposal id").to_string();

    // 2. POST /api/config/:id/apply (apply_async -> SourceCreateOp::prepare_async) hangs without
    //    stalling /api/snapshot or WS heartbeats.
    let entered = places.entered.notified();
    let http = env.http.clone();
    let apply_url = format!("{}/api/config/{proposal_id}/apply", env.base);
    let cookie = env.cookie.clone();
    let apply_req = tokio::spawn(async move {
        let r = http
            .post(apply_url)
            .header("cookie", cookie)
            .send()
            .await
            .expect("apply request");
        let s = r.status().as_u16();
        let v: Value = r.json().await.unwrap_or(Value::Null);
        (s, v)
    });
    tokio::time::timeout(Duration::from_secs(2), entered)
        .await
        .expect("POST /api/config/:id/apply entered FolderPlaces::check_path");
    env.assert_responsive_during(
        "POST /api/config/:id/apply",
        &ws_node,
        &ws_conn,
        ws_gen,
        HOLD_WINDOW,
    )
    .await;
    places.release.notify_waiters();
    let (status, body) = tokio::time::timeout(Duration::from_secs(2), apply_req)
        .await
        .expect("apply finished")
        .expect("task ok");
    assert_eq!(status, 200, "apply failed: {body}");
    assert_eq!(body["ok"], json!(true));

    // 3. Permanently hung folder probe times out cleanly at folder_probe_timeout (HTTP 400 rule).
    kb.set_folder_probe_timeout(Duration::from_millis(200));
    let started = Instant::now();
    let (status, body) = env
        .call(
            "POST",
            "/api/config/draft",
            Some(json!({
                "target": { "kind": "kb_source" },
                "text": "再加一次超时测试"
            })),
        )
        .await;
    assert_eq!(
        status, 400,
        "expected 400 rule error on probe timeout: {body}"
    );
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "probe timeout took {:?}",
        started.elapsed()
    );
}
