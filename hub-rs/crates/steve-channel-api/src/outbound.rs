//! Orthogonal outbound targets, write/read requests, receipts, interaction acks, media transfer,
//! multi-profile dispatch, startup bootstrap, and operational health contracts for `channel.v2`.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use steve_types::RawJson;

use super::capabilities::{
    AccountMode, AuthState, CapabilityKey, DepartmentRef, OrgMemberProfile, TenantInfo, WritePolicy,
};
use super::content::{EmojiRef, MediaKind, MessageContent, SemanticCard};
use super::error::ChannelError;
use super::events::{InboundEnvelope, MessageCreatedEvent, ReactionOp, SpaceMember, SpaceMetadata};
use super::ids::{
    AssetId, DepartmentId, ForwardExpandRef, IdempotencyKey, MessageLocator, PrincipalId,
    PrincipalRef, ReactionId, RealmId, RemoteSpaceId, SubscriptionId, SyncCursor, ThreadId,
    TimestampMs, is_valid_code_id, is_valid_opaque_id,
};
use super::{MAX_DEPT_CHAIN_DEPTH, MAX_TENANT_NAME_BYTES};

/// Environment variable pointing a managed local plugin to its private Unix Domain Socket path.
pub const STEVE_PLUGIN_SOCK_ENV: &str = "STEVE_PLUGIN_SOCK";

/// Environment variable pointing a managed local plugin to its persistent private data directory.
pub const STEVE_PLUGIN_DATA_ENV: &str = "STEVE_PLUGIN_DATA";

/// First-line JSON bootstrap frame delivered by the Hub over `stdin` right after spawning a
/// managed local plugin so secrets never touch plaintext files on disk (`protocol.rs` §1.1).
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct StartupBootstrap {
    pub protocol_version: u32,
    pub socket_path: String,
    pub data_dir: String,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub config: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub secrets: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub enabled_capabilities: Vec<CapabilityKey>,
}

/// Thread placement intent — strictly orthogonal to [`OutboundTarget::reply_to`].
#[derive(Clone, PartialEq, Eq, Debug, Default, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ThreadTarget {
    /// Post directly in the space's main timeline.
    #[default]
    MainTimeline,
    /// Append inside an existing thread.
    Existing { thread_id: ThreadId },
    /// Start a new thread anchored at an existing message.
    StartFromMessage { locator: MessageLocator },
    /// Create a standalone topic in a forum or topic-first space.
    CreateTopic { title: String },
}

/// Complete outbound placement specification.
///
/// `thread` (which thread/topic stream to land in) and `reply_to` (which specific message to quote
/// or reply to) are independent fields so a message can land inside an existing thread while
/// quoting a specific child message inside that thread.
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct OutboundTarget {
    pub space_id: RemoteSpaceId,
    #[serde(default)]
    pub thread: ThreadTarget,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_to: Option<MessageLocator>,
    #[serde(default)]
    pub broadcast_to_space: bool,
}

impl OutboundTarget {
    pub fn main_timeline(space_id: impl Into<RemoteSpaceId>) -> Self {
        Self {
            space_id: space_id.into(),
            thread: ThreadTarget::MainTimeline,
            reply_to: None,
            broadcast_to_space: false,
        }
    }

    pub fn in_thread(space_id: impl Into<RemoteSpaceId>, thread_id: impl Into<ThreadId>) -> Self {
        Self {
            space_id: space_id.into(),
            thread: ThreadTarget::Existing {
                thread_id: thread_id.into(),
            },
            reply_to: None,
            broadcast_to_space: false,
        }
    }

    pub fn with_reply_to(mut self, locator: MessageLocator) -> Self {
        self.reply_to = Some(locator);
        self
    }

    pub fn with_broadcast(mut self, broadcast: bool) -> Self {
        self.broadcast_to_space = broadcast;
        self
    }
}

/// Request to send a new message (`messages.send`).
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct SendMessageReq {
    pub idempotency_key: IdempotencyKey,
    pub expected_sender: PrincipalId,
    pub expected_mode: AccountMode,
    pub target: OutboundTarget,
    pub content: MessageContent,
    #[serde(default)]
    pub silent: bool,
    #[serde(default)]
    pub suppress_link_previews: bool,
}

/// Request to edit an already-sent message or card in place (`messages.edit`).
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct EditMessageReq {
    pub idempotency_key: IdempotencyKey,
    pub expected_sender: PrincipalId,
    pub expected_mode: AccountMode,
    pub target: MessageLocator,
    pub content: MessageContent,
}

/// Request to recall or delete a sent message (`messages.delete`).
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct DeleteMessageReq {
    pub idempotency_key: IdempotencyKey,
    pub expected_sender: PrincipalId,
    pub expected_mode: AccountMode,
    pub target: MessageLocator,
}

/// Hub-level semantic reaction intents mapped by each plugin to the closest platform emoji.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum SemanticReaction {
    Ack,
    Done,
    Failed,
}

impl SemanticReaction {
    pub const fn default_unicode(self) -> &'static str {
        match self {
            Self::Ack => "👀",
            Self::Done => "✅",
            Self::Failed => "❌",
        }
    }
}

/// Either a semantic Hub reaction or an explicit Unicode/custom emoji.
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ReactionValue {
    Semantic { semantic: SemanticReaction },
    Emoji { emoji: EmojiRef },
}

/// Request to add or remove a reaction on a message (`reactions.mutate`).
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct ReactionReq {
    pub idempotency_key: IdempotencyKey,
    pub expected_sender: PrincipalId,
    pub expected_mode: AccountMode,
    pub target: MessageLocator,
    pub op: ReactionOp,
    pub reaction: ReactionValue,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reaction_id: Option<ReactionId>,
}

/// Request to write a read watermark back to the native platform (`messages.mark_read`).
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct MarkReadReq {
    pub expected_sender: PrincipalId,
    pub expected_mode: AccountMode,
    pub space_id: RemoteSpaceId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread_id: Option<ThreadId>,
    pub up_to: MessageLocator,
}

/// Request to emit a best-effort typing indicator (`signals.typing`).
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct TypingReq {
    pub expected_sender: PrincipalId,
    pub expected_mode: AccountMode,
    pub space_id: RemoteSpaceId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread_id: Option<ThreadId>,
}

/// Request to open or resolve a 1:1 direct space with a peer (`spaces.open_direct`).
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct OpenDirectSpaceReq {
    pub expected_sender: PrincipalId,
    pub expected_mode: AccountMode,
    pub peer: PrincipalId,
}

/// Explicit typed code indicating any platform degradation applied while fulfilling a write.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum DegradationCode {
    ThreadFellBackToReplyQuote,
    ReplyQuoteDegradedToPrefix,
    CardDegradedToRichText,
    RichTextDegradedToPlain,
    MentionDegradedToText,
    AttachmentDegradedToLink,
    BroadcastIgnored,
}

/// Durable receipt returned by `messages.send`.
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct MessageReceipt {
    pub locator: MessageLocator,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread_id: Option<ThreadId>,
    pub sent_at: TimestampMs,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native_url: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub degradations: Vec<DegradationCode>,
}

/// Receipt returned by `messages.edit`.
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct EditReceipt {
    pub locator: MessageLocator,
    pub edited_at: TimestampMs,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<u32>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub degradations: Vec<DegradationCode>,
}

/// Receipt returned when adding a reaction.
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct ReactionReceipt {
    pub reaction_id: ReactionId,
}

/// Machine-readable notice code for fast interactive callback acknowledgements (localized at UI
/// edge, never raw prose in core).
#[derive(Clone, PartialEq, Eq, Hash, Debug, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum NoticeCode {
    ActionAccepted,
    ActionInProgress,
    ActionCompleted,
    ActionCancelled,
    ActionUnauthorized,
    ActionExpired,
    Custom(String),
}

/// Two-phase fast acknowledgement for an [`super::InteractionEvent`] or [`super::CommandEvent`].
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum InteractionAck {
    AcceptedSilent,
    Toast {
        code: NoticeCode,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        params: BTreeMap<String, String>,
    },
    UpdateCard {
        card: SemanticCard,
    },
    Deferred {
        loading_code: NoticeCode,
    },
}

// ---------------------------------------------------------------------------------------------
// Stream subscription, directory, history, media, multi-profile, and ops contracts.

/// Starting position for `changes.subscribe`.
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SubscribeFrom {
    Now,
    Resume { cursor: SyncCursor },
}

#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct SubscribeReq {
    pub from: SubscribeFrom,
}

#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct SubscribeRes {
    pub subscription: SubscriptionId,
    pub watermark_ms: TimestampMs,
    pub resumed: bool,
    pub next_seq: u64,
}

#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct AckBatchReq {
    pub subscription: SubscriptionId,
    pub seq: u64,
}

/// One sequenced batch pushed over a subscription (`changes.batch`).
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct InboundBatch {
    pub subscription: SubscriptionId,
    pub seq: u64,
    pub cursor: SyncCursor,
    pub events: Vec<InboundEnvelope>,
}

#[derive(Clone, PartialEq, Eq, Debug, Default, Serialize, Deserialize)]
pub struct SpaceListReq {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub page_token: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
}

#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct SpaceListPage {
    pub spaces: Vec<SpaceMetadata>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_page_token: Option<String>,
}

#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct MemberListReq {
    pub space_id: RemoteSpaceId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub page_token: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
}

#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct MemberListPage {
    pub members: Vec<SpaceMember>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_page_token: Option<String>,
    /// Authoritative roster completeness flag (`chat_members.v1` semantics): intermediate pages
    /// carrying `next_page_token: Some(...)` report `complete: false`; the terminal page
    /// (`next_page_token: None`) reports `complete: true` only when the platform returned the
    /// complete authoritative roster across all pages.
    pub complete: bool,
}

#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct ProfileLookupReq {
    pub principals: Vec<PrincipalId>,
}

#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct MissingScopeNotice {
    pub scope_code: String,
    pub purpose_code: String,
}

#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct ProfileLookupRes {
    pub principals: Vec<Option<PrincipalRef>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub missing_scopes: Vec<MissingScopeNotice>,
}

#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct GetMessagesReq {
    pub locators: Vec<MessageLocator>,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HistoryOrder {
    #[default]
    Asc,
    Desc,
}

#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct HistoryReq {
    pub space_id: RemoteSpaceId,
    pub from_ms: TimestampMs,
    pub to_ms: TimestampMs,
    pub limit: u32,
    #[serde(default)]
    pub order: HistoryOrder,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub page_token: Option<String>,
}

#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct ThreadHistoryReq {
    pub space_id: RemoteSpaceId,
    pub thread_id: ThreadId,
    pub limit: u32,
    #[serde(default)]
    pub order: HistoryOrder,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub page_token: Option<String>,
}

#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct HistoryPage {
    pub messages: Vec<MessageCreatedEvent>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_page_token: Option<String>,
    /// False if retention limits or missing scopes prevented returning the entire range.
    pub complete: bool,
}

#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct ExpandForwardReq {
    pub locator: MessageLocator,
    pub expand_ref: ForwardExpandRef,
}

#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct SearchReq {
    pub query: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub space_id: Option<RemoteSpaceId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sender: Option<PrincipalId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_ms: Option<TimestampMs>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to_ms: Option<TimestampMs>,
    pub limit: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub page_token: Option<String>,
}

#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct MediaDownloadReq {
    pub locator: MessageLocator,
    pub asset_id: AssetId,
    pub max_bytes: u64,
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct MediaPayload {
    pub bytes: Vec<u8>,
    pub mime: String,
    pub sha256_hex: String,
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct MediaUploadReq {
    pub expected_sender: PrincipalId,
    pub expected_mode: AccountMode,
    pub kind: MediaKind,
    pub name: Option<String>,
    pub mime: String,
    pub bytes: Vec<u8>,
}

#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct MediaUploadRes {
    pub asset_id: AssetId,
    pub sha256_hex: String,
    pub size_bytes: u64,
}

/// Request to invoke a non-IM profile declared in `ChannelHello.profiles` (`profile.call`,
/// `protocol.rs` §10) such as `calendar.v1` or `workspace_ops.v1`.
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct ProfileCallReq {
    pub profile: String,
    pub method: String,
    pub arguments: RawJson,
}

/// Opaque JSON payload returned by a coexisting profile (`profile.call`).
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct ProfileCallRes {
    pub result: RawJson,
}

/// Request updating user-enabled capability domains on an active connection
/// (`capabilities.configure`).
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct ConfigureCapabilitiesReq {
    pub enabled_capabilities: Vec<CapabilityKey>,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum UpstreamState {
    Ok,
    Degraded,
    Down,
}

#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct DriverHealth {
    pub auth_state: AuthState,
    pub write_policy: WritePolicy,
    pub upstream_state: UpstreamState,
    pub since_ms: TimestampMs,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail_code: Option<String>,
}

#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct DisconnectReq {
    pub revoke_upstream: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum RevokeStatus {
    Revoked,
    Unsupported,
    Failed,
    Skipped,
}

/// Structured disconnect result (`session.disconnect`). Carries machine-readable codes and an
/// optional copyable operator CLI command (never prose).
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct DisconnectRes {
    pub revoke_status: RevokeStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason_code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manual_command: Option<String>,
}

/// Bounded, non-PII operational telemetry pushed by a plugin (`metrics.report`), mapped directly
/// into the Hub's unified `steve_plugin_*` metric family.
#[derive(Clone, PartialEq, Debug, Default, Serialize, Deserialize)]
pub struct DriverMetricsSnapshot {
    #[serde(default)]
    pub upstream_requests: u64,
    #[serde(default)]
    pub upstream_errors: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub upstream_latency_ms: Vec<f64>,
    #[serde(default)]
    pub inbound_events: u64,
    #[serde(default)]
    pub outbound_events: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inbound_queue_depth: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub upstream_connected: Option<bool>,
    #[serde(default)]
    pub reconnects: u64,
    #[serde(default)]
    pub rate_limit_hits: u64,
}

// ---------------------------------------------------------------------------------------------
// Bounded organization / contact directory DTOs (`directory.*`).

/// One person record returned by bounded directory queries (`directory.people.lookup`,
/// `directory.department_members.list`, `directory.people.search`, or `directory.self_context`).
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct OrgPersonRecord {
    pub principal: PrincipalRef,
    /// Remote tenant key of this person; matching the connection's enterprise tenant key
    /// deterministically identifies a colleague (0-LLM).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tenant_key: Option<RealmId>,
    /// Ordered root-to-leaf department ancestor chain (capped at `MAX_DEPT_CHAIN_DEPTH`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub department_chain: Vec<DepartmentRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manager_id: Option<PrincipalId>,
    #[serde(default = "default_active_true")]
    pub active: bool,
}

const fn default_active_true() -> bool {
    true
}

impl OrgPersonRecord {
    /// Validates identifiers, department chain depth, title, and manager reference bounds.
    pub fn validate(&self) -> Result<(), ChannelError> {
        if !is_valid_opaque_id(self.principal.id.as_str()) {
            return Err(ChannelError::invalid_field(
                "org_person.principal.id",
                "invalid_opaque_id",
            ));
        }
        if let Some(key) = &self.tenant_key
            && !is_valid_code_id(key.as_str())
        {
            return Err(ChannelError::invalid_field(
                "org_person.tenant_key",
                "invalid_code_id",
            ));
        }
        if self.department_chain.len() > MAX_DEPT_CHAIN_DEPTH {
            return Err(ChannelError::invalid_field(
                "org_person.department_chain",
                "exceeds_max_depth",
            ));
        }
        for dept in &self.department_chain {
            dept.validate()?;
        }
        if let Some(title) = &self.title
            && (title.len() > MAX_TENANT_NAME_BYTES || title.bytes().any(|b| b < 0x20 || b == 0x7f))
        {
            return Err(ChannelError::invalid_field(
                "org_person.title",
                "invalid_text",
            ));
        }
        if let Some(mid) = &self.manager_id
            && !is_valid_opaque_id(mid.as_str())
        {
            return Err(ChannelError::invalid_field(
                "org_person.manager_id",
                "invalid_opaque_id",
            ));
        }
        Ok(())
    }
}

/// Layer-1 bounded organization anchor returned by `directory.self_context` for an enterprise
/// account (my org, my department chain, my upward manager chain, and my direct reports).
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct DirectorySelfContext {
    pub tenant: TenantInfo,
    pub self_profile: OrgMemberProfile,
    /// Upward reporting chain starting with direct manager (capped at `MAX_REPORTING_CHAIN_HOPS`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub manager_chain: Vec<OrgPersonRecord>,
    /// Direct reports of `self_principal` (capped at `MAX_DIRECT_REPORTS_SEED`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub direct_reports: Vec<OrgPersonRecord>,
}

/// Request for `directory.people.lookup` (bounded by `ChannelLimits.max_ids_per_call`).
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct DirectoryLookupReq {
    pub ids: Vec<PrincipalId>,
}

/// Response for `directory.people.lookup`.
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct DirectoryLookupRes {
    #[serde(default)]
    pub people: Vec<OrgPersonRecord>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub not_found: Vec<PrincipalId>,
}

/// Request for `directory.departments.list` (deterministic, resumable cursor pagination).
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct DepartmentListReq {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<DepartmentId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<SyncCursor>,
    pub limit: u32,
}

/// Page returned by `directory.departments.list`.
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct DepartmentListPage {
    pub departments: Vec<DepartmentRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<SyncCursor>,
    pub has_more: bool,
}

/// Request for `directory.department_members.list` (deterministic, resumable cursor pagination).
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct DepartmentMembersReq {
    pub department_id: DepartmentId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<SyncCursor>,
    pub limit: u32,
}

/// Page of organization people returned by `directory.department_members.list` or
/// `directory.people.search`.
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct OrgPersonPage {
    pub people: Vec<OrgPersonRecord>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<SyncCursor>,
    pub has_more: bool,
}

/// Request for `directory.people.search` (on-demand read-only query, no local DB ingestion).
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct DirectorySearchReq {
    pub query: String,
    pub limit: u32,
}
