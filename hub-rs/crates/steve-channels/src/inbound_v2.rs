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

use std::collections::BTreeMap;
use std::time::Duration;

use serde_json::{Value, json};
use steve_channel_api::{
    ActorOrigin, AuthState, ChannelErrorCode, CommandEvent, ContentBlock, ExternalBoundary,
    IdempotencyKey, IdentityKeyKind, InboundEnvelope, InboundEvent, InlineNode, InteractionAck,
    InteractionEvent, MemberRole, MembershipChangeKind, MembershipEvent, MentionTarget,
    MessageCreatedEvent, MessageDeletedEvent, MessageEditedEvent, NoticeCode, PrincipalKind,
    PrincipalRef, ReactionChangedEvent, ReactionOp, RemoteSpaceId, SpaceChangeKind,
    SpaceKind as V2SpaceKind, SpaceMetadata, SpaceUpdatedEvent, StreamGapEvent, SystemNoticeEvent,
    TurnTerminalStatus,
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
use crate::inbound::{ConnFacts, facts_system, identify_handle_as};
use crate::live_turn::{CloseBotTurnParams, HandledInteraction};
use crate::spaces::{self, Attention, Mode, NewSpace};
use crate::{ChannelResult, Channels, incoming_reactions, messages};

/// Maximum length accepted for `external_id` / `source_id` / `space_ext_id` in v2 ingress.
const MAX_V2_ID_LEN: usize = 500;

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
}

const fn event_kind_label(ev: &InboundEvent) -> &'static str {
    match ev {
        InboundEvent::MessageCreated(_) => "message_created",
        InboundEvent::MessageEdited(_) => "message_edited",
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
    let kind = event_kind_label(&env.payload);
    let result = dispatch_envelope(ch, ws, bound, env, call_timeout).await;
    let outcome = match &result {
        Ok(out) => out.metric_label(),
        Err(_) => "error",
    };
    metrics::counter!(
        "steve_channel_v2_inbound_events_total",
        "kind" => kind,
        "outcome" => outcome,
    )
    .increment(1);
    result
}

async fn dispatch_envelope(
    ch: &Channels,
    ws: &str,
    bound: &BoundDriver,
    env: InboundEnvelope,
    call_timeout: Duration,
) -> ChannelResult<InboundV2Outcome> {
    let conn = bound.connection_id();
    let now = ch.now();
    let event_id = env.event_id.as_str().to_owned();
    let occurred_at = env.occurred_at.as_i64();

    match env.payload {
        InboundEvent::MessageCreated(ev) => {
            handle_message_created(ch, ws, conn, bound, &event_id, ev, now, call_timeout).await
        }
        InboundEvent::MessageEdited(ev) => handle_message_edited(ch, ws, conn, ev),
        InboundEvent::MessageDeleted(ev) => handle_message_deleted(ch, ws, conn, ev),
        InboundEvent::ReactionChanged(ev) => {
            handle_reaction_changed(ch, ws, conn, bound, ev, occurred_at, now)
        }
        InboundEvent::ReadUpdated(_ev) => Ok(InboundV2Outcome::Ignored("read_updated")),
        InboundEvent::PinChanged(_ev) => Ok(InboundV2Outcome::Ignored("pin_changed")),
        InboundEvent::SpaceUpdated(ev) => {
            handle_space_updated(ch, ws, conn, bound, ev, now, call_timeout).await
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
            bound.update_auth_and_write_policy(ev.auth_state, ev.write_policy);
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
            Ok(InboundV2Outcome::AuthStateUpdated(ev.auth_state))
        }
        InboundEvent::CapabilitiesChanged(caps) => {
            bound.update_capabilities(caps.clone());
            ch.store()
                .write(|w| conn_v2::update_capabilities(w, ws, conn, &caps, now))?;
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

pub(crate) fn map_member_role(role: MemberRole) -> &'static str {
    match role {
        MemberRole::Owner => "owner",
        MemberRole::Admin => "admin",
        MemberRole::Member => "member",
        MemberRole::Guest => "guest",
        MemberRole::Bot => "bot",
    }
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

    msg.mine = ev.actor_origin.is_self_manual();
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
            muted: false,
            now,
            platform: facts.platform.as_deref(),
        },
    )?;
    Ok(space)
}

fn update_presentation_only(
    w: &mut steve_store::W<'_>,
    ws: &str,
    space_id: &str,
    meta: &SpaceMetadata,
    now: i64,
) -> ChannelResult<()> {
    let existing = space_v2::get_meta(w, space_id)?;
    let avatar_asset_id = crate::avatars::sanitize_avatar_asset_id(meta.avatar_asset_id.as_ref())
        .or_else(|| existing.as_ref().and_then(|p| p.avatar_asset_id.clone()));
    let native_url = meta
        .native_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or_else(|| existing.and_then(|p| p.native_url));
    space_v2::update_presentation_meta(
        w,
        ws,
        space_id,
        avatar_asset_id.as_deref(),
        native_url.as_deref(),
        now,
    )?;
    Ok(())
}

pub(crate) enum SpaceMetaFetch {
    Ok(Box<SpaceMetadata>),
    Unavailable,
    Unsupported,
    Mismatch,
    Timeout,
    Error,
}

/// Fetches space metadata via `get_space` whenever `audience` capability is usable, bounded by
/// `call_timeout`, recording structured telemetry and warnings on failure.
pub(crate) async fn fetch_space_metadata(
    bound: &BoundDriver,
    space_id: &RemoteSpaceId,
    source: &'static str,
    call_timeout: Duration,
) -> SpaceMetaFetch {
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
) -> ChannelResult<Option<(Option<EmptySpaceSnapshot>, SpaceMetadata)>> {
    enum Lookup {
        Skip,
        Fetch(Option<EmptySpaceSnapshot>),
    }

    let lookup = ch.store().read(|r| -> ChannelResult<Lookup> {
        let existing = spaces::find_as(r, ws, conn, space_id.as_str(), facts.platform.as_deref())?;
        let Some(sp) = existing else {
            return Ok(Lookup::Fetch(None));
        };
        if !sp.name.trim().is_empty()
            || spaces::settings(r, &sp.id).is_ok_and(|s| s.attention == Attention::Blocked)
        {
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

    let Lookup::Fetch(snap) = lookup else {
        return Ok(None);
    };

    match fetch_space_metadata(bound, space_id, source, call_timeout).await {
        SpaceMetaFetch::Ok(meta) => Ok(Some((snap, *meta))),
        SpaceMetaFetch::Unavailable
        | SpaceMetaFetch::Unsupported
        | SpaceMetaFetch::Mismatch
        | SpaceMetaFetch::Timeout
        | SpaceMetaFetch::Error => Ok(None),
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
) -> ChannelResult<()> {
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
    Ok(())
}

async fn run_member_sync_v2(
    ch: &Channels,
    ws: &str,
    conn: &str,
    bound: &BoundDriver,
    space_ext: &str,
    source: &'static str,
    call_timeout: Duration,
) {
    if !bound
        .effective_hello()
        .capabilities
        .audience
        .spec()
        .is_some_and(|a| a.can_list_members)
    {
        return;
    }
    match ch
        .sync_space_members_v2_with_timeout(ws, conn, space_ext, call_timeout)
        .await
    {
        Ok(true) => {}
        Ok(false) => {
            tracing::warn!(
                conn,
                space = space_ext,
                source,
                "channel.v2 member sync did not complete"
            );
            metrics::counter!(
                "steve_channel_v2_member_sync_failures_total",
                "source" => source,
                "reason" => "incomplete",
            )
            .increment(1);
        }
        Err(err) => {
            tracing::warn!(
                conn,
                space = space_ext,
                source,
                "channel.v2 member sync failed: {err}"
            );
            metrics::counter!(
                "steve_channel_v2_member_sync_failures_total",
                "source" => source,
                "reason" => "error",
            )
            .increment(1);
        }
    }
}

async fn handle_space_updated(
    ch: &Channels,
    ws: &str,
    conn: &str,
    bound: &BoundDriver,
    ev: SpaceUpdatedEvent,
    now: i64,
    call_timeout: Duration,
) -> ChannelResult<InboundV2Outcome> {
    let ext = ev.space_id.as_str();
    if ext.is_empty() || ext.len() > MAX_V2_ID_LEN {
        return Err(ApiError::invalid("space_id"));
    }

    match ev.change {
        SpaceChangeKind::Left | SpaceChangeKind::Archived => {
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
            let Some(change) = change else {
                return Ok(InboundV2Outcome::Ignored("unknown_space_left"));
            };
            if let Some(meta) = ev.metadata.as_ref() {
                let space_id = change.space_id.clone();
                ch.store()
                    .write(|w| update_presentation_only(w, ws, &space_id, meta, now))?;
            }
            return Ok(InboundV2Outcome::SpaceSynced {
                space_id: change.space_id,
            });
        }
        SpaceChangeKind::Joined => {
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
                            w, ws, &space_id, meta, false, None, now,
                        )
                    })?;
                }
                run_member_sync_v2(ch, ws, conn, bound, ext, "space_joined", call_timeout).await;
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
    let space_id = ch.store().write(|w| -> ChannelResult<String> {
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
        if matches!(ev.change, SpaceChangeKind::Unarchived) {
            registration::set_state(w, &space.id, registration::State::Active, now)?;
        }
        if let Some(meta) = ev.metadata.as_ref() {
            match ev.change {
                SpaceChangeKind::Renamed | SpaceChangeKind::AvatarChanged => {
                    // Presentation-only updates MUST NEVER refresh `membership_verified_conn` or
                    // `membership_verified_at` (prevents TTL resurrection on rename/avatar change).
                    if !meta.name.trim().is_empty() {
                        registration::rename_only(w, &space.id, meta.name.trim(), now)?;
                    }
                    update_presentation_only(w, ws, &space.id, meta, now)?;
                    // Fail-closed escalation if the update reports external members.
                    if meta.external_boundary == ExternalBoundary::HasExternal {
                        crate::avatars::sync_space_v2_metadata(
                            w, ws, &space.id, meta, false, None, now,
                        )?;
                    }
                }
                _ => {
                    // Metadata/boundary/unarchive updates invalidate verification until full
                    // paginated member sync re-verifies completeness (`members_complete = false`,
                    // `verified_conn = None`).
                    if !meta.name.trim().is_empty() {
                        registration::describe(
                            w,
                            &space.id,
                            meta.name.trim(),
                            meta.member_count
                                .and_then(|c| i64::try_from(c).ok())
                                .unwrap_or(space.member_count),
                            meta.bot_member_count.map(i64::from),
                            meta.external_boundary == ExternalBoundary::HasExternal,
                            None,
                            now,
                        )?;
                    }
                    let mut invalidated = meta.clone();
                    invalidated.human_member_count = None;
                    if invalidated.external_boundary != ExternalBoundary::HasExternal {
                        invalidated.external_boundary = ExternalBoundary::Unknown;
                    }
                    crate::avatars::sync_space_v2_metadata(
                        w,
                        ws,
                        &space.id,
                        &invalidated,
                        false,
                        None,
                        now,
                    )?;
                }
            }
        } else if !matches!(
            ev.change,
            SpaceChangeKind::Renamed | SpaceChangeKind::AvatarChanged
        ) {
            // Even when `ev.metadata` is omitted, boundary/metadata/unarchive updates MUST
            // invalidate verification fail-closed BEFORE attempting a follow-up member sync.
            registration::clear_membership_verified(w, &space.id, now)?;
        }
        Ok(space.id)
    })?;

    if matches!(
        ev.change,
        SpaceChangeKind::Unarchived
            | SpaceChangeKind::ExternalBoundaryChanged
            | SpaceChangeKind::MetadataChanged
    ) {
        run_member_sync_v2(ch, ws, conn, bound, ext, "space_updated", call_timeout).await;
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

    if let Some((snap, meta)) = prefetch_space_metadata(
        ch,
        ws,
        conn,
        bound,
        &facts,
        &ev.locator.space_id,
        "message_created",
        call_timeout,
    )
    .await?
    {
        msg.space_kind = Some(map_space_kind(meta.kind));
        let trimmed = meta.name.trim();
        if !trimmed.is_empty() {
            msg.space_name = Some(trimmed.to_owned());
        }
        if let Some(snap) = snap {
            ch.store().write(|w| {
                apply_empty_space_metadata(w, ws, conn, &snap, &meta, "message_created", now)
            })?;
        }
    }

    // Persist Layer 1 v2 fields (`content_json`, `reply_to_message_id`, `actor_origin`) and any
    // `deleted` tombstone BEFORE rule evaluation / responder execution so rules always see
    // structured v2 metadata and deleted inbound messages never trigger rules.
    let mut inbound = ch.on_inbound(ws, conn, msg).await?;

    if !inbound.blocked && !inbound.message_id.is_empty() && !inbound.duplicate {
        let space_id = inbound.space_id.clone();
        let msg_id = inbound.message_id.clone();
        let content = ev.content;
        let actor_origin = ev.actor_origin;
        let reply_to = ev.reply_to;
        let deleted = ev.deleted;
        let locator = ev.locator;
        ch.store().write(|w| -> ChannelResult<()> {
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
            Ok(())
        })?;
    }

    // Owner takeover: manual owner message cancels active Bot live turns on this space.
    if is_self_manual && !inbound.space_id.is_empty() {
        cancel_and_close_space_turns(ch, Some(conn), &inbound.space_id, now).await;
    }

    if !is_pre_deleted {
        if inbound.duplicate {
            if !inbound.blocked
                && !inbound.message_id.is_empty()
                && inbound.next != crate::Next::Record(crate::inbound::LABEL_ECHO)
            {
                inbound.response = ch.on_command(ws, conn, &inbound).await?;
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
            let needs_member_sync = ch
                .store()
                .read(|r| space_v2::get_meta(r, &inbound.space_id))
                .ok()
                .flatten()
                .is_none_or(|m| !m.members_complete);
            if needs_member_sync {
                run_member_sync_v2(
                    ch,
                    ws,
                    conn,
                    bound,
                    space_ext,
                    "message_created",
                    call_timeout,
                )
                .await;
            }
            let r = ch.respond(ws, conn, &inbound).await?;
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
) -> ChannelResult<InboundV2Outcome> {
    let space_ext = ev.space_id.as_str();
    if space_ext.is_empty() || space_ext.len() > MAX_V2_ID_LEN {
        return Err(ApiError::invalid("space_id"));
    }
    let facts = ch.facts(ws, conn)?;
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
    let ext_id = format!("sys:{event_id}");
    let created = if occurred_at > 0 { occurred_at } else { now };
    let empty_arr = json!([]);

    let outcome = ch.store().write(|w| -> ChannelResult<InboundV2Outcome> {
        let system_id = facts_system(w, &facts.account_id)?;
        if let Some((Some(snap), meta)) = prefetched.as_ref() {
            apply_empty_space_metadata(w, ws, conn, snap, meta, "system_notice", now)?;
        }
        let space = ensure_space_row(
            w,
            ws,
            conn,
            &facts,
            &system_id,
            space_ext,
            prefetched.as_ref().map(|(_, m)| m),
            now,
        )?;
        let bit = steve_store::channel_spaces::identity_bit(w, &space.id, conn)?;
        let inserted = ingress::insert(
            w,
            &ingress::NewInbound {
                ws,
                space_id: &space.id,
                external_id: &ext_id,
                thread_key: ev.thread_id.as_ref().map(|t| t.as_str()),
                reply_to: None,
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
    Ok(outcome)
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

    let realm = bound.hello().realm;
    let (space_id, matched) = ch
        .store()
        .write(|w| -> ChannelResult<(Option<String>, bool)> {
            let system_id = facts_system(w, &facts.account_id)?;
            let actor_handle = principal_to_handle(&system_id, realm.as_str(), &ev.actor);
            let source_label = format!("channel:{}", facts.adapter);
            let actor = identify_handle_as(
                w,
                ws,
                conn,
                &facts.created_by,
                &actor_handle,
                ev.actor.display_name.as_deref(),
                &source_label,
                actor_is_bot,
            )
            .ok_or_else(|| ApiError::invalid("reaction_actor"))?;

            let space = spaces::find_as(w, ws, conn, space_ext, facts.platform.as_deref())?;
            let target_id = match &space {
                Some(sp) => msg_v2::resolve_locator(w, conn, &sp.id, &ev.target)?,
                None => rx_repo::resolve_target(w, ws, conn, space_ext, msg_ext, msg_src)?,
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
                    actor_account_id: &actor.account_id,
                    emoji: &ev.emoji,
                    origin: origin.code(),
                    removed,
                    at,
                    time_source: time_source.code(),
                    revision: None,
                },
            )?;
            if let Some(id) = target_id {
                let _ = incoming_reactions::supersede(w, ws, &id)?;
                let sp_id = steve_store::channel_message_repo::space_of(w, ws, &id)?
                    .or_else(|| space.map(|s| s.id));
                if let Some(ref sp) = sp_id {
                    steve_store::channel_message_repo::emit(w, ws, sp, &id);
                }
                Ok((sp_id, true))
            } else {
                Ok((space.map(|s| s.id), false))
            }
        })?;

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
                        role: map_member_role(m.role).to_owned(),
                        external: sender.external,
                    }
                })
                .collect();
            ch.on_space_event(
                ws,
                conn,
                SpaceEvent::MembersAdded {
                    space_ext_id: space_ext.to_owned(),
                    members,
                    has_external,
                },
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
            ch.on_space_event(
                ws,
                conn,
                SpaceEvent::MembersRemoved {
                    space_ext_id: space_ext.to_owned(),
                    members: handles,
                    has_external,
                },
            )
            .await?
            .map(|c| c.space_id)
        }
        MembershipChangeKind::RoleChanged => {
            ch.store().read(|r| -> ChannelResult<Option<String>> {
                Ok(
                    spaces::find_as(r, ws, conn, space_ext, facts.platform.as_deref())?
                        .map(|s| s.id),
                )
            })?
        }
    };

    let Some(space_id) = space_id else {
        return Ok(InboundV2Outcome::Ignored("membership_unknown_space"));
    };

    // Any membership change invalidates prior `members_complete`, `human_member_count`, and
    // `membership_verified_*` fail-closed (never refreshing `verified_conn` from stale state).
    ch.store().write(|w| -> ChannelResult<()> {
        let prev = space_v2::get_meta(w, &space_id)?;
        let boundary = if ev.external_boundary == Some(ExternalBoundary::HasExternal)
            || prev
                .as_ref()
                .is_some_and(|p| p.external_boundary == ExternalBoundary::HasExternal)
            || ev.members.iter().any(|m| {
                m.principal.is_external || m.principal.kind == PrincipalKind::ExternalGuest
            }) {
            ExternalBoundary::HasExternal
        } else {
            ExternalBoundary::Unknown
        };
        space_v2::update_meta(
            w,
            ws,
            &space_id,
            &space_v2::SpaceV2MetaUpdate {
                avatar_asset_id: prev.as_ref().and_then(|p| p.avatar_asset_id.as_deref()),
                native_url: prev.as_ref().and_then(|p| p.native_url.as_deref()),
                external_boundary: boundary,
                members_complete: false,
                member_count: ev.member_count.and_then(|v| u32::try_from(v).ok()),
                human_member_count: None,
                bot_member_count: None,
                verified_conn: None,
            },
            now,
        )?;
        Ok(())
    })?;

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
}
