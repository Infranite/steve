//! Dual-side integration tests (trigger + dedupe + Bot non-duplication + auto-recovery +
//! owner-authz & safety reverse tests) for B-24 unified deterministic health watch.

use std::collections::{BTreeSet, HashMap};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::{Body, to_bytes};
use axum::extract::ConnectInfo;
use axum::http::{Method, Request, header};
use serde_json::{Value, json};
use steve_hub::api::AppState;
use steve_hub::bus::Bus;
use steve_hub::config::Config;
use steve_hub::health_watch::{
    HealthWatch, HealthWatchConfig, HealthWatchDeps, HostInspector, HostVolumeSample,
    NodeHealthInput, OrphanInspectContext, OrphanObservation, RECLAIM_ACTOR_HEALTH_WATCH,
    ReclaimAttempt, SystemHostInspector, evaluate,
};
use steve_runtime::Clock;
use steve_runtime::process::{
    OwnedProcessKind, OwnedProcessRecord, OwnedProcessRegistry, OwnedProcessState,
    OwnedServiceUnit, REHEARSAL_LEASES_SUBDIR, start_time,
};
use steve_store::account_rows::NewAccount;
use steve_store::channel_message_repo::{ingress, outbound};
use steve_store::channel_spaces;
use steve_store::health_watch as hw_store;
use steve_store::testkit::stats::seed_active_node;
use steve_store::{
    Accounts, ConnRow, Connections, Contacts, DecisionRows, HealthState, Members, NewParty,
    NewSession, Store, UserRows, WS,
};
use steve_types::{
    DecisionPrompt, DecisionStatus, HealthAlertDetail, HealthCredentialProblem,
    HealthOrphanDisposition, HealthOrphanKind, HealthReclaimOutcome, HealthReclaimReason,
    HealthSeverity,
};
use tower::ServiceExt as _;
use zeroize::Zeroizing;

const LOOPBACK_PEER: ([u8; 4], u16) = ([127, 0, 0, 1], 18799);
const GIB: u64 = 1024 * 1024 * 1024;
const HOUR_MS: i64 = 3_600_000;
const MIN_MS: i64 = 60_000;

/// Deterministic manual clock for dual-side trigger and recovery testing.
struct FakeClock {
    now_ms: Mutex<i64>,
}

impl FakeClock {
    fn new(start_ms: i64) -> Self {
        Self {
            now_ms: Mutex::new(start_ms),
        }
    }
    fn advance(&self, delta_ms: i64) {
        *self.now_ms.lock().unwrap() += delta_ms;
    }
}

impl Clock for FakeClock {
    fn now(&self) -> i64 {
        *self.now_ms.lock().unwrap()
    }
    fn sleep(&self, d: Duration) -> std::pin::Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        Box::pin(tokio::time::sleep(d))
    }
}

/// Deterministic host inspector double so tests control volume space and orphan targets cleanly.
struct FakeInspector {
    volumes: Mutex<Vec<HostVolumeSample>>,
    orphans: Mutex<Vec<OrphanObservation>>,
    reclaim_calls: Mutex<u32>,
    reclaimed_labels: Mutex<Vec<String>>,
}

impl FakeInspector {
    fn healthy() -> Self {
        Self {
            volumes: Mutex::new(vec![HostVolumeSample {
                volume_id: "dev:100".into(),
                mount_display: "/tmp/steve-test".into(),
                free_bytes: 200 * GIB,
                total_bytes: 500 * GIB,
            }]),
            orphans: Mutex::new(Vec::new()),
            reclaim_calls: Mutex::new(0),
            reclaimed_labels: Mutex::new(Vec::new()),
        }
    }
    fn set_volumes(&self, v: Vec<HostVolumeSample>) {
        *self.volumes.lock().unwrap() = v;
    }
    fn set_orphans(&self, o: Vec<OrphanObservation>) {
        *self.orphans.lock().unwrap() = o;
    }
    fn reclaim_calls(&self) -> u32 {
        *self.reclaim_calls.lock().unwrap()
    }
    fn reclaimed_labels(&self) -> Vec<String> {
        self.reclaimed_labels.lock().unwrap().clone()
    }
}

impl HostInspector for FakeInspector {
    fn inspect_volumes(&self) -> Vec<HostVolumeSample> {
        self.volumes.lock().unwrap().clone()
    }
    fn inspect_orphans(&self, _ctx: &OrphanInspectContext) -> Vec<OrphanObservation> {
        self.orphans.lock().unwrap().clone()
    }
    fn reclaim_owned_orphans(&self, _ctx: &OrphanInspectContext) -> Vec<ReclaimAttempt> {
        *self.reclaim_calls.lock().unwrap() += 1;
        let mut guard = self.orphans.lock().unwrap();
        let mut remaining = Vec::new();
        let mut attempts = Vec::new();
        for obs in guard.drain(..) {
            if obs.steve_owned {
                self.reclaimed_labels
                    .lock()
                    .unwrap()
                    .push(obs.label.clone());
                attempts.push(ReclaimAttempt { obs, error: None });
            } else {
                // Non-Steve processes are NEVER touched.
                remaining.push(obs);
            }
        }
        *guard = remaining;
        attempts
    }
}

struct TestHub {
    _home: tempfile::TempDir,
    app: axum::Router,
    owner_cookie: String,
    member_cookie: String,
    ws_owner_non_instance_cookie: String,
    store: Store,
    core: steve_core::Core,
    vault: steve_modules::vault::Vault,
    hw: Arc<HealthWatch>,
    clock: Arc<FakeClock>,
    inspector: Arc<FakeInspector>,
    session: steve_store::Session,
}

async fn req(
    app: &axum::Router,
    cookie: Option<&str>,
    method: &str,
    path: &str,
    body: Option<Value>,
) -> (u16, axum::http::HeaderMap, String) {
    let mut b = Request::builder()
        .method(Method::from_bytes(method.as_bytes()).unwrap())
        .uri(path)
        .header(header::HOST, "127.0.0.1:18799");
    if let Some(c) = cookie {
        b = b.header(header::COOKIE, c);
    }
    let req_body = if let Some(json_val) = body {
        b = b.header(header::CONTENT_TYPE, "application/json");
        Body::from(serde_json::to_vec(&json_val).unwrap())
    } else {
        Body::empty()
    };
    let mut req = b.body(req_body).unwrap();
    req.extensions_mut()
        .insert(ConnectInfo(SocketAddr::from(LOOPBACK_PEER)));
    let resp = app.clone().oneshot(req).await.unwrap();
    let status = resp.status().as_u16();
    let headers = resp.headers().clone();
    let bytes = to_bytes(resp.into_body(), 4 * 1024 * 1024).await.unwrap();
    (
        status,
        headers,
        String::from_utf8_lossy(&bytes).into_owned(),
    )
}

async fn setup_hub(start_ms: i64) -> TestHub {
    steve_modules::net::forbid_in_this_process();
    let home = tempfile::tempdir().unwrap();
    let h = home.path().to_path_buf();
    let mut env = HashMap::<String, String>::new();
    env.insert("HOME".into(), h.display().to_string());
    env.insert("STEVE_HOME".into(), h.join("steve").display().to_string());
    env.insert("STEVE_NO_RESUME".into(), "1".into());
    env.insert("STEVE_DEV_LOGIN".into(), "1".into());
    env.insert("STEVE_FORBID_REAL_HOSTS".into(), "1".into());
    env.insert("STEVE_BACKUP".into(), "off".into());
    env.insert("STEVE_VAULT_KEYSTORE".into(), "file".into());
    let env_map = Arc::new(env);
    let vars: steve_hub::wire::Vars = Arc::new({
        let m = env_map.clone();
        move |k| m.get(k).cloned()
    });
    let cfg = Arc::new(Config::from_vars(|k| vars(k)).unwrap());
    for d in [&cfg.data_dir, &cfg.worktrees, &cfg.scratch] {
        std::fs::create_dir_all(d).unwrap();
    }
    let caches = Arc::new(steve_runtime::cache::Caches::new(cfg.cache));
    let bus = Bus::new(caches);
    let asm = steve_hub::Assembly::builtin();
    let w = steve_hub::wire::wire_assembly(&cfg, &bus, vars, &asm).unwrap();

    let clock = Arc::new(FakeClock::new(start_ms));
    let inspector = Arc::new(FakeInspector::healthy());
    let modules = w.modules.clone().unwrap();
    let store = modules.store.clone();
    let vault = w.domain.plugins.vault();

    let hw = Arc::new(HealthWatch::new(HealthWatchDeps {
        store: store.clone(),
        cfg: HealthWatchConfig::with_disk(cfg.disk),
        home: cfg.home.clone(),
        data_dir: cfg.data_dir.clone(),
        hub_version: "0.23.0".into(),
        nodes: w.nodes.clone(),
        plugins: Some(w.domain.plugins.clone()),
        lifecycle: w.lifecycle.clone(),
        channels: Some(w.seams.channels.clone()),
        vault: Some(vault.clone()),
        inspector: inspector.clone(),
        clock: clock.clone(),
    }));

    let core = w.domain.core.clone();
    let st = AppState::new(cfg.clone(), w.backend, w.domain, bus)
        .with_oidc(w.oidc.clone())
        .with_nodes(w.nodes)
        .with_node(w.node)
        .with_modules(w.modules)
        .with_history(w.history)
        .with_workspaces(Some(w.workspaces))
        .with_health_watch(Some(hw.clone()));

    let app = steve_hub::app::app(st.clone(), w.auth, w.mcp, w.module_routes, w.root_routes);

    // Seed workspace and sign in the default instance+workspace owner via dev auth.
    st.backend.ensure_workspace().unwrap();
    st.domain.seed().await.unwrap();
    let (status, headers, body) = req(&app, None, "GET", "/auth/dev", None).await;
    assert!(
        status == 200 || status == 302 || status == 303,
        "dev auth failed: {status} {body}"
    );
    let owner_cookie = headers
        .get_all(header::SET_COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .find(|c| c.starts_with("steve_session="))
        .map(|s| s.split(';').next().unwrap_or_default().to_owned())
        .expect("owner session cookie");

    // Create two extra users for authz reverse tests:
    // 1. Plain workspace member (user.role = "member", member.role = "member")
    // 2. Workspace owner who is NOT instance owner (user.role = "member", member.role = "owner")
    store
        .write::<_, steve_store::StoreError>(|w| {
            UserRows(w).insert("u_member", WS, "sub_member", "Member", "member", start_ms)?;
            UserRows(w).insert(
                "u_ws_owner",
                WS,
                "sub_ws_owner",
                "WsOwner",
                "member",
                start_ms,
            )?;
            Members::new(w).add(WS, "u_member", "member", start_ms)?;
            Members::new(w).add(WS, "u_ws_owner", "owner", start_ms)?;
            Ok(())
        })
        .unwrap();
    store
        .auth_sessions()
        .create("u_member", "tok_member_test", 24 * HOUR_MS)
        .unwrap();
    store
        .auth_sessions()
        .create("u_ws_owner", "tok_ws_owner_test", 24 * HOUR_MS)
        .unwrap();
    let member_cookie = "steve_session=tok_member_test".to_owned();
    let ws_owner_non_instance_cookie = "steve_session=tok_ws_owner_test".to_owned();

    // Seed a Bot session for deterministic Bot duplicate suppression tests.
    let session = store
        .sessions()
        .create(&NewSession {
            workspace_id: WS.into(),
            bot_id: None,
            item_id: None,
            harness: "claude".into(),
            cwd: home.path().display().to_string(),
            title: "health-watch-test".into(),
            token: "tok_bot_health_watch".into(),
            ..Default::default()
        })
        .unwrap();

    // Initialize system vault for real encrypted empty-secret credential tests.
    let _ = vault.init(WS, "owner");

    TestHub {
        _home: home,
        app,
        owner_cookie,
        member_cookie,
        ws_owner_non_instance_cookie,
        store,
        core,
        vault,
        hw,
        clock,
        inspector,
        session,
    }
}

#[allow(clippy::too_many_arguments)]
fn seed_channel_connection(
    store: &Store,
    conn_id: &str,
    name: &str,
    adapter: &str,
    status: &str,
    auth: &str,
    credential_item: Option<&str>,
    enabled_at: i64,
    last_error: &str,
) -> String {
    let ext = format!("ext_{conn_id}");
    store
        .write::<_, steve_store::StoreError>(|w| {
            let party = Contacts::new(w).insert(WS, &NewParty::new("contact", name, "owner"))?;
            let account = Accounts(w).insert(
                WS,
                &NewAccount {
                    system_id: "feishu".into(),
                    family: "im".into(),
                    party_id: party.id,
                    kind: "bot".into(),
                    handle: format!("bot_{conn_id}"),
                    handle_display: name.into(),
                    display_name: name.into(),
                    verified: true,
                    confidence: 1.0,
                    source: "test".into(),
                    source_label: "test".into(),
                },
            )?;
            let health = HealthState {
                last_error: last_error.into(),
                ..Default::default()
            };
            let caps = if adapter == "github_app" {
                vec!["repo.read".into()]
            } else {
                vec!["msg.receive".into(), "msg.send".into()]
            };
            Connections(w).insert(&ConnRow {
                id: conn_id.into(),
                workspace_id: WS.into(),
                account_id: account.id,
                adapter: adapter.into(),
                auth: auth.into(),
                granted_scopes: vec![],
                caps,
                disabled_caps: vec![],
                credential_item: credential_item.map(str::to_owned),
                status: status.into(),
                health,
                config: json!({}),
                last_sync: Some(enabled_at),
                created_by: "owner".into(),
                revision: 1,
                created: enabled_at,
                updated: enabled_at,
            })?;
            channel_spaces::registration::create(
                w,
                &channel_spaces::registration::Space {
                    ws: WS,
                    system: "feishu",
                    connection: conn_id,
                    kind: "group",
                    external: &ext,
                    name: &format!("Group {name}"),
                    member_count: 3,
                    bot_count: Some(1),
                    membership_verified_conn: Some(conn_id),
                    has_external: false,
                    disclosure: "internal",
                    participation_mode: steve_types::ParticipationMode::Active,
                    platform: Some("feishu"),
                    now: enabled_at,
                },
            )?;
            let spaces = channel_spaces::rows::by_chat(w, WS, &ext)?;
            Ok(spaces[0].id.clone())
        })
        .unwrap()
}

fn open_alerts(store: &Store) -> Vec<steve_store::Decision> {
    store.read(|r| hw_store::open_health_alerts(r, WS)).unwrap()
}

fn open_notices_count(store: &Store, causal_key: Option<&str>) -> usize {
    store
        .read(|r| steve_store::thread::list_notices(r, WS, 100))
        .unwrap()
        .into_iter()
        .filter(|n| n.closed_at.is_none())
        .filter(|n| causal_key.is_none_or(|k| n.causal_key.as_deref() == Some(k)))
        .count()
}

fn insert_inbound_msg(
    store: &Store,
    space_id: &str,
    conn_id: &str,
    created: i64,
    history: Option<&str>,
) {
    let empty_arr = json!([]);
    let ext_id = format!("ext_in_{}_{}", created, history.unwrap_or("live"));
    store
        .write::<_, steve_store::StoreError>(|w| {
            ingress::insert(
                w,
                &ingress::NewInbound {
                    ws: WS,
                    space_id,
                    external_id: &ext_id,
                    thread_key: None,
                    reply_to: None,
                    root_id: None,
                    sender_account_id: None,
                    sender_party_id: None,
                    text: "hello",
                    attachments: &empty_arr,
                    mentions: &empty_arr,
                    created,
                    content_key: None,
                    fallback_from: Some(conn_id),
                    history,
                    seen_by: 0,
                },
            )?;
            Ok(())
        })
        .unwrap();
}

fn insert_outbound_msg(store: &Store, space_id: &str, status: &str, created: i64) {
    let id = format!("cm_out_{status}_{created}");
    store
        .write::<_, steve_store::StoreError>(|w| {
            outbound::insert(
                w,
                &outbound::NewMessage {
                    id: &id,
                    ws: WS,
                    space: space_id,
                    thread: None,
                    reply_to: None,
                    account: None,
                    persona: None,
                    on_behalf: "none",
                    text: Some("card"),
                    status,
                    created,
                },
            )?;
            Ok(())
        })
        .unwrap();
}

/// Class ①: Channel inbound silence vs disconnected — trigger, in-place upgrade, dedupe,
/// Bot duplicate suppression, and auto-recovery on live inbound message.
#[tokio::test]
async fn class1_channel_inbound_silent_and_disconnected_trigger_dedupe_and_recover() {
    let t0 = 1_765_000_000_000_i64;
    let hub = setup_hub(t0).await;
    let space_id = seed_channel_connection(
        &hub.store,
        "con_feishu_1",
        "Feishu Bot",
        "feishu_app",
        "ok",
        "none",
        None,
        t0 - 48 * HOUR_MS,
        "",
    );

    // Backfilled history message MUST NOT reset live inbound silence.
    insert_inbound_msg(
        &hub.store,
        &space_id,
        "con_feishu_1",
        t0 - HOUR_MS,
        Some("backfill"),
    );
    // Last real inbound was 30h ago (> 24h threshold).
    insert_inbound_msg(
        &hub.store,
        &space_id,
        "con_feishu_1",
        t0 - 30 * HOUR_MS,
        None,
    );

    // 1. Trigger connected-but-silent alert.
    hub.hw.sweep(false).await.unwrap();
    let alerts = open_alerts(&hub.store);
    assert_eq!(alerts.len(), 1);
    let card_id = alerts[0].id.clone();
    assert_eq!(alerts[0].subject_id, "channel_inbound:con_feishu_1");
    assert!(matches!(
        alerts[0].question_template,
        Some(DecisionPrompt::HealthAlert(ref p))
            if matches!(p.detail, HealthAlertDetail::ChannelInboundSilent { silent_hours: 30, .. })
    ));
    assert_eq!(
        open_notices_count(
            &hub.store,
            Some("health_alert:channel_inbound:con_feishu_1")
        ),
        1
    );

    // 2. Second sweep dedupes cleanly (still 1 card).
    hub.hw.sweep(false).await.unwrap();
    assert_eq!(open_alerts(&hub.store).len(), 1);
    assert_eq!(open_alerts(&hub.store)[0].id, card_id);

    // 3. Bot attempting to open a duplicate card for this fault is deterministically suppressed.
    let bot_err = hub
        .core
        .tool_ask_with_health_key(
            &hub.session,
            "Feishu has not received messages",
            &["Check".into()],
            None,
            None,
            Some("channel_inbound:con_feishu_1"),
        )
        .unwrap_err();
    assert!(
        bot_err
            .to_string()
            .contains("already_tracked_by_hub_health_watch"),
        "expected deterministic suppression, got: {bot_err}"
    );
    assert_eq!(
        hub.store
            .read(|r| DecisionRows(r).open_for(WS, "question", &hub.session.id))
            .unwrap(),
        None,
        "Bot must not create a duplicate question card"
    );

    // 4. Connection flips to `error` -> updates the SAME card in place to ChannelDisconnected.
    hub.store
        .write::<_, steve_store::StoreError>(|w| {
            Connections(w).set_health(
                "con_feishu_1",
                "error",
                &HealthState {
                    last_error: "ws handshake timeout".into(),
                    ..Default::default()
                },
                t0,
            )
        })
        .unwrap();
    hub.hw.sweep(false).await.unwrap();
    let alerts = open_alerts(&hub.store);
    assert_eq!(alerts.len(), 1);
    assert_eq!(alerts[0].id, card_id);
    assert!(matches!(
        alerts[0].question_template,
        Some(DecisionPrompt::HealthAlert(ref p))
            if p.severity == HealthSeverity::Critical
                && matches!(p.detail, HealthAlertDetail::ChannelDisconnected { .. })
    ));

    // 5. Connection recovers to `ok` AND receives a fresh live inbound message -> auto-closes card + notice.
    hub.store
        .write::<_, steve_store::StoreError>(|w| {
            Connections(w).set_health("con_feishu_1", "ok", &HealthState::default(), t0)
        })
        .unwrap();
    insert_inbound_msg(&hub.store, &space_id, "con_feishu_1", t0 - 5 * MIN_MS, None);
    hub.hw.sweep(false).await.unwrap();

    assert!(
        open_alerts(&hub.store).is_empty(),
        "card must auto-close on recovery"
    );
    let settled = hub
        .store
        .read(|r| DecisionRows(r).get(&card_id))
        .unwrap()
        .unwrap();
    assert_eq!(settled.status, DecisionStatus::Superseded);
    // 956-R2-S3: resolving an already-settled (non-Open) health alert MUST return 409 both
    // with no revision and when passing the settled card's own revision.
    let (c_settled_no_rev, _, _) = req(
        &hub.app,
        Some(&hub.owner_cookie),
        "POST",
        &format!("/api/decisions/{card_id}"),
        Some(json!({ "choice": "recheck", "text": "" })),
    )
    .await;
    assert_eq!(c_settled_no_rev, 409);
    let (c_settled_with_rev, _, _) = req(
        &hub.app,
        Some(&hub.owner_cookie),
        "POST",
        &format!("/api/decisions/{card_id}"),
        Some(json!({ "choice": "recheck", "text": "", "revision": settled.revision })),
    )
    .await;
    assert_eq!(c_settled_with_rev, 409);
    assert_eq!(
        open_notices_count(
            &hub.store,
            Some("health_alert:channel_inbound:con_feishu_1")
        ),
        0,
        "synced notice must auto-close on recovery"
    );

    // 6. Pure evaluator check: `status = ok` with `runtime_running = Some(false)` raises
    // `ChannelDisconnected { status: "supervisor_stopped" }`, distinct from connected-but-silent.
    let rows = hub
        .store
        .read(|r| hw_store::channel_inbound_watermarks(r, WS))
        .unwrap();
    let sup_down = evaluate::evaluate_channel_inbound(
        &[steve_hub::health_watch::ChannelInboundInput {
            row: rows[0].clone(),
            runtime_running: Some(false),
            has_credential_fault: false,
        }],
        &HealthWatchConfig::default(),
        t0,
    );
    assert_eq!(sup_down.len(), 1);
    assert!(matches!(
        sup_down[0].detail,
        HealthAlertDetail::ChannelDisconnected { ref status, .. } if status == "supervisor_stopped"
    ));
}

/// Class ②: Outbound consecutive failures — threshold, in-place increment, Bot suppression,
/// and auto-recovery after 1 successful send.
#[tokio::test]
async fn class2_channel_outbound_consecutive_failures_trigger_and_recover() {
    let t0 = 1_765_000_000_000_i64;
    let hub = setup_hub(t0).await;
    let space_id = seed_channel_connection(
        &hub.store,
        "con_feishu_out",
        "Feishu Out",
        "feishu_app",
        "ok",
        "none",
        None,
        t0 - HOUR_MS,
        "",
    );
    // Keep inbound fresh so only Class ② fires.
    insert_inbound_msg(&hub.store, &space_id, "con_feishu_out", t0 - MIN_MS, None);

    // 2 failures (< 3 threshold) -> no alert.
    insert_outbound_msg(&hub.store, &space_id, "failed", t0 - 20 * MIN_MS);
    insert_outbound_msg(&hub.store, &space_id, "unknown", t0 - 15 * MIN_MS);
    hub.hw.sweep(false).await.unwrap();
    assert!(open_alerts(&hub.store).is_empty());

    // 3rd consecutive failure -> triggers alert.
    insert_outbound_msg(&hub.store, &space_id, "failed", t0 - 10 * MIN_MS);
    hub.hw.sweep(false).await.unwrap();
    let alerts = open_alerts(&hub.store);
    assert_eq!(alerts.len(), 1);
    let card_id = alerts[0].id.clone();
    assert!(matches!(
        alerts[0].question_template,
        Some(DecisionPrompt::HealthAlert(ref p))
            if matches!(p.detail, HealthAlertDetail::ChannelOutboundFailures { consecutive_failures: 3, .. })
    ));

    // 4th failure updates same card in place (still 1 card).
    insert_outbound_msg(&hub.store, &space_id, "failed", t0 - 5 * MIN_MS);
    hub.hw.sweep(false).await.unwrap();
    let alerts = open_alerts(&hub.store);
    assert_eq!(alerts.len(), 1);
    assert_eq!(alerts[0].id, card_id);
    assert!(matches!(
        alerts[0].question_template,
        Some(DecisionPrompt::HealthAlert(ref p))
            if matches!(p.detail, HealthAlertDetail::ChannelOutboundFailures { consecutive_failures: 4, .. })
    ));

    // Bot duplicate `steve_request_approval` suppressed deterministically.
    let err = hub
        .core
        .tool_request_approval_with_health_key(
            &hub.session,
            "Fix outbound",
            "Cards failing",
            Some("channel_outbound"),
        )
        .unwrap_err();
    assert!(
        err.to_string()
            .contains("already_tracked_by_hub_health_watch")
    );

    // 1 successful send resets trailing streak -> auto-recovery closes card & notice.
    insert_outbound_msg(&hub.store, &space_id, "sent", t0 - MIN_MS);
    hub.hw.sweep(false).await.unwrap();
    assert!(open_alerts(&hub.store).is_empty());
    assert_eq!(
        open_notices_count(
            &hub.store,
            Some("health_alert:channel_outbound:con_feishu_out")
        ),
        0
    );
}

/// Class ③: Per-volume disk low watermark + floor upgrade + hysteresis + legacy notice cleanup
/// + dismiss suppression (worsening & recurrence reopen).
#[tokio::test]
async fn class3_disk_per_volume_hysteresis_legacy_notice_cleanup_and_dismiss_rules() {
    let t0 = 1_765_000_000_000_i64;
    let hub = setup_hub(t0).await;

    // Seed a pre-B-24 legacy disk notice with causal_key = NULL.
    steve_store::notify::post_coded(
        &hub.store,
        WS,
        "disk",
        steve_store::notify::NoticeClass::info(None),
        "legacy disk low",
        "hub.notice.disk_low",
        &json!({ "free": "30 GB", "low": "40 GB", "floor": "10 GB" }),
    )
    .unwrap();

    // Two distinct volumes: vol_a low (30 GiB), vol_b healthy (120 GiB).
    hub.inspector.set_volumes(vec![
        HostVolumeSample {
            volume_id: "dev:1".into(),
            mount_display: "/srv/data".into(),
            free_bytes: 30 * GIB,
            total_bytes: 500 * GIB,
        },
        HostVolumeSample {
            volume_id: "dev:2".into(),
            mount_display: "/srv/backup".into(),
            free_bytes: 120 * GIB,
            total_bytes: 500 * GIB,
        },
    ]);

    hub.hw.sweep(false).await.unwrap();
    let alerts = open_alerts(&hub.store);
    assert_eq!(alerts.len(), 1);
    let card_id = alerts[0].id.clone();
    assert_eq!(alerts[0].subject_id, "disk_low:local:dev:1");
    assert!(alerts[0].options.contains(&"reclaim_disk".to_owned()));

    // Owner dismisses the warning card -> next sweep does NOT re-spam while still warning.
    let (st_code, _, body) = req(
        &hub.app,
        Some(&hub.owner_cookie),
        "POST",
        &format!("/api/decisions/{card_id}"),
        Some(json!({ "choice": "dismiss", "text": "", "revision": alerts[0].revision })),
    )
    .await;
    assert_eq!(st_code, 200, "dismiss failed: {body}");
    hub.hw.sweep(false).await.unwrap();
    assert!(
        open_alerts(&hub.store).is_empty(),
        "dismissed warning should stay suppressed"
    );

    // Disk worsens below floor (6 GiB < 10 GiB) -> fingerprint changed -> opens fresh Critical card!
    hub.inspector.set_volumes(vec![HostVolumeSample {
        volume_id: "dev:1".into(),
        mount_display: "/srv/data".into(),
        free_bytes: 6 * GIB,
        total_bytes: 500 * GIB,
    }]);
    hub.hw.sweep(false).await.unwrap();
    let alerts = open_alerts(&hub.store);
    assert_eq!(alerts.len(), 1);
    let crit_id = alerts[0].id.clone();
    assert_ne!(crit_id, card_id);
    assert!(matches!(
        alerts[0].question_template,
        Some(DecisionPrompt::HealthAlert(ref p))
            if p.severity == HealthSeverity::Critical
                && matches!(p.detail, HealthAlertDetail::DiskLow { below_floor: true, .. })
    ));

    // Bot duplicate suppressed by class code `disk_low`.
    assert!(
        hub.core
            .tool_ask_with_health_key(
                &hub.session,
                "Disk full",
                &["OK".into()],
                None,
                None,
                Some("disk_low")
            )
            .is_err()
    );

    // Hysteresis: 41 GiB is >= 40 GiB low, but < 42 GiB recovery line -> card stays open!
    hub.inspector.set_volumes(vec![HostVolumeSample {
        volume_id: "dev:1".into(),
        mount_display: "/srv/data".into(),
        free_bytes: 41 * GIB,
        total_bytes: 500 * GIB,
    }]);
    hub.hw.sweep(false).await.unwrap();
    assert_eq!(open_alerts(&hub.store).len(), 1);

    // Full recovery (45 GiB >= 42 GiB): auto-closes card, synced notice, AND legacy disk notice!
    hub.inspector.set_volumes(vec![HostVolumeSample {
        volume_id: "dev:1".into(),
        mount_display: "/srv/data".into(),
        free_bytes: 45 * GIB,
        total_bytes: 500 * GIB,
    }]);
    hub.hw.sweep(false).await.unwrap();
    assert!(open_alerts(&hub.store).is_empty());
    assert_eq!(
        open_notices_count(&hub.store, None),
        0,
        "all disk notices including legacy must close"
    );
}

/// Class ④: Node offline (clamped by hub_started_at) and Node outdated (grace + upgrade_only).
#[tokio::test]
async fn class4_node_offline_and_outdated_trigger_and_recover() {
    let t0 = 1_765_000_000_000_i64;
    let hub = setup_hub(t0).await;
    seed_active_node(&hub.store, "node_rem", "owner", "Linux-Build").unwrap();

    // Right at boot (t0): even though node isn't linked, clamped by hub_started_at -> 0 alerts.
    hub.hw.sweep(false).await.unwrap();
    assert!(open_alerts(&hub.store).is_empty());

    // Advance 20 min (> 15 min threshold) -> node_offline card opens!
    hub.clock.advance(20 * MIN_MS);
    hub.hw.sweep(false).await.unwrap();
    let alerts = open_alerts(&hub.store);
    assert_eq!(alerts.len(), 1);
    assert_eq!(alerts[0].subject_id, "node_offline:node_rem");

    // Bot duplicate suppressed.
    assert!(
        hub.core
            .tool_ask_with_health_key(
                &hub.session,
                "Node offline",
                &["OK".into()],
                None,
                None,
                Some("node_offline")
            )
            .is_err()
    );

    // Revoking node clears the offline alert automatically.
    hub.store
        .write::<_, steve_store::StoreError>(|w| {
            steve_store::nodes::revoke(w, "node_rem", "owner", t0 + 21 * MIN_MS)?;
            Ok(())
        })
        .unwrap();
    hub.hw.sweep(false).await.unwrap();
    assert!(open_alerts(&hub.store).is_empty());

    // Pure evaluator verification for NodeOutdated (grace window vs immediate upgrade_only + recovery).
    let cfg = HealthWatchConfig::default();
    let node_behind = NodeHealthInput {
        node_id: "node_mac".into(),
        node_name: "Mac-Mini".into(),
        local: false,
        linked: true,
        upgrade_only: false,
        last_seen: Some(t0),
        created: t0,
        reported_version: Some("0.21.0".into()),
        version_outdated: true,
        outdated_since: Some(t0),
    };
    assert!(
        evaluate::evaluate_nodes(&[node_behind.clone()], "0.23.0", t0, &cfg, t0 + 10 * MIN_MS)
            .is_empty()
    );
    let outdated =
        evaluate::evaluate_nodes(&[node_behind.clone()], "0.23.0", t0, &cfg, t0 + 35 * MIN_MS);
    assert_eq!(outdated.len(), 1);
    assert_eq!(outdated[0].severity, HealthSeverity::Warning);

    let mut proto_old = node_behind.clone();
    proto_old.upgrade_only = true;
    let crit = evaluate::evaluate_nodes(&[proto_old], "0.23.0", t0, &cfg, t0);
    assert_eq!(crit.len(), 1);
    assert_eq!(crit[0].severity, HealthSeverity::Critical);

    let mut updated = node_behind;
    updated.reported_version = Some("0.23.0".into());
    updated.version_outdated = false;
    assert!(evaluate::evaluate_nodes(&[updated], "0.23.0", t0, &cfg, t0 + 40 * MIN_MS).is_empty());
}

/// Class ⑤: Steve-owned residual process groups & rehearsal LaunchAgents are automatically
/// reclaimed with durable UI audit trails (who/what/why), while non-Steve processes are strictly
/// untouched and surfaced only as notify-only alerts with auto-recovery.
#[tokio::test]
async fn class5_orphans_auto_reclaim_audit_trail_and_foreign_untouched() {
    let t0 = 1_765_000_000_000_i64;
    let hub = setup_hub(t0).await;

    // 1. Seed Steve-owned leftovers: a closed-item test server PGID, a rehearsal Hub PGID, and a
    // rehearsal LaunchAgent. Sweep MUST auto-reclaim all 3 without opening an orphan alert card,
    // and MUST record durable UI audit trails (who / what / why) in both `thread_notices` and
    // `GET /api/system/health-watch` `recent_reclaims`.
    hub.inspector.set_orphans(vec![
        OrphanObservation {
            kind: HealthOrphanKind::Process,
            steve_owned: true,
            reason: HealthReclaimReason::ClosedItemProcess,
            item_id: Some("it_closed_108".into()),
            label: "pgid:41202".into(),
            detail: "node vite --port 4173".into(),
            pid: Some(41202),
            pgid: Some(41202),
            leader_started: Some(1_000),
            record_id: Some("node-sess1-41202".into()),
            is_rehearsal_lease: false,
            lease_owner_pid: None,
            lease_owner_started: None,
            unit_path: None,
            age_secs: 900,
        },
        OrphanObservation {
            kind: HealthOrphanKind::Process,
            steve_owned: true,
            reason: HealthReclaimReason::RehearsalProcess,
            item_id: None,
            label: "pgid:41209".into(),
            detail: "steve-hub --home /tmp/steve-rehearsal-01".into(),
            pid: Some(41209),
            pgid: Some(41209),
            leader_started: Some(2_000),
            record_id: Some("rehearsal-01".into()),
            is_rehearsal_lease: true,
            lease_owner_pid: Some(99999),
            lease_owner_started: Some(1),
            unit_path: None,
            age_secs: 1800,
        },
        OrphanObservation {
            kind: HealthOrphanKind::LaunchAgent,
            steve_owned: true,
            reason: HealthReclaimReason::RehearsalLaunchAgent,
            item_id: None,
            label: "io.github.infranite.steve-rehearsal-01".into(),
            detail: "io.github.infranite.steve-rehearsal-01.plist".into(),
            pid: None,
            pgid: None,
            leader_started: None,
            record_id: Some("rehearsal-01".into()),
            is_rehearsal_lease: true,
            lease_owner_pid: Some(99999),
            lease_owner_started: Some(1),
            unit_path: None,
            age_secs: 3600,
        },
    ]);

    let snap = hub.hw.sweep(true).await.unwrap();
    assert_eq!(hub.inspector.reclaim_calls(), 1);
    assert_eq!(hub.inspector.reclaimed_labels().len(), 3);
    assert!(
        open_alerts(&hub.store).is_empty(),
        "clean auto-reclaim of Steve leftovers should not leave an open alert card"
    );
    assert_eq!(snap.recent_reclaims.len(), 3);
    assert!(
        snap.recent_reclaims
            .iter()
            .all(|r| r.actor == RECLAIM_ACTOR_HEALTH_WATCH
                && r.outcome == HealthReclaimOutcome::Reclaimed)
    );
    let closed_rec = snap
        .recent_reclaims
        .iter()
        .find(|r| r.reason == HealthReclaimReason::ClosedItemProcess)
        .expect("closed-item reclaim record");
    assert_eq!(closed_rec.item_id.as_deref(), Some("it_closed_108"));
    assert_eq!(closed_rec.pgid, Some(41202));
    assert!(closed_rec.target.contains("node vite"));

    // Verify durable UI notices were posted for all 3 reclaims (who/what/why, never closed).
    let reclaim_notices: Vec<(String, Option<String>, Option<String>)> = hub
        .store
        .read(|r| {
            let rows = steve_store::thread::list_notices(r, WS, 50)?;
            Ok::<_, steve_store::StoreError>(
                rows.into_iter()
                    .filter(|n| n.kind == "health_reclaim" && n.closed_at.is_none())
                    .map(|n| {
                        let rendered = steve_hub::notify::render_notice(
                            n.code.as_deref(),
                            n.params.as_ref(),
                            &n.text,
                        );
                        (rendered, n.code, n.item_id)
                    })
                    .collect(),
            )
        })
        .unwrap();
    assert_eq!(
        reclaim_notices.len(),
        3,
        "every reclaim must leave a UI notice"
    );
    let closed_notice = reclaim_notices
        .iter()
        .find(|(_, code, _)| code.as_deref() == Some("hub.health.reclaimed_closed_item"))
        .expect("closed item reclaim UI notice");
    assert_eq!(closed_notice.2.as_deref(), Some("it_closed_108"));
    assert!(closed_notice.0.contains("41202"));
    assert!(closed_notice.0.contains("it_closed_108"));

    // Verify GET /api/system/health-watch exposes `recent_reclaims` read-only.
    let (code, _, body) = req(
        &hub.app,
        Some(&hub.owner_cookie),
        "GET",
        "/api/system/health-watch",
        None,
    )
    .await;
    assert_eq!(code, 200);
    let v: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["recent_reclaims"].as_array().unwrap().len(), 3);

    // 2. Non-Steve / foreign process: NEVER touched (reclaim_calls stays 1), opens notify-only card
    // with NO kill button (`options == ["recheck", "dismiss"]`).
    hub.inspector.set_orphans(vec![OrphanObservation {
        kind: HealthOrphanKind::Process,
        steve_owned: false,
        reason: HealthReclaimReason::ForeignProcess,
        item_id: Some("it_closed_108".into()),
        label: "pid:52104".into(),
        detail: "python3 -m http.server 8099".into(),
        pid: Some(52104),
        pgid: Some(52001),
        leader_started: None,
        record_id: None,
        is_rehearsal_lease: false,
        lease_owner_pid: None,
        lease_owner_started: None,
        unit_path: None,
        age_secs: 600,
    }]);

    hub.hw.sweep(true).await.unwrap();
    assert_eq!(
        hub.inspector.reclaim_calls(),
        1,
        "non-Steve process MUST NEVER trigger reclaim"
    );
    let alerts = open_alerts(&hub.store);
    assert_eq!(alerts.len(), 1);
    let card = alerts[0].clone();
    assert_eq!(card.subject_id, "orphan_resources:local");
    assert_eq!(card.options, vec!["recheck", "dismiss"]);
    assert!(matches!(
        card.question_template,
        Some(DecisionPrompt::HealthAlert(ref p))
            if matches!(
                p.detail,
                HealthAlertDetail::OrphanResources { ref items, .. }
                    if items.len() == 1
                        && items[0].disposition == HealthOrphanDisposition::NonSteveUntouched
                        && items[0].pgid == Some(52001)
            )
    ));

    // Delegated approval MUST fail closed (`SkipUnsupported`) on health_alert.
    assert!(matches!(
        steve_core::delegated_approval::classify_decision(&card),
        steve_core::delegated_approval::CandidateClassification::SkipUnsupported(_)
    ));

    // Legacy `clean_orphans` choice is rejected (400), and non-owner gets 403 on `recheck`.
    let (code, _, _) = req(
        &hub.app,
        Some(&hub.owner_cookie),
        "POST",
        &format!("/api/decisions/{}", card.id),
        Some(json!({ "choice": "clean_orphans", "text": "", "revision": card.revision })),
    )
    .await;
    assert_eq!(code, 400);
    let (code, _, _) = req(
        &hub.app,
        Some(&hub.member_cookie),
        "POST",
        &format!("/api/decisions/{}", card.id),
        Some(json!({ "choice": "recheck", "text": "", "revision": card.revision })),
    )
    .await;
    assert_eq!(code, 403);

    // Reverse authz test on `reclaim_disk`: workspace owner who is NOT instance owner gets 403.
    hub.inspector.set_volumes(vec![HostVolumeSample {
        volume_id: "dev:100".into(),
        mount_display: "/tmp/steve-test".into(),
        free_bytes: 20 * GIB,
        total_bytes: 500 * GIB,
    }]);
    hub.hw.sweep(false).await.unwrap();
    let disk_card = open_alerts(&hub.store)
        .into_iter()
        .find(|d| d.subject_id == "disk_low:local:dev:100")
        .expect("disk alert card");
    let (code, _, _) = req(
        &hub.app,
        Some(&hub.ws_owner_non_instance_cookie),
        "POST",
        &format!("/api/decisions/{}", disk_card.id),
        Some(json!({ "choice": "reclaim_disk", "text": "", "revision": disk_card.revision })),
    )
    .await;
    assert_eq!(code, 403);

    // 3. When the non-Steve process exits externally, the notify-only card & synced alert notice
    // auto-recover while the earlier auto-reclaim UI audit notices remain intact.
    hub.inspector.set_orphans(vec![]);
    hub.hw.sweep(true).await.unwrap();
    assert!(
        !open_alerts(&hub.store)
            .iter()
            .any(|d| d.subject_id == "orphan_resources:local")
    );
    assert_eq!(
        open_notices_count(&hub.store, Some("health_alert:orphan_resources:local")),
        0
    );

    // 4. Real store test for structured session/item lifecycle lookup (`session_item_lifecycles`
    // and `closed_item_ids`): only ended sessions belonging to closed/archived items qualify.
    let closed_item = hub
        .store
        .items()
        .create(
            WS,
            &steve_store::NewItem {
                title: "Closed task".into(),
                goal: String::new(),
                bot_id: String::new(),
                project_id: None,
                kind: None,
                phase: Some(steve_types::ItemPhase::Closed),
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
        .unwrap();
    let open_item = hub
        .store
        .items()
        .create(
            WS,
            &steve_store::NewItem {
                title: "Open task".into(),
                goal: String::new(),
                bot_id: String::new(),
                project_id: None,
                kind: None,
                phase: Some(steve_types::ItemPhase::Active),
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
        .unwrap();
    let s_closed = hub
        .store
        .sessions()
        .create(&NewSession {
            workspace_id: WS.into(),
            item_id: Some(closed_item.id.clone()),
            harness: "claude".into(),
            title: "closed-sess".into(),
            ..Default::default()
        })
        .unwrap();
    hub.store
        .sessions()
        .patch(
            &s_closed.id,
            &steve_store::SessionPatch {
                status: Some("ended".into()),
                ..Default::default()
            },
        )
        .unwrap();
    let s_open = hub
        .store
        .sessions()
        .create(&NewSession {
            workspace_id: WS.into(),
            item_id: Some(open_item.id.clone()),
            harness: "claude".into(),
            title: "open-sess".into(),
            ..Default::default()
        })
        .unwrap();

    let lifecycles = hub
        .store
        .read(|r| hw_store::session_item_lifecycles(r, &[s_closed.id.clone(), s_open.id.clone()]))
        .unwrap();
    assert!(lifecycles[&s_closed.id].session_ended);
    assert!(lifecycles[&s_closed.id].item_closed);
    assert_eq!(
        lifecycles[&s_closed.id].item_id.as_deref(),
        Some(closed_item.id.as_str())
    );
    assert!(!lifecycles[&s_open.id].session_ended);
    assert!(!lifecycles[&s_open.id].item_closed);

    let closed_set = hub
        .store
        .read(|r| hw_store::closed_item_ids(r, &[closed_item.id.clone(), open_item.id.clone()]))
        .unwrap();
    assert!(closed_set.contains(&closed_item.id));
    assert!(!closed_set.contains(&open_item.id));

    // 5. Real filesystem safety test: dead-driver registered rehearsal plist is reclaimed,
    // unregistered rehearsal plist is notify-only, non-rehearsal plists & symlinks are NEVER touched!
    let agents_dir = tempfile::tempdir().unwrap();
    let keep_prod = agents_dir
        .path()
        .join("io.github.infranite.steve.hub.plist");
    let rehearsal_leased = agents_dir
        .path()
        .join("io.github.infranite.steve-rehearsal-test99.plist");
    let rehearsal_unregistered = agents_dir
        .path()
        .join("io.github.infranite.steve-rehearsal-unreg.plist");
    let symlink_target = tempfile::NamedTempFile::new().unwrap();
    let evil_symlink = agents_dir
        .path()
        .join("io.github.infranite.steve-rehearsal-symlink.plist");
    std::fs::write(&keep_prod, "prod").unwrap();
    std::fs::write(&rehearsal_leased, "rehearsal").unwrap();
    std::fs::write(&rehearsal_unregistered, "unregistered").unwrap();
    std::os::unix::fs::symlink(symlink_target.path(), &evil_symlink).unwrap();

    let my_pid = std::process::id();
    let my_started = start_time(my_pid).unwrap();
    let lease_reg = OwnedProcessRegistry::new(hub._home.path().join(REHEARSAL_LEASES_SUBDIR));
    lease_reg
        .write(&OwnedProcessRecord {
            record_id: "rehearsal-test99".into(),
            owner_kind: OwnedProcessKind::UpgradeRehearsal,
            pgid: 0,
            leader_pid: 0,
            leader_started: 0,
            command_summary: "upgrade-rehearsal:io.github.infranite.steve-rehearsal-test99".into(),
            state: OwnedProcessState::Active,
            item_id: None,
            session_id: None,
            plugin_id: None,
            node_incarnation: None,
            service_unit: Some(OwnedServiceUnit {
                label: "io.github.infranite.steve-rehearsal-test99".into(),
                unit_path: rehearsal_leased.to_string_lossy().into_owned(),
            }),
            // Dead driver proof (mismatched kernel start_time).
            lease_owner_pid: Some(my_pid),
            lease_owner_started: Some(my_started.wrapping_add(1)),
            created_at: t0 - 600_000,
        })
        .unwrap();

    let real_inspector = SystemHostInspector::with_scoped_agents_dir(
        hub._home.path().to_path_buf(),
        hub._home.path().to_path_buf(),
        Some(agents_dir.path().to_path_buf()),
    );
    let ctx = OrphanInspectContext {
        now_ms: t0,
        min_age_secs: 0,
        ..Default::default()
    };
    let found = real_inspector.inspect_orphans(&ctx);
    assert_eq!(found.len(), 2, "expected leased + unregistered: {found:?}");
    let leased_obs = found
        .iter()
        .find(|o| o.label == "io.github.infranite.steve-rehearsal-test99")
        .unwrap();
    assert!(leased_obs.steve_owned);
    let unreg_obs = found
        .iter()
        .find(|o| o.label == "io.github.infranite.steve-rehearsal-unreg")
        .unwrap();
    assert!(
        !unreg_obs.steve_owned,
        "unregistered rehearsal plist must be notify-only"
    );

    let attempts = real_inspector.reclaim_owned_orphans(&ctx);
    assert_eq!(attempts.len(), 1);
    assert!(attempts[0].error.is_none());
    assert!(
        !rehearsal_leased.exists(),
        "dead-driver leased rehearsal plist must be removed"
    );
    assert!(
        rehearsal_unregistered.exists(),
        "unregistered rehearsal plist must NEVER be removed"
    );
    assert!(
        keep_prod.exists(),
        "production hub plist must never be touched"
    );
    assert!(
        symlink_target.path().exists(),
        "symlink target must never be deleted"
    );
    assert!(
        evil_symlink.symlink_metadata().is_ok(),
        "symlink itself must not be unlinked"
    );
}

/// Class ⑥: Invalid / empty encrypted Vault credentials, reauth, and zero-repo GitHub binding —
/// trigger, zero secret leakage, Bot suppression, and auto-recovery.
#[tokio::test]
async fn class6_credentials_empty_reauth_zero_repo_and_recovery() {
    let t0 = 1_765_000_000_000_i64;
    let hub = setup_hub(t0).await;

    // 1. Create a real encrypted Vault credential item containing an empty secret field (`app_secret = ""`).
    let empty_cred_id = hub
        .vault
        .create_credential(
            WS,
            "owner",
            "Empty Feishu Secret",
            None,
            vec![
                ("app_id".into(), Zeroizing::new("cli_synthetic_ok".into())),
                ("app_secret".into(), Zeroizing::new("   ".into())),
            ],
        )
        .unwrap();
    let space_empty = seed_channel_connection(
        &hub.store,
        "con_empty_secret",
        "Empty Secret Bot",
        "feishu_app",
        "ok",
        "api_key",
        Some(&empty_cred_id),
        t0 - HOUR_MS,
        "",
    );
    insert_inbound_msg(
        &hub.store,
        &space_empty,
        "con_empty_secret",
        t0 - MIN_MS,
        None,
    );

    // 2. Connection with status = 'reauth'.
    seed_channel_connection(
        &hub.store,
        "con_reauth",
        "Broken App",
        "feishu_app",
        "reauth",
        "oauth",
        None,
        t0 - HOUR_MS,
        "token expired",
    );

    // 3. Active GitHub connection synced with 0 bound repos.
    seed_channel_connection(
        &hub.store,
        "con_gh_empty",
        "GitHub Personal",
        "github_app",
        "ok",
        "none",
        None,
        t0 - HOUR_MS,
        "",
    );

    hub.hw.sweep(false).await.unwrap();
    let alerts = open_alerts(&hub.store);
    assert_eq!(alerts.len(), 3, "expected 3 credential alerts: {alerts:?}");
    let keys: BTreeSet<String> = alerts.iter().map(|a| a.subject_id.clone()).collect();
    assert!(keys.contains("plugin_credential:conn:con_empty_secret"));
    assert!(keys.contains("plugin_credential:conn:con_reauth"));
    assert!(keys.contains("plugin_credential:conn:con_gh_empty"));
    // Verify `con_reauth` was NOT double-carded by Class ①!
    assert!(!keys.contains("channel_inbound:con_reauth"));

    // Verify EmptySecretField reports ONLY the field label (`app_secret`) and NEVER any secret value.
    let empty_card = alerts
        .iter()
        .find(|a| a.subject_id == "plugin_credential:conn:con_empty_secret")
        .unwrap();
    let serialized = serde_json::to_string(empty_card).unwrap();
    assert!(!serialized.contains("cli_synthetic_ok"));
    assert!(matches!(
        empty_card.question_template,
        Some(DecisionPrompt::HealthAlert(ref p))
            if matches!(
                p.detail,
                HealthAlertDetail::PluginCredential {
                    problem: HealthCredentialProblem::EmptySecretField,
                    ref field_labels,
                    ..
                } if field_labels == &vec!["app_secret".to_owned()]
            )
    ));

    // Verify EmptyRepoBinding on con_gh_empty.
    let gh_card = alerts
        .iter()
        .find(|a| a.subject_id == "plugin_credential:conn:con_gh_empty")
        .unwrap();
    assert!(matches!(
        gh_card.question_template,
        Some(DecisionPrompt::HealthAlert(ref p))
            if matches!(
                p.detail,
                HealthAlertDetail::PluginCredential {
                    problem: HealthCredentialProblem::EmptyRepoBinding,
                    ..
                }
            )
    ));

    // Bot duplicate suppressed deterministically.
    assert!(
        hub.core
            .tool_ask_with_health_key(
                &hub.session,
                "Reauth needed",
                &["Fix".into()],
                None,
                None,
                Some("plugin_credential"),
            )
            .is_err()
    );

    // Recovery: replace empty secret with valid value, pause `con_reauth`, and bind a repo to `con_gh_empty`.
    hub.vault
        .replace_credential(
            WS,
            "owner",
            &empty_cred_id,
            vec![
                ("app_id".into(), Zeroizing::new("cli_synthetic_ok".into())),
                (
                    "app_secret".into(),
                    Zeroizing::new("valid_secret_value".into()),
                ),
            ],
        )
        .unwrap();
    hub.store
        .write::<_, steve_store::StoreError>(|w| {
            Connections(w).set_health("con_reauth", "paused", &HealthState::default(), t0)?;
            steve_store::github::insert_repo(
                w,
                &steve_store::github::RepoRow {
                    id: "ghr_test_1".into(),
                    workspace_id: WS.into(),
                    connection_id: "con_gh_empty".into(),
                    gh_id: 42,
                    owner: "example-org".into(),
                    name: "demo".into(),
                    full_name: "example-org/demo".into(),
                    default_branch: "main".into(),
                    private: true,
                    project_id: None,
                    ingest: "app".into(),
                    hook_id: None,
                    last_delivery: None,
                    poll_state: json!({}),
                    settings: json!({}),
                    enabled: true,
                    revision: 1,
                    created: t0,
                    updated: t0,
                },
            )?;
            Ok(())
        })
        .unwrap();
    hub.hw.sweep(false).await.unwrap();
    assert!(
        open_alerts(&hub.store).is_empty(),
        "all 3 credential alerts must auto-close on recovery"
    );
}

/// HTTP API contract: GET /api/system/health-watch & POST /api/system/health-watch/check
/// strictly enforce instance-owner authz (956-B2), return typed snapshot, and prevent
/// non-instance workspace owners from triggering host-wide process reclaim via `recheck`.
#[tokio::test]
async fn http_api_authz_and_snapshot_contract() {
    let t0 = 1_765_000_000_000_i64;
    let hub = setup_hub(t0).await;

    // 1. Plain member gets 403 on both GET and POST.
    let (c1, _, _) = req(
        &hub.app,
        Some(&hub.member_cookie),
        "GET",
        "/api/system/health-watch",
        None,
    )
    .await;
    let (c2, _, _) = req(
        &hub.app,
        Some(&hub.member_cookie),
        "POST",
        "/api/system/health-watch/check",
        None,
    )
    .await;
    assert_eq!(c1, 403);
    assert_eq!(c2, 403);

    // 2. Workspace owner who is NOT instance owner ALSO gets 403 on both GET and POST (956-B2).
    let (c_ws_get, _, _) = req(
        &hub.app,
        Some(&hub.ws_owner_non_instance_cookie),
        "GET",
        "/api/system/health-watch",
        None,
    )
    .await;
    let (c_ws_post, _, _) = req(
        &hub.app,
        Some(&hub.ws_owner_non_instance_cookie),
        "POST",
        "/api/system/health-watch/check",
        None,
    )
    .await;
    assert_eq!(
        c_ws_get, 403,
        "non-instance workspace owner must not read cross-workspace health-watch snapshot"
    );
    assert_eq!(
        c_ws_post, 403,
        "non-instance workspace owner must not trigger host-wide health-watch sweep"
    );

    // 3. Non-instance workspace owner resolving a card with `recheck` must NOT trigger host
    // process reclaim (OrphanSweepMode::Skip).
    seed_channel_connection(
        &hub.store,
        "conn_recheck",
        "Work Feishu",
        "feishu_app",
        "ok",
        "none",
        None,
        t0,
        "",
    );
    hub.clock.advance(25 * HOUR_MS);
    hub.hw.sweep(false).await.unwrap();
    let ch_card = open_alerts(&hub.store)
        .into_iter()
        .find(|d| d.subject_id == "channel_inbound:conn_recheck")
        .expect("channel inbound card");
    let reclaims_before = hub.inspector.reclaim_calls();
    hub.inspector.set_orphans(vec![OrphanObservation {
        kind: HealthOrphanKind::Process,
        steve_owned: true,
        reason: HealthReclaimReason::OrphanedSteveProcess,
        item_id: None,
        label: "pgid:55555".into(),
        detail: "plugin:test".into(),
        pid: Some(55555),
        pgid: Some(55555),
        leader_started: Some(100),
        record_id: Some("plugin-test-55555".into()),
        is_rehearsal_lease: false,
        lease_owner_pid: None,
        lease_owner_started: None,
        unit_path: None,
        age_secs: 600,
    }]);
    let (c_recheck, _, body_recheck) = req(
        &hub.app,
        Some(&hub.ws_owner_non_instance_cookie),
        "POST",
        &format!("/api/decisions/{}", ch_card.id),
        Some(json!({ "choice": "recheck", "text": "", "revision": ch_card.revision })),
    )
    .await;
    assert_eq!(c_recheck, 200, "{body_recheck}");
    assert_eq!(
        hub.inspector.reclaim_calls(),
        reclaims_before,
        "non-instance workspace owner recheck MUST NOT trigger host orphan reclaim"
    );
    hub.inspector.set_orphans(vec![]);

    // 4. Instance owner GET works read-only, POST triggers full sweep and populates swept_at.
    let (c3, _, body3) = req(
        &hub.app,
        Some(&hub.owner_cookie),
        "GET",
        "/api/system/health-watch",
        None,
    )
    .await;
    assert_eq!(c3, 200, "{body3}");
    let v3: Value = serde_json::from_str(&body3).unwrap();
    assert_eq!(v3["thresholds"]["channel_inbound_silence_hours"], 24);
    assert_eq!(v3["thresholds"]["outbound_consecutive_fails"], 3);

    let (c4, _, body4) = req(
        &hub.app,
        Some(&hub.owner_cookie),
        "POST",
        "/api/system/health-watch/check",
        None,
    )
    .await;
    assert_eq!(c4, 200, "{body4}");
    let v4: Value = serde_json::from_str(&body4).unwrap();
    assert_eq!(v4["swept_at"], t0 + 25 * HOUR_MS);
}

/// Regression test for 956-S1: when an installation has 2+ workspaces and none is named "default",
/// installation-level alerts (disk/node/orphans) still attach deterministically to `primary_ws`.
#[tokio::test]
async fn multi_workspace_without_default_attaches_installation_alerts_to_primary_ws() {
    let t0 = 1_765_000_000_000_i64;
    let tmp = tempfile::tempdir().unwrap();
    let store = Store::open(tmp.path().join("multi.sqlite3"), steve_store::NoPublisher).unwrap();
    steve_store::testkit::hub::seed_custom_workspaces(&store, &["ws_alpha", "ws_beta"], t0)
        .unwrap();

    let clock = Arc::new(FakeClock::new(t0));
    let inspector = Arc::new(FakeInspector::healthy());
    inspector.set_volumes(vec![HostVolumeSample {
        volume_id: "dev:777".into(),
        mount_display: "/srv/steve".into(),
        free_bytes: 10 * GIB,
        total_bytes: 500 * GIB,
    }]);
    let hw = HealthWatch::new(HealthWatchDeps {
        store: store.clone(),
        cfg: HealthWatchConfig::default(),
        home: tmp.path().to_path_buf(),
        data_dir: tmp.path().to_path_buf(),
        hub_version: "0.23.0".into(),
        nodes: None,
        plugins: None,
        lifecycle: None,
        channels: None,
        vault: None,
        inspector,
        clock,
    });

    let snap = hw.sweep(false).await.unwrap();
    assert!(
        snap.active
            .iter()
            .any(|a| a.fault_key == "disk_low:local:dev:777"),
        "disk alert must be present in snapshot: {:?}",
        snap.active
    );

    let alpha_alerts = store
        .read(|r| hw_store::open_health_alerts(r, "ws_alpha"))
        .unwrap();
    let beta_alerts = store
        .read(|r| hw_store::open_health_alerts(r, "ws_beta"))
        .unwrap();
    assert_eq!(
        alpha_alerts.len(),
        1,
        "installation-level disk alert must attach to primary_ws (ws_alpha)"
    );
    assert!(
        beta_alerts.is_empty(),
        "installation-level alert must not duplicate onto secondary workspace ws_beta"
    );
}
