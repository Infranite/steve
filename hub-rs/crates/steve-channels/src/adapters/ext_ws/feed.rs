//! [`ExtWsHook`]: what runs for each `ext_ws` connection that receives (§5, §9). It dials the
//! channel service, says hello, checks who is signed in, subscribes to the changes feed from the
//! saved cursor and stores each batch before it acknowledges it; it repairs gaps by reading
//! history, and redials with a jittered backoff when the socket goes.
//!
//! - Saved before acked: the cursor is written after every message of its batch went through the
//!   inbound pipeline, then the batch is acked (§5.3). A crash in between gets the batch again,
//!   and the pipeline drops what it already stored by its delivery id (`source_id`).
//! - Only recorded, never acted on: messages before the subscription's watermark, gap repair and
//!   resume repair (backfill), and the owner's own messages (`is_mine`) (§5.6). Messages written
//!   before the connection was turned on, or arriving late, are the pipeline's own watermark.
//! - A remote never affects the Hub: every wait is bounded, the run ends with its stop token, and
//!   a remote crash only costs liveness (§9.3).

use std::collections::HashSet;
use std::sync::Arc;

use async_trait::async_trait;
use serde_json::{Value, json};
use steve_flow::AdapterError;
use steve_modules::ApiError;
use steve_modules::accounts::connections::{Health, ProviderError};
use steve_store::channel_feed::{self, DeadLetterKey};
use tokio::sync::mpsc;
use tokio::time::Instant;

use super::provider::{
    self, ExtWs, GAP_PAGE, GAP_PAGES, OpenFail, call_err, open_err, same_identity,
};
use super::session::{CallError, Note, OpenError, Session};
use super::wire::{self, Chat, Reason, SessionStatus, Status, WireMessage, WritePolicy};
use crate::Channels;
use crate::channel::{InboundMessage, SpaceEvent};
use crate::lifecycle::{ConnRun, ConnState, ConnectionHook, default_fingerprint};

/// The `chan_cursors` container of the feed's cursor.
pub const CURSOR: &str = "changes";
/// Chats one gap item repairs at most.
const GAP_CHATS: usize = 200;

/// The feed of every receiving `ext_ws` connection.
pub struct ExtWsHook {
    channels: Channels,
    ext: Arc<ExtWs>,
}

impl ExtWsHook {
    /// `ext`: the same object registered as the channel side's views (its sessions are shared).
    pub fn new(channels: Channels, ext: Arc<ExtWs>) -> Self {
        Self { channels, ext }
    }
}

/// How one session ended.
enum End {
    /// The run was stopped.
    Stopped,
    /// The credential or the identity is refused: re-authorization, no redial (§9.2).
    Auth(ProviderError),
    /// No common version, a required feature missing, a refused URL: wait the maximum (§3.4).
    Fatal(ProviderError),
    /// The dial failed.
    Failed(ProviderError),
    /// It was up, and went.
    Lost(String),
}

/// The saved resume point: the cursor of the last stored batch (none: start at now) and when it
/// was saved (the start of the repair when it is lost, §5.7).
#[derive(Debug, Clone, PartialEq)]
struct Saved {
    cursor: Option<String>,
    at: i64,
}

#[async_trait]
impl ConnectionHook for ExtWsHook {
    /// The credential, the pair, and where to dial: a new URL or pin restarts the feed.
    fn fingerprint(&self, s: &ConnState) -> String {
        format!(
            "{}\n{}\n{}",
            default_fingerprint(s),
            s.config
                .get(provider::URL)
                .and_then(Value::as_str)
                .unwrap_or_default(),
            s.config
                .get(provider::PIN)
                .and_then(Value::as_str)
                .unwrap_or_default()
        )
    }

    async fn run(&self, run: ConnRun) -> Result<(), AdapterError> {
        let t = self.ext.timing;
        let conn = run.state.id.clone();
        let backoff = t.reconnect_backoff();
        let mut attempt = 0;
        let mut failed = 0u32;
        loop {
            if run.stop.is_cancelled() {
                return Ok(());
            }
            let started = Instant::now();
            let end = self.once(&run).await;
            self.ext.set_live(&conn, None);
            let wait = match end {
                End::Stopped => return Ok(()),
                End::Auth(e) => {
                    tracing::warn!(conn, "ext_ws: re-authorization needed: {e}");
                    return Err(e.into());
                }
                End::Fatal(e) => {
                    tracing::warn!(conn, "ext_ws: cannot use the channel service: {e}");
                    run.cx.report(Health::Failed(e.to_string())).await;
                    t.backoff_max
                }
                End::Failed(e) => {
                    failed += 1;
                    tracing::info!(conn, failed, "ext_ws: dial failed: {e}");
                    // an error after 3 failed dials in a row (§9.2)
                    if failed >= 3 {
                        run.cx.report(Health::Failed(e.to_string())).await;
                    }
                    steve_runtime::policy::Jitter::Full.milliseconds(
                        backoff.supervised(
                            &mut attempt,
                            std::time::Duration::ZERO,
                            &mut rand::rng(),
                        ),
                        &mut rand::rng(),
                    )
                }
                End::Lost(why) => {
                    tracing::info!(conn, "ext_ws: session ended: {why}");
                    failed = 0;
                    steve_runtime::policy::Jitter::Full.milliseconds(
                        backoff.supervised(&mut attempt, started.elapsed(), &mut rand::rng()),
                        &mut rand::rng(),
                    )
                }
            };
            tokio::select! {
                _ = tokio::time::sleep(wait) => {}
                _ = run.stop.cancelled() => return Ok(()),
            }
        }
    }
}

impl ExtWsHook {
    /// The connection's account takes the name `me.get` gives while it has none of its own (it
    /// was made with the handle's value when the service gave no name then); a name you set stays.
    async fn name_account(&self, run: &ConnRun, me: &provider::Me) {
        if !me.named {
            return;
        }
        let (ws, conn) = (run.state.ws.clone(), run.state.id.clone());
        let conn_log = conn.clone();
        let e = steve_modules::accounts::Enrichment {
            name: Some(me.display.clone()),
            ..Default::default()
        };
        let r = self
            .channels
            .blocking(move |ch| {
                let hooks = ch.party_hooks();
                ch.store().write(|w| {
                    let Some(owner) = steve_store::connections::owner(w, &ws, &conn)? else {
                        return Ok(());
                    };
                    steve_modules::accounts::enrich(
                        w,
                        hooks,
                        &ws,
                        &owner.user,
                        &owner.account,
                        &e,
                    )?;
                    Ok::<_, ApiError>(())
                })
            })
            .await;
        if let Err(e) = r {
            tracing::warn!(conn = %conn_log, "ext_ws: the account's name was not updated: {e}");
        }
    }

    /// Keeps hello-declared connection metadata (`platform`, `connector`, `channel_messaging`)
    /// synchronized in `connections.config` on every reconnect so upgraded plugins project into
    /// their declared capability domains without requiring a new connection.
    async fn keep_hello_meta(&self, run: &ConnRun, hello: &wire::Hello) {
        let platform = hello
            .platform
            .clone()
            .map(Value::String)
            .unwrap_or(Value::Null);
        let connector = hello
            .connector
            .as_ref()
            .and_then(|m| serde_json::to_value(m).ok())
            .unwrap_or(Value::Null);
        let messaging = Value::Bool(provider::hello_has_messaging(hello));
        let cfg = run.cx.config();
        if cfg.get(provider::PLATFORM).unwrap_or(&Value::Null) == &platform
            && cfg.get("connector").unwrap_or(&Value::Null) == &connector
            && cfg.get(provider::CHANNEL_MESSAGING).unwrap_or(&Value::Null) == &messaging
        {
            return;
        }
        run.cx
            .connections()
            .update_config(&run.state.ws, &run.state.id, move |c| {
                c[provider::PLATFORM] = platform;
                c["connector"] = connector;
                c[provider::CHANNEL_MESSAGING] = messaging;
                true
            })
            .await;
    }

    /// One session: open, check, follow the feed until it ends.
    async fn once(&self, run: &ConnRun) -> End {
        let (s, notes, me) = match self.ext.open(&run.cx).await {
            Ok(x) => x,
            Err(OpenFail::Provider(e @ ProviderError::Auth(_))) => return End::Auth(e),
            Err(OpenFail::Provider(e @ ProviderError::Transient(_))) => return End::Failed(e),
            Err(OpenFail::Provider(e)) => return End::Fatal(e),
            Err(OpenFail::Open(e)) => {
                let fatal = matches!(
                    e,
                    OpenError::Version(_) | OpenError::Missing(_) | OpenError::Refused(_)
                );
                let auth = matches!(e, OpenError::Auth(_));
                let e = open_err(e);
                return if auth {
                    End::Auth(e)
                } else if fatal {
                    End::Fatal(e)
                } else {
                    End::Failed(e)
                };
            }
        };
        if let Err(e) = same_identity(run.cx.config(), &me) {
            s.close(1000, "account changed");
            return End::Auth(e);
        }
        self.name_account(run, &me).await;
        self.keep_hello_meta(run, s.hello()).await;
        self.ext.set_live(&run.state.id, Some(s.clone()));
        let known = provider::known_systems(&run.cx);
        let mut feed = Feed {
            hook: self,
            run,
            realm: me.realm.clone(),
            s,
            sub: None,
            last_acked: 0,
            watermark: 0,
            known,
            seen_chats: HashSet::new(),
        };
        let end = feed.follow(notes).await;
        if let End::Stopped = end {
            feed.s.close(1000, "stopping");
        }
        end
    }
}

struct Feed<'a> {
    hook: &'a ExtWsHook,
    run: &'a ConnRun,
    s: Arc<Session>,
    realm: String,
    /// The subscription batches are taken from; `None` while the remote session is not usable.
    sub: Option<String>,
    last_acked: u64,
    watermark: i64,
    known: HashSet<String>,
    /// Chats whose name was looked up this session.
    seen_chats: HashSet<String>,
}

/// A protocol violation or a lost socket: the session ends.
type Step = Result<(), End>;

/// Typed classification for a dead-lettered `ext_ws` feed item (recorded in audit & metrics).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DeadLetterReason {
    MalformedFeedItem,
    InvalidInbound,
    RuleRefused,
    NotFound,
    Conflict,
    GatewayRejected,
    TypedRejected,
}

impl DeadLetterReason {
    const fn code(self) -> &'static str {
        match self {
            Self::MalformedFeedItem => "malformed_feed_item",
            Self::InvalidInbound => "invalid_inbound",
            Self::RuleRefused => "rule_refused",
            Self::NotFound => "not_found",
            Self::Conflict => "conflict",
            Self::GatewayRejected => "gateway_rejected",
            Self::TypedRejected => "typed_rejected",
        }
    }
}

/// How an inbound pipeline error affects the `ext_ws` feed session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DeliverFailure {
    /// The feed run was stopped: exit cleanly without closing as an error or dead-lettering.
    Stopped,
    /// Infrastructure, auth/permission, or retryable failure: close session unacked so the batch retries.
    RetrySession,
    /// Single-message / business error: retain a typed dead letter and continue advancing.
    DeadLetter(DeadLetterReason),
}

/// Exhaustively classifies inbound pipeline errors by type (never by string matching).
/// Infrastructure, auth/permission, and transient gateway/typed failures end the session unacked
/// so systemic faults never silently swallow messages; single-message business errors dead-letter
/// the item so a poison message never stalls the channel feed.
fn classify_deliver_error(stopped: bool, err: &ApiError) -> DeliverFailure {
    use steve_modules::gateway::GatewayError;
    use steve_types::Retry;

    if stopped {
        return DeliverFailure::Stopped;
    }
    match err {
        ApiError::Internal(_) | ApiError::Unauthenticated | ApiError::Forbidden(_) => {
            DeliverFailure::RetrySession
        }
        ApiError::Gateway(e) => match e {
            GatewayError::Timeout(_)
            | GatewayError::LocalNodeUpdating
            | GatewayError::Startup(_)
            | GatewayError::Other(_) => DeliverFailure::RetrySession,
            GatewayError::HarnessUnavailable(u)
                if u.reason == steve_modules::gateway::HarnessUnavailableReason::Installing =>
            {
                DeliverFailure::RetrySession
            }
            GatewayError::NeedsTools
            | GatewayError::MissingCapability
            | GatewayError::UnsupportedMultimodal(_)
            | GatewayError::ToolDenied
            | GatewayError::HarnessUnavailable(_) => {
                DeliverFailure::DeadLetter(DeadLetterReason::GatewayRejected)
            }
        },
        ApiError::Typed(e) => match e.retry {
            Retry::Now | Retry::Later { .. } => DeliverFailure::RetrySession,
            Retry::Never => DeliverFailure::DeadLetter(DeadLetterReason::TypedRejected),
        },
        ApiError::Invalid(_) => DeliverFailure::DeadLetter(DeadLetterReason::InvalidInbound),
        ApiError::Rule(_) => DeliverFailure::DeadLetter(DeadLetterReason::RuleRefused),
        ApiError::NotFound(_) => DeliverFailure::DeadLetter(DeadLetterReason::NotFound),
        ApiError::Conflict(_) => DeliverFailure::DeadLetter(DeadLetterReason::Conflict),
    }
}

impl Feed<'_> {
    fn conn(&self) -> &str {
        &self.run.state.id
    }

    fn now(&self) -> i64 {
        self.hook.channels.now()
    }

    async fn follow(&mut self, mut notes: mpsc::Receiver<Note>) -> End {
        if let Err(e) = self.on_status(self.s.status(), true).await {
            return e;
        }
        loop {
            let note = tokio::select! {
                _ = self.run.stop.cancelled() => return End::Stopped,
                _ = self.s.closed() => return End::Lost(self.s.close_reason().unwrap_or_default()),
                n = notes.recv() => n,
            };
            let Some(note) = note else {
                return End::Lost(self.s.close_reason().unwrap_or_default());
            };
            let r = match note.method.as_str() {
                "changes.batch" => self.batch(&note.params).await,
                "session.status" => match Status::parse(&note.params, None) {
                    Ok(st) => self.on_status(st, false).await,
                    Err(e) => self.violation(&e),
                },
                "push.status" => {
                    let st = note.params.get("status").and_then(Value::as_str);
                    self.s.set_upstream_connected(st == Some("ok"));
                    if st != Some("ok") {
                        tracing::warn!(
                            conn = self.conn(),
                            status = st.unwrap_or("?"),
                            "ext_ws: the channel service's upstream is not ok; gaps are expected"
                        );
                    }
                    Ok(())
                }
                "metrics.report" => {
                    match wire::PluginMeters::parse(&note.params) {
                        Ok(meters) => self.s.record_plugin_meters(&meters),
                        Err(why) => tracing::debug!(
                            conn = self.conn(),
                            why,
                            "ext_ws: invalid metrics.report ignored"
                        ),
                    }
                    Ok(())
                }
                other => {
                    tracing::debug!(
                        conn = self.conn(),
                        method = other,
                        "ext_ws: unknown notification ignored"
                    );
                    Ok(())
                }
            };
            if let Err(end) = r {
                if self.run.stop.is_cancelled() {
                    return End::Stopped;
                }
                return end;
            }
        }
    }

    fn violation(&self, why: &str) -> Step {
        tracing::warn!(conn = self.conn(), "ext_ws: protocol violation: {why}");
        self.s.close(1008, "protocol violation");
        Err(End::Lost(format!("protocol violation: {why}")))
    }

    fn lost(&self, e: &CallError) -> End {
        match e {
            CallError::Rpc(r)
                if matches!(r.reason, Reason::Unauthorized | Reason::AccountChanged) =>
            {
                self.s.close(1000, "re-authorization needed");
                End::Auth(call_err(e.clone()))
            }
            e => {
                self.s.close(1000, "request failed");
                End::Lost(e.to_string())
            }
        }
    }

    /// A session status from hello or a notification (§9.2): usable → (re)check the identity
    /// and subscribe; expired or locked → shown, nothing taken from the feed until it is back.
    async fn on_status(&mut self, st: Status, first: bool) -> Step {
        let was = self.s.status().status;
        self.s.set_status(st.clone());
        ExtWs::remember_write_policy(&self.run.cx, &self.s).await;
        self.lift_refusals(st.write_policy).await;
        let cx = &self.run.cx;
        match st.status {
            SessionStatus::Ok => {
                if first || was != SessionStatus::Ok || self.sub.is_none() {
                    if !first {
                        let me = provider::me(&self.s).await.map_err(|e| self.lost(&e))?;
                        if let Err(e) = same_identity(cx.config(), &me) {
                            self.s.close(1000, "account changed");
                            return Err(End::Auth(e));
                        }
                        self.hook.name_account(self.run, &me).await;
                    }
                    self.subscribe().await?;
                    let now = self.hook.channels.now();
                    let conn_id = self.conn().to_owned();
                    let _ = self
                        .hook
                        .channels
                        .modules()
                        .blocking(move |m| {
                            m.store.write(|w| {
                                steve_store::channel_spaces::registration::clear_membership_verified_for_connection(
                                    w,
                                    &conn_id,
                                    now,
                                )
                            })?;
                            Ok(())
                        })
                        .await;
                    cx.report(Health::Ok).await;
                }
                Ok(())
            }
            SessionStatus::Expired | SessionStatus::Locked => {
                self.sub = None;
                let now = self.hook.channels.now();
                let conn_id = self.conn().to_owned();
                let _ = self
                    .hook
                    .channels
                    .modules()
                    .blocking(move |m| {
                        m.store.write(|w| {
                            steve_store::channel_spaces::registration::clear_membership_verified_for_connection(
                                w,
                                &conn_id,
                                now,
                            )
                        })?;
                        Ok(())
                    })
                    .await;
                let mut msg = if st.status == SessionStatus::Expired {
                    steve_i18n::t!("channels.ext_ws.session_expired")
                } else {
                    steve_i18n::t!("channels.ext_ws.session_locked")
                };
                if let Some(r) = st.reason.as_deref().filter(|r| !r.trim().is_empty()) {
                    msg = format!("{msg}（{r}）");
                }
                // shown on the connection; the socket stays and the remote brings it back
                cx.report(Health::Failed(msg)).await;
                Ok(())
            }
        }
    }

    /// The service may write again (§3.6): what the Hub remembered of its refusals is lifted, the
    /// connection's at once (`restricted`), its chats' too when nothing is refused (`allowed`).
    async fn lift_refusals(&self, policy: WritePolicy) {
        if policy == WritePolicy::Forbidden {
            return;
        }
        let every = policy == WritePolicy::Allowed;
        let conn = self.conn().to_owned();
        let conn_for_log = conn.clone();
        match self
            .hook
            .channels
            .modules()
            .blocking(move |m| {
                m.store
                    .write(|w| Ok(crate::write_blocks::lift_connection(w, &conn, every)?))
            })
            .await
        {
            Ok(true) => tracing::info!(conn = %conn_for_log, "ext_ws: writes allowed again"),
            Ok(false) => {}
            Err(e) => {
                tracing::warn!(conn = %conn_for_log, "ext_ws: refused writes not lifted: {e}")
            }
        }
    }

    async fn saved(&self) -> Option<Saved> {
        let queries = self.run.queries.clone();
        let raw = self
            .hook
            .channels
            .blocking(move |_| queries.cursor(CURSOR))
            .await
            .ok()??;
        let v: Value = serde_json::from_str(&raw).ok()?;
        Some(Saved {
            cursor: v
                .get("cursor")
                .and_then(Value::as_str)
                .filter(|c| !c.is_empty())
                .map(str::to_string),
            at: v.get("at").and_then(Value::as_i64).unwrap_or(0),
        })
    }

    async fn save(&self, s: &Saved) -> Result<(), ApiError> {
        let queries = self.run.queries.clone();
        let payload = json!({"cursor": s.cursor, "at": s.at}).to_string();
        self.hook
            .channels
            .blocking(move |_| queries.save_cursor(CURSOR, &payload))
            .await
    }

    async fn subscribe_from(&self, from: Value) -> Result<Value, CallError> {
        self.s
            .call(
                "changes.subscribe",
                json!({"from": from}),
                self.s.timing().call,
            )
            .await
    }

    /// Resumes after the saved cursor, or starts at now (§5.1, §5.7). A lost resume point is a gap
    /// of every chat from when it was saved to the new watermark, read back as backfill.
    async fn subscribe(&mut self) -> Step {
        let saved = self.saved().await;
        let mut repair_from: Option<i64> = None;
        let r = match saved.as_ref().and_then(|s| s.cursor.clone()) {
            Some(c) => match self.subscribe_from(json!({"cursor": c})).await {
                Err(CallError::Rpc(e))
                    if matches!(e.reason, Reason::UnknownCursor | Reason::CursorTooOld) =>
                {
                    tracing::warn!(
                        conn = self.conn(),
                        "ext_ws: the saved cursor is not a resume point ({}); starting at now",
                        e.reason.name()
                    );
                    repair_from = saved.as_ref().map(|s| s.at);
                    self.subscribe_from(json!("now")).await
                }
                r => r,
            },
            None => {
                // subscribed before, never got a batch: what came in meanwhile is a gap
                repair_from = saved.as_ref().map(|s| s.at).filter(|at| *at > 0);
                self.subscribe_from(json!("now")).await
            }
        };
        let v = r.map_err(|e| self.lost(&e))?;
        let Ok(sub) = wire::id(&v, "subscription") else {
            return self.violation("a subscription without an id");
        };
        let now = self.now();
        let watermark = wire::time(&v, "watermark_ms", now).unwrap_or(now);
        let next_seq = v.get("next_seq").and_then(Value::as_u64).unwrap_or(1);
        self.sub = Some(sub);
        self.last_acked = next_seq.saturating_sub(1);
        self.watermark = watermark;
        let resumed = v.get("resumed").and_then(Value::as_bool).unwrap_or(false);
        if !resumed {
            // the next start's repair begins here until a batch gives a cursor
            if let Err(e) = self
                .save(&Saved {
                    cursor: None,
                    at: watermark,
                })
                .await
            {
                tracing::warn!(conn = self.conn(), "ext_ws: resume point not saved: {e}");
            }
            if let Some(from) = repair_from.filter(|f| *f < watermark) {
                self.repair(None, from, watermark).await?;
            }
        }
        Ok(())
    }

    /// One batch (§5.3): redelivery → re-ack; else bodies fetched, every message through the
    /// pipeline, gaps repaired, the cursor saved, then the ack.
    async fn batch(&mut self, p: &Value) -> Step {
        let Some(sub) = self.sub.clone() else {
            // not subscribed (the remote session is not usable): taken again after resume
            return Ok(());
        };
        if p.get("subscription").and_then(Value::as_str) != Some(sub.as_str()) {
            return Ok(());
        }
        let Some(seq) = p.get("seq").and_then(Value::as_u64) else {
            return self.violation("a batch without a seq");
        };
        let Some(cursor) = p
            .get("cursor")
            .and_then(Value::as_str)
            .filter(|c| wire::opaque_ok(c, 1024))
            .map(str::to_string)
        else {
            return self.violation("a batch without a valid cursor");
        };
        let items = p.get("items").and_then(Value::as_array);
        let items: &[Value] = items.map_or(&[], |v| v.as_slice());
        if items.len() > self.s.limits().max_batch_items {
            return self.violation("a batch over max_batch_items");
        }
        if seq <= self.last_acked {
            return self.ack(&sub, seq).await;
        }
        let now = self.now();
        let max_text = self.s.limits().max_text_bytes;
        let mut metas: Vec<WireMessage> = Vec::new();
        let mut bodies: Vec<Option<WireMessage>> = Vec::new();
        let mut reactions: Vec<crate::ReactionEvent> = Vec::new();
        let mut gaps: Vec<(Option<Vec<String>>, i64, i64)> = Vec::new();
        let mut chats: Vec<(String, String)> = Vec::new();
        for (index, it) in items.iter().enumerate() {
            match it.get("type").and_then(Value::as_str) {
                Some("message") => match WireMessage::meta(it, now, true) {
                    Ok(m) => {
                        let inline = it
                            .get("message")
                            .filter(|_| self.s.has("changes.inline_body"))
                            .and_then(|b| WireMessage::parse(b, now, max_text).ok())
                            .filter(|b| b.chat_id == m.chat_id && b.source_id == m.source_id);
                        metas.push(m);
                        bodies.push(inline);
                    }
                    Err(e) => {
                        self.retain_dead_letter(
                            it["chat_id"].as_str().unwrap_or_default(),
                            &format!("fp:batch:{cursor}:{index}"),
                            it,
                            DeadLetterReason::MalformedFeedItem,
                            &e,
                        )
                        .await?
                    }
                },
                Some("reaction") => match wire::reaction(it, now, &self.realm) {
                    Ok(r) => reactions.push(r),
                    Err(e) => {
                        tracing::warn!(conn = self.conn(), "ext_ws: reaction dropped: {e}")
                    }
                },
                Some("gap") => match gap(it, now) {
                    Ok(g) => gaps.push(g),
                    Err(e) => tracing::warn!(conn = self.conn(), "ext_ws: gap dropped: {e}"),
                },
                Some("participants") => {
                    self.participants(it).await;
                }
                Some("event") => {
                    self.connector_event(it).await?;
                }
                Some("chat") => {
                    if let (Ok(c), Some(ch)) = (
                        wire::id(it, "chat_id"),
                        it.get("change").and_then(Value::as_str),
                    ) {
                        chats.push((c, ch.to_string()));
                    }
                }
                // message_recalled, message_edited and unknown types: skipped, still acked
                _ => {}
            }
        }
        self.fetch_bodies(&metas, &mut bodies).await?;
        for (meta, body) in metas.into_iter().zip(bodies) {
            let mut m = match body {
                Some(mut b) => {
                    // the item is what the feed says about delivery and authorship
                    b.is_mine = meta.is_mine;
                    b.source_id = meta.source_id.clone();
                    b
                }
                None => {
                    let mut m = meta;
                    m.raw = json!({"body_unavailable": true});
                    m
                }
            };
            if m.created_ms < self.watermark {
                tracing::info!(
                    conn = self.conn(),
                    "ext_ws: a message from before the watermark, only recorded"
                );
                m.raw = json!({"before_watermark": true, "raw": m.raw});
                let msg = provider::inbound(&m, &self.realm, &self.known, "ws").backfill();
                self.deliver(msg).await?;
            } else {
                let msg = provider::inbound(&m, &self.realm, &self.known, "ws");
                self.deliver(msg).await?;
            }
        }
        for (list, from, to) in gaps {
            self.repair(list, from, to).await?;
        }
        for reaction in reactions {
            if let Err(e) = self.run.inbound.reaction(reaction).await {
                if self.run.inbound.is_stopped() {
                    return Err(End::Stopped);
                }
                tracing::warn!(conn = self.conn(), "ext_ws: reaction not stored: {e}");
            }
        }
        for (chat, change) in chats {
            self.chat_change(&chat, &change).await;
        }
        // stored, then acked (§5.3 step 6)
        let saved = Saved {
            cursor: Some(cursor),
            at: self.now(),
        };
        if let Err(e) = self.save(&saved).await {
            tracing::warn!(
                conn = self.conn(),
                "ext_ws: cursor not saved, not acked: {e}"
            );
            self.s.close(1011, "cursor not saved");
            return Err(End::Lost(format!("cursor not saved: {e}")));
        }
        self.ack(&sub, seq).await
    }

    async fn ack(&mut self, sub: &str, seq: u64) -> Step {
        match self
            .s
            .call(
                "changes.ack",
                json!({"subscription": sub, "seq": seq}),
                self.s.timing().call,
            )
            .await
        {
            Ok(_) => {
                self.last_acked = self.last_acked.max(seq);
                Ok(())
            }
            Err(CallError::Rpc(e)) => {
                tracing::warn!(conn = self.conn(), seq, "ext_ws: ack refused: {e}");
                Ok(())
            }
            Err(e) => Err(self.lost(&e)),
        }
    }

    /// `messages.get` for every item without an inlined body, in chunks; a body that cannot be
    /// found stays `None` (stored as metadata only).
    async fn fetch_bodies(
        &self,
        metas: &[WireMessage],
        bodies: &mut [Option<WireMessage>],
    ) -> Step {
        let missing: Vec<usize> = (0..metas.len()).filter(|i| bodies[*i].is_none()).collect();
        let now = self.now();
        let max_text = self.s.limits().max_text_bytes;
        for chunk in missing.chunks(self.s.limits().max_ids_per_call.max(1)) {
            let items: Vec<Value> = chunk
                .iter()
                .map(|i| {
                    let m = &metas[*i];
                    let mut o = json!({"chat_id": m.chat_id, "source_id": m.source_id});
                    if let Some(id) = &m.id {
                        o["id"] = id.clone().into();
                    }
                    o
                })
                .collect();
            let v = ExtWs::read(
                &self.s,
                "messages.get",
                json!({"items": items}),
                self.s.timing().call,
            )
            .await;
            let v = match v {
                Ok(v) => v,
                Err(e @ (CallError::Closed(_) | CallError::Timeout)) => return Err(self.lost(&e)),
                Err(e) => {
                    tracing::warn!(conn = self.conn(), "ext_ws: bodies not fetched: {e}");
                    continue;
                }
            };
            let got = v.get("messages").and_then(Value::as_array);
            for (k, i) in chunk.iter().enumerate() {
                let body = got
                    .and_then(|a| a.get(k))
                    .filter(|b| !b.is_null())
                    .and_then(|b| match WireMessage::parse(b, now, max_text) {
                        Ok(b) => Some(b),
                        Err(e) => {
                            tracing::warn!(conn = self.conn(), "ext_ws: a body dropped: {e}");
                            None
                        }
                    })
                    .filter(|b| b.chat_id == metas[*i].chat_id);
                bodies[*i] = body;
            }
        }
        Ok(())
    }

    /// One message through the pipeline (its dedupe drops what is already stored). Single-message
    /// business errors are retained as typed dead letters so one poison message never stalls the
    /// feed; only storage / infrastructure failures end the session unacked.
    async fn deliver(&mut self, mut msg: InboundMessage) -> Step {
        if self.s.hello().connector.is_some() {
            for a in &mut msg.attachments {
                if let Some(key) = a["key"].as_str() {
                    a["reference_id"] = crate::connector::reference_id(
                        self.conn(),
                        &msg.space_ext_id,
                        msg.source_id.as_deref().unwrap_or(&msg.external_id),
                        key,
                    )
                    .into();
                }
            }
            // Rich bodies are represented by text + checked metadata/references, not opaque blobs.
            msg.raw = json!({"connector": true});
        }
        if msg.space_name.is_none() && !self.seen_chats.contains(&msg.space_ext_id) {
            self.seen_chats.insert(msg.space_ext_id.clone());
            if self.unknown_chat(&msg.space_ext_id).await
                && let Some(c) = self.chat(&msg.space_ext_id).await
            {
                msg.space_name = c.name;
                msg.space_kind = msg.space_kind.or(c.kind);
            }
        }
        let queries = self.run.queries.clone();
        let conn_id = self.conn().to_string();
        let chat_id = msg.space_ext_id.clone();
        let source_id = msg
            .source_id
            .as_deref()
            .unwrap_or(&msg.external_id)
            .to_string();
        let probe_msg = msg.clone();
        let skip = self
            .hook
            .channels
            .blocking(move |ch| {
                if queries.known(&probe_msg).unwrap_or(false) {
                    return Ok(true);
                }
                let key = DeadLetterKey {
                    connection: &conn_id,
                    chat: &chat_id,
                    source: &source_id,
                };
                Ok(ch.store().read(|r| channel_feed::has_dead_letter(r, key))?)
            })
            .await
            .map_err(|e| {
                self.s.close(1011, "dead letter lookup failed");
                End::Lost(format!("dead letter lookup failed: {e}"))
            })?;
        if skip {
            return Ok(());
        }
        let rejected = msg.clone();
        match self.run.inbound.message(msg).await {
            Ok(_) => Ok(()),
            Err(e) => match classify_deliver_error(self.run.inbound.is_stopped(), &e) {
                DeliverFailure::Stopped => {
                    tracing::debug!(conn = self.conn(), "ext_ws: stopped: {e}");
                    Err(End::Stopped)
                }
                DeliverFailure::RetrySession => {
                    tracing::warn!(conn = self.conn(), "ext_ws: message not stored: {e}");
                    self.s.close(1011, "message not stored");
                    Err(End::Lost(format!("message not stored: {e}")))
                }
                DeliverFailure::DeadLetter(reason) => {
                    self.dead_letter(&rejected, reason, &e.to_string()).await?;
                    Ok(())
                }
            },
        }
    }

    async fn dead_letter(
        &self,
        msg: &InboundMessage,
        reason: DeadLetterReason,
        error: &str,
    ) -> Step {
        let handle = |h: &crate::channel::HandleRef| json!({"system": h.system, "handle": h.handle, "extra": h.extra});
        let payload = json!({"chat_id": msg.space_ext_id, "id": msg.external_id,
            "source_id": msg.source_id, "text": msg.text, "raw": msg.raw,
            "created": msg.created, "edited": msg.edited, "mine": msg.mine,
            "backfill": msg.backfill, "attachments": msg.attachments,
            "sender": {"handle": handle(&msg.sender.handle), "aliases": msg.sender.aliases.iter().map(handle).collect::<Vec<_>>(),
                "display_name": msg.sender.display_name, "is_bot": msg.sender.is_bot, "external": msg.sender.external},
            "mentions": msg.mentions.iter().map(|m| json!({"handle": m.handle.as_ref().map(handle), "name": m.name, "is_connection": m.is_connection})).collect::<Vec<_>>(),
            "thread_key": msg.thread_key, "reply_to": msg.reply_to, "root_id": msg.root_id,
            "event_id": msg.event_id, "space_kind": msg.space_kind, "space_name": msg.space_name,
            "via": msg.via});
        self.retain_dead_letter(
            &msg.space_ext_id,
            msg.source_id.as_deref().unwrap_or(&msg.external_id),
            &payload,
            reason,
            error,
        )
        .await
    }

    async fn retain_dead_letter(
        &self,
        chat: &str,
        source: &str,
        payload: &Value,
        reason: DeadLetterReason,
        error: &str,
    ) -> Step {
        let (ws, conn_id, chat_owned, source_owned, payload, error_owned, now) = (
            self.run.state.ws.clone(),
            self.conn().to_string(),
            chat.to_string(),
            source.to_string(),
            payload.clone(),
            error.to_string(),
            self.now(),
        );
        let inserted = self
            .hook
            .channels
            .blocking(move |ch| {
                let key = DeadLetterKey {
                    connection: &conn_id,
                    chat: &chat_owned,
                    source: &source_owned,
                };
                ch.store().write(|w| {
                    let inserted =
                        channel_feed::retain_dead_letter(w, key, &payload, &error_owned, now)?;
                    if inserted {
                        steve_store::audit_repo::record(
                            w,
                            &ws,
                            "steve",
                            "channel.dead_letter",
                            &conn_id,
                            &json!({"chat_id": chat_owned, "source_id": source_owned, "reason": reason.code()}),
                        )?;
                    }
                    Ok::<_, ApiError>(inserted)
                })
            })
            .await
            .map_err(|e| {
                self.s.close(1011, "dead letter not stored");
                End::Lost(format!("dead letter not stored: {e}"))
            })?;
        if inserted {
            metrics::counter!(
                "steve_channel_ext_ws_dead_letters_total",
                "reason" => reason.code()
            )
            .increment(1);
        }
        tracing::warn!(
            conn = self.conn(),
            chat,
            source,
            reason = reason.code(),
            error,
            "ext_ws: message retained as dead letter"
        );
        Ok(())
    }

    async fn unknown_chat(&self, chat: &str) -> bool {
        let (ws, conn, chat) = (
            self.run.state.ws.clone(),
            self.conn().to_string(),
            chat.to_string(),
        );
        self.hook
            .channels
            .blocking(move |ch| {
                Ok(ch
                    .store()
                    .read(|r| crate::spaces::find(r, &ws, &conn, &chat))?
                    .is_none())
            })
            .await
            .unwrap_or(false)
    }

    /// Participant IDs and aliases use the same identity normalization as message senders.
    async fn participants(&self, item: &Value) {
        if self.s.hello().connector.is_none() {
            return;
        }
        let (Ok(chat), Some(members)) = (
            wire::id(item, "conversation_id"),
            item["members"].as_array().filter(|m| m.len() <= 256),
        ) else {
            return;
        };
        let members = members
            .iter()
            .filter_map(|v| {
                let wire = wire::WireSender::parse(v).ok()?;
                let sender = provider::sender(&wire, &self.realm, &self.known);
                Some(crate::channel::MemberInfo {
                    handle: sender.handle,
                    aliases: sender.aliases,
                    name: sender.display_name.unwrap_or_default(),
                    role: if sender.is_bot {
                        "bot".into()
                    } else {
                        v["role"]
                            .as_str()
                            .filter(|r| matches!(*r, "owner" | "admin" | "member"))
                            .unwrap_or("member")
                            .into()
                    },
                    external: sender.external,
                })
            })
            .collect::<Vec<_>>();
        let event = if item["change"] == "removed" {
            SpaceEvent::MembersRemoved {
                space_ext_id: chat,
                has_external: None,
                members: members.into_iter().map(|m| m.handle).collect(),
            }
        } else {
            SpaceEvent::MembersAdded {
                space_ext_id: chat,
                has_external: None,
                members,
            }
        };
        if let Err(e) = self.run.inbound.space_event(event).await {
            tracing::warn!(
                conn = self.conn(),
                "connector participants not applied: {e}"
            );
        }
    }

    /// The remote describes platform objects, never Hub IDs or visibility. EventSink binds
    /// privacy to this connection's owner and persists the stable event ID before we ack.
    async fn connector_event(&self, item: &Value) -> Step {
        let Some(manifest) = &self.s.hello().connector else {
            return Ok(());
        };
        let Some(kind) = item["event_type"]
            .as_str()
            .filter(|k| manifest.events.iter().any(|e| e == k))
        else {
            return Ok(());
        };
        let (Ok(id), Ok(occurred)) = (
            wire::id(item, "event_id"),
            wire::time(item, "occurred_ms", self.now()),
        ) else {
            tracing::warn!(
                conn = self.conn(),
                "connector event has invalid identity/time"
            );
            return Ok(());
        };
        let summary = item["summary"]
            .as_str()
            .unwrap_or(kind)
            .chars()
            .take(1000)
            .collect::<String>();
        let mut event = steve_flow::RawEvent::new(
            "connector",
            kind,
            format!("event:{}", wire::idempotency_key(&id)),
            occurred,
            &summary,
        );
        event.thread_key = wire::opt_id(item, "topic_id").ok().flatten();
        event.scope_ext_id = wire::opt_id(item, "conversation_id").ok().flatten();
        // Only checked reference metadata accompanies events. No eager remote object/download.
        event.payload = json!({"connector": manifest.id, "event_id": id,
            "conversation_id": event.scope_ext_id, "topic_id": event.thread_key});
        if occurred < self.watermark {
            event.record_only = Some("before connector watermark".into());
        }
        match self.run.inbound.connector_event(event).await {
            Ok(_) => Ok(()),
            Err(e) => match classify_deliver_error(self.run.inbound.is_stopped(), &e) {
                DeliverFailure::Stopped => Err(End::Stopped),
                DeliverFailure::RetrySession => {
                    self.s.close(1011, "event not stored");
                    Err(End::Lost(format!("event not stored: {e}")))
                }
                DeliverFailure::DeadLetter(reason) => {
                    tracing::warn!(
                        conn = self.conn(),
                        reason = reason.code(),
                        "connector event dropped: {e}"
                    );
                    Ok(())
                }
            },
        }
    }

    /// `chats.get`, best effort.
    async fn chat(&self, chat: &str) -> Option<Chat> {
        let v = ExtWs::read(
            &self.s,
            "chats.get",
            json!({"chat_id": chat}),
            self.s.timing().call,
        )
        .await
        .ok()?;
        Chat::parse(&v).ok().filter(|c| c.chat_id == chat)
    }

    /// A `chat` item (§5.2): joined, left, renamed; members changes are not followed.
    async fn chat_change(&self, chat: &str, change: &str) {
        let ev = match change {
            "joined" => {
                let c = self.chat(chat).await;
                SpaceEvent::Joined {
                    space_ext_id: chat.to_string(),
                    name: c.as_ref().and_then(|c| c.name.clone()),
                    has_external: c.map(|c| c.has_external),
                }
            }
            "left" => SpaceEvent::Left {
                space_ext_id: chat.to_string(),
                archived: false,
            },
            "renamed" => {
                let c = self.chat(chat).await;
                SpaceEvent::Updated {
                    space_ext_id: chat.to_string(),
                    name: c.as_ref().and_then(|c| c.name.clone()),
                    has_external: c.map(|c| c.has_external),
                }
            }
            _ => return,
        };
        if let Err(e) = self.run.inbound.space_event(ev).await {
            tracing::warn!(conn = self.conn(), "ext_ws: chat change not applied: {e}");
        }
    }

    /// The chats this connection sees (for a gap of every chat).
    async fn my_chats(&self) -> Vec<String> {
        let (ws, conn) = (self.run.state.ws.clone(), self.conn().to_string());
        self.hook
            .channels
            .blocking(move |ch| {
                Ok(ch.store().read(|r| {
                    steve_store::channel_spaces::recent_visible_chats(
                        r,
                        &ws,
                        &conn,
                        GAP_CHATS as u64,
                    )
                })?)
            })
            .await
            .unwrap_or_default()
    }

    /// Reads `[from, to)` of the listed chats (`None`: every chat of the connection) back as
    /// backfill, at most 10 pages of 50 per chat (§5.5); what could not be read is noted.
    async fn repair(&mut self, chats: Option<Vec<String>>, from: i64, to: i64) -> Step {
        // Connector history is pull-only. A gap is observable, not permission to import history.
        if self.s.hello().connector.is_some() {
            tracing::warn!(
                conn = self.conn(),
                from,
                to,
                "connector gap: history not backfilled"
            );
            return Ok(());
        }
        if from >= to {
            return Ok(());
        }
        let chats = match chats {
            Some(c) => c.into_iter().take(GAP_CHATS).collect(),
            None => self.my_chats().await,
        };
        let now = self.now();
        for chat in chats {
            let r = provider::read_range(
                &self.s,
                &chat,
                from,
                to,
                GAP_PAGE * GAP_PAGES,
                GAP_PAGE,
                GAP_PAGES,
                now,
            )
            .await;
            let complete = match r {
                Ok((msgs, complete)) => {
                    for m in msgs {
                        let msg = provider::inbound(&m, &self.realm, &self.known, "history");
                        self.deliver(msg.backfill()).await?;
                    }
                    complete
                }
                Err(e @ (CallError::Closed(_) | CallError::Timeout)) => {
                    self.note_missing(&chat, from, to).await;
                    return Err(self.lost(&e));
                }
                Err(e) => {
                    tracing::warn!(conn = self.conn(), chat, "ext_ws: gap not read: {e}");
                    false
                }
            };
            if !complete {
                self.note_missing(&chat, from, to).await;
            }
        }
        Ok(())
    }

    /// One line in the next report: messages of the chat in `[from, to)` may be missing (§5.5).
    async fn note_missing(&self, chat: &str, from: i64, to: i64) {
        let (ws, conn, chat_owned) = (
            self.run.state.ws.clone(),
            self.conn().to_string(),
            chat.to_string(),
        );
        let now = self.now();
        let fmt = |ms: i64| {
            chrono::DateTime::from_timestamp_millis(ms)
                .map(|t| t.format("%Y-%m-%d %H:%M UTC").to_string())
                .unwrap_or_default()
        };
        let from_s = fmt(from);
        let to_s = fmt(to);
        let r = self
            .hook
            .channels
            .blocking(move |ch| {
                ch.store().write(|w| -> Result<(), ApiError> {
                    let label = crate::spaces::find(w, &ws, &conn, &chat_owned)?
                        .map(|s| crate::spaces::display_title(w, &s))
                        .transpose()?
                        .unwrap_or_else(|| chat_owned.clone());
                    let text = format!(
                        "「{label}」在 {from_s} 到 {to_s} 之间的消息可能不全（渠道服务没能补齐）"
                    );
                    steve_store::DigestNotes(w).add(&ws, &text, None, None, now)?;
                    Ok(())
                })
            })
            .await;
        tracing::warn!(
            conn = self.conn(),
            chat,
            from,
            to,
            "ext_ws: messages may be missing"
        );
        if let Err(e) = r {
            tracing::warn!(
                conn = self.conn(),
                "ext_ws: missing messages not noted: {e}"
            );
        }
    }
}

/// A `gap` item: its chats (`None`: every chat), from, to.
fn gap(it: &Value, now: i64) -> Result<(Option<Vec<String>>, i64, i64), String> {
    let chats = it
        .get("chats")
        .and_then(Value::as_array)
        .ok_or("a gap without chats")?;
    let list = if chats.iter().any(|c| c.as_str() == Some("*")) {
        None
    } else {
        Some(
            chats
                .iter()
                .filter_map(Value::as_str)
                .filter(|c| wire::opaque_ok(c, 256))
                .map(str::to_string)
                .collect(),
        )
    };
    let from = it
        .get("from_ms")
        .and_then(Value::as_i64)
        .ok_or("a gap without from_ms")?;
    let to = it
        .get("to_ms")
        .and_then(Value::as_i64)
        .ok_or("a gap without to_ms")?;
    if from < 0 || to < from || to > now + wire::MAX_AHEAD_MS {
        return Err("a gap with a bad range".into());
    }
    Ok((list, from, to))
}

#[cfg(test)]
mod retry_sequence_tests {
    use std::time::Duration;
    #[test]
    fn feed_caps_and_stable_run_resets_the_wait() {
        let policy = super::super::session::Timing::default().reconnect_backoff();
        let mut attempt = 0;
        for (n, seconds) in [1, 2, 4, 8, 16, 32, 64, 128, 256, 300, 300]
            .into_iter()
            .enumerate()
        {
            let cap = policy.supervised(&mut attempt, Duration::ZERO, &mut rand::rng());
            assert_eq!(cap, Duration::from_secs(seconds), "restart {n}");
            for _ in 0..64 {
                let wait = steve_runtime::policy::Jitter::Full.milliseconds(cap, &mut rand::rng());
                assert!(wait <= cap);
                assert_eq!(wait.subsec_nanos() % 1_000_000, 0);
            }
        }
        assert_eq!(
            policy.supervised(&mut attempt, Duration::from_secs(59), &mut rand::rng()),
            Duration::from_secs(300)
        );
        assert_eq!(
            policy.supervised(&mut attempt, Duration::from_secs(60), &mut rand::rng()),
            Duration::from_secs(1)
        );
        assert_eq!(
            policy.supervised(&mut attempt, Duration::ZERO, &mut rand::rng()),
            Duration::from_secs(2)
        );
    }

    #[test]
    fn deliver_error_classification_retries_systemic_and_dead_letters_business_errors() {
        use super::{DeadLetterReason, DeliverFailure, classify_deliver_error};
        use steve_modules::ApiError;
        use steve_modules::gateway::{GatewayError, TimeoutPhase};
        use steve_types::{Code, Error as TypedError, Retry};

        assert_eq!(
            classify_deliver_error(true, &ApiError::Internal("db busy".into())),
            DeliverFailure::Stopped
        );
        assert_eq!(
            classify_deliver_error(true, &ApiError::conflict("run stopped")),
            DeliverFailure::Stopped
        );

        let retry_cases = [
            ApiError::Internal("disk full".into()),
            ApiError::Unauthenticated,
            ApiError::forbidden("denied"),
            ApiError::Gateway(GatewayError::Timeout(TimeoutPhase::Execution)),
            ApiError::Gateway(GatewayError::LocalNodeUpdating),
            ApiError::Gateway(GatewayError::Startup("spawn failed".into())),
            ApiError::Gateway(GatewayError::Other("model unavailable".into())),
            ApiError::typed(TypedError::later(Code::Unavailable, "store unavailable")),
            ApiError::typed(TypedError::new(Code::Busy, "contended").retry(Retry::Now)),
        ];
        for err in retry_cases {
            assert_eq!(
                classify_deliver_error(false, &err),
                DeliverFailure::RetrySession,
                "{err:?}"
            );
        }

        let dead_letter_cases = [
            (
                ApiError::not_found("空间"),
                DeadLetterReason::NotFound,
                "not_found",
            ),
            (
                ApiError::not_found("消息"),
                DeadLetterReason::NotFound,
                "not_found",
            ),
            (
                ApiError::invalid("external_id"),
                DeadLetterReason::InvalidInbound,
                "invalid_inbound",
            ),
            (
                ApiError::rule("reserved id"),
                DeadLetterReason::RuleRefused,
                "rule_refused",
            ),
            (
                ApiError::conflict("already stored"),
                DeadLetterReason::Conflict,
                "conflict",
            ),
            (
                ApiError::Gateway(GatewayError::NeedsTools),
                DeadLetterReason::GatewayRejected,
                "gateway_rejected",
            ),
            (
                ApiError::Gateway(GatewayError::MissingCapability),
                DeadLetterReason::GatewayRejected,
                "gateway_rejected",
            ),
            (
                ApiError::Gateway(GatewayError::UnsupportedMultimodal("image/webp".into())),
                DeadLetterReason::GatewayRejected,
                "gateway_rejected",
            ),
            (
                ApiError::Gateway(GatewayError::ToolDenied),
                DeadLetterReason::GatewayRejected,
                "gateway_rejected",
            ),
            (
                ApiError::typed(TypedError::new(Code::NotFound, "missing entity")),
                DeadLetterReason::TypedRejected,
                "typed_rejected",
            ),
        ];
        for (err, expected_reason, expected_code) in dead_letter_cases {
            assert_eq!(
                classify_deliver_error(false, &err),
                DeliverFailure::DeadLetter(expected_reason),
                "{err:?}"
            );
            assert_eq!(expected_reason.code(), expected_code);
        }
        assert_eq!(
            DeadLetterReason::MalformedFeedItem.code(),
            "malformed_feed_item"
        );
    }
}
