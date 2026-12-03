//! Regression coverage for #922:
//! 1. A hanging / half-open remote Node link never stalls `/api/personas`, Bot execution-node
//!    readiness, device harness probes, model catalog refresh, or `/api/nodes` for 45–95 seconds;
//!    cached observations stay available marked `stale: true` and per-Node probe latency/timeout
//!    metrics are recorded.
//! 2. Under N concurrent `/api/personas` requests + a hanging remote Node link + SQLite writer
//!    contention on a 2-worker runtime, `/api/snapshot` and WebSocket heartbeats keep responding
//!    within their normal budget.
//!
//! Runs against an isolated in-memory Hub + paired remote Node over `steve_node_wire::testkit::pair()`
//! (never touches `~/.steve*`, port `8440`, or any production service).

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use axum::body::{Body, to_bytes};
use axum::extract::ConnectInfo;
use axum::http::{Method, Request, header};
use serde_json::{Value, json};
use steve_hub::api::AppState;
use steve_hub::bus::Bus;
use steve_hub::config::Config;
use steve_hub::nodes::NodeService;
use steve_hub::nodes::upgrade::Upgrades;
use steve_node_api::testkit::FakeNode;
use steve_node_api::*;
use steve_node_wire::{Conn, ConnOptions, Identity, NodeServer, ServeHub, identity};
use steve_store::{NewBot, Store, WS};
use tower::ServiceExt as _;

const TEST_REMOTE_PROBE_TIMEOUT: Duration = Duration::from_millis(200);
const BOUNDED_RESPONSE_CEILING: Duration = Duration::from_millis(1_500);
const NORMAL_REQUEST_BUDGET: Duration = Duration::from_millis(500);
const WS_HEARTBEAT_INTERVAL: Duration = Duration::from_millis(50);
const WS_DEAD_AFTER: Duration = Duration::from_millis(250);
const CONCURRENT_PERSONAS_REQUESTS: usize = 8;

/// Wraps [`FakeNode`] and hangs `probe` / `probe_build` indefinitely while armed, modeling a
/// remote Node whose WebSocket transport has gone half-open / unresponsive.
struct HangingNode {
    base: Arc<FakeNode>,
    hang: AtomicBool,
    probe_entries: tokio::sync::watch::Sender<u64>,
    build_entries: tokio::sync::watch::Sender<u64>,
}

impl HangingNode {
    fn new(base: Arc<FakeNode>) -> Arc<Self> {
        let (probe_entries, _) = tokio::sync::watch::channel(0);
        let (build_entries, _) = tokio::sync::watch::channel(0);
        Arc::new(Self {
            base,
            hang: AtomicBool::new(false),
            probe_entries,
            build_entries,
        })
    }

    fn set_hang(&self, hang: bool) {
        self.hang.store(hang, Ordering::SeqCst);
    }

    fn subscribe_probe_entered(&self) -> (tokio::sync::watch::Receiver<u64>, u64) {
        let rx = self.probe_entries.subscribe();
        let seen = *rx.borrow();
        (rx, seen)
    }
}

impl Node for HangingNode {
    fn id(&self) -> &NodeId {
        self.base.id()
    }
}

#[async_trait]
impl SessionExecutor for HangingNode {
    async fn open_session(&self, c: Command<OpenSession>) -> ApiResult<Receipt> {
        self.base.open_session(c).await
    }
    async fn configure_session(&self, c: Command<ConfigureSession>) -> ApiResult<Receipt> {
        self.base.configure_session(c).await
    }
    async fn start_turn(&self, c: Command<TurnSpec>) -> ApiResult<Receipt> {
        self.base.start_turn(c).await
    }
    async fn session(&self, id: SessionId) -> ApiResult<SessionView> {
        self.base.session(id).await
    }
    async fn release_session(&self, c: Command<SessionId>) -> ApiResult<Receipt> {
        self.base.release_session(c).await
    }
}

#[async_trait]
impl JobExecutor for HangingNode {
    async fn start_job(&self, c: Command<JobSpec>) -> ApiResult<Receipt> {
        self.base.start_job(c).await
    }
}

#[async_trait]
impl ExecutionControl for HangingNode {
    async fn operation(&self, id: OperationId) -> ApiResult<Receipt> {
        self.base.operation(id).await
    }
    async fn cancel(&self, c: Command<Cancel>) -> ApiResult<Receipt> {
        self.base.cancel(c).await
    }
    async fn abandon(&self, c: Command<Abandon>) -> ApiResult<Receipt> {
        self.base.abandon(c).await
    }
    async fn recover(&self, c: Command<Recover>) -> ApiResult<Receipt> {
        self.base.recover(c).await
    }
    async fn resolve_permission(&self, c: Command<PermissionResolution>) -> ApiResult<Receipt> {
        self.base.resolve_permission(c).await
    }
    async fn snapshot(&self, page: PageRequest) -> ApiResult<Snapshot> {
        self.base.snapshot(page).await
    }
    async fn streams(&self) -> ApiResult<Vec<StreamHead>> {
        self.base.streams().await
    }
    async fn replay(&self, from: Watermark, max_bytes: u32) -> ApiResult<EventBatch> {
        self.base.replay(from, max_bytes).await
    }
    async fn acknowledge(&self, ack: EventAck) -> ApiResult<()> {
        self.base.acknowledge(ack).await
    }
}

#[async_trait]
impl WorkspaceExecutor for HangingNode {
    async fn prepare_workspace(&self, c: Command<Prepare>) -> ApiResult<Receipt> {
        self.base.prepare_workspace(c).await
    }
    async fn workspace(&self, w: WorkspaceRef) -> ApiResult<WorkspaceView> {
        self.base.workspace(w).await
    }
    async fn tidy_workspace(&self, c: Command<Tidy>) -> ApiResult<Receipt> {
        self.base.tidy_workspace(c).await
    }
    async fn git_facts(&self, q: GitQuery) -> ApiResult<GitFacts> {
        self.base.git_facts(q).await
    }
    async fn git_apply(&self, c: Command<GitApply>) -> ApiResult<Receipt> {
        self.base.git_apply(c).await
    }
    async fn exec(&self, c: Command<ExecSpec>) -> ApiResult<Receipt> {
        self.base.exec(c).await
    }
    async fn list_dir(&self, path: PathRef, page: PageRequest) -> ApiResult<Page<FileInfo>> {
        self.base.list_dir(path, page).await
    }
    async fn list_root(&self, at: RootPath, page: PageRequest) -> ApiResult<Page<FileInfo>> {
        self.base.list_root(at, page).await
    }
    async fn read_file(&self, q: FileRead) -> ApiResult<ReadChunk> {
        self.base.read_file(q).await
    }
    async fn scan(&self, c: Command<ScanSpec>) -> ApiResult<Receipt> {
        self.base.scan(c).await
    }
    async fn scan_page(&self, scan: OperationId, page: PageRequest) -> ApiResult<ScanPage> {
        self.base.scan_page(scan, page).await
    }
}

#[async_trait]
impl Discovery for HangingNode {
    async fn history(&self, page: PageRequest) -> ApiResult<Page<HistoryEntry>> {
        self.base.history(page).await
    }
    async fn import_history(&self, c: Command<HistoryImport>) -> ApiResult<Receipt> {
        self.base.import_history(c).await
    }
    async fn import_page(&self, import: OperationId, page: PageRequest) -> ApiResult<ImportedPage> {
        self.base.import_page(import, page).await
    }
    async fn locate(&self, source: HistoryRef) -> ApiResult<HistoryLocation> {
        self.base.locate(source).await
    }
    async fn set_session_capacity(&self, sessions: u32) -> ApiResult<()> {
        self.base.set_session_capacity(sessions).await
    }

    async fn probe(&self, fresh: bool) -> ApiResult<Capabilities> {
        if self.hang.load(Ordering::SeqCst) {
            self.probe_entries.send_modify(|count| *count += 1);
            std::future::pending::<()>().await;
        }
        self.base.probe(fresh).await
    }

    async fn probe_build(&self) -> ApiResult<upgrade_v1::ProbeBuildResponse> {
        if self.hang.load(Ordering::SeqCst) {
            self.build_entries.send_modify(|count| *count += 1);
            std::future::pending::<()>().await;
        }
        self.base.probe_build().await
    }
}

fn ready_claude_cap(version: &str, model: &str) -> HarnessCapability {
    serde_json::from_value(json!({
        "name": "claude-code",
        "version": version,
        "sessions": true,
        "jobs": false,
        "models": [model],
        "resume": true,
        "cancel": true,
        "permissions": true,
        "images": false,
        "enforcement": [],
        "adapter": {
            "title": "Claude Code",
            "status": "ready",
            "version": "adapter-1",
            "execution_modes": ["ask"],
            "session": {
                "modes": ["ask"],
                "models": [{ "id": model }],
                "default_model": model
            }
        },
        "setup": { "state": "ready", "components": [], "can_install": false }
    }))
    .expect("ready harness capability")
}

async fn send_req_raw(
    app: &axum::Router,
    peer_port: u16,
    cookie: Option<&str>,
    method: &str,
    path: &str,
    body: Option<Value>,
) -> (u16, axum::http::HeaderMap, Value) {
    let mut b = Request::builder()
        .method(Method::from_bytes(method.as_bytes()).expect("method"))
        .uri(path)
        .header(header::HOST, format!("127.0.0.1:{peer_port}"));
    if let Some(c) = cookie {
        b = b.header(header::COOKIE, c);
    }
    let body = if let Some(v) = body {
        b = b.header(header::CONTENT_TYPE, "application/json");
        Body::from(serde_json::to_vec(&v).expect("json body"))
    } else {
        Body::empty()
    };
    let mut req = b.body(body).expect("request");
    req.extensions_mut()
        .insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], peer_port))));
    let resp = app.clone().oneshot(req).await.expect("oneshot");
    let status = resp.status().as_u16();
    let headers = resp.headers().clone();
    let bytes = to_bytes(resp.into_body(), 4 * 1024 * 1024)
        .await
        .expect("read body");
    let text = String::from_utf8_lossy(&bytes);
    (
        status,
        headers,
        serde_json::from_str(&text).unwrap_or_else(|_| Value::String(text.into_owned())),
    )
}

struct TestHub {
    _home: tempfile::TempDir,
    _projection: Option<steve_runtime::jobs::Task>,
    _hub_conn: Arc<Conn>,
    _node_conn: Arc<Conn>,
    port: u16,
    app: axum::Router,
    cookie: String,
    store: Store,
    svc: Arc<NodeService>,
    upgrades: Arc<Upgrades>,
    bot_id: String,
    remote_id: String,
    hanging: Arc<HangingNode>,
}

impl TestHub {
    async fn boot(port: u16, start_projection: bool) -> Self {
        steve_modules::net::forbid_in_this_process();
        assert_ne!(port, 8440);

        let home = tempfile::tempdir().expect("tmp");
        let h = home.path().to_path_buf();
        let mut vars: HashMap<String, String> = HashMap::new();
        for (k, v) in [
            ("HOME", h.display().to_string()),
            ("STEVE_HOME", h.join("steve").display().to_string()),
            ("STEVE_PORT", port.to_string()),
            ("STEVE_LOCAL_NODE_PORT", "0".into()),
            ("STEVE_HOST", "127.0.0.1".into()),
            ("STEVE_PUBLIC_URL", format!("http://127.0.0.1:{port}")),
            ("STEVE_DEV_LOGIN", "1".into()),
            ("STEVE_REPO", "/nonexistent".into()),
            ("STEVE_VAULT_KEYSTORE", "file".into()),
            ("STEVE_FORBID_REAL_HOSTS", "1".into()),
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
        let w = steve_hub::wire::wire_with(&cfg, &bus, Arc::new(get)).expect("wire");
        let store = w.modules.as_ref().expect("modules").store.clone();
        let svc = w.nodes.clone().expect("remote nodes enabled");

        let st = AppState::new(cfg.clone(), w.backend, w.domain, bus)
            .with_nodes(Some(svc.clone()))
            .with_node(w.node)
            .with_modules(w.modules)
            .with_history(w.history)
            .with_workspaces(Some(w.workspaces));
        st.runtimes.set_harnesses(w.harnesses);

        st.node_harnesses
            .set_remote_probe_timeout(TEST_REMOTE_PROBE_TIMEOUT);
        st.runtimes
            .set_remote_probe_timeout(TEST_REMOTE_PROBE_TIMEOUT);
        let upgrades = svc.upgrades.get().expect("upgrades").clone();
        upgrades.set_probe_timeout(TEST_REMOTE_PROBE_TIMEOUT);

        let b = st.backend.clone();
        tokio::task::spawn_blocking(move || b.ensure_workspace())
            .await
            .expect("join")
            .expect("ensure workspace");
        st.domain.seed().await.expect("seed");
        let projection = if start_projection {
            st.projection.as_ref().and_then(|p| p.start())
        } else {
            None
        };
        let app = steve_hub::app::app(st.clone(), w.auth, w.mcp, w.module_routes, w.root_routes);

        let (status, headers, body) =
            send_req_raw(&app, port, None, "GET", "/auth/dev", None).await;
        assert!(
            status == 200 || status == 302 || status == 303,
            "dev login failed: {status} {body}"
        );
        let cookie = headers
            .get_all(header::SET_COOKIE)
            .iter()
            .filter_map(|v| v.to_str().ok())
            .find(|c| c.starts_with("steve_session="))
            .map(|c| c.split(';').next().unwrap_or_default().to_string())
            .expect("session cookie");

        let owner_id = store
            .access()
            .owner()
            .expect("owner")
            .expect("owner exists")
            .id;
        let bot = store
            .bots()
            .create(
                WS,
                &NewBot {
                    name: "Ops Bot".into(),
                    harness: "claude-code".into(),
                    model: Some("fixture/model".into()),
                    perm_mode: Some("ask".into()),
                    ..Default::default()
                },
                &owner_id,
            )
            .expect("create bot")
            .expect("bot row");

        let (status, _, pair_code) = send_req_raw(
            &app,
            port,
            Some(&cookie),
            "POST",
            "/api/nodes/pairings",
            Some(json!({})),
        )
        .await;
        assert_eq!(status, 200, "{pair_code}");
        let code = pair_code["code"].as_str().expect("pairing code");
        let node_key = Identity::generate().expect("node identity");
        let pk = node_key.public();
        let sig = node_key.sign(&identity::pair_message(code, &pk));
        let (status, _, claimed) = send_req_raw(
            &app,
            port,
            None,
            "POST",
            "/node/pair",
            Some(json!({
                "code": code,
                "pubkey": hex::encode(pk),
                "name": "Remote Worker",
                "sig": hex::encode(sig),
            })),
        )
        .await;
        assert_eq!(status, 200, "{claimed}");
        let remote_id_str = claimed["node_id"].as_str().expect("node_id").to_string();
        let remote_id = NodeId::new(remote_id_str.clone()).expect("valid node id");
        let (status, _, confirmed) = send_req_raw(
            &app,
            port,
            Some(&cookie),
            "POST",
            &format!("/api/nodes/{remote_id_str}/confirm"),
            Some(json!({})),
        )
        .await;
        assert_eq!(status, 200, "{confirmed}");

        let fake_remote = FakeNode::new(remote_id_str.as_str());
        fake_remote.set_harnesses(vec![ready_claude_cap("remote-1.0", "fixture/model")]);
        fake_remote.set_upgradable(true);
        fake_remote.set_build(Some(BuildIdentity {
            version: "0.23.0".into(),
            commit: "a".repeat(40),
            target: "aarch64-apple-darwin".into(),
        }));
        let hanging = HangingNode::new(fake_remote);

        let (hub_end, node_end) = steve_node_wire::testkit::pair();
        let hub_server = Arc::new(ServeHub {
            sink: svc.fleet.sink_for(&remote_id),
            tools: svc.fleet.tools_for(&remote_id),
            files: Some(svc.fleet.files_for(&remote_id)),
            secrets: svc.secrets.get().map(|s| s.for_node(remote_id.clone())),
        });
        let hub_conn = Conn::spawn(
            hub_end.sink,
            hub_end.stream,
            1,
            hub_server,
            ConnOptions {
                side: "h",
                ..Default::default()
            },
        );
        let node_conn = Conn::spawn(
            node_end.sink,
            node_end.stream,
            1,
            NodeServer::new(hanging.clone()),
            ConnOptions {
                side: "n",
                ..Default::default()
            },
        );
        assert!(
            svc.registry
                .install(remote_id.as_str(), 1, hub_conn.clone())
        );
        assert!(svc.fleet.remote(&remote_id).attach(hub_conn.clone(), false));
        svc.fleet.linked(&remote_id, PROTOCOL);

        Self {
            _home: home,
            _projection: projection,
            _hub_conn: hub_conn,
            _node_conn: node_conn,
            port,
            app,
            cookie,
            store,
            svc,
            upgrades,
            bot_id: bot.id,
            remote_id: remote_id_str,
            hanging,
        }
    }

    async fn call(&self, method: &str, path: &str, body: Option<Value>) -> (u16, Value) {
        let (status, _, value) =
            send_req_raw(&self.app, self.port, Some(&self.cookie), method, path, body).await;
        (status, value)
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn hanging_remote_node_link_stays_bounded_marks_stale_and_records_probe_metrics() {
    steve_hub::metrics::install();
    let hub = TestHub::boot(18804, false).await;

    // ── Phase 1: healthy remote Node populates fresh caches ──
    let (status, personas_seed) = hub.call("GET", "/api/personas", None).await;
    assert_eq!(status, 200, "{personas_seed}");
    assert!(!personas_seed.as_array().expect("personas").is_empty());

    let (status, fresh_harnesses) = hub
        .call(
            "GET",
            &format!("/api/node-harnesses/{}?fresh=1", hub.remote_id),
            None,
        )
        .await;
    assert_eq!(status, 200, "{fresh_harnesses}");
    assert_eq!(fresh_harnesses["report"]["state"], "reported");
    assert_eq!(fresh_harnesses["report"]["stale"], false);
    let harness_checked_at = fresh_harnesses["report"]["checked_at"]
        .as_i64()
        .expect("harness checked_at");

    let (status, fresh_models) = hub
        .call(
            "GET",
            "/api/system/models?harness=claude-code&fresh=1",
            None,
        )
        .await;
    assert_eq!(status, 200, "{fresh_models}");

    let (status, candidates_ok) = hub
        .call(
            "GET",
            &format!("/api/bots/{}/execution-nodes", hub.bot_id),
            None,
        )
        .await;
    assert_eq!(status, 200, "{candidates_ok}");
    let remote_cand_ok = candidates_ok["candidates"]
        .as_array()
        .expect("candidates")
        .iter()
        .find(|c| c["id"] == hub.remote_id)
        .expect("remote candidate");
    assert_eq!(remote_cand_ok["state"], "candidate");
    assert_eq!(remote_cand_ok["stale"], false);
    let candidate_checked_at = remote_cand_ok["checked_at"]
        .as_i64()
        .expect("candidate checked_at");

    let seen = hub.upgrades.look(&hub.remote_id).await.expect("build seen");
    assert_eq!(
        seen.build.as_ref().map(|b| b.version.as_str()),
        Some("0.23.0")
    );
    let _ = hub
        .svc
        .removals
        .get()
        .expect("removals")
        .look(&hub.remote_id)
        .await;
    let (status, nodes_ok) = hub.call("GET", "/api/nodes", None).await;
    assert_eq!(status, 200, "{nodes_ok}");
    let remote_node_ok = nodes_ok["nodes"]
        .as_array()
        .expect("nodes")
        .iter()
        .find(|n| n["node_id"] == hub.remote_id)
        .expect("remote node row");
    assert_eq!(remote_node_ok["upgrade"]["stale"], false);
    let build_checked_at = remote_node_ok["upgrade"]["checked_at"]
        .as_i64()
        .expect("build checked_at");

    // ── Phase 2: remote Node link hangs indefinitely on `probe` and `probe_build` ──
    hub.hanging.set_hang(true);
    let (mut probe_entered, probe_entries_before) = hub.hanging.subscribe_probe_entered();

    let app_for_harness = hub.app.clone();
    let port_for_harness = hub.port;
    let cookie_for_harness = hub.cookie.clone();
    let remote_for_harness = hub.remote_id.clone();
    let mut harness_req = tokio::spawn(async move {
        let started = Instant::now();
        let (status, _, body) = send_req_raw(
            &app_for_harness,
            port_for_harness,
            Some(&cookie_for_harness),
            "GET",
            &format!("/api/node-harnesses/{remote_for_harness}?fresh=1"),
            None,
        )
        .await;
        (started.elapsed(), status, body)
    });
    let upgrades_for_build = hub.upgrades.clone();
    let remote_for_build = hub.remote_id.clone();
    let build_req = tokio::spawn(async move {
        let started = Instant::now();
        let res = upgrades_for_build.look(&remote_for_build).await;
        (started.elapsed(), res)
    });

    tokio::select! {
        biased;
        res = probe_entered.wait_for(|&count| count > probe_entries_before) => {
            res.expect("probe entry watch channel stays open");
        }
        early = &mut harness_req => {
            panic!("harness refresh completed before entering hanging probe: {early:?}");
        }
    }

    let tx_before_personas = hub.store.write_tx_count();
    let personas_start = Instant::now();
    let (status, personas_while_hanging) = tokio::time::timeout(
        BOUNDED_RESPONSE_CEILING,
        hub.call("GET", "/api/personas", None),
    )
    .await
    .expect("GET /api/personas must return within timeout while remote Node hangs");
    assert_eq!(status, 200, "{personas_while_hanging}");
    assert!(
        personas_start.elapsed() < BOUNDED_RESPONSE_CEILING,
        "GET /api/personas took {:?}",
        personas_start.elapsed()
    );
    assert_eq!(
        hub.store.write_tx_count(),
        tx_before_personas,
        "steady-state GET /api/personas must execute 0 SQLite write transactions"
    );

    let (harness_elapsed, status, stale_harnesses) =
        tokio::time::timeout(BOUNDED_RESPONSE_CEILING, harness_req)
            .await
            .expect("harness refresh must return within bounded timeout")
            .expect("harness task join");
    assert_eq!(status, 200, "{stale_harnesses}");
    assert!(
        harness_elapsed < BOUNDED_RESPONSE_CEILING,
        "remote harness refresh took {harness_elapsed:?}"
    );
    assert_eq!(stale_harnesses["report"]["state"], "failed");
    assert_eq!(stale_harnesses["report"]["stale"], true);
    assert_eq!(stale_harnesses["report"]["checked_at"], harness_checked_at);
    assert_eq!(
        stale_harnesses["report"]["harnesses"][0]["version"],
        "remote-1.0"
    );
    assert!(
        stale_harnesses["report"]["error"]
            .as_str()
            .unwrap_or_default()
            .contains("timed out")
    );

    let (build_elapsed, build_res) = tokio::time::timeout(BOUNDED_RESPONSE_CEILING, build_req)
        .await
        .expect("build probe must return within bounded timeout")
        .expect("build task join");
    assert!(build_res.is_none());
    assert!(
        build_elapsed < BOUNDED_RESPONSE_CEILING,
        "remote build probe took {build_elapsed:?}"
    );
    let (status, nodes_stale) = hub.call("GET", "/api/nodes", None).await;
    assert_eq!(status, 200, "{nodes_stale}");
    let remote_node_stale = nodes_stale["nodes"]
        .as_array()
        .expect("nodes")
        .iter()
        .find(|n| n["node_id"] == hub.remote_id)
        .expect("remote node row");
    assert_eq!(remote_node_stale["upgrade"]["stale"], true);
    assert_eq!(remote_node_stale["upgrade"]["checked_at"], build_checked_at);
    assert_eq!(remote_node_stale["upgrade"]["build"]["version"], "0.23.0");

    let models_start = Instant::now();
    let (status, models_after_timeout) = tokio::time::timeout(
        BOUNDED_RESPONSE_CEILING,
        hub.call(
            "GET",
            "/api/system/models?harness=claude-code&fresh=1",
            None,
        ),
    )
    .await
    .expect("GET /api/system/models?fresh=1 must return within bounded timeout");
    assert_eq!(status, 200, "{models_after_timeout}");
    assert!(
        models_start.elapsed() < BOUNDED_RESPONSE_CEILING,
        "GET /api/system/models?fresh=1 took {:?}",
        models_start.elapsed()
    );

    let (status, candidates_stale) = hub
        .call(
            "GET",
            &format!("/api/bots/{}/execution-nodes", hub.bot_id),
            None,
        )
        .await;
    assert_eq!(status, 200, "{candidates_stale}");
    let remote_cand_stale = candidates_stale["candidates"]
        .as_array()
        .expect("candidates")
        .iter()
        .find(|c| c["id"] == hub.remote_id)
        .expect("remote candidate");
    assert_eq!(remote_cand_stale["state"], "pending");
    assert_eq!(remote_cand_stale["stale"], true);
    assert_eq!(remote_cand_stale["checked_at"], candidate_checked_at);

    let rendered = steve_hub::metrics::render().expect("prometheus metrics rendered");
    for kind in ["build", "harness", "runtime"] {
        for outcome in ["ok", "timeout"] {
            let has_counter = rendered.lines().any(|line| {
                line.starts_with("steve_node_probes_total{")
                    && line.contains(&format!("node=\"{}\"", hub.remote_id))
                    && line.contains(&format!("kind=\"{kind}\""))
                    && line.contains(&format!("outcome=\"{outcome}\""))
            });
            assert!(
                has_counter,
                "expected steve_node_probes_total for node={} kind={kind} outcome={outcome}\n{rendered}",
                hub.remote_id
            );
            let has_histogram = rendered.lines().any(|line| {
                line.starts_with("steve_node_probe_seconds_count{")
                    && line.contains(&format!("node=\"{}\"", hub.remote_id))
                    && line.contains(&format!("kind=\"{kind}\""))
                    && line.contains(&format!("outcome=\"{outcome}\""))
            });
            assert!(
                has_histogram,
                "expected steve_node_probe_seconds_count for node={} kind={kind} outcome={outcome}\n{rendered}",
                hub.remote_id
            );
        }
    }
    assert!(
        rendered.lines().any(|line| {
            line.starts_with("steve_node_probes_total{")
                && line.contains(&format!("node=\"{}\"", hub.remote_id))
                && line.contains("kind=\"removal\"")
                && line.contains("outcome=\"ok\"")
        }),
        "expected removal probe counter for node={}\n{rendered}",
        hub.remote_id
    );
    assert!(
        rendered.lines().any(|line| {
            line.starts_with("steve_node_probe_seconds_count{")
                && line.contains(&format!("node=\"{}\"", hub.remote_id))
                && line.contains("kind=\"removal\"")
                && line.contains("outcome=\"ok\"")
        }),
        "expected removal probe histogram for node={}\n{rendered}",
        hub.remote_id
    );

    // ── Phase 3: revoking the Node cleans up every per-Node probe metric series ──
    hub.svc.revoked(&hub.remote_id).await;
    let rendered_after_revoke = steve_hub::metrics::render().expect("prometheus metrics rendered");
    let node_tag = format!("node=\"{}\"", hub.remote_id);
    assert!(
        !rendered_after_revoke.lines().any(|line| {
            (line.starts_with("steve_node_probes_total{")
                || line.starts_with("steve_node_probe_seconds"))
                && line.contains(&node_tag)
        }),
        "revoking node={} must remove all steve_node_probe* series from /metrics\n{rendered_after_revoke}",
        hub.remote_id
    );
}

/// Acceptance test for #922 runtime starvation:
/// Runs with only 2 Tokio worker threads, N=8 concurrent `/api/personas` requests, a hanging
/// remote Node link, AND active SQLite writer lock contention longer than the WebSocket heartbeat
/// timeout. `/api/personas`, `/api/snapshot`, and WebSocket heartbeats must all stay within budget.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_personas_with_hanging_node_keeps_snapshot_and_ws_heartbeat_within_budget() {
    let hub = TestHub::boot(18805, true).await;

    // Seed default persona and warm up the projection so `/api/snapshot` serves live 200 responses.
    let (status, seeded) = hub.call("GET", "/api/personas", None).await;
    assert_eq!(status, 200, "{seeded}");
    let (status, snap0) = hub.call("GET", "/api/snapshot", None).await;
    assert_eq!(status, 200, "{snap0}");
    let _ = hub
        .call(
            "GET",
            &format!("/api/node-harnesses/{}?fresh=1", hub.remote_id),
            None,
        )
        .await;
    let _ = hub.upgrades.look(&hub.remote_id).await;

    // Start a real WebSocket-framed heartbeat connection with a tight dead_after budget (250 ms),
    // mirroring IM/Node WebSocket heartbeats that drop if Hub Tokio workers stall.
    let (hb_a_end, hb_b_end) = steve_node_wire::testkit::pair();
    let peer_node = FakeNode::new("n_hb");
    let hb_opts_a = ConnOptions {
        heartbeat: WS_HEARTBEAT_INTERVAL,
        dead_after: WS_DEAD_AFTER,
        side: "h",
        ..Default::default()
    };
    let hb_opts_b = ConnOptions {
        heartbeat: WS_HEARTBEAT_INTERVAL,
        dead_after: WS_DEAD_AFTER,
        side: "n",
        ..Default::default()
    };
    let hb_peer_id = NodeId::new("n_hb").expect("id");
    let hb_server = Arc::new(ServeHub {
        sink: hub.svc.fleet.sink_for(&hb_peer_id),
        tools: hub.svc.fleet.tools_for(&hb_peer_id),
        files: Some(hub.svc.fleet.files_for(&hb_peer_id)),
        secrets: None,
    });
    let ws_a = Conn::spawn(hb_a_end.sink, hb_a_end.stream, 1, hb_server, hb_opts_a);
    let ws_b = Conn::spawn(
        hb_b_end.sink,
        hb_b_end.stream,
        1,
        NodeServer::new(peer_node),
        hb_opts_b,
    );

    // Track runtime timer responsiveness alongside the WebSocket heartbeat frames.
    let stop_hb = Arc::new(AtomicBool::new(false));
    let stop_hb_task = stop_hb.clone();
    let hb_monitor = tokio::spawn(async move {
        let mut interval = tokio::time::interval(WS_HEARTBEAT_INTERVAL);
        interval.tick().await;
        let mut last = Instant::now();
        let mut ticks = 0usize;
        let mut max_gap = Duration::ZERO;
        while !stop_hb_task.load(Ordering::Relaxed) {
            interval.tick().await;
            let gap = last.elapsed();
            if gap > max_gap {
                max_gap = gap;
            }
            last = Instant::now();
            ticks += 1;
        }
        (ticks, max_gap)
    });

    // Arm the remote Node to hang and launch hanging remote probes.
    hub.hanging.set_hang(true);
    let (mut probe_entered, probe_entries_before) = hub.hanging.subscribe_probe_entered();
    let mut hanging_harness = {
        let (app, port, cookie, remote) = (
            hub.app.clone(),
            hub.port,
            hub.cookie.clone(),
            hub.remote_id.clone(),
        );
        tokio::spawn(async move {
            send_req_raw(
                &app,
                port,
                Some(&cookie),
                "GET",
                &format!("/api/node-harnesses/{remote}?fresh=1"),
                None,
            )
            .await
        })
    };
    let hanging_build = {
        let (upgrades, remote) = (hub.upgrades.clone(), hub.remote_id.clone());
        tokio::spawn(async move { upgrades.look(&remote).await })
    };
    tokio::select! {
        biased;
        res = probe_entered.wait_for(|&count| count > probe_entries_before) => {
            res.expect("probe entry watch channel stays open");
        }
        early = &mut hanging_harness => {
            panic!("harness refresh completed before entering hanging probe: {early:?}");
        }
    }

    // Hold the SQLite writer lock for 500 ms (2x WS_DEAD_AFTER) on a separate OS thread.
    // If `/api/personas` acquired `Store::writer` on async worker threads (as in 0.23.0), both
    // Tokio workers would freeze immediately, causing `/api/snapshot` to fail and `ws_a`/`ws_b`
    // to close with `DEAD`.
    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let store_holder = hub.store.clone();
    let writer_holder = std::thread::spawn(move || {
        store_holder
            .write(|_| {
                let _ = entered_tx.send(());
                let _ = release_rx.recv();
                Ok::<_, steve_store::StoreError>(())
            })
            .expect("writer holder");
    });
    entered_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("writer lock acquired");

    let hold_start = Instant::now();

    // Fire N=8 concurrent `/api/personas` requests + concurrent `/api/channels` + `/api/spaces`.
    let mut persona_tasks = Vec::with_capacity(CONCURRENT_PERSONAS_REQUESTS);
    for _ in 0..CONCURRENT_PERSONAS_REQUESTS {
        let (app, port, cookie) = (hub.app.clone(), hub.port, hub.cookie.clone());
        persona_tasks.push(tokio::spawn(async move {
            let t0 = Instant::now();
            let (status, _, body) =
                send_req_raw(&app, port, Some(&cookie), "GET", "/api/personas", None).await;
            (t0.elapsed(), status, body)
        }));
    }
    let channels_task = {
        let (app, port, cookie) = (hub.app.clone(), hub.port, hub.cookie.clone());
        tokio::spawn(async move {
            let t0 = Instant::now();
            let (status, _, body) =
                send_req_raw(&app, port, Some(&cookie), "GET", "/api/channels", None).await;
            (t0.elapsed(), status, body)
        })
    };
    let spaces_task = {
        let (app, port, cookie) = (hub.app.clone(), hub.port, hub.cookie.clone());
        tokio::spawn(async move {
            let t0 = Instant::now();
            let (status, _, body) =
                send_req_raw(&app, port, Some(&cookie), "GET", "/api/spaces", None).await;
            (t0.elapsed(), status, body)
        })
    };

    // Repeatedly poll `/api/snapshot` across the entire 500 ms writer-lock + hanging-node window.
    let mut snapshot_ok = 0usize;
    while hold_start.elapsed() < Duration::from_millis(500) {
        let t0 = Instant::now();
        let (status, snap) = tokio::time::timeout(
            NORMAL_REQUEST_BUDGET,
            hub.call("GET", "/api/snapshot", None),
        )
        .await
        .expect("/api/snapshot must stay within normal budget");
        assert_eq!(status, 200, "unexpected /api/snapshot failure: {snap}");
        assert!(
            t0.elapsed() < NORMAL_REQUEST_BUDGET,
            "/api/snapshot took {:?}",
            t0.elapsed()
        );
        snapshot_ok += 1;
        tokio::time::sleep(Duration::from_millis(60)).await;
    }
    assert!(snapshot_ok >= 4, "expected repeated /api/snapshot polls");

    for task in persona_tasks {
        let (elapsed, status, body) = tokio::time::timeout(NORMAL_REQUEST_BUDGET, task)
            .await
            .expect("concurrent /api/personas must finish within budget")
            .expect("personas join");
        assert_eq!(status, 200, "{body}");
        assert!(
            elapsed < NORMAL_REQUEST_BUDGET,
            "concurrent /api/personas took {elapsed:?}"
        );
    }
    let (ch_elapsed, ch_status, ch_body) =
        tokio::time::timeout(NORMAL_REQUEST_BUDGET, channels_task)
            .await
            .expect("/api/channels must finish within budget")
            .expect("channels join");
    assert_eq!(ch_status, 200, "{ch_body}");
    assert!(ch_elapsed < NORMAL_REQUEST_BUDGET);

    let (sp_elapsed, sp_status, sp_body) = tokio::time::timeout(NORMAL_REQUEST_BUDGET, spaces_task)
        .await
        .expect("/api/spaces must finish within budget")
        .expect("spaces join");
    assert_eq!(sp_status, 200, "{sp_body}");
    assert!(sp_elapsed < NORMAL_REQUEST_BUDGET);

    // Release the writer lock and verify WebSocket heartbeats never stalled or dropped.
    let _ = release_tx.send(());
    writer_holder.join().expect("writer holder join");

    stop_hb.store(true, Ordering::Relaxed);
    let (hb_ticks, hb_max_gap) = hb_monitor.await.expect("hb monitor join");
    assert!(
        hb_ticks >= 6,
        "expected >= 6 heartbeat ticks, got {hb_ticks}"
    );
    assert!(
        hb_max_gap < WS_DEAD_AFTER,
        "heartbeat stalled for {hb_max_gap:?} (budget {WS_DEAD_AFTER:?})"
    );
    assert!(
        !ws_a.is_closed() && !ws_b.is_closed(),
        "WebSocket heartbeat connection dropped during concurrent /api/personas + hanging Node"
    );

    // Hanging remote probes must also finish cleanly within their bounded deadline and mark stale.
    let (harness_status, _, harness_body) =
        tokio::time::timeout(BOUNDED_RESPONSE_CEILING, hanging_harness)
            .await
            .expect("hanging harness probe timed out")
            .expect("hanging harness join");
    assert_eq!(harness_status, 200, "{harness_body}");
    assert_eq!(harness_body["report"]["stale"], true);

    let build_res = tokio::time::timeout(BOUNDED_RESPONSE_CEILING, hanging_build)
        .await
        .expect("hanging build probe timed out")
        .expect("hanging build join");
    assert!(build_res.is_none());
    let (status, nodes_stale) = hub.call("GET", "/api/nodes", None).await;
    assert_eq!(status, 200, "{nodes_stale}");
    let row = nodes_stale["nodes"]
        .as_array()
        .expect("nodes")
        .iter()
        .find(|n| n["node_id"] == hub.remote_id)
        .expect("remote node row");
    assert_eq!(row["upgrade"]["stale"], true);
}
