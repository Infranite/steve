//! End-to-end regression test for #939: inbound channel supersession and history replay must
//! never stall the Hub, hold the SQLite global write lock on Tokio async workers, drop WebSocket
//! heartbeats, or stall `/api/snapshot`.
//!
//! Topology mirrors the production stall report:
//! - Constrained 2-worker Tokio runtime (`WORKER_THREADS = 2`).
//! - Real wired Hub (`AppState`, `Channels`, `Store`, `/api/snapshot`, Prometheus metrics).
//! - A personal (`Mode::Own`) DM space seeded with 15,000 inbound messages, 6 outbound
//!   drafts/failed replies (covering both `reply_to` and `chan_reply_sources` links), and an
//!   open hand-off `ask` card.
//! - Concurrent live `steve_node_wire::Conn` heartbeat pair (50 ms cadence, 300 ms dead timeout),
//!   async runtime timer probe (25 ms tick), and continuous `GET /api/snapshot` requests.
//! - Back-to-back replay of 500 history messages followed by live owner supersession passes.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use axum::body::{Body, to_bytes};
use axum::extract::ConnectInfo;
use axum::http::{Method, Request, header};
use serde_json::{Value, json};
use steve_channels::fake::channel::FakeChannel;
use steve_channels::inbound::History;
use steve_channels::presence::{self, Answering, BY_YOU, SupersedeCaller};
use steve_channels::respond::SUBJECT_MESSAGE;
use steve_channels::spaces::{self, Mode};
use steve_channels::{InboundMessage, SpaceKind};
use steve_hub::api::AppState;
use steve_hub::bus::Bus;
use steve_hub::config::Config;
use steve_hub::metrics;
use steve_modules::Caller;
use steve_node_api::ApiResult as NodeApiResult;
use steve_node_wire::{Conn, ConnOptions, Handler, testkit as wire_testkit};
use steve_store::base::DecisionKind;
use steve_store::channel_message_repo::{incoming_reactions, ingress, outbound};
use steve_store::{DecisionRows, NewDecision, Store, WS, uid};
use steve_types::DecisionStatus;
use tower::ServiceExt as _;

/// Production-sized space history from #939 (largest space ~15k messages).
const SEEDED_INBOUND_MESSAGES: usize = 15_000;
/// Waiting outbound drafts/failed replies seeded in the large space (production had ~11 total).
const SEEDED_DRAFTS: usize = 6;
/// Back-to-back replayed messages on reconnect (#939).
const REPLAY_BATCH_SIZE: usize = 500;
/// Number of live empty supersession probes executed against the 15.5k-message space.
const LIVE_SUPERSESSION_PROBES: usize = 20;
/// Named per-message budget for supersession on a 15k-message space. Unindexed `OR EXISTS`
/// full-space scans took ~3 s per message in production; indexed `UNION` lookup stays well
/// below 50 ms even in unoptimized debug builds.
const MAX_SUPERSESSION_PER_MSG: Duration = Duration::from_millis(50);
/// Named end-to-end budget for a non-empty inbound owner message that persists the message and
/// closes waiting drafts + an open ask card in a 15.5k-message space.
const MAX_NONEMPTY_OWNER_MSG: Duration = Duration::from_millis(500);
/// Maximum acceptable `/api/snapshot` response latency while 500 messages replay concurrently
/// (production stalled 22–48 s / 503).
const MAX_SNAPSHOT_LATENCY: Duration = Duration::from_millis(500);
/// Minimum `/api/snapshot` samples required while replay is actively running.
const MIN_CONCURRENT_SNAPSHOTS: u64 = 5;
/// Constrained Tokio runtime worker count so any synchronous SQLite blocking on async workers
/// immediately starves `/api/snapshot` and WebSocket heartbeats.
const WORKER_THREADS: usize = 2;
/// Aggressive framed WebSocket heartbeat cadence and dead timeout for the duplex pair.
const WS_HEARTBEAT_INTERVAL: Duration = Duration::from_millis(50);
const WS_DEAD_AFTER: Duration = Duration::from_millis(300);
/// Async runtime responsiveness probe cadence and maximum permitted gap.
const RUNTIME_TICK: Duration = Duration::from_millis(25);
const MAX_RUNTIME_GAP: Duration = Duration::from_millis(250);
/// Isolated loopback peer address (never production port 8440).
const LOOPBACK_PEER: ([u8; 4], u16) = ([127, 0, 0, 1], 18939);

struct NoopWireHandler;

#[async_trait]
impl Handler for NoopWireHandler {
    async fn handle(&self, _method: &str, _p: Value) -> NodeApiResult<Value> {
        Ok(json!({"ok": true}))
    }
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
        .header(header::HOST, format!("127.0.0.1:{}", LOOPBACK_PEER.1));
    if let Some(c) = cookie {
        b = b.header(header::COOKIE, c);
    }
    let mut req = b.body(Body::empty()).expect("request");
    req.extensions_mut()
        .insert(ConnectInfo(SocketAddr::from(LOOPBACK_PEER)));
    let resp = app.clone().oneshot(req).await.expect("oneshot");
    let status = resp.status().as_u16();
    let headers = resp.headers().clone();
    let bytes = to_bytes(resp.into_body(), 8 * 1024 * 1024)
        .await
        .expect("read body");
    (
        status,
        headers,
        String::from_utf8_lossy(&bytes).into_owned(),
    )
}

fn find_owner_user(store: &Store) -> String {
    store
        .read(|r| {
            let owners = r.members().owners(WS)?;
            Ok::<_, steve_store::StoreError>(owners.into_iter().next())
        })
        .expect("read owners")
        .expect("seeded workspace owner")
}

fn draft_status(store: &Store, id: &str) -> String {
    store
        .read(|r| outbound::send_row(r, id))
        .expect("read outbound row")
        .expect("outbound row exists")
        .status
}

fn decision_status(store: &Store, id: &str) -> DecisionStatus {
    store
        .read(|r| steve_store::decision_repo::get(r, id))
        .expect("read decision")
        .expect("decision exists")
        .status
}

#[test]
fn inbound_replay_15k_space_keeps_snapshot_and_ws_heartbeats_responsive() {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(WORKER_THREADS)
        .enable_all()
        .build()
        .expect("build constrained tokio runtime");

    rt.block_on(async {
        steve_modules::net::forbid_in_this_process();
        metrics::install();

        let home = tempfile::tempdir().expect("isolated temp STEVE_HOME");
        let h = home.path().to_path_buf();
        let port = LOOPBACK_PEER.1;
        assert_ne!(port, 8440, "test must never target production port 8440");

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
        let channels = w.seams.channels.clone();
        let st = AppState::new(cfg.clone(), w.backend, w.domain, bus).with_modules(w.modules);
        steve_hub::app::boot(&st).await.expect("boot");
        let app = steve_hub::app::app(st, w.auth, w.mcp, w.module_routes, w.root_routes);

        let (status, headers, body) = send_req(&app, None, "GET", "/auth/dev").await;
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

        let owner_user = find_owner_user(&store);
        let owner_caller = Caller {
            ws: WS.to_string(),
            me: owner_user.clone(),
        };
        let (conn_id, owner_account_id) =
            FakeChannel::seed_connection(&store, &owner_caller, Some("upx"))
                .expect("seed personal connection");

        // Bootstrap the DM space and Alice's party/account via one backfill message so we reuse
        // the real inbound identification path, then bulk-insert 15,000 historical rows.
        let now = channels.now();
        let base_ts = now - 30 * 24 * 3_600_000;
        let space_ext = "D_BIG_15K";
        let mut init_msg = FakeChannel::message(space_ext, "seed_init", "ualice", "init").backfill();
        init_msg.space_kind = Some(SpaceKind::Dm);
        init_msg.created = base_ts - 1_000;
        let init_inbound = channels
            .on_message(WS, &conn_id, init_msg)
            .await
            .expect("bootstrap DM space");
        let space_id = init_inbound.space_id.clone();
        let other_account_id = init_inbound
            .sender_account_id
            .clone()
            .expect("alice account");
        let other_party_id = init_inbound.sender_party_id.clone().expect("alice party");

        // Seed the large DM space with 15,000 inbound messages, 6 outbound drafts/failed replies
        // (reply_to-only, chan_reply_sources-only, and both), and 1 open ask decision.
        // Set `enabled_at` to 3 hours ago so older history classifies as `History::Before` while
        // post-enable gap repairs and delayed deliveries classify as `History::Backfill`/`Late`.
        let enabled_at = now - 3 * 3_600_000;
        let (draft_ids, ask_decision_id) = store
            .write(|tx| -> steve_channels::ChannelResult<(Vec<String>, String)> {
                steve_store::Connections(tx).set_enabled_at(&conn_id, enabled_at)?;
                spaces::ensure_channel_settings(tx, WS, &conn_id, Mode::Own, now)?;
                let empty_arr = json!([]);
                let mut recent_sources: Vec<(String, String)> = Vec::new();
                let live_start = SEEDED_INBOUND_MESSAGES - (SEEDED_DRAFTS + 1);
                for i in 0..SEEDED_INBOUND_MESSAGES {
                    let ext = format!("seed_ext_{i}");
                    let (created, history) = if i < live_start {
                        (base_ts + (i as i64) * 1_000, Some("before"))
                    } else {
                        // First 2 draft sources at `now - 60s` (covered by Phase B1 backfill),
                        // remaining 4 drafts + ask source at `now - 20s` (covered by Phase B2 live).
                        let offset = i - live_start;
                        let ts = if offset < 2 {
                            now - 60_000 + offset as i64 * 100
                        } else {
                            now - 20_000 + offset as i64 * 100
                        };
                        (ts, None)
                    };
                    let id = ingress::insert(
                        tx,
                        &ingress::NewInbound {
                            ws: WS,
                            space_id: &space_id,
                            external_id: &ext,
                            thread_key: None,
                            reply_to: None,
                            root_id: None,
                            sender_account_id: Some(&other_account_id),
                            sender_party_id: Some(&other_party_id),
                            text: "historical message",
                            attachments: &empty_arr,
                            mentions: &empty_arr,
                            created,
                            content_key: None,
                            fallback_from: None,
                            history,
                            seen_by: 1,
                        },
                    )?
                    .expect("insert seeded inbound");
                    if i >= live_start {
                        recent_sources.push((id, ext));
                    }
                }

                // 6 waiting drafts/failed replies across both lookup paths of the UNION:
                //  - indices 0, 1: reply_to only
                //  - indices 2, 3: chan_reply_sources only (reply_to = NULL)
                //  - indices 4, 5: both reply_to and chan_reply_sources
                let mut draft_ids = Vec::with_capacity(SEEDED_DRAFTS);
                for idx in 0..SEEDED_DRAFTS {
                    let (src_id, src_ext) = &recent_sources[idx];
                    let draft_id = uid("cm");
                    let reply_to = if idx == 2 || idx == 3 {
                        None
                    } else {
                        Some(src_ext.as_str())
                    };
                    let status = if idx % 2 == 0 { "draft" } else { "failed" };
                    outbound::insert(
                        tx,
                        &outbound::NewMessage {
                            id: &draft_id,
                            ws: WS,
                            space: &space_id,
                            thread: None,
                            reply_to,
                            account: Some(&owner_account_id),
                            persona: None,
                            on_behalf: "none",
                            text: Some("pending reply draft"),
                            status,
                            created: now - 60_000 + idx as i64,
                        },
                    )?;
                    if idx >= 2 {
                        incoming_reactions::record_reply_source(tx, &draft_id, src_id)?;
                    }
                    draft_ids.push(draft_id);
                }

                // 1 open ask hand-off card for the newest seeded inbound message.
                let (ask_src_id, _) = recent_sources.last().expect("ask source");
                let ask = DecisionRows(tx).open(&NewDecision {
                    workspace_id: WS.into(),
                    kind: DecisionKind::Ask.code().into(),
                    subject_type: SUBJECT_MESSAGE.into(),
                    subject_id: ask_src_id.clone(),
                    item_id: None,
                    session_id: None,
                    question: "需要你确认如何回复".into(),
                    draft: None,
                    options: Some(vec!["done".into()]),
                    requested_by: "steve".into(),
                    question_template: None,
                    source: None,
                    wait: None,
                    card: None,
                })?;

                Ok((draft_ids, ask.id))
            })
            .expect("seed 15k space");

        // Start live WebSocket/framed heartbeat link on the same 2-worker Tokio runtime.
        let (end_a, end_b) = wire_testkit::pair();
        let handler: Arc<dyn Handler> = Arc::new(NoopWireHandler);
        let ws_a = Conn::spawn(
            end_a.sink,
            end_a.stream,
            1,
            handler.clone(),
            ConnOptions {
                heartbeat: WS_HEARTBEAT_INTERVAL,
                dead_after: WS_DEAD_AFTER,
                side: "hub",
                ..Default::default()
            },
        );
        let ws_b = Conn::spawn(
            end_b.sink,
            end_b.stream,
            1,
            handler,
            ConnOptions {
                heartbeat: WS_HEARTBEAT_INTERVAL,
                dead_after: WS_DEAD_AFTER,
                side: "peer",
                ..Default::default()
            },
        );

        // Start async runtime tick monitor + concurrent `/api/snapshot` poller.
        let stop = Arc::new(AtomicBool::new(false));
        let max_tick_gap_ms = Arc::new(AtomicU64::new(0));
        let tick_task = {
            let stop = stop.clone();
            let max_gap = max_tick_gap_ms.clone();
            tokio::spawn(async move {
                let mut tick = tokio::time::interval(RUNTIME_TICK);
                tick.tick().await;
                let mut prev = Instant::now();
                while !stop.load(Ordering::Acquire) {
                    tick.tick().await;
                    let gap = prev.elapsed().as_millis() as u64;
                    prev = Instant::now();
                    max_gap.fetch_max(gap, Ordering::Relaxed);
                }
            })
        };

        let snapshot_count = Arc::new(AtomicU64::new(0));
        let max_snapshot_ms = Arc::new(AtomicU64::new(0));
        let snapshot_task = {
            let stop = stop.clone();
            let app = app.clone();
            let cookie = cookie.clone();
            let snapshot_count = snapshot_count.clone();
            let max_snapshot_ms = max_snapshot_ms.clone();
            tokio::spawn(async move {
                while !stop.load(Ordering::Acquire) {
                    let t0 = Instant::now();
                    let (code, _, body) =
                        send_req(&app, Some(&cookie), "GET", "/api/snapshot").await;
                    let elapsed = t0.elapsed();
                    assert_eq!(code, 200, "/api/snapshot failed ({code}): {body}");
                    max_snapshot_ms.fetch_max(elapsed.as_millis() as u64, Ordering::Relaxed);
                    snapshot_count.fetch_add(1, Ordering::Relaxed);
                    tokio::time::sleep(Duration::from_millis(15)).await;
                }
            })
        };

        // Phase A: Replay 500 history messages back-to-back across all three history categories
        // (pre-watermark `History::Before`, older `History::Late`, and older `History::Backfill`
        // predating the waiting drafts), alternating owner and other sender.
        for i in 0..REPLAY_BATCH_SIZE {
            let from = if i % 2 == 0 { "upx" } else { "ualice" };
            let mut m = FakeChannel::message(
                space_ext,
                &format!("replay_ext_{i}"),
                from,
                &format!("replayed line {i}"),
            );
            m.space_kind = Some(SpaceKind::Dm);
            let expected = if i % 3 == 0 {
                // Pre-watermark history (`created < enabled_at - grace`): skips supersession.
                m.created = enabled_at - 3_600_000 + i as i64 * 100;
                m = m.backfill();
                History::Before
            } else if i % 3 == 1 {
                // Post-watermark `History::Late` older than all live draft sources.
                m.created = now - 2 * 3_600_000 + i as i64 * 100;
                History::Late
            } else {
                // Post-watermark `History::Backfill` older than all live draft sources.
                m.created = now - 120_000 + i as i64 * 10;
                m = m.backfill();
                History::Backfill
            };
            let res = channels
                .on_message(WS, &conn_id, m)
                .await
                .expect("replay message");
            assert_eq!(
                res.history,
                Some(expected),
                "replayed message {i} classified unexpectedly"
            );
        }

        // Pre-watermark history and older backfill/late replay must NOT supersede newer live
        // drafts or hand-off cards.
        for id in &draft_ids {
            let st = draft_status(&store, id);
            assert!(
                st == "draft" || st == "failed",
                "history replay unexpectedly changed draft {id} status to {st}"
            );
        }
        assert_eq!(
            decision_status(&store, &ask_decision_id),
            DecisionStatus::Open,
            "history replay must not expire open ask decision"
        );

        // Phase B1: Post-draft reconnect backfill (`History::Backfill` at `now - 40s`) MUST still
        // supersede the 2 older drafts (`now - 60s`) while leaving newer drafts (`now - 20s`) open.
        let mut bf_owner =
            FakeChannel::message(space_ext, "backfill_owner_1", "upx", "断线期间我已回复")
                .backfill();
        bf_owner.space_kind = Some(SpaceKind::Dm);
        bf_owner.created = now - 40_000;
        let bf_t0 = Instant::now();
        let bf_res = channels
            .on_message(WS, &conn_id, bf_owner)
            .await
            .expect("backfill owner message");
        let bf_elapsed = bf_t0.elapsed();
        assert_eq!(bf_res.history, Some(History::Backfill));
        assert!(
            bf_elapsed <= MAX_NONEMPTY_OWNER_MSG,
            "backfill owner supersession took {bf_elapsed:?} (budget {MAX_NONEMPTY_OWNER_MSG:?})"
        );
        for id in &draft_ids[..2] {
            assert_eq!(
                draft_status(&store, id),
                "discarded",
                "post-draft backfill owner message must discard older draft {id}"
            );
        }
        for id in &draft_ids[2..] {
            let st = draft_status(&store, id);
            assert!(
                st == "draft" || st == "failed",
                "backfill owner message at now-40s must not discard newer draft {id} ({st})"
            );
        }
        assert_eq!(
            decision_status(&store, &ask_decision_id),
            DecisionStatus::Open,
            "backfill owner message at now-40s must not expire newer ask decision"
        );

        // Phase B2: Live owner message against the 15,500-message space supersedes all remaining
        // drafts (covering `chan_reply_sources`-only and both-linked rows) and the open ask card.
        let mut live_owner: InboundMessage =
            FakeChannel::message(space_ext, "live_owner_1", "upx", "我已亲自回复");
        live_owner.space_kind = Some(SpaceKind::Dm);
        live_owner.created = channels.now() + 1_000;
        let live_t0 = Instant::now();
        let live_res = channels
            .on_message(WS, &conn_id, live_owner)
            .await
            .expect("live owner message");
        let live_elapsed = live_t0.elapsed();
        assert_eq!(live_res.history, None);
        assert!(
            live_elapsed <= MAX_NONEMPTY_OWNER_MSG,
            "live owner supersession took {live_elapsed:?} (budget {MAX_NONEMPTY_OWNER_MSG:?})"
        );
        for id in &draft_ids {
            assert_eq!(
                draft_status(&store, id),
                "discarded",
                "live owner message must discard draft {id}"
            );
        }
        assert_eq!(
            decision_status(&store, &ask_decision_id),
            DecisionStatus::Expired,
            "live owner message must supersede open ask decision"
        );

        // Measure 20 consecutive live `supersede_store` passes over the 15,500-message space:
        // each must stay well under `MAX_SUPERSESSION_PER_MSG` and acquire 0 write locks.
        let writes_before = store.write_tx_count();
        let mut max_supersede = Duration::ZERO;
        let probe_now = channels.now() + 2_000;
        for i in 0..LIVE_SUPERSESSION_PROBES {
            let t0 = Instant::now();
            let closed = presence::supersede_store(
                &store,
                WS,
                &space_id,
                Answering::YouThere {
                    before: probe_now + i as i64,
                    now: probe_now + i as i64,
                },
                BY_YOU,
                &live_res.message_id,
                SupersedeCaller::OwnerMessage,
            )
            .expect("supersede probe");
            let d = t0.elapsed();
            assert_eq!(closed, 0);
            max_supersede = max_supersede.max(d);
        }
        assert_eq!(
            store.write_tx_count(),
            writes_before,
            "empty supersession probes must not take the SQLite writer lock"
        );
        assert!(
            max_supersede <= MAX_SUPERSESSION_PER_MSG,
            "per-message supersession took {max_supersede:?} (budget {MAX_SUPERSESSION_PER_MSG:?}; live owner msg took {live_elapsed:?})"
        );

        // Stop monitors and verify zero stalls / zero dropped heartbeats throughout.
        stop.store(true, Ordering::Release);
        tick_task.await.expect("tick task");
        snapshot_task.await.expect("snapshot task");

        assert!(
            !ws_a.is_closed() && !ws_b.is_closed(),
            "WebSocket heartbeat link dropped during 500-message replay"
        );
        let max_gap = Duration::from_millis(max_tick_gap_ms.load(Ordering::Relaxed));
        assert!(
            max_gap <= MAX_RUNTIME_GAP,
            "Tokio runtime stalled for {max_gap:?} (budget {MAX_RUNTIME_GAP:?})"
        );
        let snaps = snapshot_count.load(Ordering::Relaxed);
        let max_snap = Duration::from_millis(max_snapshot_ms.load(Ordering::Relaxed));
        assert!(
            snaps >= MIN_CONCURRENT_SNAPSHOTS,
            "expected at least {MIN_CONCURRENT_SNAPSHOTS} concurrent /api/snapshot calls, got {snaps}"
        );
        assert!(
            max_snap <= MAX_SNAPSHOT_LATENCY,
            "/api/snapshot stalled at {max_snap:?} (budget {MAX_SNAPSHOT_LATENCY:?}, samples={snaps})"
        );

        // Phase C: Verify supersession duration + write-lock hold metrics per caller.
        let rendered = metrics::render().expect("prometheus recorder installed");
        assert!(
            rendered.contains(
                "steve_channel_supersession_seconds_count{caller=\"owner_message\",outcome=\"skipped_history\"}"
            ),
            "missing skipped_history supersession duration metric:\n{rendered}"
        );
        assert!(
            rendered.contains(
                "steve_channel_supersession_seconds_count{caller=\"owner_message\",outcome=\"applied\"}"
            ),
            "missing applied supersession duration metric:\n{rendered}"
        );
        assert!(
            rendered.contains(
                "steve_channel_supersession_seconds_count{caller=\"owner_message\",outcome=\"empty\"}"
            ),
            "missing empty supersession duration metric:\n{rendered}"
        );
        assert!(
            rendered.contains(
                "steve_channel_supersession_total{caller=\"owner_message\",outcome=\"skipped_history\"}"
            ),
            "missing supersession counter metric:\n{rendered}"
        );
        assert!(
            rendered.contains(
                "steve_channel_supersession_write_lock_seconds_count{caller=\"owner_message\"}"
            ),
            "missing supersession write-lock hold duration metric:\n{rendered}"
        );
        assert!(
            rendered.contains("steve_lock_hold_seconds_count{lock=\"store\",caller=")
                && rendered.contains("inbound.rs:"),
            "missing per-caller store write-lock hold metric for inbound.rs:\n{rendered}"
        );

        ws_a.close(None, 1000, "test done");
        ws_b.close(None, 1000, "test done");
    });
}
