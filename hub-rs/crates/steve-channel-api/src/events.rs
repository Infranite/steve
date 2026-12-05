//! Unified inbound event model, space/member audience facts, and echo attribution for
//! `channel.v2`.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use super::capabilities::{AuthState, ChannelCapabilities, WritePolicy};
use super::content::{EmojiRef, MessageContent};
use super::ids::{
    ActionId, AssetId, EventId, IdempotencyKey, InteractionId, MessageLocator, PrincipalId,
    PrincipalRef, ReactionId, RemoteSpaceId, SyncCursor, ThreadId, TimestampMs,
};

/// Provenance of who initiated a message, edit, delete, reaction, read, or pin action.
///
/// Critical in `DelegatedUser` mode so the Hub distinguishes manual human actions (which cancel
/// drafts and yield control) from echoes of Steve's own plugin-sent writes.
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ActorOrigin {
    /// Another person or bot.
    Peer,
    /// The account owner acted directly in the native IM client.
    SelfManual,
    /// Echo of a write performed by Steve through this plugin.
    SelfViaPlugin {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        idempotency_key: Option<IdempotencyKey>,
    },
    /// Platform-generated system event.
    System,
    /// Could not be proven; Hub treats fail-safe (never triggers automation).
    Unknown,
}

impl ActorOrigin {
    /// True when the action is provably an echo of Steve's own write via this plugin.
    pub fn is_plugin_echo(&self) -> bool {
        matches!(self, Self::SelfViaPlugin { .. })
    }

    /// True when the action is provably a manual human action by the connected account owner.
    pub fn is_self_manual(&self) -> bool {
        matches!(self, Self::SelfManual)
    }
}

/// Kind of conversation container reported by the platform.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum SpaceKind {
    /// Private self-chat / saved messages / file transfer assistant (owner only).
    SelfNote,
    /// 1:1 direct message with another principal.
    Direct,
    /// Multi-member group chat.
    Group,
    /// Broadcast or topic channel.
    Channel,
    /// Topic-first forum space.
    Forum,
}

/// Whether a space includes external/cross-organization participants.
///
/// Hub treats `HasExternal` and `Unknown` fail-closed during disclosure checks.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Default, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum ExternalBoundary {
    InternalOnly,
    HasExternal,
    #[default]
    Unknown,
}

/// Structured metadata and audience facts for one conversation space.
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct SpaceMetadata {
    pub space_id: RemoteSpaceId,
    pub kind: SpaceKind,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub topic: Option<String>,
    /// Direct public HTTPS avatar URL, when the upstream platform serves a cookie-free URL.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub avatar_url: Option<String>,
    /// Opaque media asset id resolved via `media.download`, when the space's avatar requires
    /// authenticated proxy download through the plugin/gateway.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub avatar_asset_id: Option<AssetId>,
    /// Total participant count (`human + bot`), when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(type = "number | null"))]
    pub member_count: Option<u64>,
    /// Count of human participants, when the platform reports humans separately from bots so
    /// owner-only audience checks can distinguish "owner + bot" from "owner + colleague".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub human_member_count: Option<u32>,
    /// Count of bot/app participants, when reported separately by the platform.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bot_member_count: Option<u32>,
    #[serde(default)]
    pub external_boundary: ExternalBoundary,
    /// Canonical cross-connection space identifier when multiple connections share a space.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shared_space_key: Option<String>,
    #[serde(default)]
    pub archived: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native_url: Option<String>,
}

/// Role of a member inside a space.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum MemberRole {
    Owner,
    Admin,
    Member,
    Guest,
    Bot,
}

/// One participant in a space's member roster.
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct SpaceMember {
    pub principal: PrincipalRef,
    pub role: MemberRole,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub joined_at: Option<TimestampMs>,
}

/// Reaction mutation direction.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum ReactionOp {
    Add,
    Remove,
}

/// Reason a message was deleted or recalled.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Default, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum DeleteReason {
    RecalledBySender,
    RemovedByModerator,
    Expired,
    #[default]
    Unknown,
}

/// Snapshot of one reaction bucket attached to a historical or fetched message.
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct MessageReactionSummary {
    pub emoji: EmojiRef,
    pub count: u32,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reactors: Vec<PrincipalId>,
    /// Optional resolved actor profiles for `reactors` (display names, avatars, cross-app keys)
    /// carried on historical/fetched snapshots so cold reactors persist readable names.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reactor_profiles: Vec<PrincipalRef>,
    #[serde(default)]
    pub includes_self: bool,
}

/// Deletion tombstone attached to a fetched/historical message that was recalled or removed.
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct MessageDeletedInfo {
    pub deleted_at: TimestampMs,
    #[serde(default)]
    pub reason: DeleteReason,
}

/// New message created in a space or thread (also returned by `messages.get` / `messages.history`).
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct MessageCreatedEvent {
    pub locator: MessageLocator,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread_id: Option<ThreadId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub root_locator: Option<MessageLocator>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_to: Option<MessageLocator>,
    pub sender: PrincipalRef,
    pub actor_origin: ActorOrigin,
    pub content: MessageContent,
    pub created_at: TimestampMs,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub edited_at: Option<TimestampMs>,
    #[serde(default)]
    pub mentions_self: bool,
    #[serde(default)]
    pub is_backfill: bool,
    /// Existing reactions on this message when read via `messages.get` / `messages.history`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reactions: Vec<MessageReactionSummary>,
    /// Deletion state when a fetched/historical message has already been recalled or deleted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deleted: Option<MessageDeletedInfo>,
}

impl MessageCreatedEvent {
    /// Single source of truth for the space containing this message (`locator.space_id`).
    pub fn space_id(&self) -> &RemoteSpaceId {
        &self.locator.space_id
    }
}

/// An existing message's content was edited.
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct MessageEditedEvent {
    pub target: MessageLocator,
    pub edited_at: TimestampMs,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub editor: Option<PrincipalRef>,
    pub actor_origin: ActorOrigin,
    pub new_content: MessageContent,
}

/// An existing message's rendered content changed without constituting a user edit
/// (for example interactive card updates or streaming chunk snapshots).
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct MessageContentUpdatedEvent {
    pub target: MessageLocator,
    pub updated_at: TimestampMs,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actor: Option<PrincipalRef>,
    pub actor_origin: ActorOrigin,
    pub new_content: MessageContent,
}

impl MessageContentUpdatedEvent {
    /// Converts a non-edit content refresh into a legacy [`MessageEditedEvent`] for Hubs that
    /// have not negotiated [`MessageContentUpdatedEvent`] support.
    pub fn into_message_edited(self) -> MessageEditedEvent {
        MessageEditedEvent {
            target: self.target,
            edited_at: self.updated_at,
            revision: self.revision,
            editor: self.actor,
            actor_origin: self.actor_origin,
            new_content: self.new_content,
        }
    }
}

/// An existing message was recalled or deleted.
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct MessageDeletedEvent {
    pub target: MessageLocator,
    pub deleted_at: TimestampMs,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actor: Option<PrincipalRef>,
    pub actor_origin: ActorOrigin,
    #[serde(default)]
    pub reason: DeleteReason,
}

/// An emoji reaction was added to or removed from a message.
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct ReactionChangedEvent {
    pub target: MessageLocator,
    pub actor: PrincipalRef,
    pub actor_origin: ActorOrigin,
    pub emoji: EmojiRef,
    pub op: ReactionOp,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reaction_id: Option<ReactionId>,
}

/// Read watermark or unread count changed for a space/thread.
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct ReadUpdatedEvent {
    pub space_id: RemoteSpaceId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread_id: Option<ThreadId>,
    pub actor: PrincipalRef,
    pub actor_origin: ActorOrigin,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub up_to_locator: Option<MessageLocator>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub up_to_at: Option<TimestampMs>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(type = "number | null"))]
    pub unread_count: Option<u64>,
}

/// A message was pinned or unpinned.
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct PinChangedEvent {
    pub target: MessageLocator,
    pub pinned: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actor: Option<PrincipalRef>,
    pub actor_origin: ActorOrigin,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum SpaceChangeKind {
    Joined,
    Left,
    Archived,
    Unarchived,
    Renamed,
    AvatarChanged,
    ExternalBoundaryChanged,
    MetadataChanged,
}

/// Space lifecycle or metadata change.
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct SpaceUpdatedEvent {
    pub space_id: RemoteSpaceId,
    pub change: SpaceChangeKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata: Option<SpaceMetadata>,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum MembershipChangeKind {
    Added,
    Removed,
    RoleChanged,
}

/// Space membership roster change.
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct MembershipEvent {
    pub space_id: RemoteSpaceId,
    pub change: MembershipChangeKind,
    pub members: Vec<SpaceMember>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external_boundary: Option<ExternalBoundary>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(type = "number | null"))]
    pub member_count: Option<u64>,
}

/// Thread metadata update (title, archive state, reply count).
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct ThreadUpdatedEvent {
    pub space_id: RemoteSpaceId,
    pub thread_id: ThreadId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub archived: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(type = "number | null"))]
    pub reply_count: Option<u64>,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Default, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum SystemNoticeKind {
    MemberJoined,
    MemberLeft,
    SpaceRenamed,
    PinNotice,
    Announcement,
    CallActivity,
    #[default]
    Other,
}

/// System timeline notice that does not map solely to a structured metadata event.
///
/// MUST NEVER masquerade as a bot chat message (`MessageCreated`).
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct SystemNoticeEvent {
    pub space_id: RemoteSpaceId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread_id: Option<ThreadId>,
    pub notice_kind: SystemNoticeKind,
    pub content: MessageContent,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actor: Option<PrincipalRef>,
}

/// Card button or select menu callback requiring fast `InteractionAck`.
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct InteractionEvent {
    pub interaction_id: InteractionId,
    pub deadline_ms: u32,
    pub space_id: RemoteSpaceId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread_id: Option<ThreadId>,
    pub target: MessageLocator,
    pub actor: PrincipalRef,
    pub action_id: ActionId,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub values: BTreeMap<String, String>,
}

/// Slash command or bot menu invocation.
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct CommandEvent {
    pub interaction_id: InteractionId,
    pub deadline_ms: u32,
    pub space_id: RemoteSpaceId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread_id: Option<ThreadId>,
    pub actor: PrincipalRef,
    pub command: String,
    pub raw_args: String,
}

/// Ephemeral typing signal (`InboundEnvelope.cursor` is `None`).
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct TypingEvent {
    pub space_id: RemoteSpaceId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread_id: Option<ThreadId>,
    pub actor: PrincipalRef,
    pub expires_in_ms: u32,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum StreamGapReason {
    UpstreamReconnect,
    BufferOverflow,
    CursorExpired,
    PermissionChanged,
}

/// Which spaces may have missed live events during a stream gap.
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum GapScope {
    All,
    List { spaces: Vec<RemoteSpaceId> },
}

/// Explicit loss signal instructing the Hub to run backfill over `[from_ms, to_ms)`.
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct StreamGapEvent {
    pub reason: StreamGapReason,
    pub affected_spaces: GapScope,
    pub from_ms: TimestampMs,
    pub to_ms: TimestampMs,
}

/// Auth or write-policy state transition pushed by the plugin.
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct AuthStateEvent {
    pub auth_state: AuthState,
    pub write_policy: WritePolicy,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason_code: Option<String>,
}

/// Unified inbound event union across lifecycle, audience, interactivity, and ops.
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(tag = "type", content = "data", rename_all = "snake_case")]
pub enum InboundEvent {
    // 1. Message lifecycle
    MessageCreated(MessageCreatedEvent),
    MessageEdited(MessageEditedEvent),
    MessageContentUpdated(MessageContentUpdatedEvent),
    MessageDeleted(MessageDeletedEvent),
    ReactionChanged(ReactionChangedEvent),
    ReadUpdated(ReadUpdatedEvent),
    PinChanged(PinChangedEvent),

    // 2. Space, thread, and membership facts
    SpaceUpdated(SpaceUpdatedEvent),
    MembershipChanged(MembershipEvent),
    ThreadUpdated(ThreadUpdatedEvent),
    SystemNotice(SystemNoticeEvent),

    // 3. Interactive callbacks and commands
    InteractionTriggered(InteractionEvent),
    CommandInvoked(CommandEvent),

    // 4. Signals, gaps, and operational state
    Typing(TypingEvent),
    StreamGap(StreamGapEvent),
    AuthStateChanged(AuthStateEvent),
    CapabilitiesChanged(ChannelCapabilities),
}

/// Delivery envelope wrapping one [`InboundEvent`] with deduplication ID, optional resumable
/// cursor, and timing metadata.
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct InboundEnvelope {
    pub event_id: EventId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<SyncCursor>,
    pub occurred_at: TimestampMs,
    pub time_precision_ms: u32,
    pub received_at: TimestampMs,
    pub payload: InboundEvent,
}
