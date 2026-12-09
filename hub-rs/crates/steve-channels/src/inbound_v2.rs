//! Unified `channel.v2` inbound consumer bridging all 16 [`InboundEvent`] variants into Hub
//! storage, rules/automation, live-turn callbacks, and audience/avatar metadata.
//!
//! Security & loop-prevention invariants:
//! - [`ActorOrigin::SelfViaPlugin`] echoes NEVER trigger rules, responders, or owner takeover
//!   (even if an echo races ahead of the outbound receipt).
//! - [`ActorOrigin::SelfManual`] marks owner presence, supersedes waiting drafts, and cancels
//!   active Bot live turns in the same space.
//! - [`ActorOrigin::System`] and [`ActorOrigin::Unknown`] are treated fail-safe (recorded without
//!   triggering automation).
//! - [`InboundEvent::SystemNotice`] persists strictly with `kind = system_notice` and NEVER enters
//!   message rules or LLM replies.
//! - [`InboundEvent::SpaceUpdated`] persists space avatars exclusively through
//!   [`crate::avatars::sync_space_v2_metadata`] (proxy-only opaque `avatar_asset_id`, zero raw
//!   external URL forwarding).
//! - [`InboundEvent::InteractionTriggered`] enforces second-layer fail-closed validation via
//!   [`crate::live_turn::LiveTurnBridge::handle_interaction_event`], propagates Stop to the
//!   underlying `steve-core` guest thread, and fast-acks unknown actions with `ActionExpired`.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::sync::{OwnedSemaphorePermit, Semaphore, watch};

use serde_json::{Value, json};
use steve_channel_api::{
    ActorOrigin, AuthState, ChannelErrorCode, CommandEvent, ContentBlock, ExternalBoundary,
    IdempotencyKey, IdentityKeyKind, InboundEnvelope, InboundEvent, InlineNode, InteractionAck,
    InteractionEvent, MemberRole, MembershipChangeKind, MembershipEvent, MentionTarget,
    MessageContentUpdatedEvent, MessageCreatedEvent, MessageDeletedEvent, MessageEditedEvent,
    MessageLocator, MessageReactionSummary, NoticeCode, PrincipalKind, PrincipalRef,
    ReactionChangedEvent, ReactionOp, RemoteSpaceId, SpaceChangeKind, SpaceKind as V2SpaceKind,
    SpaceMetadata, SpaceUpdatedEvent, StreamGapEvent, SystemNoticeEvent, TurnTerminalStatus,
};
use steve_modules::ApiError;
use steve_store::channel_message_repo::{
    incoming_reactions as rx_repo, ingress,
    v2::{self as msg_v2, MessageRowKind, UpsertReactionV2, V2MessagePatch},
};
use steve_store::channel_spaces::{registration, v2 as space_v2};
use steve_store::connections::v2 as conn_v2;

use crate::channel::{
    HandleRef, InboundMessage, MemberInfo, Mention, ReactionOrigin, ReactionTimeSource, Sender,
    SpaceEvent, SpaceKind,
};
use crate::drivers::BoundDriver;
use crate::ext::MessageIds;
use crate::inbound::{ConnFacts, facts_system, identify_handle_as, identify_with_aliases};
use crate::live_turn::{CloseBotTurnParams, HandledInteraction};
use crate::spaces::{self, Attention, Mode, NewSpace};
use crate::{ChannelResult, Channels, incoming_reactions, messages};

/// Maximum length accepted for `external_id` / `source_id` / `space_ext_id` in v2 ingress.
const MAX_V2_ID_LEN: usize = 500;

/// Total live inbound lag threshold (`hub_now - occurred_at`, 30 s) above which the Hub emits
/// `WARN channel inbound late` (after adding [`INBOUND_LAG_CLOCK_SKEW_MS`] and the envelope's
/// `time_precision_ms`).
pub const INBOUND_LATE_WARN_MS: i64 = 30_000;

/// Modest host/NTP clock-skew tolerance (5 s) added on top of [`INBOUND_LATE_WARN_MS`] and
/// `time_precision_ms` so slight provider clock drift or coarse timestamps do not trigger false
/// alarms. Intentionally smaller than [`crate::inbound::CLOCK_SKEW_MS`] (120 s), which guards the
/// 30-minute history cutoff and would otherwise hide 30–150 s live lag.
pub const INBOUND_LAG_CLOCK_SKEW_MS: i64 = 5_000;

/// Single-envelope live handling duration threshold (5 s) above which the Hub emits
/// `WARN channel inbound slow handling`.
pub const INBOUND_SLOW_HANDLE_MS: u64 = 5_000;

/// Live session batch context attached when `v2_session` dispatches an envelope sequentially.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct InboundBatchMeta {
    pub seq: u64,
    pub size: usize,
    pub prev_handle_ms: Option<u64>,
}

/// Per-hop lag snapshot captured when the Hub takes an envelope for handling.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct InboundLag {
    pub source_lag_ms: Option<i64>,
    pub delivery_lag_ms: Option<i64>,
    pub total_lag_ms: Option<i64>,
    pub threshold_ms: i64,
}

impl InboundLag {
    pub(crate) const fn is_late(self) -> bool {
        match self.total_lag_ms {
            Some(lag) => lag > self.threshold_ms,
            None => false,
        }
    }
}

/// Computes `source_lag = received_at - occurred_at`, `delivery_lag = hub_now - received_at`,
/// and `total_lag = hub_now - occurred_at`, plus the precision- and skew-adjusted warning
/// threshold. Missing/zero (`<= 0`) timestamps are ignored (`None`).
pub(crate) fn compute_inbound_lag(
    occurred_at: i64,
    received_at: i64,
    hub_now: i64,
    time_precision_ms: u32,
) -> InboundLag {
    let threshold_ms = INBOUND_LATE_WARN_MS
        .saturating_add(INBOUND_LAG_CLOCK_SKEW_MS)
        .saturating_add(i64::from(time_precision_ms));
    if occurred_at <= 0 || received_at <= 0 || hub_now <= 0 {
        return InboundLag {
            source_lag_ms: None,
            delivery_lag_ms: None,
            total_lag_ms: None,
            threshold_ms,
        };
    }
    InboundLag {
        source_lag_ms: Some(received_at.saturating_sub(occurred_at)),
        delivery_lag_ms: Some(hub_now.saturating_sub(received_at)),
        total_lag_ms: Some(hub_now.saturating_sub(occurred_at)),
        threshold_ms,
    }
}

/// Cheap per-step monotonic timings (`ms`) collected while handling one envelope.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct StepTimings {
    pub prefetch_ms: u64,
    pub store_ms: u64,
    pub member_sync_ms: u64,
    pub respond_ms: u64,
}

impl StepTimings {
    pub(crate) const fn slowest_step(self) -> &'static str {
        let mut best_ms = 0u64;
        let mut best = "dispatch";
        if self.prefetch_ms > best_ms {
            best_ms = self.prefetch_ms;
            best = "prefetch";
        }
        if self.store_ms > best_ms {
            best_ms = self.store_ms;
            best = "store";
        }
        if self.member_sync_ms > best_ms {
            best_ms = self.member_sync_ms;
            best = "member_sync";
        }
        if self.respond_ms > best_ms {
            best = "respond";
        }
        best
    }
}

fn elapsed_ms(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
}

const fn is_backfill_envelope(ev: &InboundEvent) -> bool {
    matches!(ev, InboundEvent::MessageCreated(m) if m.is_backfill)
}

fn lag_ms_to_histogram_secs(lag_ms: i64) -> f64 {
    lag_ms.max(0) as f64 / 1000.0
}

fn record_inbound_lag_metrics(lag: InboundLag) {
    if let Some(source_ms) = lag.source_lag_ms {
        metrics::histogram!(
            "steve_channel_v2_inbound_lag_seconds",
            "hop" => "source",
        )
        .record(lag_ms_to_histogram_secs(source_ms));
    }
    if let Some(delivery_ms) = lag.delivery_lag_ms {
        metrics::histogram!(
            "steve_channel_v2_inbound_lag_seconds",
            "hop" => "delivery",
        )
        .record(lag_ms_to_histogram_secs(delivery_ms));
    }
}

#[allow(clippy::too_many_arguments)]
fn maybe_warn_inbound_late(
    conn: &str,
    kind: &'static str,
    event_id: &str,
    space_id: Option<&str>,
    lag: InboundLag,
    time_precision_ms: u32,
    batch: Option<InboundBatchMeta>,
    is_backfill: bool,
) {
    if is_backfill || !lag.is_late() {
        return;
    }
    tracing::warn!(
        connection = conn,
        kind,
        event_id,
        space_id = space_id.unwrap_or(""),
        total_lag_ms = lag.total_lag_ms,
        source_lag_ms = lag.source_lag_ms,
        delivery_lag_ms = lag.delivery_lag_ms,
        time_precision_ms,
        threshold_ms = lag.threshold_ms,
        batch_seq = batch.map(|b| b.seq),
        batch_size = batch.map(|b| b.size),
        prev_handle_ms = batch.and_then(|b| b.prev_handle_ms),
        "channel inbound late"
    );
}

fn maybe_warn_inbound_slow(
    conn: &str,
    kind: &'static str,
    event_id: &str,
    space_id: Option<&str>,
    handle_ms: u64,
    timings: StepTimings,
    is_backfill: bool,
) {
    if is_backfill || handle_ms <= INBOUND_SLOW_HANDLE_MS {
        return;
    }
    tracing::warn!(
        connection = conn,
        kind,
        event_id,
        space_id = space_id.unwrap_or(""),
        handle_ms,
        slowest_step = timings.slowest_step(),
        prefetch_ms = timings.prefetch_ms,
        store_ms = timings.store_ms,
        member_sync_ms = timings.member_sync_ms,
        respond_ms = timings.respond_ms,
        "channel inbound slow handling"
    );
}

/// Structured outcome of dispatching one [`InboundEnvelope`] through [`handle_envelope`].
#[derive(Debug, Clone, PartialEq)]
pub enum InboundV2Outcome {
    StoredMessage {
        space_id: String,
        message_id: String,
        duplicate: bool,
    },
    Edited {
        space_id: String,
        message_id: String,
    },
    ContentUpdated {
        space_id: String,
        message_id: String,
    },
    ContentUnchanged {
        space_id: String,
        message_id: String,
    },
    Deleted {
        space_id: String,
        message_id: String,
    },
    SystemNotice {
        space_id: String,
        message_id: String,
    },
    ReactionRecorded {
        space_id: Option<String>,
        matched: bool,
    },
    SpaceSynced {
        space_id: String,
    },
    MembershipUpdated {
        space_id: String,
    },
    InteractionHandled(HandledInteraction),
    CommandAcked,
    StreamGapRequested(StreamGapEvent),
    CapabilitiesUpdated,
    AuthStateUpdated(AuthState),
    Ignored(&'static str),
}

impl InboundV2Outcome {
    const fn metric_label(&self) -> &'static str {
        match self {
            Self::StoredMessage {
                duplicate: false, ..
            } => "stored",
            Self::StoredMessage {
                duplicate: true, ..
            } => "duplicate",
            Self::Edited { .. } => "edited",
            Self::ContentUpdated { .. } => "content_updated",
            Self::ContentUnchanged { .. } => "unchanged",
            Self::Deleted { .. } => "deleted",
            Self::SystemNotice { .. } => "system_notice",
            Self::ReactionRecorded { .. } => "reaction",
            Self::SpaceSynced { .. } => "space_synced",
            Self::MembershipUpdated { .. } => "membership_updated",
            Self::InteractionHandled(_) => "interaction",
            Self::CommandAcked => "command_acked",
            Self::StreamGapRequested(_) => "stream_gap",
            Self::CapabilitiesUpdated => "capabilities_updated",
            Self::AuthStateUpdated(_) => "auth_state_updated",
            Self::Ignored(_) => "ignored",
        }
    }

    fn space_id(&self) -> Option<&str> {
        let id = match self {
            Self::StoredMessage { space_id, .. }
            | Self::Edited { space_id, .. }
            | Self::ContentUpdated { space_id, .. }
            | Self::ContentUnchanged { space_id, .. }
            | Self::Deleted { space_id, .. }
            | Self::SystemNotice { space_id, .. }
            | Self::SpaceSynced { space_id }
            | Self::MembershipUpdated { space_id } => Some(space_id.as_str()),
            Self::ReactionRecorded { space_id, .. } => space_id.as_deref(),
            Self::InteractionHandled(_)
            | Self::CommandAcked
            | Self::StreamGapRequested(_)
            | Self::CapabilitiesUpdated
            | Self::AuthStateUpdated(_)
            | Self::Ignored(_) => None,
        };
        id.filter(|s| !s.is_empty())
    }
}

const fn event_kind_label(ev: &InboundEvent) -> &'static str {
    match ev {
        InboundEvent::MessageCreated(_) => "message_created",
        InboundEvent::MessageEdited(_) => "message_edited",
        InboundEvent::MessageContentUpdated(_) => "message_content_updated",
        InboundEvent::MessageDeleted(_) => "message_deleted",
        InboundEvent::ReactionChanged(_) => "reaction_changed",
        InboundEvent::ReadUpdated(_) => "read_updated",
        InboundEvent::PinChanged(_) => "pin_changed",
        InboundEvent::SpaceUpdated(_) => "space_updated",
        InboundEvent::MembershipChanged(_) => "membership_changed",
        InboundEvent::ThreadUpdated(_) => "thread_updated",
        InboundEvent::SystemNotice(_) => "system_notice",
        InboundEvent::InteractionTriggered(_) => "interaction_triggered",
        InboundEvent::CommandInvoked(_) => "command_invoked",
        InboundEvent::Typing(_) => "typing",
        InboundEvent::StreamGap(_) => "stream_gap",
        InboundEvent::AuthStateChanged(_) => "auth_state_changed",
        InboundEvent::CapabilitiesChanged(_) => "capabilities_changed",
    }
}

/// Cancels and closes any active `channel.v2` Bot live turns for `hub_space_id` (optionally scoped
/// to one `connection_id`). Returns the number of turns signalled.
pub(crate) async fn cancel_and_close_space_turns(
    ch: &Channels,
    connection_id: Option<&str>,
    hub_space_id: &str,
    now_ms: i64,
) -> usize {
    let signalled = ch
        .live_turns()
        .cancel_turns_for_space(connection_id, hub_space_id);
    let count = signalled.len();
    for (conn_id, turn_id) in signalled {
        if let Some(bound) = ch.drivers().get(&conn_id) {
            let _ = ch
                .live_turns()
                .close_bot_turn(
                    &bound,
                    Some(ch.store()),
                    &turn_id,
                    CloseBotTurnParams {
                        idempotency_key: IdempotencyKey::new(format!("stop-space:{turn_id}")),
                        status: TurnTerminalStatus::Cancelled,
                        final_markdown: None,
                        error: None,
                        usage: None,
                        footer: None,
                    },
                    now_ms,
                )
                .await;
        }
    }
    count
}

/// Dispatches one `channel.v2` [`InboundEnvelope`] into Hub storage, rules/automation, live-turn
/// callbacks, or session control using the default [`crate::v2_session::V2_CALL_TIMEOUT`] bound.
pub async fn handle_envelope(
    ch: &Channels,
    ws: &str,
    bound: &BoundDriver,
    env: InboundEnvelope,
) -> ChannelResult<InboundV2Outcome> {
    handle_envelope_with_timeout(ch, ws, bound, env, crate::v2_session::V2_CALL_TIMEOUT).await
}

/// Dispatches one `channel.v2` [`InboundEnvelope`] into Hub storage, rules/automation, live-turn
/// callbacks, or session control with an explicit per-RPC `call_timeout` bound.
pub async fn handle_envelope_with_timeout(
    ch: &Channels,
    ws: &str,
    bound: &BoundDriver,
    env: InboundEnvelope,
    call_timeout: Duration,
) -> ChannelResult<InboundV2Outcome> {
    handle_envelope_with_batch(ch, ws, bound, env, call_timeout, None)
        .await
        .0
}

/// Same as [`handle_envelope_with_timeout`], attaching sequential session batch metadata and
/// returning the measured `handle_ms` for the next envelope's `prev_handle_ms` field.
pub(crate) async fn handle_envelope_with_batch(
    ch: &Channels,
    ws: &str,
    bound: &BoundDriver,
    env: InboundEnvelope,
    call_timeout: Duration,
    batch: Option<InboundBatchMeta>,
) -> (ChannelResult<InboundV2Outcome>, u64) {
    let conn = bound.connection_id().to_owned();
    let kind = event_kind_label(&env.payload);
    let event_id = env.event_id.as_str().to_owned();
    let is_backfill = is_backfill_envelope(&env.payload);
    let mode = if is_backfill { "backfill" } else { "live" };
    let time_precision_ms = env.time_precision_ms;
    let taken_at_ms = ch.now();
    let lag = compute_inbound_lag(
        env.occurred_at.as_i64(),
        env.received_at.as_i64(),
        taken_at_ms,
        time_precision_ms,
    );
    if !is_backfill {
        record_inbound_lag_metrics(lag);
    }

    let started = Instant::now();
    let mut timings = StepTimings::default();
    let result =
        dispatch_envelope(ch, ws, bound, env, taken_at_ms, call_timeout, &mut timings).await;
    let elapsed = started.elapsed();
    let handle_ms = u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX);
    let space_id = result.as_ref().ok().and_then(InboundV2Outcome::space_id);

    maybe_warn_inbound_late(
        &conn,
        kind,
        &event_id,
        space_id,
        lag,
        time_precision_ms,
        batch,
        is_backfill,
    );
    maybe_warn_inbound_slow(
        &conn,
        kind,
        &event_id,
        space_id,
        handle_ms,
        timings,
        is_backfill,
    );

    let outcome = match &result {
        Ok(out) => out.metric_label(),
        Err(_) => "error",
    };
    metrics::histogram!(
        "steve_channel_v2_inbound_handle_seconds",
        "kind" => kind,
    )
    .record(elapsed.as_secs_f64());
    metrics::counter!(
        "steve_channel_v2_inbound_events_total",
        "kind" => kind,
        "outcome" => outcome,
        "mode" => mode,
    )
    .increment(1);
    (result, handle_ms)
}

async fn dispatch_envelope(
    ch: &Channels,
    ws: &str,
    bound: &BoundDriver,
    env: InboundEnvelope,
    now: i64,
    call_timeout: Duration,
    timings: &mut StepTimings,
) -> ChannelResult<InboundV2Outcome> {
    let conn = bound.connection_id();
    let event_id = env.event_id.as_str().to_owned();
    let occurred_at = env.occurred_at.as_i64();

    match env.payload {
        InboundEvent::MessageCreated(ev) => {
            handle_message_created(
                ch,
                ws,
                conn,
                bound,
                &event_id,
                ev,
                now,
                call_timeout,
                timings,
            )
            .await
        }
        InboundEvent::MessageEdited(ev) => handle_message_edited(ch, ws, conn, ev),
        InboundEvent::MessageContentUpdated(ev) => handle_message_content_updated(ch, ws, conn, ev),
        InboundEvent::MessageDeleted(ev) => handle_message_deleted(ch, ws, conn, ev),
        InboundEvent::ReactionChanged(ev) => {
            handle_reaction_changed(ch, ws, conn, bound, ev, occurred_at, now)
        }
        InboundEvent::ReadUpdated(_ev) => Ok(InboundV2Outcome::Ignored("read_updated")),
        InboundEvent::PinChanged(_ev) => Ok(InboundV2Outcome::Ignored("pin_changed")),
        InboundEvent::SpaceUpdated(ev) => {
            handle_space_updated(ch, ws, conn, bound, ev, now, call_timeout, timings).await
        }
        InboundEvent::MembershipChanged(ev) => {
            handle_membership_changed(ch, ws, conn, bound, ev, now).await
        }
        InboundEvent::ThreadUpdated(_ev) => Ok(InboundV2Outcome::Ignored("thread_updated")),
        InboundEvent::SystemNotice(ev) => {
            handle_system_notice(
                ch,
                ws,
                conn,
                bound,
                &event_id,
                ev,
                occurred_at,
                now,
                call_timeout,
                timings,
            )
            .await
        }
        InboundEvent::InteractionTriggered(ev) => {
            handle_interaction_triggered(ch, ws, conn, bound, ev, now).await
        }
        InboundEvent::CommandInvoked(ev) => handle_command_invoked(bound, ev).await,
        InboundEvent::Typing(_ev) => Ok(InboundV2Outcome::Ignored("typing")),
        InboundEvent::StreamGap(gap) => Ok(InboundV2Outcome::StreamGapRequested(gap)),
        InboundEvent::AuthStateChanged(ev) => {
            if ev.auth_state == AuthState::Ready {
                let policy_val =
                    Value::from(crate::adapters::ext_ws::write_policy_name(ev.write_policy));
                let at = now;
                ch.connections()
                    .update_config(ws, conn, move |c| {
                        if c.get(crate::adapters::ext_ws::WRITE_POLICY) == Some(&policy_val) {
                            return false;
                        }
                        c[crate::adapters::ext_ws::WRITE_POLICY] = policy_val;
                        c[crate::adapters::ext_ws::WRITE_POLICY_AT] = at.into();
                        true
                    })
                    .await;
                crate::adapters::ext_ws::lift_connection_refusals_if_ready(
                    ch,
                    conn,
                    ev.auth_state,
                    ev.write_policy,
                )
                .await;
                ch.wake_outbox_deferred();
                bound.update_auth_and_write_policy(ev.auth_state, ev.write_policy);
                ch.wake_outbox_deferred();
            } else {
                bound.update_auth_and_write_policy(ev.auth_state, ev.write_policy);
                tracing::debug!(
                    conn,
                    auth_state = ?ev.auth_state,
                    policy = crate::adapters::ext_ws::write_policy_name(ev.write_policy),
                    "inbound_v2: skipping persisted write_policy update and refusal lift while auth_state is not ready"
                );
            }
            Ok(InboundV2Outcome::AuthStateUpdated(ev.auth_state))
        }
        InboundEvent::CapabilitiesChanged(caps) => {
            bound.update_capabilities(caps.clone());
            ch.store().write(|w| {
                conn_v2::update_capabilities(w, ws, conn, &caps, now)?;
                // Clear stale 10-minute member-sync cooldowns and cancel/invalidate any in-flight
                // sync that captured older capability flags (e.g. `receives_membership_events`).
                ch.member_sync_cache().invalidate_connection(conn);
                Ok::<_, steve_store::StoreError>(())
            })?;
            Ok(InboundV2Outcome::CapabilitiesUpdated)
        }
    }
}

pub(crate) fn map_space_kind(kind: V2SpaceKind) -> SpaceKind {
    match kind {
        V2SpaceKind::SelfNote | V2SpaceKind::Direct => SpaceKind::Dm,
        V2SpaceKind::Group => SpaceKind::Group,
        V2SpaceKind::Channel | V2SpaceKind::Forum => SpaceKind::Channel,
    }
}

fn map_member_role(role: MemberRole) -> &'static str {
    match role {
        MemberRole::Owner => "owner",
        MemberRole::Admin => "admin",
        MemberRole::Member => "member",
        MemberRole::Guest => "guest",
        MemberRole::Bot => "bot",
    }
}

/// Projects a `channel.v2` principal + membership role into the persisted `space_members.role`
/// string. [`PrincipalKind::Bot`] always takes precedence over `Owner`/`Admin`/`Member` so a bot
/// with elevated role is never misclassified as a human member.
pub(crate) fn map_principal_member_role(
    principal: &PrincipalRef,
    role: MemberRole,
) -> &'static str {
    if principal.kind == PrincipalKind::Bot {
        "bot"
    } else {
        map_member_role(role)
    }
}

/// Returns `true` when the provider failed to supply a verified identity for `principal`.
pub(crate) fn is_unidentified_principal(principal: &PrincipalRef) -> bool {
    principal.kind == PrincipalKind::Unknown || principal.id.as_str().trim().is_empty()
}

pub(crate) fn format_v2_handle(system: &str, realm: &str, id: &str) -> String {
    if system == crate::adapters::ext_ws::SYSTEM && !realm.is_empty() {
        format!("{realm}:id:{id}")
    } else {
        id.to_owned()
    }
}

fn format_v2_stable_handle(system: &str, realm: &str, value: &str) -> String {
    if system == crate::adapters::ext_ws::SYSTEM && !realm.is_empty() {
        format!("{realm}:stable:{value}")
    } else {
        value.to_owned()
    }
}

pub(crate) fn principal_to_handle(
    system: &str,
    realm: &str,
    principal: &PrincipalRef,
) -> HandleRef {
    if is_unidentified_principal(principal) {
        return HandleRef::new(system, "");
    }
    let mut handle = HandleRef::new(
        system,
        format_v2_handle(system, realm, principal.id.as_str()),
    );
    for key in &principal.cross_app_keys {
        if matches!(
            key.kind,
            IdentityKeyKind::UnionId
                | IdentityKeyKind::GlobalHandle
                | IdentityKeyKind::TenantUserId
        ) && key.value != principal.id.as_str()
        {
            handle = handle.with_extra(format_v2_stable_handle(system, realm, &key.value));
        }
    }
    handle
}

pub(crate) fn principal_to_sender(system: &str, realm: &str, principal: &PrincipalRef) -> Sender {
    if is_unidentified_principal(principal) {
        let mut sender = Sender::new(HandleRef::new(system, "")).external(principal.is_external);
        if let Some(name) = principal.display_name.as_deref() {
            sender = sender.display_name(name);
        }
        return sender;
    }
    let mut sender = Sender::new(principal_to_handle(system, realm, principal))
        .bot(principal.kind == PrincipalKind::Bot)
        .external(principal.is_external || principal.kind == PrincipalKind::ExternalGuest);
    if let Some(name) = principal.display_name.as_deref() {
        sender = sender.display_name(name);
    }
    for key in &principal.cross_app_keys {
        let alias = match key.kind {
            IdentityKeyKind::Email => HandleRef::new("mail", key.value.to_lowercase()),
            IdentityKeyKind::UnionId
            | IdentityKeyKind::GlobalHandle
            | IdentityKeyKind::TenantUserId => {
                HandleRef::new(system, format_v2_stable_handle(system, realm, &key.value))
            }
        };
        sender = sender.alias(alias);
    }
    sender
}

fn collect_inline_mentions(
    system: &str,
    realm: &str,
    inlines: &[InlineNode],
    out: &mut Vec<Mention>,
) {
    for node in inlines {
        match node {
            InlineNode::Mention { target } => match target {
                MentionTarget::User { principal, is_self } => {
                    out.push(Mention {
                        handle: Some(principal_to_handle(system, realm, principal)),
                        name: principal.readable_label().to_owned(),
                        is_connection: *is_self,
                    });
                }
                MentionTarget::All => out.push(Mention {
                    handle: None,
                    name: "all".to_owned(),
                    is_connection: false,
                }),
                MentionTarget::Here => out.push(Mention {
                    handle: None,
                    name: "here".to_owned(),
                    is_connection: false,
                }),
                MentionTarget::Role { label, .. } => out.push(Mention {
                    handle: None,
                    name: label.clone(),
                    is_connection: false,
                }),
                MentionTarget::Space { space_id, label } => out.push(Mention {
                    handle: None,
                    name: label
                        .clone()
                        .unwrap_or_else(|| space_id.as_str().to_owned()),
                    is_connection: false,
                }),
            },
            InlineNode::Styled { children, .. } => {
                collect_inline_mentions(system, realm, children, out)
            }
            InlineNode::Link { label, .. } => collect_inline_mentions(system, realm, label, out),
            InlineNode::Text { .. } | InlineNode::Emoji { .. } | InlineNode::LineBreak => {}
        }
    }
}

fn collect_block_mentions(
    system: &str,
    realm: &str,
    blocks: &[ContentBlock],
    out: &mut Vec<Mention>,
) {
    for block in blocks {
        match block {
            ContentBlock::Paragraph { inlines }
            | ContentBlock::Heading { inlines, .. }
            | ContentBlock::Footer { inlines } => {
                collect_inline_mentions(system, realm, inlines, out)
            }
            ContentBlock::List { items, .. } => {
                for item in items {
                    collect_block_mentions(system, realm, item, out);
                }
            }
            ContentBlock::BlockQuote { blocks } => {
                collect_block_mentions(system, realm, blocks, out)
            }
            ContentBlock::Card { card } => {
                collect_block_mentions(system, realm, &card.body, out);
                if let Some(footer) = &card.footer {
                    collect_inline_mentions(system, realm, footer, out);
                }
            }
            ContentBlock::CodeBlock { .. }
            | ContentBlock::Divider
            | ContentBlock::Attachment { .. }
            | ContentBlock::ForwardedBundle { .. }
            | ContentBlock::SharedObject { .. }
            | ContentBlock::Unsupported { .. } => {}
        }
    }
}

/// Converts a `channel.v2` [`MessageCreatedEvent`] into a Hub [`InboundMessage`] (shared between
/// live inbound ingestion and explicit [`crate::history::HistoryRead`]).
pub(crate) fn message_created_to_inbound(
    system_id: &str,
    realm: &str,
    self_principal: &PrincipalRef,
    without_ids: bool,
    event_id: Option<&str>,
    via: &str,
    ev: &MessageCreatedEvent,
) -> InboundMessage {
    let space_ext_owned = ev.locator.space_id.as_str().to_owned();
    let space_ext = space_ext_owned.as_str();
    let external_id = match (
        ev.locator.platform_id.as_ref(),
        ev.locator.source_id.as_ref(),
    ) {
        (Some(pid), _) => pid.as_str().to_owned(),
        (None, Some(_)) if without_ids => String::new(),
        (None, Some(sid)) => sid.as_str().to_owned(),
        (None, None) => {
            if without_ids {
                String::new()
            } else if let Some(eid) = event_id {
                format!("v2:{eid}")
            } else {
                String::new()
            }
        }
    };

    let sender = principal_to_sender(system_id, realm, &ev.sender);
    let mut msg = InboundMessage::text(
        space_ext,
        external_id,
        sender.handle.clone(),
        ev.content.plain_fallback.clone(),
        ev.created_at.as_i64(),
    );
    msg.sender = sender;
    msg.event_id = event_id.map(str::to_owned);
    msg.via = Some(via.to_owned());
    if let Some(sid) = ev.locator.source_id.as_ref() {
        msg = msg.source_id(sid.as_str());
    }
    if let Some(edited) = ev.edited_at {
        msg = msg.edited(edited.as_i64());
    }
    if let Some(tid) = ev.thread_id.as_ref() {
        msg.thread_key = Some(tid.as_str().to_owned());
    }
    if let Some(root) = ev.root_locator.as_ref() {
        msg.root_id = root
            .platform_id
            .as_ref()
            .map(|p| p.as_str().to_owned())
            .or_else(|| root.source_id.as_ref().map(|s| s.as_str().to_owned()));
    }
    if let Some(reply) = ev.reply_to.as_ref() {
        msg.reply_to = reply
            .platform_id
            .as_ref()
            .map(|p| p.as_str().to_owned())
            .or_else(|| reply.source_id.as_ref().map(|s| s.as_str().to_owned()));
    }

    msg.attachments
        .extend(crate::media::collect_v2_attachments(&ev.content.blocks));
    collect_block_mentions(system_id, realm, &ev.content.blocks, &mut msg.mentions);
    if ev.mentions_self && !msg.mentions_connection() {
        msg.mentions.push(Mention {
            handle: Some(principal_to_handle(system_id, realm, self_principal)),
            name: self_principal.readable_label().to_owned(),
            is_connection: true,
        });
    }

    msg.mine = if ev.actor_origin.is_self_manual() {
        if ev.sender.id == self_principal.id {
            true
        } else {
            tracing::warn!(
                event_id = ?event_id,
                via,
                sender_id = %ev.sender.id.as_str(),
                self_id = %self_principal.id.as_str(),
                "inbound_v2: ignoring ActorOrigin::SelfManual from non-self sender"
            );
            false
        }
    } else {
        false
    };
    if ev.is_backfill || matches!(ev.actor_origin, ActorOrigin::System | ActorOrigin::Unknown) {
        msg = msg.backfill();
    }
    msg
}

fn ensure_space_row(
    w: &mut steve_store::W<'_>,
    ws: &str,
    conn: &str,
    facts: &ConnFacts,
    system_id: &str,
    space_ext_id: &str,
    meta: Option<&SpaceMetadata>,
    now: i64,
) -> ChannelResult<spaces::SpaceRow> {
    let mode = match spaces::channel_settings(w, ws, conn)? {
        Some(s) => s.mode,
        None if facts.owner_user.is_some() => Mode::Own,
        None => Mode::Bot,
    };
    spaces::ensure_channel_settings(w, ws, conn, mode, now)?;
    let kind = meta.map_or(SpaceKind::Group, |m| map_space_kind(m.kind));
    let name = meta.map_or("", |m| m.name.trim());
    let member_count = meta
        .and_then(|m| m.member_count)
        .and_then(|c| i64::try_from(c).ok())
        .unwrap_or(0);
    let has_external = meta.is_some_and(|m| m.external_boundary == ExternalBoundary::HasExternal);
    let bot_count = meta.and_then(|m| m.bot_member_count.map(i64::from));
    let (space, _) = spaces::locate_or_create(
        w,
        &NewSpace {
            ws,
            system_id,
            connection_id: conn,
            kind,
            external_id: space_ext_id,
            name,
            member_count,
            bot_count,
            has_external,
            membership_verified_conn: None,
            participation_mode: steve_types::ParticipationMode::Active,
            now,
            platform: facts.platform.as_deref(),
        },
    )?;
    Ok(space)
}

fn normalized_native_url(meta: &SpaceMetadata) -> Option<&str> {
    meta.native_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn has_presentation_update(
    meta: &SpaceMetadata,
    prev_avatar: Option<&str>,
    prev_native_url: Option<&str>,
) -> bool {
    let avatar_changed = crate::avatars::sanitize_avatar_asset_id(meta.avatar_asset_id.as_ref())
        .as_deref()
        .is_some_and(|id| Some(id) != prev_avatar);
    let url_changed = normalized_native_url(meta).is_some_and(|url| Some(url) != prev_native_url);
    avatar_changed || url_changed
}

#[derive(Clone, Copy, Debug, Default)]
struct PresentationUpdate {
    updated: bool,
    avatar_changed: bool,
}

fn update_presentation_only(
    w: &mut steve_store::W<'_>,
    ws: &str,
    space_id: &str,
    meta: &SpaceMetadata,
    kind: steve_types::SpaceEventKind,
    now: i64,
) -> ChannelResult<PresentationUpdate> {
    let existing = space_v2::get_meta(w, space_id)?;
    let prev_avatar = existing.as_ref().and_then(|p| p.avatar_asset_id.clone());
    let prev_native_url = existing.and_then(|p| p.native_url);
    let avatar_asset_id = crate::avatars::sanitize_avatar_asset_id(meta.avatar_asset_id.as_ref())
        .or_else(|| prev_avatar.clone());
    let native_url = normalized_native_url(meta)
        .map(str::to_owned)
        .or_else(|| prev_native_url.clone());
    let avatar_changed = avatar_asset_id != prev_avatar;
    let url_changed = native_url != prev_native_url;
    if !avatar_changed && !url_changed {
        return Ok(PresentationUpdate::default());
    }
    space_v2::update_presentation_meta(
        w,
        ws,
        space_id,
        avatar_asset_id.as_deref(),
        native_url.as_deref(),
        kind,
        now,
    )?;
    Ok(PresentationUpdate {
        updated: true,
        avatar_changed,
    })
}

pub(crate) enum SpaceMetaFetch {
    Ok(Box<SpaceMetadata>),
    Unavailable,
    Unsupported,
    Mismatch,
    Timeout,
    Error,
}

/// Bounded capacity for per-`(connection_id, space_id)` negative/empty-name cooldown entries.
const V2_SPACE_PREFETCH_COOLDOWN_MAX_ENTRIES: usize = 4_096;

type PrefetchWatchTx = Arc<watch::Sender<Option<Option<SpaceMetadata>>>>;

/// Differentiates cached metadata cooldowns (empty-name spaces and named/unnamed unverified DMs)
/// from failed/timed-out/unsupported `get_space` lookups so subsequent messages reuse cached
/// metadata without re-polling `get_space` on every event.
enum CooldownKind {
    Cached(Box<SpaceMetadata>),
    Failure,
}

struct CooldownEntry {
    until: Instant,
    kind: CooldownKind,
}

#[derive(Default)]
struct SpacePrefetchState {
    cooldowns: HashMap<(String, String), CooldownEntry>,
    in_flight: HashMap<(String, String), PrefetchWatchTx>,
}

/// Coordinates per-`(connection_id, space_id)` in-flight single-flight deduplication and short
/// negative/empty-name cooldowns for inline `channel.v2` inbound `get_space` prefetches.
#[derive(Clone)]
pub(crate) struct SpacePrefetchCache {
    state: Arc<Mutex<SpacePrefetchState>>,
    cooldown_ttl: Duration,
}

impl Default for SpacePrefetchCache {
    fn default() -> Self {
        Self::new()
    }
}

impl SpacePrefetchCache {
    pub(crate) fn new() -> Self {
        Self::with_cooldown_ttl(crate::v2_session::V2_SPACE_PREFETCH_COOLDOWN)
    }

    fn with_cooldown_ttl(cooldown_ttl: Duration) -> Self {
        Self {
            state: Arc::new(Mutex::new(SpacePrefetchState::default())),
            cooldown_ttl,
        }
    }

    fn begin_or_join(&self, conn: &str, space_id: &str) -> PrefetchTicket {
        let key = (conn.to_owned(), space_id.to_owned());
        let now = Instant::now();
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(tx) = st.in_flight.get(&key) {
            return PrefetchTicket::Follow(tx.subscribe());
        }
        if let Some(entry) = st.cooldowns.get(&key) {
            if entry.until > now {
                return match &entry.kind {
                    CooldownKind::Cached(meta) => PrefetchTicket::CachedCooldown((**meta).clone()),
                    CooldownKind::Failure => PrefetchTicket::Cooldown,
                };
            }
            st.cooldowns.remove(&key);
        }
        let (tx, _rx) = watch::channel(None);
        let tx = Arc::new(tx);
        st.in_flight.insert(key.clone(), Arc::clone(&tx));
        PrefetchTicket::Lead(InFlightGuard {
            state: Arc::clone(&self.state),
            cooldown_ttl: self.cooldown_ttl,
            key,
            tx,
            finished: false,
        })
    }

    pub(crate) fn clear_cooldown(&self, conn: &str, space_id: &str) {
        let key = (conn.to_owned(), space_id.to_owned());
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .cooldowns
            .remove(&key);
    }
}

enum PrefetchTicket {
    Cooldown,
    CachedCooldown(SpaceMetadata),
    Follow(watch::Receiver<Option<Option<SpaceMetadata>>>),
    Lead(InFlightGuard),
}

type MemberSyncWatchTx = Arc<watch::Sender<Option<bool>>>;

struct MemberSyncInFlight {
    tx: MemberSyncWatchTx,
    started_at: Instant,
    /// Per-task cancellation token triggered on space/connection invalidation so stale RPCs stop
    /// promptly instead of holding a concurrency slot until timeout.
    cancel: tokio_util::sync::CancellationToken,
    /// Set when invalidated while running so a stale task cannot commit or stamp a cooldown.
    invalidated: bool,
}

struct PendingMemberSync {
    ch_weak: crate::service::WeakChannels,
    ws: String,
    conn: String,
    space_ext: String,
    source: &'static str,
    is_dm: bool,
    call_timeout: Duration,
}

/// Lightweight handle checked inside `store.write` by a background `channel.v2` member sync to
/// verify it has not been invalidated by a concurrent `MembershipChanged`, `SpaceUpdated`,
/// `Left`/`Archived`, or connection reset.
#[derive(Clone)]
pub(crate) struct MemberSyncStaleCheck {
    state: Arc<Mutex<MemberSyncState>>,
    key: (String, String),
    tx: MemberSyncWatchTx,
}

impl MemberSyncStaleCheck {
    pub(crate) fn is_stale(&self) -> bool {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        !st.in_flight
            .get(&self.key)
            .is_some_and(|cur| Arc::ptr_eq(&cur.tx, &self.tx) && !cur.invalidated)
    }
}

#[derive(Default)]
struct MemberSyncState {
    cooldowns: HashMap<(String, String), Instant>,
    in_flight: HashMap<(String, String), MemberSyncInFlight>,
    /// Bounded queue of invalidated `SpaceUpdated` re-sync requests that hit a saturated semaphore
    /// while a cancelled task had not yet dropped its permit. Drained as soon as any permit in the
    /// matching pool (`is_dm`) is released.
    pending_resync: HashMap<(String, String), PendingMemberSync>,
    pending_resync_dropped: u64,
}

/// Coordinates per-`(connection_id, space_id)` single-flight deduplication, global concurrency
/// caps (separate pools for non-DM groups vs DMs so large groups cannot starve 1:1 DM checks),
/// monotonic invalidation / per-task cancellation, and retry cooldowns for failed or incomplete
/// `channel.v2` `list_members` syncs.
#[derive(Clone)]
pub(crate) struct MemberSyncCache {
    state: Arc<Mutex<MemberSyncState>>,
    group_slots: Arc<Semaphore>,
    dm_slots: Arc<Semaphore>,
    cooldown_ttl: Duration,
}

impl Default for MemberSyncCache {
    fn default() -> Self {
        Self::new()
    }
}

impl MemberSyncCache {
    pub(crate) fn new() -> Self {
        Self::with_config(
            crate::v2_session::V2_MEMBER_SYNC_FAILURE_COOLDOWN,
            crate::v2_session::V2_MEMBER_SYNC_CONCURRENCY,
            crate::v2_session::V2_DM_MEMBER_SYNC_CONCURRENCY,
        )
    }

    fn with_config(
        cooldown_ttl: Duration,
        max_group_concurrency: usize,
        max_dm_concurrency: usize,
    ) -> Self {
        Self {
            state: Arc::new(Mutex::new(MemberSyncState::default())),
            group_slots: Arc::new(Semaphore::new(max_group_concurrency.max(1))),
            dm_slots: Arc::new(Semaphore::new(max_dm_concurrency.max(1))),
            cooldown_ttl,
        }
    }

    /// Returns `true` when `(conn, space_id)` is currently in a failure/incomplete cooldown.
    fn is_in_cooldown(&self, conn: &str, space_id: &str) -> bool {
        let key = (conn.to_owned(), space_id.to_owned());
        let now = Instant::now();
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(&until) = st.cooldowns.get(&key) {
            if until > now {
                return true;
            }
            st.cooldowns.remove(&key);
        }
        false
    }

    /// Checks in-flight deduplication, cooldown, and the non-DM or DM global concurrency semaphore
    /// atomically **before** spawning a background sync task. Never stamps a cooldown when the
    /// concurrency cap defers a sync. When `pending_if_capped` is `Some(...)` (used for
    /// `SpaceUpdated` re-syncs after invalidating a running task), records it under the same mutex
    /// so no permit release between `try_acquire_owned` and queueing can be missed.
    fn begin_or_join(
        &self,
        conn: &str,
        space_id: &str,
        is_dm: bool,
        pending_if_capped: Option<PendingMemberSync>,
    ) -> MemberSyncTicket {
        let key = (conn.to_owned(), space_id.to_owned());
        let now = Instant::now();
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = st.in_flight.get(&key) {
            return MemberSyncTicket::Follow {
                rx: entry.tx.subscribe(),
                started_at: entry.started_at,
            };
        }
        if let Some(&until) = st.cooldowns.get(&key) {
            if until > now {
                return MemberSyncTicket::Cooldown;
            }
            st.cooldowns.remove(&key);
        }
        let pool = if is_dm {
            &self.dm_slots
        } else {
            &self.group_slots
        };
        let Ok(permit) = Arc::clone(pool).try_acquire_owned() else {
            if let Some(pending) = pending_if_capped {
                if st.pending_resync.contains_key(&key)
                    || st.pending_resync.len() < V2_SPACE_PREFETCH_COOLDOWN_MAX_ENTRIES
                {
                    st.pending_resync.insert(key, pending);
                } else {
                    st.pending_resync_dropped = st.pending_resync_dropped.saturating_add(1);
                    tracing::debug!(
                        conn,
                        space = space_id,
                        is_dm,
                        cap = V2_SPACE_PREFETCH_COOLDOWN_MAX_ENTRIES,
                        dropped_total = st.pending_resync_dropped,
                        "channel.v2 member sync pending_resync queue full; dropping re-sync request"
                    );
                }
            }
            return MemberSyncTicket::DeferredCap;
        };
        st.pending_resync.remove(&key);
        let (guard, cancel) = activate_in_flight_locked(
            &mut st,
            &self.state,
            pool,
            self.cooldown_ttl,
            key,
            is_dm,
            permit,
        );
        MemberSyncTicket::Lead { guard, cancel }
    }

    /// Clears cooldown, drops any queued re-sync, and removes + cancels any in-flight sync for
    /// `(conn, space_id)` so stale pre-change RPCs neither write back nor block a fresh leader.
    pub(crate) fn clear_cooldown(&self, conn: &str, space_id: &str) {
        self.clear_cooldown_for_connections([conn], space_id);
    }

    /// Atomically clears cooldowns, pending re-syncs, and in-flight entries for all `conns`
    /// linked to `space_id` under one `state` lock acquisition, then cancels every removed token.
    pub(crate) fn clear_cooldown_for_connections<I, S>(&self, conns: I, space_id: &str)
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let cancels: Vec<tokio_util::sync::CancellationToken> = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let mut out = Vec::new();
            for conn in conns {
                let key = (conn.as_ref().to_owned(), space_id.to_owned());
                st.cooldowns.remove(&key);
                st.pending_resync.remove(&key);
                if let Some(mut entry) = st.in_flight.remove(&key) {
                    entry.invalidated = true;
                    out.push(entry.cancel);
                }
            }
            out
        };
        for cancel in cancels {
            cancel.cancel();
        }
    }

    fn inflight_waiters(&self, conn: &str, space_id: &str) -> usize {
        let key = (conn.to_owned(), space_id.to_owned());
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.in_flight
            .get(&key)
            .map_or(0, |entry| entry.tx.receiver_count())
    }

    fn is_inflight(&self, conn: &str, space_id: &str) -> bool {
        let key = (conn.to_owned(), space_id.to_owned());
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.in_flight.contains_key(&key)
    }

    #[cfg(test)]
    fn pending_resync_dropped(&self) -> u64 {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pending_resync_dropped
    }

    /// Connection-wide invalidation for reconnects, `StreamGap`, `sync_spaces`, and
    /// `CapabilitiesChanged`: clears all cooldowns and pending re-syncs for `conn`, and removes +
    /// cancels every in-flight member sync belonging to `conn`.
    pub(crate) fn invalidate_connection(&self, conn: &str) {
        let cancels: Vec<tokio_util::sync::CancellationToken> = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.cooldowns.retain(|(c, _), _| c != conn);
            st.pending_resync.retain(|(c, _), _| c != conn);
            let keys: Vec<(String, String)> = st
                .in_flight
                .keys()
                .filter(|(c, _)| c == conn)
                .cloned()
                .collect();
            let mut out = Vec::with_capacity(keys.len());
            for key in keys {
                if let Some(mut entry) = st.in_flight.remove(&key) {
                    entry.invalidated = true;
                    out.push(entry.cancel);
                }
            }
            out
        };
        for cancel in cancels {
            cancel.cancel();
        }
    }
}

enum MemberSyncTicket {
    Cooldown,
    DeferredCap,
    Follow {
        rx: watch::Receiver<Option<bool>>,
        started_at: Instant,
    },
    Lead {
        guard: MemberSyncGuard,
        cancel: tokio_util::sync::CancellationToken,
    },
}

struct MemberSyncGuard {
    state: Arc<Mutex<MemberSyncState>>,
    pool: Arc<Semaphore>,
    cooldown_ttl: Duration,
    key: (String, String),
    tx: MemberSyncWatchTx,
    is_dm: bool,
    /// Owned directly inside the guard so the semaphore slot is always released *before* waking
    /// watch followers or draining any pending `SpaceUpdated` re-sync (eliminates false `DeferredCap`).
    permit: Option<OwnedSemaphorePermit>,
    finished: bool,
}

fn activate_in_flight_locked(
    st: &mut MemberSyncState,
    state: &Arc<Mutex<MemberSyncState>>,
    pool: &Arc<Semaphore>,
    cooldown_ttl: Duration,
    key: (String, String),
    is_dm: bool,
    permit: OwnedSemaphorePermit,
) -> (MemberSyncGuard, tokio_util::sync::CancellationToken) {
    let now = Instant::now();
    let (tx, _rx) = watch::channel(None);
    let tx = Arc::new(tx);
    let cancel = tokio_util::sync::CancellationToken::new();
    st.in_flight.insert(
        key.clone(),
        MemberSyncInFlight {
            tx: Arc::clone(&tx),
            started_at: now,
            cancel: cancel.clone(),
            invalidated: false,
        },
    );
    (
        MemberSyncGuard {
            state: Arc::clone(state),
            pool: Arc::clone(pool),
            cooldown_ttl,
            key,
            tx,
            is_dm,
            permit: Some(permit),
            finished: false,
        },
        cancel,
    )
}

/// Returns how many `watch` receivers are attached to the currently in-flight member sync for
/// `(conn, space_ext)` (1 per active bounded waiter or `Follow` subscriber; 0 when no entry is in
/// flight or only an unbounded off-loop sync is running). Exposed only for deterministic
/// integration test synchronization.
#[doc(hidden)]
pub fn member_sync_inflight_waiters(ch: &Channels, conn: &str, space_ext: &str) -> usize {
    ch.member_sync_cache().inflight_waiters(conn, space_ext)
}

#[doc(hidden)]
pub use crate::membership::MemberSyncOutcome;

/// Returns `true` while an uninvalidated member sync entry for `(conn, space_ext)` is present
/// in `in_flight`. Exposed only for deterministic integration test synchronization.
#[doc(hidden)]
pub fn member_sync_is_inflight(ch: &Channels, conn: &str, space_ext: &str) -> bool {
    ch.member_sync_cache().is_inflight(conn, space_ext)
}

/// Returns `true` when `GroupAvatarBackfillCache` currently suppresses `(conn, space_ext)` via an
/// active in-flight fetch or unexpired failure/absent cooldown. Exposed only for tests.
#[doc(hidden)]
pub fn group_avatar_backfill_is_suppressed(ch: &Channels, conn: &str, space_ext: &str) -> bool {
    ch.group_avatar_backfill().is_suppressed(conn, space_ext)
}

/// Runs one member sync pass using `MemberSyncCache` ticket & `stale_check` tracking **without**
/// selecting on the task `CancellationToken`, allowing tests to pin the race between async RPC
/// completion (`get_space` / `list_members`) and concurrent DB-level invalidation (`is_stale()`).
#[doc(hidden)]
pub async fn run_member_sync_v2_uncancelled_for_test(
    ch: &Channels,
    ws: &str,
    conn: &str,
    bound: &BoundDriver,
    space_ext: &str,
    is_dm: bool,
    call_timeout: Duration,
) -> ChannelResult<Option<MemberSyncOutcome>> {
    let MemberSyncTicket::Lead {
        guard,
        cancel: _cancel,
    } = ch
        .member_sync_cache()
        .begin_or_join(conn, space_ext, is_dm, None)
    else {
        return Ok(None);
    };
    let stale_check = guard.stale_check();
    let res = crate::membership::sync_space_members_v2_with_bound(
        &ch.downgrade(),
        ws,
        conn,
        bound,
        space_ext,
        "test_uncancelled",
        call_timeout,
        None,
        Some(&stale_check),
    )
    .await;
    match &res {
        Ok(MemberSyncOutcome::Complete) => guard.finish(true, false),
        Ok(MemberSyncOutcome::Unavailable | MemberSyncOutcome::Stale) | Err(_) => {
            guard.finish(false, false);
        }
        Ok(MemberSyncOutcome::Incomplete) => guard.finish(false, true),
    }
    res.map(Some)
}

/// Invalidates cooldowns, queued re-syncs, and active in-flight member syncs for `receiving_conn`
/// and every currently active connection linked to `space_id` via `space_identities`
/// (`left_at IS NULL`).
///
/// Must run inside `store.write` (lock order: `store.write -> MemberSyncState`).
pub(crate) fn invalidate_space_member_syncs(
    w: &mut steve_store::W<'_>,
    ch: &Channels,
    space_id: &str,
    receiving_conn: &str,
    space_ext: &str,
) -> ChannelResult<()> {
    let mut conns = steve_store::channel_spaces::active_connections(w, space_id)?;
    if !conns.iter().any(|c| c == receiving_conn) {
        conns.push(receiving_conn.to_owned());
    }
    ch.member_sync_cache()
        .clear_cooldown_for_connections(&conns, space_ext);
    Ok(())
}

/// Invalidates group avatar backfill cooldowns, marks in-flight backfills stale, and advances
/// invalidation revisions for `receiving_conn` and every currently active connection linked to
/// `space_id` via `space_identities` (`left_at IS NULL`).
///
/// Must run inside `store.write` (lock order: `store.write -> AvatarBackfillState`).
pub(crate) fn invalidate_space_avatar_backfills(
    w: &mut steve_store::W<'_>,
    ch: &Channels,
    space_id: &str,
    receiving_conn: &str,
    space_ext: &str,
) -> ChannelResult<()> {
    let mut conns = steve_store::channel_spaces::active_connections(w, space_id)?;
    if !conns.iter().any(|c| c == receiving_conn) {
        conns.push(receiving_conn.to_owned());
    }
    ch.group_avatar_backfill()
        .clear_cooldown_for_connections(&conns, space_ext);
    Ok(())
}

impl MemberSyncGuard {
    fn subscribe(&self) -> watch::Receiver<Option<bool>> {
        self.tx.subscribe()
    }

    fn stale_check(&self) -> MemberSyncStaleCheck {
        MemberSyncStaleCheck {
            state: Arc::clone(&self.state),
            key: self.key.clone(),
            tx: Arc::clone(&self.tx),
        }
    }

    fn release_permit_and_drain_pending(&mut self) {
        // Drop the semaphore permit FIRST, then acquire `state` ONCE to atomically acquire the
        // next permit, pop from `pending_resync`, upgrade `WeakChannels` + resolve the current
        // `BoundDriver`, and register `in_flight` without unlocking in between.
        let had_permit = self.permit.take().is_some();
        if !had_permit || tokio::runtime::Handle::try_current().is_err() {
            return;
        }
        let mut stale_channels: Vec<Channels> = Vec::new();
        let mut spawned = None;
        {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let now = Instant::now();
            loop {
                let next_key = if st
                    .pending_resync
                    .get(&self.key)
                    .is_some_and(|p| p.is_dm == self.is_dm)
                {
                    Some(self.key.clone())
                } else {
                    st.pending_resync
                        .iter()
                        .find(|(_, p)| p.is_dm == self.is_dm)
                        .map(|(k, _)| k.clone())
                };
                let Some(key) = next_key else {
                    break;
                };
                if st.in_flight.contains_key(&key) {
                    st.pending_resync.remove(&key);
                    continue;
                }
                if let Some(&until) = st.cooldowns.get(&key) {
                    if until > now {
                        st.pending_resync.remove(&key);
                        continue;
                    }
                    st.cooldowns.remove(&key);
                }
                let Ok(permit) = Arc::clone(&self.pool).try_acquire_owned() else {
                    break;
                };
                let Some(p) = st.pending_resync.remove(&key) else {
                    drop(permit);
                    break;
                };
                let Some(ch) = p.ch_weak.upgrade() else {
                    drop(permit);
                    continue;
                };
                if ch.closed_token().is_cancelled() {
                    stale_channels.push(ch);
                    drop(permit);
                    continue;
                }
                let Some(bound) = ch.drivers().get(&p.conn) else {
                    tracing::debug!(
                        conn = p.conn,
                        space = p.space_ext,
                        "dropping pending member resync: driver unregistered"
                    );
                    stale_channels.push(ch);
                    drop(permit);
                    continue;
                };
                let (guard, cancel) = activate_in_flight_locked(
                    &mut st,
                    &self.state,
                    &self.pool,
                    self.cooldown_ttl,
                    key,
                    p.is_dm,
                    permit,
                );
                spawned = Some((ch, bound, p, guard, cancel));
                break;
            }
        }
        drop(stale_channels);
        if let Some((ch, bound, p, guard, cancel)) = spawned {
            spawn_member_sync_task(
                &ch,
                &p.ws,
                &p.conn,
                bound,
                &p.space_ext,
                p.source,
                p.call_timeout,
                None,
                guard,
                cancel,
            );
        }
    }

    fn finish(mut self, completed: bool, arm_cooldown: bool) {
        {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let still_active = st
                .in_flight
                .get(&self.key)
                .is_some_and(|cur| Arc::ptr_eq(&cur.tx, &self.tx));
            let invalidated = if still_active {
                st.in_flight.remove(&self.key).is_none_or(|e| e.invalidated)
            } else {
                true
            };
            if arm_cooldown && !invalidated && !self.cooldown_ttl.is_zero() {
                let now = Instant::now();
                let until = now + self.cooldown_ttl;
                if st.cooldowns.len() >= V2_SPACE_PREFETCH_COOLDOWN_MAX_ENTRIES
                    && !st.cooldowns.contains_key(&self.key)
                {
                    st.cooldowns.retain(|_, expiry| *expiry > now);
                    if st.cooldowns.len() >= V2_SPACE_PREFETCH_COOLDOWN_MAX_ENTRIES
                        && let Some(oldest_key) = st
                            .cooldowns
                            .iter()
                            .min_by_key(|(_, expiry)| *expiry)
                            .map(|(k, _)| k.clone())
                    {
                        st.cooldowns.remove(&oldest_key);
                    }
                }
                st.cooldowns.insert(self.key.clone(), until);
            } else if !arm_cooldown && !invalidated {
                st.cooldowns.remove(&self.key);
            }
            self.finished = true;
        }
        self.release_permit_and_drain_pending();
        let _ = self.tx.send(Some(completed));
    }
}

impl Drop for MemberSyncGuard {
    fn drop(&mut self) {
        if self.finished {
            return;
        }
        {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if st
                .in_flight
                .get(&self.key)
                .is_some_and(|cur| Arc::ptr_eq(&cur.tx, &self.tx))
            {
                st.in_flight.remove(&self.key);
            }
        }
        self.release_permit_and_drain_pending();
    }
}

struct InFlightGuard {
    state: Arc<Mutex<SpacePrefetchState>>,
    cooldown_ttl: Duration,
    key: (String, String),
    tx: PrefetchWatchTx,
    finished: bool,
}

impl InFlightGuard {
    fn finish(mut self, result: Option<SpaceMetadata>, cooldown: Option<CooldownKind>) {
        {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if st
                .in_flight
                .get(&self.key)
                .is_some_and(|cur| Arc::ptr_eq(cur, &self.tx))
            {
                st.in_flight.remove(&self.key);
            }
            if let Some(kind) = cooldown
                && !self.cooldown_ttl.is_zero()
            {
                let now = Instant::now();
                let until = now + self.cooldown_ttl;
                if st.cooldowns.len() >= V2_SPACE_PREFETCH_COOLDOWN_MAX_ENTRIES
                    && !st.cooldowns.contains_key(&self.key)
                {
                    st.cooldowns.retain(|_, entry| entry.until > now);
                    if st.cooldowns.len() >= V2_SPACE_PREFETCH_COOLDOWN_MAX_ENTRIES
                        && let Some(oldest_key) = st
                            .cooldowns
                            .iter()
                            .min_by_key(|(_, entry)| entry.until)
                            .map(|(k, _)| k.clone())
                    {
                        st.cooldowns.remove(&oldest_key);
                    }
                }
                st.cooldowns
                    .insert(self.key.clone(), CooldownEntry { until, kind });
            } else {
                st.cooldowns.remove(&self.key);
            }
            self.finished = true;
        }
        let _ = self.tx.send(Some(result));
    }
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        if self.finished {
            return;
        }
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if st
            .in_flight
            .get(&self.key)
            .is_some_and(|cur| Arc::ptr_eq(cur, &self.tx))
        {
            st.in_flight.remove(&self.key);
        }
        // `self.tx` drops right after this body, closing the watch channel cleanly so waiting
        // followers wake with `RecvError` rather than hanging or leaking state.
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AvatarBackfillOutcome {
    /// Upstream returned a valid group `avatar_asset_id` (or space already had one).
    Found,
    /// Upstream `get_space` returned `Ok` without a valid `avatar_asset_id` -> long `absent_ttl`.
    Absent,
    /// Transient error, timeout, mismatch, or unsupported -> short `failure_ttl`.
    TransientFailure,
    /// Local pre-condition skipped (`Unavailable`, non-group, blocked, or missing space).
    SkipNoCooldown,
}

#[derive(Default)]
struct AvatarBackfillState {
    cooldowns: HashMap<(String, String), Instant>,
    /// Value tracks whether `clear_cooldown` invalidated this space while the fetch was in flight,
    /// preventing a stale pre-`AvatarChanged` `Absent` result from stamping a multi-hour cooldown.
    in_flight: HashMap<(String, String), bool>,
    /// Monotonic per-space invalidation revisions (bounded with `floor_rev` fail-closed fallback)
    /// so external callers (`prefetch_space_metadata`, `sync_space_members_v2_with_bound`) cannot
    /// stamp stale absent cooldowns or roll back avatars after a concurrent `AvatarChanged`.
    next_rev: u64,
    floor_rev: u64,
    space_revs: HashMap<(String, String), u64>,
}

impl AvatarBackfillState {
    fn revision_for(&self, key: &(String, String)) -> u64 {
        self.space_revs.get(key).copied().unwrap_or(self.floor_rev)
    }

    fn bump_revision(&mut self, key: (String, String)) {
        self.next_rev = self.next_rev.saturating_add(1);
        if self.space_revs.len() >= V2_SPACE_PREFETCH_COOLDOWN_MAX_ENTRIES
            && !self.space_revs.contains_key(&key)
            && let Some((oldest_key, oldest_rev)) = self
                .space_revs
                .iter()
                .min_by_key(|(_, rev)| **rev)
                .map(|(k, r)| (k.clone(), *r))
        {
            self.space_revs.remove(&oldest_key);
            self.floor_rev = self.floor_rev.max(oldest_rev);
        }
        self.space_revs.insert(key, self.next_rev);
    }

    fn insert_cooldown(&mut self, key: (String, String), now: Instant, ttl: Duration) {
        if ttl.is_zero() {
            self.cooldowns.remove(&key);
            return;
        }
        let until = now + ttl;
        if self.cooldowns.len() >= V2_SPACE_PREFETCH_COOLDOWN_MAX_ENTRIES
            && !self.cooldowns.contains_key(&key)
        {
            self.cooldowns.retain(|_, exp| *exp > now);
            if self.cooldowns.len() >= V2_SPACE_PREFETCH_COOLDOWN_MAX_ENTRIES
                && let Some(oldest_key) = self
                    .cooldowns
                    .iter()
                    .min_by_key(|(_, exp)| *exp)
                    .map(|(k, _)| k.clone())
            {
                self.cooldowns.remove(&oldest_key);
            }
        }
        self.cooldowns.insert(key, until);
    }
}

/// Bounded concurrency, single-flight, and split-TTL cooldown cache for background `channel.v2`
/// group avatar `get_space` backfills. Kept separate from [`SpacePrefetchCache`] so avatar-only
/// cooldowns never interfere with inline unknown/empty-name prefetching or member sync.
#[derive(Clone)]
pub(crate) struct GroupAvatarBackfillCache {
    state: Arc<Mutex<AvatarBackfillState>>,
    slots: Arc<Semaphore>,
    failure_ttl: Duration,
    absent_ttl: Duration,
}

impl Default for GroupAvatarBackfillCache {
    fn default() -> Self {
        Self::new()
    }
}

impl GroupAvatarBackfillCache {
    pub(crate) fn new() -> Self {
        Self::with_config(
            crate::v2_session::V2_SPACE_PREFETCH_COOLDOWN,
            crate::v2_session::V2_GROUP_AVATAR_ABSENT_TTL,
            crate::v2_session::V2_GROUP_AVATAR_BACKFILL_CONCURRENCY,
        )
    }

    fn with_config(failure_ttl: Duration, absent_ttl: Duration, max_concurrency: usize) -> Self {
        Self {
            state: Arc::new(Mutex::new(AvatarBackfillState::default())),
            slots: Arc::new(Semaphore::new(max_concurrency.max(1))),
            failure_ttl,
            absent_ttl,
        }
    }

    pub(crate) fn is_suppressed(&self, conn: &str, space_id: &str) -> bool {
        let key = (conn.to_owned(), space_id.to_owned());
        let now = Instant::now();
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if st.in_flight.contains_key(&key) {
            return true;
        }
        if let Some(&until) = st.cooldowns.get(&key) {
            if until > now {
                return true;
            }
            st.cooldowns.remove(&key);
        }
        false
    }

    fn try_acquire_slot(&self) -> Option<OwnedSemaphorePermit> {
        Arc::clone(&self.slots).try_acquire_owned().ok()
    }

    async fn acquire_slot(&self) -> Option<OwnedSemaphorePermit> {
        Arc::clone(&self.slots).acquire_owned().await.ok()
    }

    fn try_begin(&self, conn: &str, space_id: &str) -> Option<AvatarBackfillGuard> {
        let key = (conn.to_owned(), space_id.to_owned());
        let now = Instant::now();
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if st.in_flight.contains_key(&key) {
            return None;
        }
        if let Some(&until) = st.cooldowns.get(&key) {
            if until > now {
                return None;
            }
            st.cooldowns.remove(&key);
        }
        st.in_flight.insert(key.clone(), false);
        Some(AvatarBackfillGuard {
            state: Arc::clone(&self.state),
            failure_ttl: self.failure_ttl,
            absent_ttl: self.absent_ttl,
            key,
            finished: false,
        })
    }

    pub(crate) fn revision(&self, conn: &str, space_id: &str) -> u64 {
        let key = (conn.to_owned(), space_id.to_owned());
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.revision_for(&key)
    }

    pub(crate) fn has_changed_since(&self, conn: &str, space_id: &str, observed_rev: u64) -> bool {
        self.revision(conn, space_id) != observed_rev
    }

    /// Stamps `absent_ttl` cooldown ONLY when no `clear_cooldown` invalidated `(conn, space_id)`
    /// since `observed_rev` was sampled and no dedicated avatar backfill is currently in flight.
    pub(crate) fn record_absent_if_unchanged(
        &self,
        conn: &str,
        space_id: &str,
        observed_rev: u64,
    ) -> bool {
        let key = (conn.to_owned(), space_id.to_owned());
        let now = Instant::now();
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if st.revision_for(&key) != observed_rev || st.in_flight.contains_key(&key) {
            return false;
        }
        st.insert_cooldown(key, now, self.absent_ttl);
        true
    }

    /// Removes any existing cooldown after observing a non-empty avatar without advancing the
    /// invalidation revision (so the caller's own `observed_rev` remains valid for commit checks).
    pub(crate) fn remove_cooldown_only(&self, conn: &str, space_id: &str) {
        let key = (conn.to_owned(), space_id.to_owned());
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.cooldowns.remove(&key);
    }

    pub(crate) fn clear_cooldown(&self, conn: &str, space_id: &str) {
        self.clear_cooldown_for_connections([conn], space_id);
    }

    /// Atomically clears cooldowns, flags in-flight backfills as invalidated, and bumps revisions
    /// for all `conns` linked to `space_id` under one `state` lock acquisition.
    pub(crate) fn clear_cooldown_for_connections<I, S>(&self, conns: I, space_id: &str)
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        for conn in conns {
            let key = (conn.as_ref().to_owned(), space_id.to_owned());
            st.cooldowns.remove(&key);
            if let Some(invalidated) = st.in_flight.get_mut(&key) {
                *invalidated = true;
            }
            st.bump_revision(key);
        }
    }
}

struct AvatarBackfillGuard {
    state: Arc<Mutex<AvatarBackfillState>>,
    failure_ttl: Duration,
    absent_ttl: Duration,
    key: (String, String),
    finished: bool,
}

impl AvatarBackfillGuard {
    fn finish(mut self, outcome: AvatarBackfillOutcome) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let invalidated = st.in_flight.remove(&self.key).unwrap_or(false);
        let now = Instant::now();
        match outcome {
            AvatarBackfillOutcome::Found => {
                st.cooldowns.remove(&self.key);
            }
            AvatarBackfillOutcome::Absent if !invalidated => {
                st.insert_cooldown(self.key.clone(), now, self.absent_ttl);
            }
            AvatarBackfillOutcome::TransientFailure if !invalidated => {
                st.insert_cooldown(self.key.clone(), now, self.failure_ttl);
            }
            AvatarBackfillOutcome::Absent
            | AvatarBackfillOutcome::TransientFailure
            | AvatarBackfillOutcome::SkipNoCooldown => {}
        }
        self.finished = true;
    }
}

impl Drop for AvatarBackfillGuard {
    fn drop(&mut self) {
        if self.finished {
            return;
        }
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .in_flight
            .remove(&self.key);
    }
}

/// Fetches space metadata via `get_space` whenever `audience` capability is usable and the
/// session's `Unsupported` circuit breaker has not tripped, bounded by `call_timeout`.
pub(crate) async fn fetch_space_metadata(
    bound: &BoundDriver,
    space_id: &RemoteSpaceId,
    source: &'static str,
    call_timeout: Duration,
) -> SpaceMetaFetch {
    if bound.is_get_space_unsupported() {
        tracing::debug!(
            conn = bound.connection_id(),
            space = %space_id,
            source,
            "channel.v2 get_space skipped: unsupported circuit open"
        );
        metrics::counter!(
            "steve_channel_v2_space_metadata_fetch_total",
            "source" => source,
            "result" => "circuit_open",
        )
        .increment(1);
        return SpaceMetaFetch::Unsupported;
    }

    if !bound.effective_hello().capabilities.audience.is_usable() {
        tracing::debug!(
            conn = bound.connection_id(),
            space = %space_id,
            source,
            "channel.v2 get_space skipped: audience capability unavailable"
        );
        metrics::counter!(
            "steve_channel_v2_space_metadata_fetch_total",
            "source" => source,
            "result" => "unavailable",
        )
        .increment(1);
        return SpaceMetaFetch::Unavailable;
    }

    match tokio::time::timeout(call_timeout, bound.driver().get_space(space_id)).await {
        Ok(Ok(meta)) if meta.space_id == *space_id => {
            metrics::counter!(
                "steve_channel_v2_space_metadata_fetch_total",
                "source" => source,
                "result" => "ok",
            )
            .increment(1);
            SpaceMetaFetch::Ok(Box::new(meta))
        }
        Ok(Ok(meta)) => {
            tracing::warn!(
                conn = bound.connection_id(),
                expected = %space_id,
                actual = %meta.space_id,
                source,
                "channel.v2 get_space returned mismatched space_id"
            );
            metrics::counter!(
                "steve_channel_v2_space_metadata_fetch_total",
                "source" => source,
                "result" => "mismatch",
            )
            .increment(1);
            SpaceMetaFetch::Mismatch
        }
        Ok(Err(err)) if err.code == ChannelErrorCode::CapabilityUnsupported => {
            bound.mark_get_space_unsupported();
            tracing::warn!(
                conn = bound.connection_id(),
                space = %space_id,
                source,
                code = err.code.as_code(),
                "channel.v2 get_space unsupported: {err}"
            );
            metrics::counter!(
                "steve_channel_v2_space_metadata_fetch_total",
                "source" => source,
                "result" => "unsupported",
            )
            .increment(1);
            SpaceMetaFetch::Unsupported
        }
        Ok(Err(err)) => {
            tracing::warn!(
                conn = bound.connection_id(),
                space = %space_id,
                source,
                code = err.code.as_code(),
                "channel.v2 get_space failed: {err}"
            );
            metrics::counter!(
                "steve_channel_v2_space_metadata_fetch_total",
                "source" => source,
                "result" => "error",
            )
            .increment(1);
            SpaceMetaFetch::Error
        }
        Err(_) => {
            tracing::warn!(
                conn = bound.connection_id(),
                space = %space_id,
                source,
                timeout_ms = u64::try_from(call_timeout.as_millis()).unwrap_or(u64::MAX),
                "channel.v2 get_space timed out"
            );
            metrics::counter!(
                "steve_channel_v2_space_metadata_fetch_total",
                "source" => source,
                "result" => "timeout",
            )
            .increment(1);
            SpaceMetaFetch::Timeout
        }
    }
}

struct EmptySpaceSnapshot {
    id: String,
    external_id: String,
    name: String,
    kind: String,
    status: String,
    updated: i64,
}

enum PrefetchOutcome {
    Skipped,
    Resolved {
        snap: Option<EmptySpaceSnapshot>,
        meta: SpaceMetadata,
    },
    CachedCooldown(SpaceMetadata),
    SuppressedOrFailed,
}

fn space_info_from_v2(meta: &SpaceMetadata) -> crate::channel::SpaceInfo {
    crate::channel::SpaceInfo {
        name: meta.name.trim().to_owned(),
        kind: map_space_kind(meta.kind),
        member_count: meta.member_count.unwrap_or(0) as i64,
        bot_count: meta.bot_member_count.map(i64::from),
        has_external: meta.external_boundary == ExternalBoundary::HasExternal,
    }
}

#[allow(clippy::too_many_arguments)]
async fn prefetch_space_metadata(
    ch: &Channels,
    ws: &str,
    conn: &str,
    bound: &BoundDriver,
    facts: &ConnFacts,
    space_id: &RemoteSpaceId,
    source: &'static str,
    call_timeout: Duration,
) -> ChannelResult<PrefetchOutcome> {
    enum Lookup {
        Skip,
        BackfillAvatarAsync,
        Fetch(Option<EmptySpaceSnapshot>),
    }

    let lookup = ch.store().read(|r| -> ChannelResult<Lookup> {
        let existing = spaces::find_as(r, ws, conn, space_id.as_str(), facts.platform.as_deref())?;
        let Some(sp) = existing else {
            return Ok(Lookup::Fetch(None));
        };
        if spaces::settings(r, &sp.id).is_ok_and(|s| s.attention == Attention::Blocked) {
            return Ok(Lookup::Skip);
        }
        let is_dm = sp.kind == "dm";
        if is_dm {
            let dm_verified = sp.bot_count.is_some()
                && space_v2::get_meta(r, &sp.id)?.is_some_and(|m| {
                    m.members_complete && m.external_boundary != ExternalBoundary::Unknown
                });
            if dm_verified {
                return Ok(Lookup::Skip);
            }
        } else if !sp.name.trim().is_empty() {
            // Named groups without an avatar must NEVER stall the serial inbound loop on
            // `get_space` or suppress follow-up member sync; check in-memory suppression before
            // touching `space_v2::get_meta`, then offload at most one bounded background fetch.
            let is_group = SpaceKind::parse(&sp.kind).is_some_and(SpaceKind::is_group);
            if is_group
                && !ch.closed_token().is_cancelled()
                && bound.effective_hello().capabilities.audience.is_usable()
                && !bound.is_get_space_unsupported()
                && !ch
                    .group_avatar_backfill()
                    .is_suppressed(conn, space_id.as_str())
            {
                let missing_avatar = space_v2::get_meta(r, &sp.id)?
                    .and_then(|m| m.avatar_asset_id)
                    .as_deref()
                    .is_none_or(|id| !crate::avatars::is_valid_avatar_asset_id(id));
                if missing_avatar {
                    return Ok(Lookup::BackfillAvatarAsync);
                }
            }
            return Ok(Lookup::Skip);
        }
        Ok(Lookup::Fetch(Some(EmptySpaceSnapshot {
            id: sp.id,
            external_id: sp.external_id,
            name: sp.name,
            kind: sp.kind,
            status: sp.status,
            updated: sp.updated,
        })))
    })?;

    let snap = match lookup {
        Lookup::Skip => return Ok(PrefetchOutcome::Skipped),
        Lookup::BackfillAvatarAsync => {
            if let Some(bound_arc) = ch.drivers().get(conn) {
                let _ = spawn_group_avatar_backfill(
                    ch,
                    ws,
                    conn,
                    bound_arc,
                    space_id,
                    source,
                    call_timeout,
                );
            }
            return Ok(PrefetchOutcome::Skipped);
        }
        Lookup::Fetch(snap) => snap,
    };

    if bound.is_get_space_unsupported() {
        metrics::counter!(
            "steve_channel_v2_space_metadata_fetch_total",
            "source" => source,
            "result" => "circuit_open",
        )
        .increment(1);
        return Ok(PrefetchOutcome::SuppressedOrFailed);
    }

    let prefetch_timeout = call_timeout.min(crate::v2_session::V2_SPACE_PREFETCH_TIMEOUT);
    let ticket = ch.space_prefetch().begin_or_join(conn, space_id.as_str());
    match ticket {
        PrefetchTicket::Cooldown => {
            metrics::counter!(
                "steve_channel_v2_space_metadata_fetch_total",
                "source" => source,
                "result" => "cooldown",
            )
            .increment(1);
            Ok(PrefetchOutcome::SuppressedOrFailed)
        }
        PrefetchTicket::CachedCooldown(meta) => {
            metrics::counter!(
                "steve_channel_v2_space_metadata_fetch_total",
                "source" => source,
                "result" => "cooldown",
            )
            .increment(1);
            Ok(PrefetchOutcome::CachedCooldown(meta))
        }
        PrefetchTicket::Follow(mut rx) => {
            match tokio::time::timeout(prefetch_timeout, rx.wait_for(Option::is_some)).await {
                Ok(Ok(val)) => {
                    metrics::counter!(
                        "steve_channel_v2_space_metadata_fetch_total",
                        "source" => source,
                        "result" => "coalesced",
                    )
                    .increment(1);
                    match val.as_ref().and_then(|inner| inner.clone()) {
                        Some(meta) => Ok(PrefetchOutcome::Resolved { snap, meta }),
                        None => Ok(PrefetchOutcome::SuppressedOrFailed),
                    }
                }
                Ok(Err(_)) => Ok(PrefetchOutcome::SuppressedOrFailed),
                Err(_) => {
                    metrics::counter!(
                        "steve_channel_v2_space_metadata_fetch_total",
                        "source" => source,
                        "result" => "timeout",
                    )
                    .increment(1);
                    Ok(PrefetchOutcome::SuppressedOrFailed)
                }
            }
        }
        PrefetchTicket::Lead(guard) => {
            let avatar_rev = ch.group_avatar_backfill().revision(conn, space_id.as_str());
            let fetch = fetch_space_metadata(bound, space_id, source, prefetch_timeout).await;
            match fetch {
                SpaceMetaFetch::Ok(meta) => {
                    let meta = *meta;
                    if map_space_kind(meta.kind).is_group() {
                        if crate::avatars::sanitize_avatar_asset_id(meta.avatar_asset_id.as_ref())
                            .is_none()
                        {
                            ch.group_avatar_backfill().record_absent_if_unchanged(
                                conn,
                                space_id.as_str(),
                                avatar_rev,
                            );
                        } else {
                            ch.group_avatar_backfill()
                                .remove_cooldown_only(conn, space_id.as_str());
                        }
                    }
                    let is_dm_meta =
                        matches!(meta.kind, V2SpaceKind::Direct | V2SpaceKind::SelfNote)
                            || snap.as_ref().is_some_and(|s| s.kind == "dm");
                    let cooldown = (meta.name.trim().is_empty() || is_dm_meta)
                        .then(|| CooldownKind::Cached(Box::new(meta.clone())));
                    guard.finish(Some(meta.clone()), cooldown);
                    Ok(PrefetchOutcome::Resolved { snap, meta })
                }
                SpaceMetaFetch::Unavailable => {
                    // Capability toggles can enable `audience` without restarting the session, and
                    // the check is already a local in-memory read.
                    guard.finish(None, None);
                    Ok(PrefetchOutcome::SuppressedOrFailed)
                }
                SpaceMetaFetch::Unsupported
                | SpaceMetaFetch::Mismatch
                | SpaceMetaFetch::Timeout
                | SpaceMetaFetch::Error => {
                    guard.finish(None, Some(CooldownKind::Failure));
                    Ok(PrefetchOutcome::SuppressedOrFailed)
                }
            }
        }
    }
}

fn apply_empty_space_metadata(
    w: &mut steve_store::W<'_>,
    ws: &str,
    conn: &str,
    snap: &EmptySpaceSnapshot,
    meta: &SpaceMetadata,
    source: &'static str,
    now: i64,
) -> ChannelResult<bool> {
    if snap.name.trim().is_empty() {
        let outcome = registration::fill_empty_metadata_cas(
            w,
            &registration::EmptySpaceMetadataCas {
                ws,
                space_id: &snap.id,
                external_id: &snap.external_id,
                expected_name: &snap.name,
                expected_kind: &snap.kind,
                expected_status: &snap.status,
                expected_updated: snap.updated,
                name: &meta.name,
                kind: map_space_kind(meta.kind).code(),
                now,
            },
        )?;
        if outcome == registration::EmptySpaceFill::Stale {
            tracing::warn!(
                conn,
                space = %snap.external_id,
                space_id = %snap.id,
                source,
                "channel.v2 space metadata backfill discarded stale snapshot after concurrent update"
            );
            metrics::counter!(
                "steve_channel_v2_space_metadata_fetch_total",
                "source" => source,
                "result" => "stale",
            )
            .increment(1);
        }
    }
    Ok(update_presentation_only(
        w,
        ws,
        &snap.id,
        meta,
        steve_types::SpaceEventKind::Data,
        now,
    )?
    .updated)
}

struct AvatarBackfillSnapshot {
    space: EmptySpaceSnapshot,
    prev_avatar: Option<String>,
    prev_native_url: Option<String>,
}

#[allow(clippy::too_many_arguments)]
async fn run_group_avatar_backfill(
    ch_weak: &crate::service::WeakChannels,
    ws: &str,
    conn: &str,
    bound: &BoundDriver,
    space_id: &RemoteSpaceId,
    source: &'static str,
    fetch_timeout: Duration,
    guard: AvatarBackfillGuard,
) -> ChannelResult<bool> {
    // Never hold a strong `Channels` across `fetch_space_metadata().await`, otherwise dropping
    // the last external `Channels` handle would not fire `Inner::drop` / `closed_token()`.
    let snap = {
        let Some(ch) = ch_weak.upgrade() else {
            return Ok(false);
        };
        let facts = ch.facts(ws, conn)?;
        ch.store()
            .read(|r| -> ChannelResult<Option<AvatarBackfillSnapshot>> {
                let Some(sp) =
                    spaces::find_as(r, ws, conn, space_id.as_str(), facts.platform.as_deref())?
                else {
                    return Ok(None);
                };
                if !SpaceKind::parse(&sp.kind).is_some_and(SpaceKind::is_group)
                    || spaces::settings(r, &sp.id).is_ok_and(|s| s.attention == Attention::Blocked)
                {
                    return Ok(None);
                }
                let existing = space_v2::get_meta(r, &sp.id)?;
                let prev_avatar = existing.as_ref().and_then(|m| m.avatar_asset_id.clone());
                let prev_native_url = existing.and_then(|m| m.native_url);
                let missing_avatar = prev_avatar
                    .as_deref()
                    .is_none_or(|id| !crate::avatars::is_valid_avatar_asset_id(id));
                if !missing_avatar && !sp.name.trim().is_empty() {
                    return Ok(None);
                }
                Ok(Some(AvatarBackfillSnapshot {
                    space: EmptySpaceSnapshot {
                        id: sp.id,
                        external_id: sp.external_id,
                        name: sp.name,
                        kind: sp.kind,
                        status: sp.status,
                        updated: sp.updated,
                    },
                    prev_avatar,
                    prev_native_url,
                }))
            })?
    };
    let Some(snap) = snap else {
        guard.finish(AvatarBackfillOutcome::SkipNoCooldown);
        return Ok(false);
    };

    match fetch_space_metadata(bound, space_id, source, fetch_timeout).await {
        SpaceMetaFetch::Ok(meta) => {
            let meta = *meta;
            let has_valid_avatar =
                crate::avatars::sanitize_avatar_asset_id(meta.avatar_asset_id.as_ref()).is_some();
            let outcome = if has_valid_avatar {
                AvatarBackfillOutcome::Found
            } else {
                AvatarBackfillOutcome::Absent
            };
            let needs_name_or_kind = snap.space.name.trim().is_empty()
                && (!meta.name.trim().is_empty()
                    || map_space_kind(meta.kind).code() != snap.space.kind);
            let needs_pres = has_presentation_update(
                &meta,
                snap.prev_avatar.as_deref(),
                snap.prev_native_url.as_deref(),
            );
            let updated = if needs_name_or_kind || needs_pres {
                let Some(ch) = ch_weak.upgrade() else {
                    return Ok(false);
                };
                let now = ch.now();
                ch.store().write(|w| {
                    apply_empty_space_metadata(w, ws, conn, &snap.space, &meta, source, now)
                })?
            } else {
                false
            };
            guard.finish(outcome);
            Ok(updated)
        }
        SpaceMetaFetch::Unavailable => {
            guard.finish(AvatarBackfillOutcome::SkipNoCooldown);
            Ok(false)
        }
        SpaceMetaFetch::Unsupported
        | SpaceMetaFetch::Mismatch
        | SpaceMetaFetch::Timeout
        | SpaceMetaFetch::Error => {
            guard.finish(AvatarBackfillOutcome::TransientFailure);
            Ok(false)
        }
    }
}

/// Schedules a bounded, cancellable background `get_space` call to backfill a missing group
/// avatar (`avatar_asset_id`). Capability/circuit checks, cancellation, cooldown/in-flight
/// suppression, and the global concurrency semaphore are all checked **before** `tokio::spawn`.
/// Holds only a [`crate::service::WeakChannels`] handle across `await` so dropping the last
/// [`Channels`] owner immediately cancels in-flight RPCs. Returns `true` iff a task was spawned.
pub(crate) fn spawn_group_avatar_backfill(
    ch: &Channels,
    ws: &str,
    conn: &str,
    bound: Arc<BoundDriver>,
    space_id: &RemoteSpaceId,
    source: &'static str,
    call_timeout: Duration,
) -> bool {
    let cancel = ch.closed_token();
    if cancel.is_cancelled()
        || !bound.effective_hello().capabilities.audience.is_usable()
        || bound.is_get_space_unsupported()
    {
        return false;
    }
    let cache = ch.group_avatar_backfill();
    if cache.is_suppressed(conn, space_id.as_str()) {
        return false;
    }
    let Some(permit) = cache.try_acquire_slot() else {
        tracing::debug!(
            conn,
            space = %space_id,
            source,
            "channel.v2 group avatar backfill skipped: concurrency cap reached"
        );
        return false;
    };
    let Some(guard) = cache.try_begin(conn, space_id.as_str()) else {
        drop(permit);
        return false;
    };
    let ch_weak = ch.downgrade();
    let ws_bg = ws.to_owned();
    let conn_bg = conn.to_owned();
    let remote_id = space_id.clone();
    let fetch_timeout = call_timeout.min(crate::v2_session::V2_SPACE_PREFETCH_TIMEOUT);
    tokio::spawn(async move {
        let _permit = permit;
        tokio::select! {
            _ = cancel.cancelled() => {}
            res = run_group_avatar_backfill(
                &ch_weak,
                &ws_bg,
                &conn_bg,
                &bound,
                &remote_id,
                source,
                fetch_timeout,
                guard,
            ) => {
                if let Err(err) = res {
                    tracing::debug!(
                        space = %remote_id,
                        conn = conn_bg,
                        source,
                        "channel.v2 background group avatar backfill failed: {err}"
                    );
                }
            }
        }
    });
    true
}

/// Fetches `SpaceMetadata` through [`GroupAvatarBackfillCache`] (bounded concurrency, single-flight
/// dedup, long absent TTL, zero empty write tx) and persists any missing group avatar
/// (`avatar_asset_id`) or empty name when `audience` is usable.
pub(crate) async fn backfill_space_avatar_if_missing(
    ch: &Channels,
    ws: &str,
    conn: &str,
    bound: &BoundDriver,
    space_id: &RemoteSpaceId,
    source: &'static str,
    call_timeout: Duration,
) -> ChannelResult<bool> {
    let cancel = ch.closed_token();
    if cancel.is_cancelled()
        || !bound.effective_hello().capabilities.audience.is_usable()
        || bound.is_get_space_unsupported()
    {
        return Ok(false);
    }
    let cache = ch.group_avatar_backfill();
    if cache.is_suppressed(conn, space_id.as_str()) {
        return Ok(false);
    }
    let permit = tokio::select! {
        _ = cancel.cancelled() => return Ok(false),
        p = cache.acquire_slot() => match p {
            Some(p) => p,
            None => return Ok(false),
        },
    };
    let Some(guard) = cache.try_begin(conn, space_id.as_str()) else {
        drop(permit);
        return Ok(false);
    };
    let _permit = permit;
    let ch_weak = ch.downgrade();
    let fetch_timeout = call_timeout.min(crate::v2_session::V2_SPACE_PREFETCH_TIMEOUT);
    run_group_avatar_backfill(
        &ch_weak,
        ws,
        conn,
        bound,
        space_id,
        source,
        fetch_timeout,
        guard,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
fn spawn_member_sync_task(
    ch: &Channels,
    ws: &str,
    conn: &str,
    bound: Arc<BoundDriver>,
    space_ext: &str,
    source: &'static str,
    call_timeout: Duration,
    prefetched_meta: Option<SpaceMetadata>,
    guard: MemberSyncGuard,
    task_cancel: tokio_util::sync::CancellationToken,
) {
    let hub_cancel = ch.closed_token();
    let stale_check = guard.stale_check();
    let ch_weak = ch.downgrade();
    let ws_bg = ws.to_owned();
    let conn_bg = conn.to_owned();
    let space_bg = space_ext.to_owned();
    tokio::spawn(async move {
        tokio::select! {
            biased;
            _ = hub_cancel.cancelled() => {
                // Dropping `guard` removes `in_flight` (if still active), releases the semaphore
                // permit without stamping a cooldown, and wakes any DM follower immediately.
            }
            _ = task_cancel.cancelled() => {
                // Invalidated by a concurrent `MembershipChanged` / `SpaceUpdated` / connection
                // reset; dropping `guard` releases the permit and drains any queued re-sync.
            }
            res = crate::membership::sync_space_members_v2_with_bound(
                &ch_weak,
                &ws_bg,
                &conn_bg,
                &bound,
                &space_bg,
                source,
                call_timeout,
                prefetched_meta,
                Some(&stale_check),
            ) => {
                match res {
                    Ok(crate::membership::MemberSyncOutcome::Complete) => {
                        guard.finish(true, false);
                    }
                    Ok(crate::membership::MemberSyncOutcome::Unavailable)
                    | Ok(crate::membership::MemberSyncOutcome::Stale) => {
                        // `Unavailable` (local capability/circuit check) and `Stale` (superseded)
                        // must never stamp the 10-minute failure cooldown or emit false failures.
                        guard.finish(false, false);
                    }
                    Ok(crate::membership::MemberSyncOutcome::Incomplete) => {
                        // Specific failure/incomplete metric was already recorded inside
                        // `sync_space_members_v2_with_bound` so one failure never double-counts.
                        tracing::warn!(
                            conn = conn_bg,
                            space = space_bg,
                            source,
                            "channel.v2 member sync did not complete"
                        );
                        guard.finish(false, true);
                    }
                    Err(err) => {
                        if stale_check.is_stale() {
                            guard.finish(false, false);
                            return;
                        }
                        tracing::warn!(
                            conn = conn_bg,
                            space = space_bg,
                            source,
                            "channel.v2 member sync failed: {err}"
                        );
                        metrics::counter!(
                            "steve_channel_v2_member_sync_failures_total",
                            "source" => source,
                            "reason" => "error",
                        )
                        .increment(1);
                        guard.finish(false, true);
                    }
                }
            }
        }
    });
}

/// Schedules a bounded, single-flight, shutdown- and invalidation-cancellable `channel.v2` member
/// sync.
///
/// - **Non-DM spaces (`is_dm == false`, groups/channels/forums):** NEVER awaited on the serial
///   inbound loop; cooldown, in-flight deduplication, and the global group concurrency semaphore
///   are all checked before `tokio::spawn`. Audience remains fail-closed (`SpaceOnly`) until the
///   background sync persists `members_complete = true`.
/// - **DM spaces (`is_dm == true`):** spawns in the background on the dedicated DM concurrency
///   pool and waits at most `call_timeout.min(V2_MEMBER_SYNC_INLINE_WAIT)` (≤ 2 s) for immediate
///   `#1036` audience verification. If the budget expires, the current message proceeds fail-closed
///   while the single-flight task continues in the background, and subsequent `Follow` callers wait
///   only the remaining leader budget (`wait_budget.saturating_sub(started_at.elapsed())`).
/// - **`retry_on_cap == true`** (used after `SpaceUpdated` invalidation): if all semaphore permits
///   are momentarily held (e.g. by the just-cancelled predecessor before Tokio drops its permit),
///   records a bounded `PendingMemberSync` (`WeakChannels`) that launches automatically on the
///   first released permit in the same pool.
#[allow(clippy::too_many_arguments)]
async fn run_member_sync_v2(
    ch: &Channels,
    ws: &str,
    conn: &str,
    bound: &BoundDriver,
    space_ext: &str,
    source: &'static str,
    is_dm: bool,
    call_timeout: Duration,
    prefetched_meta: Option<SpaceMetadata>,
    retry_on_cap: bool,
) {
    if ch.closed_token().is_cancelled()
        || !bound
            .effective_hello()
            .capabilities
            .audience
            .spec()
            .is_some_and(|a| a.can_list_members)
    {
        return;
    }
    let Some(bound_arc) = ch.drivers().get(conn) else {
        return;
    };
    let wait_budget = if is_dm {
        call_timeout.min(crate::v2_session::V2_MEMBER_SYNC_INLINE_WAIT)
    } else {
        Duration::ZERO
    };
    let pending_if_capped = retry_on_cap.then(|| PendingMemberSync {
        ch_weak: ch.downgrade(),
        ws: ws.to_owned(),
        conn: conn.to_owned(),
        space_ext: space_ext.to_owned(),
        source,
        is_dm,
        call_timeout,
    });
    match ch
        .member_sync_cache()
        .begin_or_join(conn, space_ext, is_dm, pending_if_capped)
    {
        MemberSyncTicket::Cooldown => {
            tracing::debug!(
                conn,
                space = space_ext,
                source,
                is_dm,
                "channel.v2 member sync suppressed by cooldown"
            );
        }
        MemberSyncTicket::DeferredCap => {
            tracing::debug!(
                conn,
                space = space_ext,
                source,
                is_dm,
                retry_on_cap,
                "channel.v2 member sync deferred: concurrency cap reached"
            );
        }
        MemberSyncTicket::Follow { mut rx, started_at } => {
            let remaining = wait_budget.saturating_sub(started_at.elapsed());
            if !remaining.is_zero() {
                let _ = tokio::time::timeout(remaining, rx.wait_for(Option::is_some)).await;
            }
        }
        MemberSyncTicket::Lead { guard, cancel } => {
            let mut rx = (!wait_budget.is_zero()).then(|| guard.subscribe());
            spawn_member_sync_task(
                ch,
                ws,
                conn,
                bound_arc,
                space_ext,
                source,
                call_timeout,
                prefetched_meta,
                guard,
                cancel,
            );
            if let Some(ref mut rx) = rx
                && tokio::time::timeout(wait_budget, rx.wait_for(Option::is_some))
                    .await
                    .is_err()
            {
                tracing::warn!(
                    conn,
                    space = space_ext,
                    source,
                    wait_ms = u64::try_from(wait_budget.as_millis()).unwrap_or(u64::MAX),
                    "channel.v2 DM member sync exceeded inline wait budget; proceeding fail-closed while sync continues in background"
                );
            }
        }
    }
}

/// Triggers a bounded, single-flight `run_member_sync_v2` pass when an inbound live message
/// touches a v2 space whose membership is unverified (or a DM whose `ExternalBoundary` or
/// `bot_member_count` is newly reported as known). Non-DM spaces always run off-loop; DMs wait
/// at most [`crate::v2_session::V2_MEMBER_SYNC_INLINE_WAIT`].
#[allow(clippy::too_many_arguments)]
async fn maybe_sync_space_members_v2(
    ch: &Channels,
    ws: &str,
    conn: &str,
    bound: &BoundDriver,
    space_id: &str,
    space_ext: &str,
    is_backfill: bool,
    skip_member_sync: bool,
    dm_only: bool,
    call_timeout: Duration,
    prefetched_meta: Option<SpaceMetadata>,
    timings: &mut StepTimings,
) {
    if is_backfill
        || skip_member_sync
        || space_id.is_empty()
        || ch.closed_token().is_cancelled()
        || !bound
            .effective_hello()
            .capabilities
            .audience
            .spec()
            .is_some_and(|a| a.can_list_members)
        || ch.member_sync_cache().is_in_cooldown(conn, space_ext)
    {
        return;
    }
    let Ok((space_row, v2_meta)) = ch.store().read(|r| {
        let row = steve_store::channel_spaces::rows::get(r, space_id)?;
        let meta = space_v2::get_meta(r, space_id)?;
        Ok::<_, steve_store::StoreError>((row, meta))
    }) else {
        return;
    };
    let is_dm = space_row.as_ref().is_some_and(|s| s.kind == "dm")
        && prefetched_meta
            .as_ref()
            .is_none_or(|m| matches!(m.kind, V2SpaceKind::Direct | V2SpaceKind::SelfNote));
    if dm_only && !is_dm {
        return;
    }
    let bot_count = space_row.as_ref().and_then(|s| s.bot_count);
    let needs_sync = v2_meta.as_ref().is_none_or(|m| {
        !m.members_complete
            || (is_dm
                && prefetched_meta.as_ref().is_some_and(|pm| {
                    (m.external_boundary == ExternalBoundary::Unknown
                        && pm.external_boundary != ExternalBoundary::Unknown)
                        || (bot_count.is_none() && pm.bot_member_count.is_some())
                }))
    });
    if needs_sync {
        let t_sync = Instant::now();
        run_member_sync_v2(
            ch,
            ws,
            conn,
            bound,
            space_ext,
            "message_created",
            is_dm,
            call_timeout,
            prefetched_meta,
            false,
        )
        .await;
        timings.member_sync_ms = timings.member_sync_ms.saturating_add(elapsed_ms(t_sync));
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_space_updated(
    ch: &Channels,
    ws: &str,
    conn: &str,
    bound: &BoundDriver,
    ev: SpaceUpdatedEvent,
    now: i64,
    call_timeout: Duration,
    timings: &mut StepTimings,
) -> ChannelResult<InboundV2Outcome> {
    let ext = ev.space_id.as_str();
    if ext.is_empty() || ext.len() > MAX_V2_ID_LEN {
        return Err(ApiError::invalid("space_id"));
    }

    match ev.change {
        SpaceChangeKind::Left | SpaceChangeKind::Archived => {
            ch.space_prefetch().clear_cooldown(conn, ext);
            ch.group_avatar_backfill().clear_cooldown(conn, ext);
            ch.member_sync_cache().clear_cooldown(conn, ext);
            let archived = matches!(ev.change, SpaceChangeKind::Archived);
            let change = ch
                .on_space_event(
                    ws,
                    conn,
                    SpaceEvent::Left {
                        space_ext_id: ext.to_owned(),
                        archived,
                    },
                )
                .await?;
            ch.member_sync_cache().clear_cooldown(conn, ext);
            let Some(change) = change else {
                return Ok(InboundV2Outcome::Ignored("unknown_space_left"));
            };
            if let Some(meta) = ev.metadata.as_ref()
                && has_presentation_update(meta, None, None)
            {
                let space_id = change.space_id.clone();
                ch.store().write(|w| {
                    update_presentation_only(
                        w,
                        ws,
                        &space_id,
                        meta,
                        steve_types::SpaceEventKind::Data,
                        now,
                    )
                    .map(|_| ())
                })?;
            }
            return Ok(InboundV2Outcome::SpaceSynced {
                space_id: change.space_id,
            });
        }
        SpaceChangeKind::Joined => {
            ch.group_avatar_backfill().clear_cooldown(conn, ext);
            ch.member_sync_cache().clear_cooldown(conn, ext);
            let name = ev
                .metadata
                .as_ref()
                .map(|m| m.name.clone())
                .filter(|n| !n.trim().is_empty());
            let has_external = ev
                .metadata
                .as_ref()
                .map(|m| m.external_boundary == ExternalBoundary::HasExternal);
            let change = ch
                .on_space_event(
                    ws,
                    conn,
                    SpaceEvent::Joined {
                        space_ext_id: ext.to_owned(),
                        name,
                        has_external,
                    },
                )
                .await?;
            if let Some(change) = change {
                if let Some(meta) = ev.metadata.as_ref() {
                    let space_id = change.space_id.clone();
                    ch.store().write(|w| {
                        crate::avatars::sync_space_v2_metadata(
                            w,
                            ws,
                            &space_id,
                            meta,
                            false,
                            None,
                            steve_types::SpaceEventKind::Data,
                            now,
                        )?;
                        invalidate_space_avatar_backfills(w, ch, &space_id, conn, ext)?;
                        invalidate_space_member_syncs(w, ch, &space_id, conn, ext)?;
                        Ok::<_, crate::ChannelError>(())
                    })?;
                } else {
                    ch.member_sync_cache().clear_cooldown(conn, ext);
                }
                ch.space_prefetch().clear_cooldown(conn, ext);
                let row_is_dm = ch
                    .store()
                    .read(|r| steve_store::channel_spaces::rows::get(r, &change.space_id))
                    .ok()
                    .flatten()
                    .is_some_and(|s| s.kind == "dm");
                let is_dm = match ev.metadata.as_ref() {
                    Some(m) => matches!(m.kind, V2SpaceKind::Direct | V2SpaceKind::SelfNote),
                    None => row_is_dm,
                };
                let t_sync = Instant::now();
                run_member_sync_v2(
                    ch,
                    ws,
                    conn,
                    bound,
                    ext,
                    "space_joined",
                    is_dm,
                    call_timeout,
                    None,
                    true,
                )
                .await;
                timings.member_sync_ms = timings.member_sync_ms.saturating_add(elapsed_ms(t_sync));
                return Ok(InboundV2Outcome::SpaceSynced {
                    space_id: change.space_id,
                });
            }
        }
        SpaceChangeKind::Unarchived
        | SpaceChangeKind::Renamed
        | SpaceChangeKind::AvatarChanged
        | SpaceChangeKind::ExternalBoundaryChanged
        | SpaceChangeKind::MetadataChanged => {}
    }

    let facts = ch.facts(ws, conn)?;
    let (space_id, space_is_dm, renamed_avatar_changed) =
        ch.store()
            .write(|w| -> ChannelResult<(String, bool, bool)> {
                let system_id = facts_system(w, &facts.account_id)?;
                let space = ensure_space_row(
                    w,
                    ws,
                    conn,
                    &facts,
                    &system_id,
                    ext,
                    ev.metadata.as_ref(),
                    now,
                )?;
                let unarchived = matches!(ev.change, SpaceChangeKind::Unarchived)
                    && space.status == "archived"
                    && steve_store::channel_spaces::is_active_connection(w, &space.id, conn)?
                    && registration::set_state(w, &space.id, registration::State::Active, now)?;
                let mut renamed_avatar_changed = false;
                if let Some(meta) = ev.metadata.as_ref() {
                    match ev.change {
                        SpaceChangeKind::Renamed | SpaceChangeKind::AvatarChanged => {
                            // Presentation-only updates MUST NEVER refresh `membership_verified_conn` or
                            // `membership_verified_at` (prevents TTL resurrection on rename/avatar change).
                            let renamed = !meta.name.trim().is_empty()
                                && registration::rename_only(w, &space.id, meta.name.trim(), now)?;
                            // Name changes alter config-plane identity; avatar-only presentation updates
                            // stay Data across all ingress/backfill/event paths.
                            let event_kind = if renamed {
                                steve_types::SpaceEventKind::Config
                            } else {
                                steve_types::SpaceEventKind::Data
                            };
                            let pres =
                                update_presentation_only(w, ws, &space.id, meta, event_kind, now)?;
                            if renamed && !pres.updated {
                                registration::emit(
                                    w,
                                    ws,
                                    &space.id,
                                    steve_types::SpaceEventKind::Config,
                                );
                            }
                            if ev.change == SpaceChangeKind::Renamed && pres.avatar_changed {
                                renamed_avatar_changed = true;
                            }
                            // Fail-closed escalation if the update reports external members.
                            if meta.external_boundary == ExternalBoundary::HasExternal {
                                crate::avatars::sync_space_v2_metadata(
                                    w,
                                    ws,
                                    &space.id,
                                    meta,
                                    false,
                                    None,
                                    steve_types::SpaceEventKind::Data,
                                    now,
                                )?;
                                invalidate_space_member_syncs(w, ch, &space.id, conn, ext)?;
                            }
                        }
                        _ => {
                            // Metadata/boundary/unarchive updates invalidate verification until full
                            // paginated member sync re-verifies completeness (`members_complete = false`,
                            // `verified_conn = None`).
                            let trimmed_name = meta.name.trim();
                            let name_changed =
                                !trimmed_name.is_empty() && space.name != trimmed_name;
                            let described = if !trimmed_name.is_empty() {
                                let next_members = meta
                                    .member_count
                                    .and_then(|c| i64::try_from(c).ok())
                                    .unwrap_or(space.member_count);
                                let next_bot_count = meta.bot_member_count.map(i64::from);
                                let next_has_external = space.has_external
                                    || meta.external_boundary == ExternalBoundary::HasExternal;
                                let changed = name_changed
                                    || (next_members > 0 && space.member_count != next_members)
                                    || space.bot_count != next_bot_count
                                    || space.has_external != next_has_external
                                    || space.membership_verified_conn.is_some()
                                    || space.membership_verified_at.is_some();
                                if changed {
                                    registration::describe(
                                        w,
                                        &space.id,
                                        trimmed_name,
                                        next_members,
                                        next_bot_count,
                                        meta.external_boundary == ExternalBoundary::HasExternal,
                                        None,
                                        now,
                                    )?;
                                }
                                changed
                            } else {
                                false
                            };
                            let mut invalidated = meta.clone();
                            invalidated.human_member_count = None;
                            if invalidated.external_boundary != ExternalBoundary::HasExternal {
                                invalidated.external_boundary = ExternalBoundary::Unknown;
                            }
                            let event_kind = if unarchived || name_changed {
                                steve_types::SpaceEventKind::Config
                            } else {
                                steve_types::SpaceEventKind::Data
                            };
                            let meta_emitted = crate::avatars::sync_space_v2_metadata(
                                w,
                                ws,
                                &space.id,
                                &invalidated,
                                false,
                                None,
                                event_kind,
                                now,
                            )?;
                            if (unarchived || described) && !meta_emitted {
                                registration::emit(w, ws, &space.id, event_kind);
                            }
                        }
                    }
                } else if !matches!(
                    ev.change,
                    SpaceChangeKind::Renamed | SpaceChangeKind::AvatarChanged
                ) {
                    // Even when `ev.metadata` is omitted, boundary/metadata/unarchive updates MUST
                    // invalidate verification fail-closed BEFORE attempting a follow-up member sync.
                    let prev_meta = space_v2::get_meta(w, &space.id)?;
                    let had_verified_state = space.membership_verified_conn.is_some()
                        || space.membership_verified_at.is_some()
                        || prev_meta.as_ref().is_some_and(|m| {
                            m.members_complete
                                || m.external_boundary != ExternalBoundary::Unknown
                                || m.human_member_count.is_some()
                        });
                    if had_verified_state {
                        registration::clear_membership_verified(w, &space.id, now)?;
                    }
                    if unarchived || had_verified_state {
                        let event_kind = if unarchived {
                            steve_types::SpaceEventKind::Config
                        } else {
                            steve_types::SpaceEventKind::Data
                        };
                        registration::emit(w, ws, &space.id, event_kind);
                    }
                }
                // Invalidate caches *inside* the SQLite write transaction (lock order:
                // `store.write -> cache state`) so no in-flight background task can observe stale valid
                // state after this commit.
                if renamed_avatar_changed
                    || matches!(
                        ev.change,
                        SpaceChangeKind::AvatarChanged
                            | SpaceChangeKind::Joined
                            | SpaceChangeKind::MetadataChanged
                            | SpaceChangeKind::Unarchived
                    )
                {
                    invalidate_space_avatar_backfills(w, ch, &space.id, conn, ext)?;
                }
                if matches!(
                    ev.change,
                    SpaceChangeKind::Unarchived
                        | SpaceChangeKind::ExternalBoundaryChanged
                        | SpaceChangeKind::MetadataChanged
                ) {
                    invalidate_space_member_syncs(w, ch, &space.id, conn, ext)?;
                }
                let is_dm = space.kind == "dm"
                    && ev.metadata.as_ref().is_none_or(|m| {
                        matches!(m.kind, V2SpaceKind::Direct | V2SpaceKind::SelfNote)
                    });
                Ok((space.id, is_dm, renamed_avatar_changed))
            })?;

    if renamed_avatar_changed
        || ev
            .metadata
            .as_ref()
            .is_some_and(|m| !m.name.trim().is_empty())
        || matches!(
            ev.change,
            SpaceChangeKind::AvatarChanged
                | SpaceChangeKind::Unarchived
                | SpaceChangeKind::ExternalBoundaryChanged
                | SpaceChangeKind::MetadataChanged
        )
    {
        ch.space_prefetch().clear_cooldown(conn, ext);
    }

    if matches!(
        ev.change,
        SpaceChangeKind::Unarchived
            | SpaceChangeKind::ExternalBoundaryChanged
            | SpaceChangeKind::MetadataChanged
    ) {
        let t_sync = Instant::now();
        run_member_sync_v2(
            ch,
            ws,
            conn,
            bound,
            ext,
            "space_updated",
            space_is_dm,
            call_timeout,
            None,
            true,
        )
        .await;
        timings.member_sync_ms = timings.member_sync_ms.saturating_add(elapsed_ms(t_sync));
    }

    Ok(InboundV2Outcome::SpaceSynced { space_id })
}

#[allow(clippy::too_many_arguments)]
async fn handle_message_created(
    ch: &Channels,
    ws: &str,
    conn: &str,
    bound: &BoundDriver,
    event_id: &str,
    ev: MessageCreatedEvent,
    now: i64,
    call_timeout: Duration,
    timings: &mut StepTimings,
) -> ChannelResult<InboundV2Outcome> {
    let space_ext_owned = ev.locator.space_id.as_str().to_owned();
    let space_ext = space_ext_owned.as_str();
    if space_ext.is_empty() || space_ext.len() > MAX_V2_ID_LEN {
        return Err(ApiError::invalid("space_id"));
    }

    let facts = ch.facts(ws, conn)?;
    let system_id = ch.store().read(|r| facts_system(r, &facts.account_id))?;

    // SelfViaPlugin echoes MUST NEVER trigger rules, responder, or owner takeover.
    if ev.actor_origin.is_plugin_echo() {
        let existing_id = ch.store().write(|w| -> ChannelResult<Option<String>> {
            if let Some(space) = spaces::find_as(w, ws, conn, space_ext, facts.platform.as_deref())?
                && let Some(id) = msg_v2::resolve_locator(w, conn, &space.id, &ev.locator)?
            {
                ingress::mark_seen(w, &id, conn)?;
                return Ok(Some(id));
            }
            let ext_id = ev
                .locator
                .platform_id
                .as_ref()
                .map(|p| p.as_str())
                .unwrap_or("");
            if let Some((id, _)) = messages::our_echo(
                w,
                ws,
                space_ext,
                ext_id,
                &ev.content.plain_fallback,
                now.saturating_sub(crate::inbound::ECHO_WINDOW_MS),
            )? {
                ingress::mark_seen(w, &id, conn)?;
                return Ok(Some(id));
            }
            Ok(None)
        })?;
        if existing_id.is_some() {
            return Ok(InboundV2Outcome::Ignored("plugin_echo"));
        }
        return Ok(InboundV2Outcome::Ignored("plugin_echo_unmatched"));
    }

    let without_ids = ch
        .decl(&facts.adapter)
        .is_some_and(|d| d.message_ids == MessageIds::None);
    let hello = bound.hello();
    let mut msg = message_created_to_inbound(
        &system_id,
        hello.realm.as_str(),
        &hello.self_principal,
        without_ids,
        Some(event_id),
        "v2",
        &ev,
    );
    let is_self_manual = ev.actor_origin.is_self_manual();
    let is_pre_deleted = ev.deleted.is_some();
    let is_backfill = ev.is_backfill;
    let sender_avatar_asset =
        crate::avatars::sanitize_avatar_asset_id(ev.sender.avatar_asset_id.as_ref());
    let created_at_ms = ev.created_at.as_i64();
    let realm_owned = hello.realm.as_str().to_owned();
    let self_principal_id = hello.self_principal.id.as_str().to_owned();

    let mut prefetched_info = crate::inbound::PrefetchedSpaceInfo::None;
    let mut prefetched_meta: Option<SpaceMetadata> = None;
    let mut prefetched_created_new_space = false;
    let mut skip_member_sync = false;
    let t_prefetch = Instant::now();
    let prefetch_outcome = prefetch_space_metadata(
        ch,
        ws,
        conn,
        bound,
        &facts,
        &ev.locator.space_id,
        "message_created",
        call_timeout,
    )
    .await?;
    timings.prefetch_ms = timings.prefetch_ms.saturating_add(elapsed_ms(t_prefetch));
    match prefetch_outcome {
        PrefetchOutcome::Resolved { snap, meta } => {
            msg.space_kind = Some(map_space_kind(meta.kind));
            let trimmed = meta.name.trim();
            if !trimmed.is_empty() {
                msg.space_name = Some(trimmed.to_owned());
            }
            if let Some(snap) = snap
                && snap.name.trim().is_empty()
            {
                ch.store().write(|w| {
                    apply_empty_space_metadata(w, ws, conn, &snap, &meta, "message_created", now)
                        .map(|_| ())
                })?;
            } else {
                prefetched_created_new_space = true;
            }
            prefetched_info =
                crate::inbound::PrefetchedSpaceInfo::Resolved(space_info_from_v2(&meta));
            prefetched_meta = Some(meta);
        }
        PrefetchOutcome::CachedCooldown(meta) => {
            msg.space_kind = Some(map_space_kind(meta.kind));
            prefetched_info = crate::inbound::PrefetchedSpaceInfo::SkippedOrFailed;
            prefetched_meta = Some(meta);
        }
        PrefetchOutcome::SuppressedOrFailed => {
            prefetched_info = crate::inbound::PrefetchedSpaceInfo::SkippedOrFailed;
            skip_member_sync = true;
        }
        PrefetchOutcome::Skipped => {}
    }

    // Persist Layer 1 v2 fields (`content_json`, `reply_to_message_id`, `actor_origin`) and any
    // `deleted` tombstone BEFORE rule evaluation / responder execution so rules always see
    // structured v2 metadata and deleted inbound messages never trigger rules.
    let t_store = Instant::now();
    let mut inbound = ch
        .on_inbound_with_prefetched_space(ws, conn, msg, prefetched_info)
        .await?;
    timings.store_ms = timings.store_ms.saturating_add(elapsed_ms(t_store));

    if !inbound.blocked
        && !inbound.message_id.is_empty()
        && (!inbound.duplicate || !ev.reactions.is_empty())
    {
        let space_id = inbound.space_id.clone();
        let msg_id = inbound.message_id.clone();
        let duplicate = inbound.duplicate;
        let reactions = ev.reactions;
        let content = ev.content;
        let actor_origin = ev.actor_origin;
        let reply_to = ev.reply_to;
        let deleted = ev.deleted;
        let locator = ev.locator;
        let (history_rx_origins, history_superseded, should_cancel_handoffs) =
            ch.store()
                .write(|w| -> ChannelResult<(Vec<&'static str>, usize, bool)> {
                    if !duplicate {
                        let reply_to_message_id = match reply_to.as_ref() {
                            Some(loc) => msg_v2::resolve_locator(w, conn, &space_id, loc)?,
                            None => None,
                        };
                        msg_v2::record_v2_fields(
                            w,
                            ws,
                            &space_id,
                            &msg_id,
                            &V2MessagePatch {
                                content: &content,
                                kind: MessageRowKind::Message,
                                actor_origin,
                                reply_to_message_id: reply_to_message_id.as_deref(),
                            },
                        )?;
                        if let Some(del) = deleted {
                            msg_v2::apply_delete(
                                w,
                                ws,
                                conn,
                                &space_id,
                                &locator,
                                del.deleted_at.as_i64(),
                                del.reason,
                            )?;
                        }
                    }
                    if !reactions.is_empty() {
                        persist_v2_history_reactions(
                            w,
                            ws,
                            conn,
                            &facts,
                            &system_id,
                            &realm_owned,
                            &self_principal_id,
                            &space_id,
                            &msg_id,
                            &locator,
                            &reactions,
                            created_at_ms,
                        )
                    } else {
                        Ok((Vec::new(), 0, false))
                    }
                })?;
        for rx_origin in history_rx_origins {
            metrics::counter!(
                "steve_channel_incoming_reactions_total",
                "change" => "created",
                "origin" => rx_origin,
                "matched" => "yes",
                "superseded" => if history_superseded > 0 { "yes" } else { "no" },
            )
            .increment(1);
        }
        if should_cancel_handoffs {
            let _ = ch.cancel_in_flight_handoffs(ws, &space_id, Some(&msg_id));
        }
    }

    if !inbound.blocked
        && !inbound.space_id.is_empty()
        && prefetched_created_new_space
        && let Some(meta) = prefetched_meta.as_ref()
        && has_presentation_update(meta, None, None)
    {
        let space_id_pres = inbound.space_id.clone();
        ch.store().write(|w| {
            update_presentation_only(
                w,
                ws,
                &space_id_pres,
                meta,
                steve_types::SpaceEventKind::Data,
                now,
            )
            .map(|_| ())
        })?;
    }

    if !inbound.blocked
        && let (Some(sender_acc), Some(asset_id)) = (
            inbound.sender_account_id.as_deref(),
            sender_avatar_asset.as_deref(),
        )
    {
        let owner_actor = facts.owner_user.as_deref().unwrap_or(&facts.created_by);
        crate::avatars::sync_v2_account_avatar_if_changed(
            ch,
            ws,
            owner_actor,
            conn,
            sender_acc,
            Some(asset_id),
        );
    }

    // Owner takeover: manual owner message cancels active Bot streaming `live_turns()` on this
    // space only; persistent `conversation_scope_turns` stay strictly isolated per `scope_hash`.
    if is_self_manual && !inbound.space_id.is_empty() {
        cancel_and_close_space_turns(ch, Some(conn), &inbound.space_id, now).await;
    }

    if !is_pre_deleted {
        if inbound.duplicate {
            if !inbound.blocked
                && !inbound.message_id.is_empty()
                && inbound.next != crate::Next::Record(crate::inbound::LABEL_ECHO)
            {
                if !is_backfill && ch.has_pending_dm_command(ws, conn, &inbound).await? {
                    maybe_sync_space_members_v2(
                        ch,
                        ws,
                        conn,
                        bound,
                        &inbound.space_id,
                        space_ext,
                        is_backfill,
                        skip_member_sync,
                        true,
                        call_timeout,
                        prefetched_meta,
                        timings,
                    )
                    .await;
                }
                if !is_backfill
                    && ch.flow().is_some()
                    && let Some(scope_rt) = ch.scope_runtime()
                    && let Some(r) = scope_rt
                        .try_handle_v2_inbound(ch, ws, conn, &inbound, now)
                        .await?
                {
                    ch.store().write(|tx| {
                        crate::respond::mark_message_event(tx, &inbound.message_id, &r)
                    })?;
                    inbound.response = Some(r);
                    return Ok(InboundV2Outcome::StoredMessage {
                        space_id: inbound.space_id,
                        message_id: inbound.message_id,
                        duplicate: inbound.duplicate,
                    });
                }
                let t_respond = Instant::now();
                inbound.response = ch.on_command(ws, conn, &inbound).await?;
                timings.respond_ms = timings.respond_ms.saturating_add(elapsed_ms(t_respond));
                if let Some(r) = &inbound.response {
                    ch.store().write(|tx| {
                        crate::respond::mark_message_event(tx, &inbound.message_id, r)
                    })?;
                }
            }
        } else if !inbound.blocked && !inbound.message_id.is_empty() {
            // Ensure newly discovered or unverified v2 spaces attempt a full member sync before
            // rules/disclosure run so verified internal DMs/groups are not permanently stuck at
            // `SpaceOnly`.
            maybe_sync_space_members_v2(
                ch,
                ws,
                conn,
                bound,
                &inbound.space_id,
                space_ext,
                is_backfill,
                skip_member_sync,
                false,
                call_timeout,
                prefetched_meta,
                timings,
            )
            .await;
            let t_respond = Instant::now();
            let r = if !is_backfill
                && ch.flow().is_some()
                && let Some(scope_rt) = ch.scope_runtime()
                && let Some(scope_resp) = scope_rt
                    .try_handle_v2_inbound(ch, ws, conn, &inbound, now)
                    .await?
            {
                ch.store().write(|tx| {
                    crate::respond::mark_message_event(tx, &inbound.message_id, &scope_resp)
                })?;
                scope_resp
            } else {
                Box::pin(ch.respond(ws, conn, &inbound)).await?
            };
            timings.respond_ms = timings.respond_ms.saturating_add(elapsed_ms(t_respond));
            inbound.response = Some(r);
        }
    }

    Ok(InboundV2Outcome::StoredMessage {
        space_id: inbound.space_id,
        message_id: inbound.message_id,
        duplicate: inbound.duplicate,
    })
}

fn handle_message_edited(
    ch: &Channels,
    ws: &str,
    conn: &str,
    ev: MessageEditedEvent,
) -> ChannelResult<InboundV2Outcome> {
    let facts = ch.facts(ws, conn)?;
    let edited = ch
        .store()
        .write(|w| -> ChannelResult<Option<msg_v2::V2EditOutcome>> {
            let Some(space) = spaces::find_as(
                w,
                ws,
                conn,
                ev.target.space_id.as_str(),
                facts.platform.as_deref(),
            )?
            else {
                return Ok(None);
            };
            Ok(msg_v2::apply_edit(
                w,
                ws,
                conn,
                &space.id,
                &ev.target,
                &ev.new_content,
                ev.edited_at.as_i64(),
            )?)
        })?;
    Ok(match edited {
        Some(out) => InboundV2Outcome::Edited {
            space_id: out.space_id,
            message_id: out.id,
        },
        None => InboundV2Outcome::Ignored("edit_target_not_found"),
    })
}

fn handle_message_content_updated(
    ch: &Channels,
    ws: &str,
    conn: &str,
    ev: MessageContentUpdatedEvent,
) -> ChannelResult<InboundV2Outcome> {
    let prepared = msg_v2::PreparedV2Content::new(&ev.new_content)?;
    let facts = ch.facts(ws, conn)?;
    let precheck = ch.store().read(
        |r| -> ChannelResult<Option<(String, msg_v2::ContentUpdateCheck)>> {
            let Some(space) = spaces::find_as(
                r,
                ws,
                conn,
                ev.target.space_id.as_str(),
                facts.platform.as_deref(),
            )?
            else {
                return Ok(None);
            };
            let check = msg_v2::check_content_update_prepared(
                r, ws, conn, &space.id, &ev.target, &prepared,
            )?;
            Ok(Some((space.id, check)))
        },
    )?;
    match precheck {
        None | Some((_, msg_v2::ContentUpdateCheck::NotFound)) => {
            return Ok(InboundV2Outcome::Ignored("content_update_target_not_found"));
        }
        Some((space_id, msg_v2::ContentUpdateCheck::Unchanged { id })) => {
            return Ok(InboundV2Outcome::ContentUnchanged {
                space_id,
                message_id: id,
            });
        }
        Some((_, msg_v2::ContentUpdateCheck::Changed { .. })) => {}
    }

    let outcome = ch
        .store()
        .write(|w| -> ChannelResult<msg_v2::V2ContentUpdateOutcome> {
            let Some(space) = spaces::find_as(
                w,
                ws,
                conn,
                ev.target.space_id.as_str(),
                facts.platform.as_deref(),
            )?
            else {
                return Ok(msg_v2::V2ContentUpdateOutcome::NotFound);
            };
            Ok(msg_v2::apply_content_update_prepared(
                w, ws, conn, &space.id, &ev.target, &prepared,
            )?)
        })?;
    Ok(match outcome {
        msg_v2::V2ContentUpdateOutcome::Updated { id, space_id } => {
            InboundV2Outcome::ContentUpdated {
                space_id,
                message_id: id,
            }
        }
        msg_v2::V2ContentUpdateOutcome::Unchanged { id, space_id } => {
            InboundV2Outcome::ContentUnchanged {
                space_id,
                message_id: id,
            }
        }
        msg_v2::V2ContentUpdateOutcome::NotFound => {
            InboundV2Outcome::Ignored("content_update_target_not_found")
        }
    })
}

fn handle_message_deleted(
    ch: &Channels,
    ws: &str,
    conn: &str,
    ev: MessageDeletedEvent,
) -> ChannelResult<InboundV2Outcome> {
    let facts = ch.facts(ws, conn)?;
    let deleted = ch
        .store()
        .write(|w| -> ChannelResult<Option<msg_v2::V2DeleteOutcome>> {
            let Some(space) = spaces::find_as(
                w,
                ws,
                conn,
                ev.target.space_id.as_str(),
                facts.platform.as_deref(),
            )?
            else {
                return Ok(None);
            };
            Ok(msg_v2::apply_delete(
                w,
                ws,
                conn,
                &space.id,
                &ev.target,
                ev.deleted_at.as_i64(),
                ev.reason,
            )?)
        })?;
    Ok(match deleted {
        Some(out) => InboundV2Outcome::Deleted {
            space_id: out.space_id,
            message_id: out.id,
        },
        None => InboundV2Outcome::Ignored("delete_target_not_found"),
    })
}

#[allow(clippy::too_many_arguments)]
async fn handle_system_notice(
    ch: &Channels,
    ws: &str,
    conn: &str,
    bound: &BoundDriver,
    event_id: &str,
    ev: SystemNoticeEvent,
    occurred_at: i64,
    now: i64,
    call_timeout: Duration,
    timings: &mut StepTimings,
) -> ChannelResult<InboundV2Outcome> {
    let space_ext = ev.space_id.as_str();
    if space_ext.is_empty() || space_ext.len() > MAX_V2_ID_LEN {
        return Err(ApiError::invalid("space_id"));
    }
    let facts = ch.facts(ws, conn)?;
    let t_prefetch = Instant::now();
    let prefetched = prefetch_space_metadata(
        ch,
        ws,
        conn,
        bound,
        &facts,
        &ev.space_id,
        "system_notice",
        call_timeout,
    )
    .await?;
    timings.prefetch_ms = timings.prefetch_ms.saturating_add(elapsed_ms(t_prefetch));
    let ext_id = format!("sys:{event_id}");
    let created = if occurred_at > 0 { occurred_at } else { now };
    let empty_arr = json!([]);
    let notice_actor = ev.actor.clone();
    let notice_actor_avatar = notice_actor
        .as_ref()
        .and_then(|a| crate::avatars::sanitize_avatar_asset_id(a.avatar_asset_id.as_ref()));
    let realm = bound.hello().realm;
    let hooks = ch.party_hooks();
    let owner_actor = facts.owner_user.as_deref().unwrap_or(&facts.created_by);

    let t_store = Instant::now();
    let outcome = ch.store().write(|w| -> ChannelResult<InboundV2Outcome> {
        let system_id = facts_system(w, &facts.account_id)?;
        if let PrefetchOutcome::Resolved {
            snap: Some(snap),
            meta,
        } = &prefetched
            && snap.name.trim().is_empty()
        {
            apply_empty_space_metadata(w, ws, conn, snap, meta, "system_notice", now)?;
        }
        let prefetched_meta = match &prefetched {
            PrefetchOutcome::Resolved { meta, .. } | PrefetchOutcome::CachedCooldown(meta) => {
                Some(meta)
            }
            PrefetchOutcome::Skipped | PrefetchOutcome::SuppressedOrFailed => None,
        };
        let space = ensure_space_row(
            w,
            ws,
            conn,
            &facts,
            &system_id,
            space_ext,
            prefetched_meta,
            now,
        )?;
        if let Some(meta) = prefetched_meta {
            let _ = update_presentation_only(
                w,
                ws,
                &space.id,
                meta,
                steve_types::SpaceEventKind::Data,
                now,
            )?;
        }
        if let (Some(actor_ref), Some(asset_id)) =
            (notice_actor.as_ref(), notice_actor_avatar.as_deref())
        {
            let trimmed_id = actor_ref.id.as_str().trim();
            if !matches!(actor_ref.kind, PrincipalKind::System)
                && !trimmed_id.is_empty()
                && trimmed_id != "0"
            {
                let sender = principal_to_sender(&system_id, realm.as_str(), actor_ref);
                let mut acc_id = None;
                for h in std::iter::once(&sender.handle.handle)
                    .chain(sender.aliases.iter().map(|a| &a.handle))
                {
                    let trimmed_h = h.trim();
                    if trimmed_h.is_empty() {
                        continue;
                    }
                    if let Some(found) = steve_store::accounts::by_any_handle(w, ws, trimmed_h)? {
                        acc_id = Some(found);
                        break;
                    }
                }
                if acc_id.is_none()
                    && actor_ref
                        .display_name
                        .as_deref()
                        .is_some_and(|n| !n.trim().is_empty())
                    && matches!(
                        actor_ref.kind,
                        PrincipalKind::Human | PrincipalKind::ExternalGuest | PrincipalKind::Bot
                    )
                {
                    let source_label = format!("channel:{}", facts.adapter);
                    acc_id = identify_with_aliases(
                        w,
                        ws,
                        conn,
                        &facts.created_by,
                        &sender.handle,
                        &sender.aliases,
                        actor_ref.display_name.as_deref(),
                        &source_label,
                        actor_ref.kind == PrincipalKind::Bot,
                    )
                    .map(|id| id.account_id);
                }
                if let Some(ref account_id) = acc_id {
                    crate::avatars::persist_v2_account_avatar(
                        w,
                        hooks,
                        ws,
                        owner_actor,
                        conn,
                        account_id,
                        Some(asset_id),
                    );
                }
            }
        }
        let bit = steve_store::channel_spaces::identity_bit(w, &space.id, conn)?;
        let inserted = ingress::insert(
            w,
            &ingress::NewInbound {
                ws,
                space_id: &space.id,
                external_id: &ext_id,
                thread_key: ev.thread_id.as_ref().map(|t| t.as_str()),
                reply_to: None,
                root_id: None,
                sender_account_id: None,
                sender_party_id: None,
                text: &ev.content.plain_fallback,
                attachments: &empty_arr,
                mentions: &empty_arr,
                created,
                content_key: None,
                fallback_from: None,
                history: None,
                seen_by: bit,
            },
        )?;
        let Some(message_id) = inserted else {
            return Ok(InboundV2Outcome::Ignored("duplicate_system_notice"));
        };
        msg_v2::record_v2_fields(
            w,
            ws,
            &space.id,
            &message_id,
            &V2MessagePatch {
                content: &ev.content,
                kind: MessageRowKind::SystemNotice,
                actor_origin: ActorOrigin::System,
                reply_to_message_id: None,
            },
        )?;
        Ok(InboundV2Outcome::SystemNotice {
            space_id: space.id,
            message_id,
        })
    })?;
    timings.store_ms = timings.store_ms.saturating_add(elapsed_ms(t_store));
    Ok(outcome)
}

#[allow(clippy::too_many_arguments)]
fn resolve_reaction_actor_account(
    w: &mut steve_store::W<'_>,
    ws: &str,
    conn: &str,
    facts: &ConnFacts,
    system_id: &str,
    realm: &str,
    actor: &PrincipalRef,
    actor_is_bot: bool,
    is_self_mode: bool,
    is_self_actor: bool,
) -> ChannelResult<String> {
    if is_self_mode && !actor_is_bot && is_self_actor {
        return Ok(facts.account_id.clone());
    }
    let sender = principal_to_sender(system_id, realm, actor);
    let source_label = format!("channel:{}", facts.adapter);
    identify_with_aliases(
        w,
        ws,
        conn,
        &facts.created_by,
        &sender.handle,
        &sender.aliases,
        actor.display_name.as_deref(),
        &source_label,
        actor_is_bot,
    )
    .map(|id| id.account_id)
    .ok_or_else(|| ApiError::invalid("reaction_actor"))
}

#[allow(clippy::too_many_arguments)]
fn persist_v2_history_reactions(
    w: &mut steve_store::W<'_>,
    ws: &str,
    conn: &str,
    facts: &ConnFacts,
    system_id: &str,
    realm: &str,
    self_principal_id: &str,
    space_id: &str,
    message_id: &str,
    locator: &MessageLocator,
    reactions: &[MessageReactionSummary],
    created_at_ms: i64,
) -> ChannelResult<(Vec<&'static str>, usize, bool)> {
    let is_self_mode = spaces::channel_settings(w, ws, conn)?
        .map_or(facts.owner_user.is_some(), |s| s.mode == Mode::Own);
    let space_ext = locator.space_id.as_str();
    let msg_ext = locator
        .platform_id
        .as_ref()
        .map(|p| p.as_str())
        .unwrap_or("");
    let msg_src = locator.source_id.as_ref().map(|s| s.as_str()).unwrap_or("");
    let source_label = format!("channel:{}", facts.adapter);
    let mut origins = Vec::new();

    for summary in reactions {
        let emoji_key = msg_v2::emoji_storage_key(&summary.emoji);
        let profiles_by_id: HashMap<&str, &PrincipalRef> = summary
            .reactor_profiles
            .iter()
            .map(|profile| (profile.id.as_str(), profile))
            .collect();
        let mut wrote_self = false;
        for reactor_id in &summary.reactors {
            let is_self_principal =
                !self_principal_id.is_empty() && reactor_id.as_str() == self_principal_id;
            let profile = profiles_by_id.get(reactor_id.as_str()).copied();
            let actor_account_id = if is_self_mode && is_self_principal {
                wrote_self = true;
                facts.account_id.clone()
            } else if let Some(profile) = profile {
                let actor_is_bot = profile.kind == PrincipalKind::Bot;
                let Ok(account_id) = resolve_reaction_actor_account(
                    w,
                    ws,
                    conn,
                    facts,
                    system_id,
                    realm,
                    profile,
                    actor_is_bot,
                    is_self_mode,
                    is_self_principal,
                ) else {
                    continue;
                };
                if account_id == facts.account_id {
                    wrote_self = true;
                }
                account_id
            } else {
                let handle = HandleRef::new(
                    system_id,
                    format_v2_handle(system_id, realm, reactor_id.as_str()),
                );
                let Some(id) = identify_handle_as(
                    w,
                    ws,
                    conn,
                    &facts.created_by,
                    &handle,
                    None,
                    &source_label,
                    false,
                ) else {
                    continue;
                };
                if id.account_id == facts.account_id {
                    wrote_self = true;
                }
                id.account_id
            };
            let origin = if actor_account_id == facts.account_id
                && rx_repo::is_our_outgoing_reaction(w, message_id, &emoji_key)?
            {
                ReactionOrigin::Automated.code()
            } else {
                ReactionOrigin::Unknown.code()
            };
            msg_v2::upsert_v2_reaction(
                w,
                &UpsertReactionV2 {
                    ws,
                    conn,
                    space_ext_id: space_ext,
                    message_ext_id: msg_ext,
                    message_source_id: msg_src,
                    message_id: Some(message_id),
                    actor_account_id: &actor_account_id,
                    emoji: &summary.emoji,
                    origin,
                    removed: false,
                    at: created_at_ms,
                    time_source: ReactionTimeSource::Observed.code(),
                    revision: None,
                },
            )?;
            origins.push(origin);
        }
        if summary.includes_self && !wrote_self && is_self_mode {
            let origin = if rx_repo::is_our_outgoing_reaction(w, message_id, &emoji_key)? {
                ReactionOrigin::Automated.code()
            } else {
                ReactionOrigin::Unknown.code()
            };
            msg_v2::upsert_v2_reaction(
                w,
                &UpsertReactionV2 {
                    ws,
                    conn,
                    space_ext_id: space_ext,
                    message_ext_id: msg_ext,
                    message_source_id: msg_src,
                    message_id: Some(message_id),
                    actor_account_id: &facts.account_id,
                    emoji: &summary.emoji,
                    origin,
                    removed: false,
                    at: created_at_ms,
                    time_source: ReactionTimeSource::Observed.code(),
                    revision: None,
                },
            )?;
            origins.push(origin);
        }
    }

    if origins.is_empty() {
        return Ok((origins, 0, false));
    }
    let closed = incoming_reactions::supersede(w, ws, message_id)?;
    let should_cancel = incoming_reactions::owner_reacted(w, ws, message_id)?.is_some()
        && spaces::speaks_as_you(w, ws, space_id, None)?;
    steve_store::channel_message_repo::emit(w, ws, space_id, message_id);
    Ok((origins, closed, should_cancel))
}

fn handle_reaction_changed(
    ch: &Channels,
    ws: &str,
    conn: &str,
    bound: &BoundDriver,
    ev: ReactionChangedEvent,
    occurred_at: i64,
    now: i64,
) -> ChannelResult<InboundV2Outcome> {
    if ev.actor_origin.is_plugin_echo() {
        return Ok(InboundV2Outcome::Ignored("plugin_echo_reaction"));
    }

    let facts = ch.facts(ws, conn)?;
    let actor_is_bot = ev.actor.kind == PrincipalKind::Bot;
    let origin = if actor_is_bot {
        ReactionOrigin::Automated
    } else {
        match ev.actor_origin {
            ActorOrigin::SelfManual | ActorOrigin::Peer => ReactionOrigin::Manual,
            ActorOrigin::System | ActorOrigin::SelfViaPlugin { .. } => ReactionOrigin::Automated,
            ActorOrigin::Unknown => ReactionOrigin::Unknown,
        }
    };
    let removed = matches!(ev.op, ReactionOp::Remove);
    let at = if occurred_at > 0 { occurred_at } else { now };
    let time_source = if occurred_at > 0 {
        ReactionTimeSource::Provider
    } else {
        ReactionTimeSource::Observed
    };
    let space_ext = ev.target.space_id.as_str();
    let msg_ext = ev
        .target
        .platform_id
        .as_ref()
        .map(|p| p.as_str())
        .unwrap_or("");
    let msg_src = ev
        .target
        .source_id
        .as_ref()
        .map(|s| s.as_str())
        .unwrap_or("");
    if msg_ext.is_empty() && msg_src.is_empty() {
        return Err(ApiError::invalid("reaction_target"));
    }

    let hello = bound.hello();
    let realm = hello.realm;
    let actor_avatar_asset =
        crate::avatars::sanitize_avatar_asset_id(ev.actor.avatar_asset_id.as_ref());
    let hooks = ch.party_hooks();
    let owner_actor = facts.owner_user.as_deref().unwrap_or(&facts.created_by);
    let is_self_actor = matches!(
        ev.actor_origin,
        ActorOrigin::SelfManual | ActorOrigin::SelfViaPlugin { .. }
    ) || (!hello.self_principal.id.as_str().is_empty()
        && ev.actor.id == hello.self_principal.id);
    struct ReactionChangedWrite {
        space_id: Option<String>,
        matched: bool,
        closed: usize,
        cancel_msg_id: Option<String>,
        effective_origin: &'static str,
    }
    let ReactionChangedWrite {
        space_id,
        matched,
        closed,
        cancel_msg_id,
        effective_origin,
    } = ch
        .store()
        .write(|w| -> ChannelResult<ReactionChangedWrite> {
            let system_id = facts_system(w, &facts.account_id)?;
            let is_self_mode = spaces::channel_settings(w, ws, conn)?
                .map_or(facts.owner_user.is_some(), |s| s.mode == Mode::Own);
            let actor_account_id = resolve_reaction_actor_account(
                w,
                ws,
                conn,
                &facts,
                &system_id,
                realm.as_str(),
                &ev.actor,
                actor_is_bot,
                is_self_mode,
                is_self_actor,
            )?;
            crate::avatars::persist_v2_account_avatar(
                w,
                hooks,
                ws,
                owner_actor,
                conn,
                &actor_account_id,
                actor_avatar_asset.as_deref(),
            );

            let space = spaces::find_as(w, ws, conn, space_ext, facts.platform.as_deref())?;
            let target_id = match &space {
                Some(sp) => msg_v2::resolve_locator(w, conn, &sp.id, &ev.target)?,
                None => rx_repo::resolve_target(w, ws, conn, space_ext, msg_ext, msg_src)?,
            };
            let emoji_key = msg_v2::emoji_storage_key(&ev.emoji);
            let effective_origin = if let Some(ref tid) = target_id
                && actor_account_id == facts.account_id
                && matches!(origin, ReactionOrigin::Unknown)
                && rx_repo::is_our_outgoing_reaction(w, tid, &emoji_key)?
            {
                ReactionOrigin::Automated
            } else {
                origin
            };
            msg_v2::upsert_v2_reaction(
                w,
                &UpsertReactionV2 {
                    ws,
                    conn,
                    space_ext_id: space_ext,
                    message_ext_id: msg_ext,
                    message_source_id: msg_src,
                    message_id: target_id.as_deref(),
                    actor_account_id: &actor_account_id,
                    emoji: &ev.emoji,
                    origin: effective_origin.code(),
                    removed,
                    at,
                    time_source: time_source.code(),
                    revision: None,
                },
            )?;
            if let Some(id) = target_id {
                let closed = incoming_reactions::supersede(w, ws, &id)?;
                let sp_id = steve_store::channel_message_repo::space_of(w, ws, &id)?
                    .or_else(|| space.map(|s| s.id));
                let cancel_id = if let Some(ref sp) = sp_id
                    && !removed
                    && incoming_reactions::owner_reacted(w, ws, &id)?.is_some()
                    && spaces::speaks_as_you(w, ws, sp, None)?
                {
                    Some(id.clone())
                } else {
                    None
                };
                if let Some(ref sp) = sp_id {
                    steve_store::channel_message_repo::emit(w, ws, sp, &id);
                }
                Ok(ReactionChangedWrite {
                    space_id: sp_id,
                    matched: true,
                    closed,
                    cancel_msg_id: cancel_id,
                    effective_origin: effective_origin.code(),
                })
            } else {
                Ok(ReactionChangedWrite {
                    space_id: space.map(|s| s.id),
                    matched: false,
                    closed: 0,
                    cancel_msg_id: None,
                    effective_origin: effective_origin.code(),
                })
            }
        })?;

    metrics::counter!(
        "steve_channel_incoming_reactions_total",
        "change" => if removed { "removed" } else { "created" },
        "origin" => effective_origin,
        "matched" => if matched { "yes" } else { "pending" },
        "superseded" => if closed > 0 { "yes" } else { "no" },
    )
    .increment(1);
    if let (Some(sp), Some(mid)) = (&space_id, &cancel_msg_id) {
        let _ = ch.cancel_in_flight_handoffs(ws, sp, Some(mid));
    }

    Ok(InboundV2Outcome::ReactionRecorded { space_id, matched })
}

/// Returns `true` when `principal` identifies the connected Bot account itself.
pub(crate) fn is_self_bot_principal(
    hello: &steve_channel_api::ChannelHello,
    principal: &PrincipalRef,
) -> bool {
    hello.account_mode == steve_channel_api::AccountMode::Bot
        && !principal.is_external
        && principal.id == hello.self_principal.id
}

async fn handle_membership_changed(
    ch: &Channels,
    ws: &str,
    conn: &str,
    bound: &BoundDriver,
    ev: MembershipEvent,
    now: i64,
) -> ChannelResult<InboundV2Outcome> {
    let space_ext = ev.space_id.as_str();
    if space_ext.is_empty() || space_ext.len() > MAX_V2_ID_LEN {
        return Err(ApiError::invalid("space_id"));
    }
    let facts = ch.facts(ws, conn)?;
    let system_id = ch.store().read(|r| facts_system(r, &facts.account_id))?;
    let hello = bound.hello();
    let realm = hello.realm.as_str();
    let has_external = ev
        .external_boundary
        .map(|b| b == ExternalBoundary::HasExternal);
    let finalize = crate::membership::V2MembershipMetaFinalize {
        external_boundary: ev.external_boundary,
        member_count: ev.member_count.and_then(|v| u32::try_from(v).ok()),
        has_external_member: ev
            .members
            .iter()
            .any(|m| m.principal.is_external || m.principal.kind == PrincipalKind::ExternalGuest),
        now,
    };

    // Perform member row updates, fail-closed metadata invalidation (`members_complete = false`,
    // `verified_conn = None`), and cross-connection cache invalidation in a single SQLite write
    // transaction per event so no in-flight sync can observe the new roster with stale validity.
    let space_id = match ev.change {
        MembershipChangeKind::Added => {
            let members = ev
                .members
                .iter()
                .filter(|m| !is_self_bot_principal(&hello, &m.principal))
                .map(|m| {
                    let sender = principal_to_sender(&system_id, realm, &m.principal);
                    MemberInfo {
                        handle: sender.handle,
                        aliases: sender.aliases,
                        name: m
                            .principal
                            .display_name
                            .clone()
                            .unwrap_or_else(|| m.principal.id.as_str().to_owned()),
                        avatar_asset_id: crate::avatars::sanitize_avatar_asset_id(
                            m.principal.avatar_asset_id.as_ref(),
                        ),
                        role: map_principal_member_role(&m.principal, m.role).to_owned(),
                        external: sender.external,
                    }
                })
                .collect();
            ch.apply_v2_membership_change(
                ws,
                conn,
                space_ext,
                crate::membership::V2MembershipMutation::Added(members),
                has_external,
                finalize,
            )
            .await?
            .map(|c| c.space_id)
        }
        MembershipChangeKind::Removed => {
            let handles = ev
                .members
                .iter()
                .map(|m| principal_to_handle(&system_id, realm, &m.principal))
                .collect();
            ch.apply_v2_membership_change(
                ws,
                conn,
                space_ext,
                crate::membership::V2MembershipMutation::Removed(handles),
                has_external,
                finalize,
            )
            .await?
            .map(|c| c.space_id)
        }
        MembershipChangeKind::RoleChanged => {
            let owner_actor = facts.owner_user.as_deref().unwrap_or(&facts.created_by);
            let source_label = format!("channel:{}", facts.adapter);
            ch.store().write(|w| -> ChannelResult<Option<String>> {
                let Some(space) =
                    spaces::find_as(w, ws, conn, space_ext, facts.platform.as_deref())?
                else {
                    return Ok(None);
                };
                let prev = space_v2::get_meta(w, &space.id)?;
                crate::membership::finalize_v2_membership_meta(
                    w,
                    ws,
                    &space.id,
                    prev.as_ref(),
                    false,
                    &finalize,
                )?;
                for m in &ev.members {
                    if is_self_bot_principal(&hello, &m.principal) {
                        continue;
                    }
                    let Some(asset_id) = crate::avatars::sanitize_avatar_asset_id(
                        m.principal.avatar_asset_id.as_ref(),
                    ) else {
                        continue;
                    };
                    let sender = principal_to_sender(&system_id, realm, &m.principal);
                    let is_bot =
                        m.principal.kind == PrincipalKind::Bot || map_member_role(m.role) == "bot";
                    if let Some(id) = identify_with_aliases(
                        w,
                        ws,
                        conn,
                        &facts.created_by,
                        &sender.handle,
                        &sender.aliases,
                        m.principal.display_name.as_deref(),
                        &source_label,
                        is_bot,
                    ) {
                        crate::avatars::persist_v2_account_avatar(
                            w,
                            ch.party_hooks(),
                            ws,
                            owner_actor,
                            conn,
                            &id.account_id,
                            Some(&asset_id),
                        );
                    }
                }
                invalidate_space_member_syncs(w, ch, &space.id, conn, space_ext)?;
                Ok(Some(space.id))
            })?
        }
    };

    let Some(space_id) = space_id else {
        return Ok(InboundV2Outcome::Ignored("membership_unknown_space"));
    };

    ch.space_prefetch().clear_cooldown(conn, space_ext);
    if ch.flow().is_some()
        && let Some(scope_rt) = ch.scope_runtime()
        && let Err(err) = scope_rt
            .on_membership_changed(ch, ws, conn, &space_id, now)
            .await
    {
        tracing::warn!(
            ws,
            conn,
            space_id = %space_id,
            "failed to re-evaluate open conversation scopes after membership change: {err}"
        );
    }

    Ok(InboundV2Outcome::MembershipUpdated { space_id })
}

fn resolve_interaction_actor_user(
    ch: &Channels,
    ws: &str,
    conn: &str,
    bound: &BoundDriver,
    actor: &PrincipalRef,
) -> Option<String> {
    let facts = ch.facts(ws, conn).ok()?;
    let realm = bound.hello().realm;
    ch.store()
        .read(|r| -> ChannelResult<Option<String>> {
            let system_id = facts_system(r, &facts.account_id)?;
            let handle = principal_to_handle(&system_id, realm.as_str(), actor);
            for raw in std::iter::once(&handle.handle).chain(handle.extra.iter()) {
                let raw = raw.trim();
                if raw.is_empty() {
                    continue;
                }
                if let Some(acc_id) = steve_store::accounts::by_any_handle(r, ws, raw)?
                    && let Some(acc) = steve_store::Accounts(r).get(&acc_id)?
                    && let Some(uid) = steve_store::parties::linked_user(r, ws, &acc.party_id)?
                {
                    return Ok(Some(uid));
                }
            }
            // Fallback for raw principal handle stored directly on an account row.
            if let Some(acc_id) = steve_store::accounts::by_any_handle(r, ws, actor.id.as_str())?
                && let Some(acc) = steve_store::Accounts(r).get(&acc_id)?
                && let Some(uid) = steve_store::parties::linked_user(r, ws, &acc.party_id)?
            {
                return Ok(Some(uid));
            }
            Ok(None)
        })
        .ok()
        .flatten()
}

fn pick_approval_choice(
    d: &steve_store::Decision,
    decision: steve_channel_api::ApprovalDecisionKind,
) -> Option<String> {
    if d.subject_type == "tool_call" {
        let parsed = crate::proactive_outbox::parse_tool_call_options(&d.options);
        return match decision {
            steve_channel_api::ApprovalDecisionKind::AllowOnce => parsed
                .iter()
                .find(|(_, k)| *k == "allow_once")
                .map(|(c, _)| (*c).to_owned()),
            steve_channel_api::ApprovalDecisionKind::Deny => parsed
                .iter()
                .find(|(_, k)| matches!(*k, "reject_once" | "reject"))
                .or_else(|| parsed.iter().find(|(_, k)| *k == "reject_always"))
                .map(|(c, _)| (*c).to_owned()),
        };
    }
    let want = match decision {
        steve_channel_api::ApprovalDecisionKind::AllowOnce => "yes",
        steve_channel_api::ApprovalDecisionKind::Deny => "no",
    };
    d.options.iter().find(|o| o.as_str() == want).cloned()
}

fn format_human_input_answers(
    answers: &BTreeMap<String, steve_channel_api::HumanInputAnswer>,
) -> (String, String) {
    let mut choice = String::new();
    let mut parts = Vec::new();
    for (qid, ans) in answers {
        let mut rendered = Vec::new();
        if !ans.selected.is_empty() {
            if choice.is_empty() {
                choice = ans.selected[0].clone();
            }
            rendered.push(ans.selected.join(", "));
        }
        if let Some(text) = ans
            .free_text
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            rendered.push(text.to_owned());
        }
        if !rendered.is_empty() {
            parts.push(format!("{qid}: {}", rendered.join(" / ")));
        }
    }
    let text = parts.join("\n");
    if choice.is_empty() {
        choice = text.clone();
    }
    (choice, text)
}

async fn handle_interaction_triggered(
    ch: &Channels,
    ws: &str,
    conn: &str,
    bound: &BoundDriver,
    ev: InteractionEvent,
    now: i64,
) -> ChannelResult<InboundV2Outcome> {
    let checked = ch
        .live_turns()
        .validate_interaction_event(bound, Some(ch.store()), &ev, now)
        .await
        .map_err(|err| ApiError::Internal(format!("interaction validation failed: {err}")))?;

    let handled = match checked {
        crate::live_turn::PendingInteractionCheck::AlreadyHandled(handled) => handled,
        crate::live_turn::PendingInteractionCheck::ReadyApproval {
            request_id,
            decision_id: Some(did),
            decision,
            ..
        } if ch.thread().is_some() => {
            let thread = ch.thread().cloned().expect("checked is_some");
            let Some(actor_user) = resolve_interaction_actor_user(ch, ws, conn, bound, &ev.actor)
            else {
                tracing::warn!(
                    decision_id = %did,
                    actor = %ev.actor.id,
                    "IM approval actor is not linked to a Hub workspace user; keeping pending prompt open"
                );
                metrics::counter!(
                    "steve_channel_v2_decision_sync_total",
                    "direction" => "im_to_hub",
                    "kind" => "approval",
                    "result" => "unlinked_actor"
                )
                .increment(1);
                return Ok(InboundV2Outcome::InteractionHandled(
                    ch.live_turns()
                        .reject_pending_interaction(
                            bound,
                            &ev.interaction_id,
                            "approval_decide",
                            "unlinked_actor",
                            NoticeCode::ActionUnauthorized,
                        )
                        .await
                        .map_err(|err| ApiError::Internal(format!("reject ack failed: {err}")))?,
                ));
            };
            let dec = ch.store().decisions().get(&did)?;
            let Some(choice) = dec.as_ref().and_then(|d| pick_approval_choice(d, decision)) else {
                let still_open = dec
                    .as_ref()
                    .is_some_and(|d| d.status == steve_types::DecisionStatus::Open);
                if let Some(settled) = dec.as_ref().filter(|_| !still_open) {
                    let outcome = crate::proactive_outbox::resolve_hub_approval_outcome(settled);
                    let _ = ch
                        .live_turns()
                        .settle_approval_from_hub(bound, &settled.id, outcome)
                        .await;
                }
                let code = if still_open {
                    NoticeCode::ActionUnauthorized
                } else {
                    NoticeCode::ActionExpired
                };
                metrics::counter!(
                    "steve_channel_v2_decision_sync_total",
                    "direction" => "im_to_hub",
                    "kind" => "approval",
                    "result" => "invalid_option"
                )
                .increment(1);
                return Ok(InboundV2Outcome::InteractionHandled(
                    ch.live_turns()
                        .reject_pending_interaction(
                            bound,
                            &ev.interaction_id,
                            "approval_decide",
                            "invalid_option",
                            code,
                        )
                        .await
                        .map_err(|err| ApiError::Internal(format!("reject ack failed: {err}")))?,
                ));
            };
            let Some(commit_guard) = ch
                .live_turns()
                .try_begin_im_commit(crate::live_turn::PendingDecisionKind::Approval, &request_id)
            else {
                return Ok(InboundV2Outcome::InteractionHandled(
                    ch.live_turns()
                        .reject_pending_interaction(
                            bound,
                            &ev.interaction_id,
                            "approval_decide",
                            "expired",
                            NoticeCode::ActionExpired,
                        )
                        .await
                        .map_err(|err| ApiError::Internal(format!("reject ack failed: {err}")))?,
                ));
            };
            let ws_owned = ws.to_owned();
            let did_owned = did.clone();
            let res = tokio::task::spawn_blocking(move || {
                thread.resolve_decision(&ws_owned, &actor_user, &did_owned, &choice, "")
            })
            .await;
            match res {
                Ok(Ok(())) => {
                    metrics::counter!(
                        "steve_channel_v2_decision_sync_total",
                        "direction" => "im_to_hub",
                        "kind" => "approval",
                        "result" => "ok"
                    )
                    .increment(1);
                    let committed = ch
                        .live_turns()
                        .commit_approval_interaction(bound, &ev, &request_id, decision)
                        .await
                        .map_err(|err| {
                            ApiError::Internal(format!("commit approval failed: {err}"))
                        })?;
                    commit_guard.mark_committed();
                    committed
                }
                Ok(Err(err)) => {
                    drop(commit_guard);
                    tracing::warn!(
                        decision_id = %did,
                        "IM approval callback rejected by Hub decision center (pending preserved): {err}"
                    );
                    metrics::counter!(
                        "steve_channel_v2_decision_sync_total",
                        "direction" => "im_to_hub",
                        "kind" => "approval",
                        "result" => "error"
                    )
                    .increment(1);
                    let current = ch.store().decisions().get(&did).ok().flatten();
                    let still_open = current
                        .as_ref()
                        .is_some_and(|d| d.status == steve_types::DecisionStatus::Open);
                    if let Some(settled) = current
                        && !still_open
                    {
                        let outcome =
                            crate::proactive_outbox::resolve_hub_approval_outcome(&settled);
                        let _ = ch
                            .live_turns()
                            .settle_approval_from_hub(bound, &settled.id, outcome)
                            .await;
                    }
                    let code = if still_open {
                        NoticeCode::ActionUnauthorized
                    } else {
                        NoticeCode::ActionExpired
                    };
                    ch.live_turns()
                        .reject_pending_interaction(
                            bound,
                            &ev.interaction_id,
                            "approval_decide",
                            "hub_rejected",
                            code,
                        )
                        .await
                        .map_err(|e| ApiError::Internal(format!("reject ack failed: {e}")))?
                }
                Err(err) => {
                    drop(commit_guard);
                    tracing::warn!(decision_id = %did, "IM approval join error: {err}");
                    ch.live_turns()
                        .reject_pending_interaction(
                            bound,
                            &ev.interaction_id,
                            "approval_decide",
                            "hub_join_error",
                            NoticeCode::ActionExpired,
                        )
                        .await
                        .map_err(|e| ApiError::Internal(format!("reject ack failed: {e}")))?
                }
            }
        }
        crate::live_turn::PendingInteractionCheck::ReadyApproval {
            request_id,
            decision,
            ..
        } => ch
            .live_turns()
            .commit_approval_interaction(bound, &ev, &request_id, decision)
            .await
            .map_err(|err| ApiError::Internal(format!("commit approval failed: {err}")))?,
        crate::live_turn::PendingInteractionCheck::ReadyHumanInput {
            request_id,
            decision_id: Some(did),
            outcome,
            answers,
            ..
        } if ch.thread().is_some() => {
            let thread = ch.thread().cloned().expect("checked is_some");
            let action_label = match outcome {
                steve_channel_api::HumanInputOutcome::Submitted => "human_input_submit",
                _ => "human_input_cancel",
            };
            let Some(actor_user) = resolve_interaction_actor_user(ch, ws, conn, bound, &ev.actor)
            else {
                tracing::warn!(
                    decision_id = %did,
                    actor = %ev.actor.id,
                    "IM human_input actor is not linked to a Hub workspace user; keeping pending prompt open"
                );
                metrics::counter!(
                    "steve_channel_v2_decision_sync_total",
                    "direction" => "im_to_hub",
                    "kind" => "human_input",
                    "result" => "unlinked_actor"
                )
                .increment(1);
                return Ok(InboundV2Outcome::InteractionHandled(
                    ch.live_turns()
                        .reject_pending_interaction(
                            bound,
                            &ev.interaction_id,
                            action_label,
                            "unlinked_actor",
                            NoticeCode::ActionUnauthorized,
                        )
                        .await
                        .map_err(|err| ApiError::Internal(format!("reject ack failed: {err}")))?,
                ));
            };
            let Some(commit_guard) = ch.live_turns().try_begin_im_commit(
                crate::live_turn::PendingDecisionKind::HumanInput,
                &request_id,
            ) else {
                return Ok(InboundV2Outcome::InteractionHandled(
                    ch.live_turns()
                        .reject_pending_interaction(
                            bound,
                            &ev.interaction_id,
                            action_label,
                            "expired",
                            NoticeCode::ActionExpired,
                        )
                        .await
                        .map_err(|err| ApiError::Internal(format!("reject ack failed: {err}")))?,
                ));
            };
            let ws_owned = ws.to_owned();
            let did_owned = did.clone();
            let (choice, text) = format_human_input_answers(&answers);
            let res = tokio::task::spawn_blocking(move || match outcome {
                steve_channel_api::HumanInputOutcome::Submitted => {
                    thread.resolve_decision(&ws_owned, &actor_user, &did_owned, &choice, &text)
                }
                _ => thread.dismiss_decision(&ws_owned, &actor_user, &did_owned),
            })
            .await;
            match res {
                Ok(Ok(())) => {
                    metrics::counter!(
                        "steve_channel_v2_decision_sync_total",
                        "direction" => "im_to_hub",
                        "kind" => "human_input",
                        "result" => "ok"
                    )
                    .increment(1);
                    let committed = ch
                        .live_turns()
                        .commit_human_input_interaction(bound, &ev, &request_id, outcome, answers)
                        .await
                        .map_err(|err| ApiError::Internal(format!("commit input failed: {err}")))?;
                    commit_guard.mark_committed();
                    committed
                }
                Ok(Err(err)) => {
                    drop(commit_guard);
                    tracing::warn!(
                        decision_id = %did,
                        "IM human_input callback rejected by Hub decision center (pending preserved): {err}"
                    );
                    metrics::counter!(
                        "steve_channel_v2_decision_sync_total",
                        "direction" => "im_to_hub",
                        "kind" => "human_input",
                        "result" => "error"
                    )
                    .increment(1);
                    let current = ch.store().decisions().get(&did).ok().flatten();
                    let still_open = current
                        .as_ref()
                        .is_some_and(|d| d.status == steve_types::DecisionStatus::Open);
                    if let Some(settled) = current
                        && !still_open
                    {
                        let hi_outcome = match settled.status {
                            steve_types::DecisionStatus::Resolved => {
                                steve_channel_api::HumanInputOutcome::Submitted
                            }
                            steve_types::DecisionStatus::Expired => {
                                steve_channel_api::HumanInputOutcome::TimedOut
                            }
                            _ => steve_channel_api::HumanInputOutcome::Cancelled,
                        };
                        let _ = ch
                            .live_turns()
                            .settle_human_input_from_hub(bound, &settled.id, hi_outcome)
                            .await;
                    }
                    let code = if still_open {
                        NoticeCode::ActionUnauthorized
                    } else {
                        NoticeCode::ActionExpired
                    };
                    ch.live_turns()
                        .reject_pending_interaction(
                            bound,
                            &ev.interaction_id,
                            action_label,
                            "hub_rejected",
                            code,
                        )
                        .await
                        .map_err(|e| ApiError::Internal(format!("reject ack failed: {e}")))?
                }
                Err(err) => {
                    drop(commit_guard);
                    tracing::warn!(decision_id = %did, "IM human_input join error: {err}");
                    ch.live_turns()
                        .reject_pending_interaction(
                            bound,
                            &ev.interaction_id,
                            action_label,
                            "hub_join_error",
                            NoticeCode::ActionExpired,
                        )
                        .await
                        .map_err(|e| ApiError::Internal(format!("reject ack failed: {e}")))?
                }
            }
        }
        crate::live_turn::PendingInteractionCheck::ReadyHumanInput {
            request_id,
            outcome,
            answers,
            ..
        } => ch
            .live_turns()
            .commit_human_input_interaction(bound, &ev, &request_id, outcome, answers)
            .await
            .map_err(|err| ApiError::Internal(format!("commit input failed: {err}")))?,
    };

    match &handled {
        HandledInteraction::TurnStopped { turn_id, .. } => {
            let hub_space = ch.live_turns().hub_space_id(turn_id).or_else(|| {
                let facts = ch.facts(ws, conn).ok()?;
                ch.store()
                    .read(|r| {
                        spaces::find_as(
                            r,
                            ws,
                            conn,
                            ev.space_id.as_str(),
                            facts.platform.as_deref(),
                        )
                    })
                    .ok()
                    .flatten()
                    .map(|s| s.id)
            });
            if let Some(space_id) = hub_space {
                ch.stop_conversation_space(ws, &space_id);
            }
        }
        HandledInteraction::NotLiveTurnAction => {
            // Fail-closed: unknown card action never hangs the native IM button spinner.
            let _ = bound
                .driver()
                .ack_interaction(
                    &ev.interaction_id,
                    InteractionAck::Toast {
                        code: NoticeCode::ActionExpired,
                        params: BTreeMap::new(),
                    },
                )
                .await;
        }
        HandledInteraction::Rejected { .. }
        | HandledInteraction::ApprovalDecided { .. }
        | HandledInteraction::HumanInputResolved { .. } => {}
    }

    Ok(InboundV2Outcome::InteractionHandled(handled))
}

async fn handle_command_invoked(
    bound: &BoundDriver,
    ev: CommandEvent,
) -> ChannelResult<InboundV2Outcome> {
    let _ = bound
        .driver()
        .ack_interaction(
            &ev.interaction_id,
            InteractionAck::Toast {
                code: NoticeCode::ActionAccepted,
                params: BTreeMap::new(),
            },
        )
        .await;
    Ok(InboundV2Outcome::CommandAcked)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn map_space_kind_preserves_channel_and_forum_as_channel() {
        assert_eq!(map_space_kind(V2SpaceKind::SelfNote), SpaceKind::Dm);
        assert_eq!(map_space_kind(V2SpaceKind::Direct), SpaceKind::Dm);
        assert_eq!(map_space_kind(V2SpaceKind::Group), SpaceKind::Group);
        assert_eq!(map_space_kind(V2SpaceKind::Channel), SpaceKind::Channel);
        assert_eq!(map_space_kind(V2SpaceKind::Forum), SpaceKind::Channel);
    }

    #[tokio::test]
    async fn single_flight_drop_wakes_followers_and_clears_inflight_entry() {
        let cache = SpacePrefetchCache::with_cooldown_ttl(Duration::from_secs(30));
        let PrefetchTicket::Lead(guard) = cache.begin_or_join("c1", "sp1") else {
            panic!("first caller must lead");
        };
        let PrefetchTicket::Follow(mut rx) = cache.begin_or_join("c1", "sp1") else {
            panic!("second caller must follow");
        };

        // Simulate leader future cancellation before calling `finish`.
        drop(guard);

        let waited = tokio::time::timeout(Duration::from_secs(1), rx.wait_for(Option::is_some))
            .await
            .expect("follower must wake promptly when leader drops");
        assert!(
            waited.is_err(),
            "dropped leader closes watch channel cleanly"
        );

        let PrefetchTicket::Lead(next_guard) = cache.begin_or_join("c1", "sp1") else {
            panic!("after leader drop, subsequent caller must be able to lead");
        };
        drop(next_guard);
    }

    #[tokio::test]
    async fn group_avatar_backfill_cache_splits_absent_and_failure_ttls_and_clears_inflight() {
        let cache = GroupAvatarBackfillCache::with_config(
            Duration::from_millis(40),
            Duration::from_secs(3600),
            2,
        );

        // Single-flight deduplication and Drop cleanup on cancellation.
        let g1 = cache.try_begin("c1", "g_cancel").expect("first leads");
        assert!(cache.is_suppressed("c1", "g_cancel"));
        assert!(cache.try_begin("c1", "g_cancel").is_none());
        drop(g1);
        assert!(
            !cache.is_suppressed("c1", "g_cancel"),
            "dropping unfinished guard must not stamp a cooldown"
        );

        // Absent gets the long TTL, cleared explicitly by `clear_cooldown`.
        let g_abs = cache.try_begin("c1", "g_absent").expect("absent leads");
        g_abs.finish(AvatarBackfillOutcome::Absent);
        assert!(cache.is_suppressed("c1", "g_absent"));
        tokio::time::sleep(Duration::from_millis(60)).await;
        assert!(
            cache.is_suppressed("c1", "g_absent"),
            "absent TTL must outlive failure TTL"
        );
        cache.clear_cooldown("c1", "g_absent");
        assert!(!cache.is_suppressed("c1", "g_absent"));

        // Clear during an in-flight fetch stops a stale Absent response from re-stamping cooldown.
        let g_race = cache.try_begin("c1", "g_race").expect("race leads");
        cache.clear_cooldown("c1", "g_race");
        g_race.finish(AvatarBackfillOutcome::Absent);
        assert!(
            !cache.is_suppressed("c1", "g_race"),
            "invalidated in-flight fetch must not stamp absent cooldown"
        );

        // Transient failure expires after the short failure TTL.
        let g_fail = cache.try_begin("c1", "g_fail").expect("fail leads");
        g_fail.finish(AvatarBackfillOutcome::TransientFailure);
        assert!(cache.is_suppressed("c1", "g_fail"));
        tokio::time::sleep(Duration::from_millis(60)).await;
        assert!(!cache.is_suppressed("c1", "g_fail"));

        // Found clears cooldown immediately; revision guard blocks stale pre-clear `record_absent`.
        let rev_before = cache.revision("c1", "g_found");
        assert!(cache.record_absent_if_unchanged("c1", "g_found", rev_before));
        assert!(cache.is_suppressed("c1", "g_found"));
        cache.clear_cooldown("c1", "g_found");
        assert!(cache.has_changed_since("c1", "g_found", rev_before));
        assert!(
            !cache.record_absent_if_unchanged("c1", "g_found", rev_before),
            "stale revision must not stamp 6h absent cooldown after clear_cooldown"
        );
        assert!(!cache.is_suppressed("c1", "g_found"));
        let rev_after = cache.revision("c1", "g_found");
        cache.remove_cooldown_only("c1", "g_found");
        assert!(!cache.has_changed_since("c1", "g_found", rev_after));
        let g_found = cache.try_begin("c1", "g_found").expect("found leads");
        g_found.finish(AvatarBackfillOutcome::Found);
        assert!(!cache.is_suppressed("c1", "g_found"));

        // Global concurrency cap rejects excess permits without queuing.
        let p1 = cache.try_acquire_slot().expect("slot 1");
        let p2 = cache.try_acquire_slot().expect("slot 2");
        assert!(cache.try_acquire_slot().is_none(), "slot 3 must fail fast");
        drop(p1);
        let p3 = cache.try_acquire_slot().expect("slot released");
        drop((p2, p3));
    }

    #[derive(Clone, Debug)]
    struct CapturedEvent {
        level: tracing::Level,
        fields: BTreeMap<String, String>,
    }

    #[derive(Default)]
    struct CaptureSubscriber {
        events: Arc<Mutex<Vec<CapturedEvent>>>,
    }

    struct FieldVisitor(BTreeMap<String, String>);

    impl tracing::field::Visit for FieldVisitor {
        fn record_i64(&mut self, field: &tracing::field::Field, value: i64) {
            self.0.insert(field.name().into(), value.to_string());
        }
        fn record_u64(&mut self, field: &tracing::field::Field, value: u64) {
            self.0.insert(field.name().into(), value.to_string());
        }
        fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
            self.0.insert(field.name().into(), value.into());
        }
        fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
            self.0.insert(field.name().into(), format!("{value:?}"));
        }
    }

    impl tracing::Subscriber for CaptureSubscriber {
        fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
            metadata.level() <= &tracing::Level::WARN
        }
        fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
            tracing::span::Id::from_u64(1)
        }
        fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
        fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
        fn event(&self, event: &tracing::Event<'_>) {
            let mut visitor = FieldVisitor(BTreeMap::new());
            event.record(&mut visitor);
            self.events.lock().unwrap().push(CapturedEvent {
                level: *event.metadata().level(),
                fields: visitor.0,
            });
        }
        fn enter(&self, _: &tracing::span::Id) {}
        fn exit(&self, _: &tracing::span::Id) {}
    }

    fn capture_warns(f: impl FnOnce()) -> Vec<CapturedEvent> {
        let events = Arc::new(Mutex::new(Vec::new()));
        let subscriber = CaptureSubscriber {
            events: events.clone(),
        };
        tracing::subscriber::with_default(subscriber, f);
        let guard = events.lock().unwrap();
        guard.clone()
    }

    #[test]
    fn inbound_lag_thresholds_precision_and_zero_timestamps() {
        let base = 1_750_000_000_000_i64;
        // Precision = 1 ms -> threshold = 30_000 + 5_000 + 1 = 35_001 ms.
        let at_limit = compute_inbound_lag(base, base + 20_000, base + 35_001, 1);
        assert_eq!(at_limit.source_lag_ms, Some(20_000));
        assert_eq!(at_limit.delivery_lag_ms, Some(15_001));
        assert_eq!(at_limit.total_lag_ms, Some(35_001));
        assert_eq!(at_limit.threshold_ms, 35_001);
        assert!(!at_limit.is_late());

        let over_limit = compute_inbound_lag(base, base + 25_000, base + 35_002, 1);
        assert!(over_limit.is_late());

        let batch = Some(InboundBatchMeta {
            seq: 42,
            size: 3,
            prev_handle_ms: Some(1_234),
        });
        let captured = capture_warns(|| {
            maybe_warn_inbound_late(
                "con_1",
                "message_created",
                "ev_ok",
                Some("spc_1"),
                at_limit,
                1,
                batch,
                false,
            );
            maybe_warn_inbound_late(
                "con_1",
                "message_created",
                "ev_late",
                Some("spc_1"),
                over_limit,
                1,
                batch,
                false,
            );
        });
        assert_eq!(captured.len(), 1);
        let ev = &captured[0];
        assert_eq!(ev.level, tracing::Level::WARN);
        assert_eq!(
            ev.fields.get("message").map(String::as_str),
            Some("channel inbound late")
        );
        assert_eq!(
            ev.fields.get("connection").map(String::as_str),
            Some("con_1")
        );
        assert_eq!(
            ev.fields.get("kind").map(String::as_str),
            Some("message_created")
        );
        assert_eq!(
            ev.fields.get("event_id").map(String::as_str),
            Some("ev_late")
        );
        assert_eq!(ev.fields.get("space_id").map(String::as_str), Some("spc_1"));
        assert_eq!(
            ev.fields.get("source_lag_ms").map(String::as_str),
            Some("25000")
        );
        assert_eq!(
            ev.fields.get("delivery_lag_ms").map(String::as_str),
            Some("10002")
        );
        assert_eq!(ev.fields.get("batch_seq").map(String::as_str), Some("42"));
        assert_eq!(ev.fields.get("batch_size").map(String::as_str), Some("3"));
        assert_eq!(
            ev.fields.get("prev_handle_ms").map(String::as_str),
            Some("1234")
        );
        assert!(!ev.fields.contains_key("text"));
        assert!(!ev.fields.contains_key("sender_name"));

        // Coarse provider clock (minute precision) does not false-alarm at 59 s lag.
        let coarse_ok = compute_inbound_lag(base, base + 59_000, base + 59_000, 60_000);
        assert_eq!(coarse_ok.threshold_ms, 95_000);
        assert!(!coarse_ok.is_late());
        let coarse_late = compute_inbound_lag(base, base + 95_001, base + 95_001, 60_000);
        assert!(coarse_late.is_late());

        // Negative clock skew never false-alarms and clamps histogram seconds to 0.0.
        let skewed = compute_inbound_lag(base + 3_000, base, base + 50, 1);
        assert_eq!(skewed.source_lag_ms, Some(-3_000));
        assert!(!skewed.is_late());
        assert_eq!(lag_ms_to_histogram_secs(-3_000), 0.0);

        // Zero or negative timestamps are ignored without warning.
        for (occ, rec) in [(0, base), (base, 0), (0, 0), (-1, base)] {
            let ignored = compute_inbound_lag(occ, rec, base + 120_000, 1);
            assert_eq!(ignored.source_lag_ms, None);
            assert_eq!(ignored.delivery_lag_ms, None);
            assert_eq!(ignored.total_lag_ms, None);
            assert!(!ignored.is_late());
            let warns = capture_warns(|| {
                maybe_warn_inbound_late(
                    "con_1",
                    "message_created",
                    "ev_zero",
                    None,
                    ignored,
                    1,
                    None,
                    false,
                );
            });
            assert!(warns.is_empty());
        }
    }

    #[test]
    fn inbound_lag_and_slow_warns_exclude_backfill_and_report_slowest_step() {
        let base = 1_750_000_000_000_i64;
        let very_late = compute_inbound_lag(base, base + 3_600_000, base + 3_600_500, 1);
        assert!(very_late.is_late());

        let mut msg_ev = MessageCreatedEvent {
            locator: steve_channel_api::MessageLocator::from_source("sp_ext", "m_1"),
            thread_id: None,
            root_locator: None,
            reply_to: None,
            sender: PrincipalRef::human("u_1", "Alice"),
            actor_origin: ActorOrigin::Peer,
            content: steve_channel_api::MessageContent::plain("secret message body"),
            created_at: steve_channel_api::TimestampMs::new(base),
            edited_at: None,
            mentions_self: false,
            is_backfill: true,
            reactions: vec![],
            deleted: None,
        };
        assert!(is_backfill_envelope(&InboundEvent::MessageCreated(
            msg_ev.clone()
        )));
        msg_ev.is_backfill = false;
        assert!(!is_backfill_envelope(&InboundEvent::MessageCreated(msg_ev)));

        let backfill_warns = capture_warns(|| {
            maybe_warn_inbound_late(
                "con_1",
                "message_created",
                "ev_bf",
                Some("spc_1"),
                very_late,
                1,
                None,
                true,
            );
            maybe_warn_inbound_slow(
                "con_1",
                "message_created",
                "ev_bf",
                Some("spc_1"),
                INBOUND_SLOW_HANDLE_MS + 500,
                StepTimings {
                    prefetch_ms: 5_500,
                    ..StepTimings::default()
                },
                true,
            );
        });
        assert!(backfill_warns.is_empty());

        let timings = StepTimings {
            prefetch_ms: 120,
            store_ms: 40,
            member_sync_ms: 4_700,
            respond_ms: 141,
        };
        assert_eq!(timings.slowest_step(), "member_sync");
        assert_eq!(StepTimings::default().slowest_step(), "dispatch");
        assert_eq!(
            StepTimings {
                respond_ms: 10,
                ..StepTimings::default()
            }
            .slowest_step(),
            "respond"
        );

        let slow_warns = capture_warns(|| {
            // Exactly at threshold does not warn.
            maybe_warn_inbound_slow(
                "con_1",
                "message_created",
                "ev_edge",
                Some("spc_1"),
                INBOUND_SLOW_HANDLE_MS,
                timings,
                false,
            );
            // Above threshold warns with step breakdown.
            maybe_warn_inbound_slow(
                "con_1",
                "message_created",
                "ev_slow",
                Some("spc_1"),
                INBOUND_SLOW_HANDLE_MS + 1,
                timings,
                false,
            );
        });
        assert_eq!(slow_warns.len(), 1);
        let ev = &slow_warns[0];
        assert_eq!(ev.level, tracing::Level::WARN);
        assert_eq!(
            ev.fields.get("message").map(String::as_str),
            Some("channel inbound slow handling")
        );
        assert_eq!(
            ev.fields.get("event_id").map(String::as_str),
            Some("ev_slow")
        );
        assert_eq!(ev.fields.get("handle_ms").map(String::as_str), Some("5001"));
        assert_eq!(
            ev.fields.get("slowest_step").map(String::as_str),
            Some("member_sync")
        );
        assert_eq!(
            ev.fields.get("member_sync_ms").map(String::as_str),
            Some("4700")
        );
        assert_eq!(
            ev.fields.get("prefetch_ms").map(String::as_str),
            Some("120")
        );
        assert_eq!(ev.fields.get("respond_ms").map(String::as_str), Some("141"));
    }

    #[test]
    fn cached_cooldown_preserves_metadata_while_failure_cooldown_fails_closed() {
        let cache = SpacePrefetchCache::with_cooldown_ttl(Duration::from_secs(30));

        let PrefetchTicket::Lead(empty_guard) = cache.begin_or_join("c1", "dm_empty") else {
            panic!("expected lead ticket for dm_empty");
        };
        let meta = SpaceMetadata {
            space_id: RemoteSpaceId::from("oc_dm_empty"),
            kind: V2SpaceKind::Direct,
            name: String::new(),
            topic: None,
            avatar_url: None,
            avatar_asset_id: None,
            member_count: Some(1),
            human_member_count: Some(1),
            bot_member_count: Some(0),
            external_boundary: ExternalBoundary::InternalOnly,
            shared_space_key: None,
            archived: false,
            native_url: None,
        };
        empty_guard.finish(
            Some(meta.clone()),
            Some(CooldownKind::Cached(Box::new(meta.clone()))),
        );
        match cache.begin_or_join("c1", "dm_empty") {
            PrefetchTicket::CachedCooldown(cached) => assert_eq!(cached, meta),
            _ => panic!("expected CachedCooldown carrying cached metadata"),
        }
        cache.clear_cooldown("c1", "dm_empty");
        assert!(matches!(
            cache.begin_or_join("c1", "dm_empty"),
            PrefetchTicket::Lead(_)
        ));

        let PrefetchTicket::Lead(fail_guard) = cache.begin_or_join("c1", "sp_fail") else {
            panic!("expected lead ticket for sp_fail");
        };
        fail_guard.finish(None, Some(CooldownKind::Failure));
        assert!(matches!(
            cache.begin_or_join("c1", "sp_fail"),
            PrefetchTicket::Cooldown
        ));
        cache.clear_cooldown("c1", "sp_fail");
        assert!(matches!(
            cache.begin_or_join("c1", "sp_fail"),
            PrefetchTicket::Lead(_)
        ));
    }

    #[tokio::test]
    async fn member_sync_cache_coalesces_inflight_and_cools_down_incomplete_syncs() {
        assert_eq!(
            crate::v2_session::V2_MEMBER_SYNC_FAILURE_COOLDOWN,
            Duration::from_secs(10 * 60),
            "incomplete/failed member sync cooldown must be 10 minutes (not 60s)"
        );
        let cache = MemberSyncCache::with_config(Duration::from_secs(30), 2, 1);

        let MemberSyncTicket::Lead { guard: lead, .. } =
            cache.begin_or_join("c1", "sp1", false, None)
        else {
            panic!("expected lead ticket");
        };
        let MemberSyncTicket::Follow { mut rx, started_at } =
            cache.begin_or_join("c1", "sp1", false, None)
        else {
            panic!("expected follower ticket while leader is in flight");
        };
        assert!(started_at.elapsed() < Duration::from_secs(5));
        lead.finish(false, true);
        let res = tokio::time::timeout(Duration::from_secs(2), rx.wait_for(Option::is_some))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(*res, Some(false));
        assert!(cache.is_in_cooldown("c1", "sp1"));
        assert!(matches!(
            cache.begin_or_join("c1", "sp1", false, None),
            MemberSyncTicket::Cooldown
        ));
        cache.clear_cooldown("c1", "sp1");
        assert!(!cache.is_in_cooldown("c1", "sp1"));

        let MemberSyncTicket::Lead { guard: ok_lead, .. } =
            cache.begin_or_join("c1", "sp1", false, None)
        else {
            panic!("expected lead ticket after cooldown clear");
        };
        ok_lead.finish(true, false);
        assert!(matches!(
            cache.begin_or_join("c1", "sp1", false, None),
            MemberSyncTicket::Lead { .. }
        ));

        // Invalidating an in-flight sync cancels its token, marks `stale_check`, evicts it so a
        // fresh leader can start immediately (SF2), and prevents a stale failure from stamping
        // cooldown (SF1).
        let MemberSyncTicket::Lead {
            guard: race_lead,
            cancel: race_cancel,
        } = cache.begin_or_join("c1", "sp_race", false, None)
        else {
            panic!("expected lead ticket for sp_race");
        };
        let race_stale = race_lead.stale_check();
        assert!(!race_stale.is_stale());
        assert!(!race_cancel.is_cancelled());
        cache.clear_cooldown("c1", "sp_race");
        assert!(race_stale.is_stale());
        assert!(race_cancel.is_cancelled());
        let MemberSyncTicket::Lead {
            guard: replacement, ..
        } = cache.begin_or_join("c1", "sp_race", false, None)
        else {
            panic!("fresh leader must take over immediately after clear_cooldown");
        };
        let rep_stale = replacement.stale_check();
        assert!(!rep_stale.is_stale());
        race_lead.finish(false, true);
        assert!(
            !rep_stale.is_stale(),
            "finishing stale predecessor must not evict replacement leader"
        );
        assert!(
            !cache.is_in_cooldown("c1", "sp_race"),
            "invalidated in-flight failure must not stamp cooldown"
        );
        replacement.finish(true, false);

        // Connection-wide invalidation cancels in-flight syncs and clears cooldowns only for `conn`.
        let MemberSyncTicket::Lead {
            guard: c1_lead,
            cancel: c1_cancel,
        } = cache.begin_or_join("c1", "sp_conn", false, None)
        else {
            panic!("c1 lead");
        };
        let MemberSyncTicket::Lead {
            guard: c2_lead,
            cancel: c2_cancel,
        } = cache.begin_or_join("c2", "sp_conn", false, None)
        else {
            panic!("c2 lead");
        };
        cache.invalidate_connection("c1");
        assert!(c1_cancel.is_cancelled());
        assert!(c1_lead.stale_check().is_stale());
        assert!(!c2_cancel.is_cancelled());
        assert!(!c2_lead.stale_check().is_stale());
        drop((c1_lead, c2_lead));

        // Dropping an unfinished leader wakes followers and clears in-flight without cooldown.
        let MemberSyncTicket::Lead {
            guard: drop_lead, ..
        } = cache.begin_or_join("c1", "sp2", true, None)
        else {
            panic!("expected lead ticket for sp2");
        };
        let MemberSyncTicket::Follow { rx: mut rx2, .. } =
            cache.begin_or_join("c1", "sp2", true, None)
        else {
            panic!("expected follower for sp2");
        };
        drop(drop_lead);
        assert!(
            tokio::time::timeout(Duration::from_secs(2), rx2.wait_for(Option::is_some))
                .await
                .unwrap()
                .is_err()
        );
        assert!(!cache.is_in_cooldown("c1", "sp2"));
        assert!(matches!(
            cache.begin_or_join("c1", "sp2", true, None),
            MemberSyncTicket::Lead { .. }
        ));

        // Group concurrency cap defers excess groups WITHOUT stamping cooldown and does NOT
        // starve the separate DM concurrency pool.
        let MemberSyncTicket::Lead { guard: g1, .. } =
            cache.begin_or_join("c1", "grp_1", false, None)
        else {
            panic!("group slot 1");
        };
        let MemberSyncTicket::Lead { guard: g2, .. } =
            cache.begin_or_join("c1", "grp_2", false, None)
        else {
            panic!("group slot 2");
        };
        assert!(matches!(
            cache.begin_or_join("c1", "grp_3", false, None),
            MemberSyncTicket::DeferredCap
        ));
        assert!(
            !cache.is_in_cooldown("c1", "grp_3"),
            "concurrency-cap deferral must not stamp cooldown"
        );
        let MemberSyncTicket::Lead { guard: dm1, .. } =
            cache.begin_or_join("c1", "dm_1", true, None)
        else {
            panic!("saturated group slots must not starve DM member sync");
        };
        assert!(matches!(
            cache.begin_or_join("c1", "dm_2", true, None),
            MemberSyncTicket::DeferredCap
        ));
        // Finishing `g1` releases its permit synchronously inside `finish` before returning (N1).
        g1.finish(true, false);
        assert!(matches!(
            cache.begin_or_join("c1", "grp_3", false, None),
            MemberSyncTicket::Lead { .. }
        ));
        drop((g2, dm1));
    }

    #[tokio::test]
    async fn member_sync_cache_pending_resync_cap_counts_drops_and_clear_for_connections_batches() {
        let batch_cache = MemberSyncCache::with_config(Duration::from_secs(30), 4, 1);
        let MemberSyncTicket::Lead {
            guard: b1,
            cancel: b1_cancel,
        } = batch_cache.begin_or_join("c1", "sp_shared", false, None)
        else {
            panic!("batch c1 lead");
        };
        let MemberSyncTicket::Lead {
            guard: b2,
            cancel: b2_cancel,
        } = batch_cache.begin_or_join("c2", "sp_shared", false, None)
        else {
            panic!("batch c2 lead");
        };
        let MemberSyncTicket::Lead {
            guard: b2_other,
            cancel: b2_other_cancel,
        } = batch_cache.begin_or_join("c2", "sp_other", false, None)
        else {
            panic!("batch c2 other lead");
        };
        let MemberSyncTicket::Lead {
            guard: b3,
            cancel: b3_cancel,
        } = batch_cache.begin_or_join("c3", "sp_shared", false, None)
        else {
            panic!("batch c3 lead");
        };
        batch_cache.clear_cooldown_for_connections(["c1", "c2"], "sp_shared");
        assert!(b1_cancel.is_cancelled());
        assert!(b2_cancel.is_cancelled());
        assert!(b1.stale_check().is_stale());
        assert!(b2.stale_check().is_stale());
        assert!(!b2_other_cancel.is_cancelled());
        assert!(!b2_other.stale_check().is_stale());
        assert!(!b3_cancel.is_cancelled());
        assert!(!b3.stale_check().is_stale());
        drop((b1, b2, b2_other, b3));

        // Saturation + pending_resync cap 4096 drop tracking and dead-WeakChannels drain without leak.
        let cache = MemberSyncCache::with_config(Duration::from_secs(30), 1, 1);
        let MemberSyncTicket::Lead { guard: active, .. } =
            cache.begin_or_join("c1", "grp_active", false, None)
        else {
            panic!("saturate group slot");
        };
        let mk_pending = |ext: String| PendingMemberSync {
            ch_weak: crate::service::WeakChannels::disconnected(),
            ws: "ws_1".to_owned(),
            conn: "c1".to_owned(),
            space_ext: ext,
            source: "test_cap",
            is_dm: false,
            call_timeout: Duration::from_secs(1),
        };
        for i in 0..V2_SPACE_PREFETCH_COOLDOWN_MAX_ENTRIES {
            assert!(matches!(
                cache.begin_or_join(
                    "c1",
                    &format!("sp_{i}"),
                    false,
                    Some(mk_pending(format!("sp_{i}")))
                ),
                MemberSyncTicket::DeferredCap
            ));
        }
        assert_eq!(cache.pending_resync_dropped(), 0);

        // Replacing an already-queued key does not count as dropped.
        assert!(matches!(
            cache.begin_or_join("c1", "sp_0", false, Some(mk_pending("sp_0".to_owned()))),
            MemberSyncTicket::DeferredCap
        ));
        assert_eq!(cache.pending_resync_dropped(), 0);

        // Distinct key past the 4096 cap is dropped and counted.
        assert!(matches!(
            cache.begin_or_join(
                "c1",
                "sp_overflow",
                false,
                Some(mk_pending("sp_overflow".to_owned())),
            ),
            MemberSyncTicket::DeferredCap
        ));
        assert_eq!(cache.pending_resync_dropped(), 1);

        // Releasing `active` drains all dead WeakChannels entries without leaking the semaphore permit.
        active.finish(true, false);
        assert!(matches!(
            cache.begin_or_join("c1", "sp_overflow", false, None),
            MemberSyncTicket::Lead { .. }
        ));
    }

    #[tokio::test]
    async fn group_avatar_backfill_clear_cooldown_for_connections_batches_and_isolates() {
        let cache = GroupAvatarBackfillCache::with_config(
            Duration::from_secs(30),
            Duration::from_secs(600),
            2,
        );
        let rev_c1 = cache.revision("c1", "sp_shared");
        let rev_c3 = cache.revision("c3", "sp_shared");
        let rev_other = cache.revision("c1", "sp_other");

        assert!(cache.record_absent_if_unchanged("c1", "sp_shared", rev_c1));
        assert!(cache.record_absent_if_unchanged("c3", "sp_shared", rev_c3));
        assert!(cache.record_absent_if_unchanged("c1", "sp_other", rev_other));
        assert!(cache.is_suppressed("c1", "sp_shared"));

        let guard_c2 = cache
            .try_begin("c2", "sp_shared")
            .expect("c2 acquires in-flight slot");

        cache.clear_cooldown_for_connections(["c1", "c2"], "sp_shared");

        assert!(!cache.is_suppressed("c1", "sp_shared"));
        assert!(cache.has_changed_since("c1", "sp_shared", rev_c1));
        assert!(
            !cache.record_absent_if_unchanged("c1", "sp_shared", rev_c1),
            "stale pre-invalidation revision must not re-arm absent cooldown"
        );
        assert!(!cache.is_suppressed("c1", "sp_shared"));

        guard_c2.finish(AvatarBackfillOutcome::Absent);
        assert!(
            !cache.is_suppressed("c2", "sp_shared"),
            "invalidated in-flight avatar backfill must not re-arm absent cooldown"
        );

        assert!(cache.is_suppressed("c3", "sp_shared"));
        assert!(!cache.has_changed_since("c3", "sp_shared", rev_c3));
        assert!(cache.is_suppressed("c1", "sp_other"));
        assert!(!cache.has_changed_since("c1", "sp_other", rev_other));
    }
}
