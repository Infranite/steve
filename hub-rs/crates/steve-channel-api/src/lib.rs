//! Strongly-typed `channel.v2` contract: normative wire specification, versioned capabilities,
//! three-layer content model, unified inbound events, orthogonal outbound targets, typed errors,
//! and the unified [`ChannelDriver`] port.
//!
//! Lightweight and standalone (mirroring `steve-node-api`): depends only on `steve-types`,
//! `serde`, `serde_json`, `async-trait`, and `tokio::sync`, so Hub crates (`steve-store`,
//! `steve-channels`), Web TypeScript bindings (`ts-rs`), and external channel plugins can all
//! depend on one single source of truth.
//!
//! Design invariants:
//! - Zero `serde_json::Value` smuggling in business contracts.
//! - Zero localized prose in core contract types (machine-readable codes only; i18n lives at the
//!   UI edge).
//! - Zero platform-specific logic or branching (`PlatformCode` is metadata only).
//! - Single unified [`ChannelDriver`] + [`AccountMode`] replacing legacy split channel traits.

pub mod attention;
pub mod capabilities;
pub mod content;
pub mod driver;
pub mod error;
pub mod events;
pub mod ids;
pub mod live_turn;
pub mod outbound;
pub mod protocol;
#[cfg(test)]
mod ts_gen;

pub use capabilities::{
    AccountMode, AttachmentSpec, AudienceSpec, AuthState, CapabilityGapReason, CapabilityKey,
    CapabilityState, CardSpec, ChannelCapabilities, ChannelHello, ChannelLimits, DeleteSpec,
    DepartmentRef, DirectorySpec, EditSpec, HistorySpec, InteractivitySpec, LiveTurnSpec,
    NativeLinkSpec, OrgMemberProfile, ProfileDecl, ReactionSpec, ReadStateSpec, ReplyQuoteSpec,
    RichTextSpec, SignalSpec, TenantInfo, TenantKind, ThreadModel, ThreadSpec, WorkLocation,
    WritePolicy,
};
pub use content::{
    AttachmentRef, CardAction, CardActionStyle, CardField, CardHeader, CardSelectOption, CardTone,
    ContentBlock, ContentFidelity, ContentProvenance, ContentViolation, EmojiRef, ForwardedBundle,
    ForwardedItem, InlineNode, MediaKind, MentionTarget, MessageContent, SemanticCard,
    SharedObject, SharedObjectKind, TextStyleFlags, UnsupportedBlock, UnsupportedCategory,
    render_plain_fallback,
};
pub use driver::ChannelDriver;
pub use error::{ChannelError, ChannelErrorCode, ErrorDetail, ErrorScope, RetryDirective};
pub use events::{
    ActorOrigin, AuthStateEvent, CommandEvent, DeleteReason, ExternalBoundary, GapScope,
    InboundEnvelope, InboundEvent, InteractionEvent, MemberRole, MembershipChangeKind,
    MembershipEvent, MessageContentUpdatedEvent, MessageCreatedEvent, MessageDeletedEvent,
    MessageDeletedInfo, MessageEditedEvent, MessageReactionSummary, PinChangedEvent,
    ReactionChangedEvent, ReactionOp, ReadUpdatedEvent, SpaceChangeKind, SpaceKind, SpaceMember,
    SpaceMetadata, SpaceUpdatedEvent, StreamGapEvent, StreamGapReason, SystemNoticeEvent,
    SystemNoticeKind, ThreadUpdatedEvent, TypingEvent,
};
pub use ids::{
    ActionId, AssetId, DepartmentId, EventId, ForwardExpandRef, IdempotencyKey, IdentityKey,
    IdentityKeyKind, InteractionId, MessageLocator, MessageSourceId, NameResolutionSource,
    PlatformCode, PlatformMessageId, PluginId, PrincipalId, PrincipalKind, PrincipalRef,
    PromptRequestId, ReactionId, RealmId, RemoteSpaceId, SubscriptionId, SyncCursor, ThreadId,
    TimestampMs, TurnId, is_valid_code_id, is_valid_idempotency_key, is_valid_opaque_id,
    is_valid_path_segment_id, is_valid_sync_cursor,
};
pub use live_turn::{
    ACTION_APPROVAL_DECIDE, ACTION_HUMAN_INPUT_CANCEL, ACTION_HUMAN_INPUT_SUBMIT, ACTION_TURN_STOP,
    ActivityStatus, ApprovalDecisionKind, ApprovalOutcome, CloseTurnReq, HumanInputAnswer,
    HumanInputOption, HumanInputOutcome, HumanInputQuestion, InteractionAction, OpenTurnReq,
    ProactiveNotifyKind, ProactiveNotifyReq, PromptApprovalReq, PromptHumanInputReq,
    SettleApprovalReq, SettleHumanInputReq, ToolCategory, TurnEvent, TurnEventReq, TurnFooter,
    TurnHandle, TurnPlanItem, TurnPlanStatus, TurnReceipt, TurnTerminalStatus, TurnUsage,
};
pub use outbound::{
    AckBatchReq, ConfigureCapabilitiesReq, DegradationCode, DeleteMessageReq, DepartmentListPage,
    DepartmentListReq, DepartmentMembersReq, DirectoryLookupReq, DirectoryLookupRes,
    DirectorySearchReq, DirectorySelfContext, DisconnectReq, DisconnectRes, DriverHealth,
    DriverMetricsSnapshot, EditMessageReq, EditReceipt, ExpandForwardReq, GetMessagesReq,
    HistoryOrder, HistoryPage, HistoryReq, InboundBatch, InteractionAck, MarkReadReq,
    MediaDownloadReq, MediaPayload, MediaUploadReq, MediaUploadRes, MemberListPage, MemberListReq,
    MessageReceipt, MissingScopeNotice, NoticeCode, OpenDirectSpaceReq, OrgPersonPage,
    OrgPersonRecord, OutboundTarget, ProfileCallReq, ProfileCallRes, ProfileLookupReq,
    ProfileLookupRes, ReactionReceipt, ReactionReq, ReactionValue, RevokeStatus,
    STEVE_PLUGIN_DATA_ENV, STEVE_PLUGIN_SOCK_ENV, SearchReq, SemanticReaction, SendMessageReq,
    SpaceListPage, SpaceListReq, StartupBootstrap, SubscribeFrom, SubscribeReq, SubscribeRes,
    ThreadHistoryReq, ThreadTarget, TypingReq, UpstreamState,
};
pub use steve_types::RawJson;

// ---------------------------------------------------------------------------------------------
// Named protocol constants, defaults, and hard ceilings (zero magic numbers).

/// Exact integer protocol version required on both Hub and plugin sides.
pub const CHANNEL_PROTOCOL_VERSION: u32 = 2;

/// Profile identifier advertised in `ChannelHello.profiles`.
pub const CHANNEL_PROFILE_ID: &str = "channel.v2";

/// Initial `spec_version` for every `CapabilityState::Available` domain in v2.
pub const DEFAULT_SPEC_VERSION: u16 = 1;

/// Minimum allowed JSON-RPC frame cap a plugin may advertise (1 KiB).
pub const MIN_FRAME_BYTES_FLOOR: usize = 1024;

/// Maximum JSON-RPC frame size in bytes (1 MiB).
pub const MAX_FRAME_BYTES_CEILING: usize = 1 << 20;

/// Conservative default single-message UTF-8 byte budget (150 KiB, matching typical IM API limits).
pub const DEFAULT_MAX_TEXT_BYTES: usize = 153_600;

/// Maximum UTF-8 byte length of a single message's text representation (256 KiB).
pub const MAX_TEXT_BYTES_CEILING: usize = 256 * 1024;

/// Conservative default single-message character limit before Hub deterministic segmentation.
pub const MAX_TEXT_CHARS_DEFAULT: u32 = 4_000;

/// Upper ceiling on a plugin's advertised single-message character limit.
pub const MAX_TEXT_CHARS_CEILING: u32 = 65_536;

/// Conservative default block count per message.
pub const DEFAULT_MAX_BLOCKS_PER_MESSAGE: usize = 128;

/// Upper ceiling on total Layer-1 structural blocks per message (including nested blocks).
pub const MAX_BLOCKS_PER_MESSAGE: usize = 256;

/// Maximum structural nesting depth across `List`, `BlockQuote`, `Card`, and `ForwardedBundle`.
pub const MAX_CONTENT_NESTING_DEPTH: usize = 16;

/// Conservative default attachment count per message.
pub const DEFAULT_MAX_ATTACHMENTS_PER_MESSAGE: usize = 16;

/// Upper ceiling on media attachments per message.
pub const MAX_ATTACHMENTS_PER_MESSAGE: usize = 32;

/// Default single attachment byte cap advertised by plugins (25 MiB).
pub const DEFAULT_MAX_ATTACHMENT_BYTES: u64 = 25 * 1024 * 1024;

/// Default event count per `changes.batch`.
pub const DEFAULT_MAX_BATCH_ITEMS: usize = 100;

/// Upper ceiling on events per `changes.batch`.
pub const MAX_BATCH_ITEMS_CEILING: usize = 200;

/// Default maximum unacknowledged in-flight batches before applying backpressure.
pub const DEFAULT_MAX_UNACKED_BATCHES: usize = 4;

/// Upper ceiling on unacknowledged in-flight batches.
pub const MAX_UNACKED_BATCHES_CEILING: usize = 16;

/// Default batch size for `messages.get` and `people.lookup`.
pub const DEFAULT_MAX_IDS_PER_CALL: usize = 50;

/// Upper ceiling on IDs per batch read (`messages.get`, `people.lookup`).
pub const MAX_IDS_PER_CALL_CEILING: usize = 100;

/// Default page size for `messages.history`, `threads.history`, and `messages.search`.
pub const DEFAULT_HISTORY_MAX_LIMIT: usize = 50;

/// Upper ceiling on messages per history page.
pub const HISTORY_MAX_LIMIT_CEILING: usize = 200;

/// Default token-bucket sustained outbound write rate (requests/sec).
pub const DEFAULT_WRITE_PER_SEC: f64 = 5.0;

/// Default token-bucket outbound write burst size.
pub const DEFAULT_WRITE_BURST: u32 = 5;

/// Hard ceiling on advertised outbound write burst size.
pub const MAX_WRITE_BURST_CEILING: u32 = 1_000;

/// Upper ceiling on concurrent in-flight JSON-RPC requests per connection.
pub const MAX_INFLIGHT_REQUESTS_CEILING: usize = 32;

/// Minimum allowed interactive callback ack deadline (100 ms).
pub const MIN_CALLBACK_DEADLINE_MS_FLOOR: u32 = 100;

/// Upper ceiling on interactive callback ack deadline (10 s).
pub const MAX_CALLBACK_DEADLINE_MS_CEILING: u32 = 10_000;

/// Default interactive callback ack deadline (2.5 s, leaving safety margin under 3 s platform SLAs).
pub const DEFAULT_INTERACTION_ACK_DEADLINE_MS: u32 = 2_500;

/// Minimum idempotency-key retention window required of plugins (24 h).
pub const MIN_IDEMPOTENCY_RETENTION_SECS: u64 = 24 * 3_600;

/// Minimum valid `time_precision_ms` (1 ms).
pub const MIN_TIME_PRECISION_MS: u32 = 1;

/// Maximum valid `time_precision_ms` (60 s).
pub const MAX_TIME_PRECISION_MS: u32 = 60_000;

/// Earliest valid UTC Unix millisecond timestamp (2000-01-01T00:00:00Z).
pub const MIN_TIMESTAMP_MS: i64 = 946_684_800_000;

/// Maximum allowed forward clock skew for remote timestamps (24 h).
pub const MAX_FUTURE_SKEW_MS: i64 = 24 * 3_600_000;

/// Maximum byte length of general remote opaque IDs.
pub const MAX_OPAQUE_ID_BYTES: usize = 256;

/// Maximum byte length of resumable sync position tokens.
pub const MAX_CURSOR_BYTES: usize = 1024;

/// Maximum byte length of `plugin_id`, `platform_code`, and `realm`.
pub const MAX_REALM_CODE_BYTES: usize = 64;

/// Maximum byte length of write `idempotency_key` values.
pub const MAX_IDEMPOTENCY_KEY_BYTES: usize = 128;

/// Reserved Hub-internal ID prefix refused on remote identifiers.
pub const HUB_INTERNAL_ID_PREFIX: &str = "fp:";

/// Maximum length of `DriverMetricsSnapshot::upstream_latency_ms` samples per report.
pub const MAX_METRIC_LATENCY_SAMPLES: usize = 128;

/// Maximum byte length of human-facing `tenant.name`, department names, titles, and location
/// city/region/site labels.
pub const MAX_TENANT_NAME_BYTES: usize = 128;

/// Maximum byte length of ISO country/region codes in [`WorkLocation::country_code`].
pub const MAX_COUNTRY_CODE_BYTES: usize = 8;

/// Maximum verified corporate email domains reported in `TenantInfo.verified_domains`.
pub const MAX_VERIFIED_DOMAINS: usize = 32;

/// Default page size for bounded `directory.*` pagination calls.
pub const DEFAULT_DIRECTORY_PAGE_LIMIT: u32 = 50;

/// Hard ceiling on items returned per `directory.*` page.
pub const MAX_DIRECTORY_PAGE_LIMIT: u32 = 200;

/// Maximum root-to-leaf department ancestor chain depth reported on an `OrgMemberProfile`.
pub const MAX_DEPT_CHAIN_DEPTH: usize = 16;

/// Recommended Hub default depth when seeding self-anchored department `team` nodes.
pub const MAX_SELF_DEPT_CHAIN_SYNC: usize = 6;

/// Maximum upward reporting-chain hops seeded in `DirectorySelfContext.manager_chain`.
pub const MAX_REPORTING_CHAIN_HOPS: usize = 4;

/// Maximum direct reports seeded in `DirectorySelfContext.direct_reports`.
pub const MAX_DIRECT_REPORTS_SEED: usize = 100;

/// Maximum resumable directory pages fetched in one sync round before checkpointing cursor.
pub const MAX_DIRECTORY_PAGES_PER_ROUND: u32 = 10;

/// Default plugin-side persistent LRU name-book capacity (Tier 3 sender name fallback).
pub const NAME_BOOK_MAX_ENTRIES: usize = 5_000;

/// Debounce window before rewriting touched Tier 3 name-book entries to disk (24 hours).
pub const NAME_BOOK_TOUCH_DEBOUNCE_SECS: u64 = 86_400;

/// Maximum lazy member-list pages scanned per sync round during Tier 4a name fallback.
pub const MEMBER_SCAN_MAX_PAGES_PER_ROUND: u32 = 10;

/// Cumulative member-list page ceiling per space across rounds (~50k members at 100/page).
pub const MEMBER_SCAN_TOTAL_PAGES_CAP: u32 = 500;

/// Surrounding pages scanned on each side of a message during Tier 4b `@mention` name fallback.
pub const MENTION_SCAN_WINDOW_PAGES: u32 = 4;

/// Default streaming update cadence applied by live-turn plugins (1,000 ms).
pub const DEFAULT_LIVE_TURN_STREAM_INTERVAL_MS: u32 = 1_000;

/// Lower floor for live-turn streaming update cadence (100 ms).
pub const MIN_LIVE_TURN_STREAM_INTERVAL_MS: u32 = 100;

/// Upper ceiling for live-turn streaming update cadence (10 s).
pub const MAX_LIVE_TURN_STREAM_INTERVAL_MS: u32 = 10_000;

/// Default single-card answer character ceiling before continuation chunks are emitted.
pub const DEFAULT_LIVE_TURN_MAX_ANSWER_CHARS: u32 = 6_000;

/// Default serialized card JSON byte ceiling (28 KiB, leaving margin under 30 KiB platform limits).
pub const DEFAULT_LIVE_TURN_MAX_CARD_BYTES: u32 = 28 * 1024;

/// Maximum structured questions per human-input form prompt (`1..=3`).
pub const MAX_HUMAN_INPUT_QUESTIONS: usize = 3;

/// Minimum choices on a selectable human-input question.
pub const MIN_HUMAN_INPUT_OPTIONS: usize = 2;

/// Maximum choices on a selectable human-input question.
pub const MAX_HUMAN_INPUT_OPTIONS: usize = 20;

/// Maximum characters allowed in one free-text human-input answer.
pub const MAX_HUMAN_INPUT_ANSWER_CHARS: usize = 1_000;

/// Maximum UTF-8 bytes allowed in one free-text human-input answer.
pub const MAX_HUMAN_INPUT_ANSWER_BYTES: usize = 4_000;

/// Default human-input form timeout (30 minutes).
pub const DEFAULT_HUMAN_INPUT_TIMEOUT_SECS: u32 = 1_800;

/// Maximum characters allowed in a proactive completion/attention notification summary.
pub const MAX_PROACTIVE_SUMMARY_CHARS: usize = 500;

/// Default bounded capacity of the Hub's durable proactive notification outbox.
pub const DEFAULT_PROACTIVE_OUTBOX_CAPACITY: usize = 64;

/// Default TTL for queued proactive notifications before expiry (15 minutes).
pub const DEFAULT_PROACTIVE_TTL_SECS: u64 = 900;

/// Maximum proactive notifications allowed per space within one rate-limit window.
pub const DEFAULT_PROACTIVE_RATE_LIMIT_COUNT: u32 = 3;

/// Per-space proactive notification rate-limit window (10 minutes).
pub const DEFAULT_PROACTIVE_RATE_LIMIT_WINDOW_SECS: u64 = 600;

/// Maximum delivery attempts for one proactive notification before permanent failure.
pub const DEFAULT_PROACTIVE_MAX_ATTEMPTS: u32 = 5;

/// Exponential retry schedule in seconds for failed proactive notification attempts.
pub const PROACTIVE_RETRY_BACKOFF_SECS: [u64; 5] = [1, 2, 4, 8, 16];

/// Default bounded capacity of a plugin's durable inbound redelivery deduplication window.
pub const DEFAULT_INBOUND_DEDUP_WINDOW: usize = 1_024;

/// Maximum plan items accepted in a single `TurnEvent::PlanReplaced`.
pub const MAX_TURN_PLAN_ITEMS: usize = 100;

/// Maximum characters accepted in `CloseTurnReq.error`.
pub const MAX_TURN_ERROR_CHARS: usize = 2_000;

#[cfg(test)]
mod ts_export_tests {
    use ts_rs::TS;

    use crate::{
        AccountMode, ActorOrigin, ChannelCapabilities, ChannelError, ChannelErrorCode,
        ChannelHello, ContentBlock, ExternalBoundary, InboundEnvelope, InboundEvent,
        InteractionAck, MessageContent, OutboundTarget, PrincipalRef, SemanticCard, SpaceKind,
        SpaceMember, SpaceMetadata,
    };

    /// Proves all public `channel.v2` wire/UI DTOs generate valid TypeScript definitions via `ts-rs`
    /// without manual TS drift.
    #[test]
    fn public_contract_types_generate_typescript_bindings() {
        let ts_cfg = ts_rs::Config::default();
        let decls = [
            AccountMode::decl(&ts_cfg),
            ActorOrigin::decl(&ts_cfg),
            SpaceKind::decl(&ts_cfg),
            ExternalBoundary::decl(&ts_cfg),
            PrincipalRef::decl(&ts_cfg),
            SpaceMetadata::decl(&ts_cfg),
            SpaceMember::decl(&ts_cfg),
            MessageContent::decl(&ts_cfg),
            ContentBlock::decl(&ts_cfg),
            SemanticCard::decl(&ts_cfg),
            InboundEvent::decl(&ts_cfg),
            InboundEnvelope::decl(&ts_cfg),
            OutboundTarget::decl(&ts_cfg),
            InteractionAck::decl(&ts_cfg),
            ChannelCapabilities::decl(&ts_cfg),
            ChannelHello::decl(&ts_cfg),
            ChannelErrorCode::decl(&ts_cfg),
            ChannelError::decl(&ts_cfg),
        ];
        for decl in decls {
            assert!(!decl.trim().is_empty(), "empty ts-rs declaration");
            assert!(
                !decl.contains("bigint"),
                "channel.v2 TS bindings must use JSON number, not bigint:\n{decl}"
            );
        }
    }
}
