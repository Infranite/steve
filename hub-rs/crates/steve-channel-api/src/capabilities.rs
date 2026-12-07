//! Handshake, account modes, limits, and versioned structured capabilities for `channel.v2`.
//!
//! Replaces flat boolean feature bags and static adapter declarations with a single
//! runtime-verified capability model that explicitly distinguishes why any capability is
//! unavailable or degraded.

use serde::{Deserialize, Serialize};

use super::content::{MediaKind, TextStyleFlags};
use super::error::{ChannelError, ChannelErrorCode, ErrorDetail, ErrorScope, RetryDirective};
use super::ids::{
    DepartmentId, IdentityKeyKind, PlatformCode, PluginId, PrincipalId, PrincipalRef, RealmId,
    TimestampMs, is_valid_code_id, is_valid_opaque_id,
};
use super::{
    CHANNEL_PROTOCOL_VERSION, DEFAULT_HISTORY_MAX_LIMIT, DEFAULT_INTERACTION_ACK_DEADLINE_MS,
    DEFAULT_MAX_ATTACHMENT_BYTES, DEFAULT_MAX_ATTACHMENTS_PER_MESSAGE, DEFAULT_MAX_BATCH_ITEMS,
    DEFAULT_MAX_BLOCKS_PER_MESSAGE, DEFAULT_MAX_IDS_PER_CALL, DEFAULT_MAX_TEXT_BYTES,
    DEFAULT_MAX_UNACKED_BATCHES, DEFAULT_SPEC_VERSION, DEFAULT_WRITE_BURST, DEFAULT_WRITE_PER_SEC,
    HISTORY_MAX_LIMIT_CEILING, MAX_ATTACHMENTS_PER_MESSAGE, MAX_BATCH_ITEMS_CEILING,
    MAX_BLOCKS_PER_MESSAGE, MAX_CALLBACK_DEADLINE_MS_CEILING, MAX_COUNTRY_CODE_BYTES,
    MAX_DEPT_CHAIN_DEPTH, MAX_DIRECTORY_PAGE_LIMIT, MAX_FRAME_BYTES_CEILING,
    MAX_IDS_PER_CALL_CEILING, MAX_INFLIGHT_REQUESTS_CEILING, MAX_LIVE_TURN_STREAM_INTERVAL_MS,
    MAX_TENANT_NAME_BYTES, MAX_TEXT_BYTES_CEILING, MAX_TEXT_CHARS_CEILING,
    MAX_TEXT_CHARS_DEFAULT, MAX_TIME_PRECISION_MS, MAX_UNACKED_BATCHES_CEILING,
    MAX_VERIFIED_DOMAINS, MAX_WRITE_BURST_CEILING, MIN_CALLBACK_DEADLINE_MS_FLOOR,
    MIN_FRAME_BYTES_FLOOR, MIN_LIVE_TURN_STREAM_INTERVAL_MS, MIN_TIME_PRECISION_MS,
};

/// Locked identity mode of a channel connection. Never implicitly converted or downgraded.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum AccountMode {
    /// Independent AI bot identity.
    Bot,
    /// Acting with the signed-in human owner's account.
    DelegatedUser,
}

impl AccountMode {
    pub const fn as_label(self) -> &'static str {
        match self {
            Self::Bot => "bot",
            Self::DelegatedUser => "delegated_user",
        }
    }
}

/// Authentication and session health of the upstream account.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum AuthState {
    Ready,
    AuthRequired,
    Locked,
    Degraded,
}

/// Upstream write gate reported by the plugin or gateway.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum WritePolicy {
    /// Outbound writes may be attempted normally.
    Allowed,
    /// Only allowlisted targets accept writes; refused targets return `TargetForbidden`.
    Restricted,
    /// Read-only connection; every outbound write fails with `WriteForbidden`.
    Forbidden,
}

/// One profile implemented by a multi-profile provider process (e.g. `channel.v2`, `calendar.v1`).
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct ProfileDecl {
    pub id: String,
    pub spec_version: u16,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub capabilities: Vec<String>,
}

/// Concrete transport and platform ceilings advertised in [`ChannelHello`].
#[derive(Clone, PartialEq, Debug, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct ChannelLimits {
    #[cfg_attr(test, ts(type = "number"))]
    pub max_frame_bytes: usize,
    pub max_text_chars: u32,
    #[cfg_attr(test, ts(type = "number"))]
    pub max_text_bytes: usize,
    #[cfg_attr(test, ts(type = "number"))]
    pub max_blocks_per_message: usize,
    #[cfg_attr(test, ts(type = "number"))]
    pub max_attachments_per_message: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(type = "number | null"))]
    pub max_attachment_bytes: Option<u64>,
    #[cfg_attr(test, ts(type = "number"))]
    pub max_batch_items: usize,
    #[cfg_attr(test, ts(type = "number"))]
    pub max_unacked_batches: usize,
    #[cfg_attr(test, ts(type = "number"))]
    pub max_ids_per_call: usize,
    #[cfg_attr(test, ts(type = "number"))]
    pub history_max_limit: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub write_per_sec: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub write_burst: Option<u32>,
    #[cfg_attr(test, ts(type = "number"))]
    pub max_inflight_requests: usize,
    pub max_callback_deadline_ms: u32,
}

impl Default for ChannelLimits {
    fn default() -> Self {
        Self {
            max_frame_bytes: MAX_FRAME_BYTES_CEILING,
            max_text_chars: MAX_TEXT_CHARS_DEFAULT,
            max_text_bytes: DEFAULT_MAX_TEXT_BYTES,
            max_blocks_per_message: DEFAULT_MAX_BLOCKS_PER_MESSAGE,
            max_attachments_per_message: DEFAULT_MAX_ATTACHMENTS_PER_MESSAGE,
            max_attachment_bytes: Some(DEFAULT_MAX_ATTACHMENT_BYTES),
            max_batch_items: DEFAULT_MAX_BATCH_ITEMS,
            max_unacked_batches: DEFAULT_MAX_UNACKED_BATCHES,
            max_ids_per_call: DEFAULT_MAX_IDS_PER_CALL,
            history_max_limit: DEFAULT_HISTORY_MAX_LIMIT,
            write_per_sec: Some(DEFAULT_WRITE_PER_SEC),
            write_burst: Some(DEFAULT_WRITE_BURST),
            max_inflight_requests: MAX_INFLIGHT_REQUESTS_CEILING,
            max_callback_deadline_ms: DEFAULT_INTERACTION_ACK_DEADLINE_MS,
        }
    }
}

impl ChannelLimits {
    /// Returns the effective limits after clamping every field to the Hub's hard ceilings.
    pub fn clamped_to_ceiling(&self) -> Self {
        Self {
            max_frame_bytes: self
                .max_frame_bytes
                .clamp(MIN_FRAME_BYTES_FLOOR, MAX_FRAME_BYTES_CEILING),
            max_text_chars: self.max_text_chars.clamp(1, MAX_TEXT_CHARS_CEILING),
            max_text_bytes: self.max_text_bytes.clamp(1, MAX_TEXT_BYTES_CEILING),
            max_blocks_per_message: self.max_blocks_per_message.clamp(1, MAX_BLOCKS_PER_MESSAGE),
            max_attachments_per_message: self
                .max_attachments_per_message
                .clamp(1, MAX_ATTACHMENTS_PER_MESSAGE),
            max_attachment_bytes: self.max_attachment_bytes.filter(|&b| b > 0),
            max_batch_items: self.max_batch_items.clamp(1, MAX_BATCH_ITEMS_CEILING),
            max_unacked_batches: self
                .max_unacked_batches
                .clamp(1, MAX_UNACKED_BATCHES_CEILING),
            max_ids_per_call: self.max_ids_per_call.clamp(1, MAX_IDS_PER_CALL_CEILING),
            history_max_limit: self.history_max_limit.clamp(1, HISTORY_MAX_LIMIT_CEILING),
            write_per_sec: self.write_per_sec.filter(|r| r.is_finite() && *r > 0.0),
            write_burst: self
                .write_burst
                .filter(|&b| b >= 1)
                .map(|b| b.min(MAX_WRITE_BURST_CEILING)),
            max_inflight_requests: self
                .max_inflight_requests
                .clamp(1, MAX_INFLIGHT_REQUESTS_CEILING),
            max_callback_deadline_ms: self.max_callback_deadline_ms.clamp(
                MIN_CALLBACK_DEADLINE_MS_FLOOR,
                MAX_CALLBACK_DEADLINE_MS_CEILING,
            ),
        }
    }
}

/// Stable identifier of one capability domain inside [`ChannelCapabilities`].
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Debug, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum CapabilityKey {
    Threads,
    ReplyQuote,
    RichText,
    Attachments,
    Cards,
    Editing,
    Deletion,
    Reactions,
    ReadState,
    History,
    Audience,
    Interactivity,
    Signals,
    NativeLinks,
    Directory,
    LiveTurn,
}

/// Structured explanation of why a capability is unavailable or degraded.
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CapabilityGapReason {
    /// The messaging platform itself does not support this feature.
    PlatformUnsupported,
    /// The current [`AccountMode`] does not support this feature (e.g. interactive cards in
    /// `DelegatedUser` mode).
    ModeUnsupported,
    /// The current credential is missing a required permission or OAuth scope.
    MissingPermission { scope_code: String },
    /// The upstream session requires re-authentication before this capability can work.
    AuthRequired,
    /// Disabled by an upstream organization admin or gateway policy.
    DisabledByRemotePolicy,
}

/// Versioned runtime state of one capability domain.
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum CapabilityState<T> {
    Available {
        spec_version: u16,
        spec: T,
    },
    Degraded {
        spec_version: u16,
        spec: T,
        reason: CapabilityGapReason,
    },
    Unavailable {
        reason: CapabilityGapReason,
    },
}

impl<T> CapabilityState<T> {
    pub fn available(spec: T) -> Self {
        Self::Available {
            spec_version: DEFAULT_SPEC_VERSION,
            spec,
        }
    }

    pub fn degraded(spec: T, reason: CapabilityGapReason) -> Self {
        Self::Degraded {
            spec_version: DEFAULT_SPEC_VERSION,
            spec,
            reason,
        }
    }

    pub fn unavailable(reason: CapabilityGapReason) -> Self {
        Self::Unavailable { reason }
    }

    pub fn is_available(&self) -> bool {
        matches!(self, Self::Available { .. })
    }

    /// True when the capability can be invoked (`Available` or `Degraded`).
    pub fn is_usable(&self) -> bool {
        matches!(self, Self::Available { .. } | Self::Degraded { .. })
    }

    pub fn spec(&self) -> Option<&T> {
        match self {
            Self::Available { spec, .. } | Self::Degraded { spec, .. } => Some(spec),
            Self::Unavailable { .. } => None,
        }
    }

    pub fn spec_version(&self) -> Option<u16> {
        match self {
            Self::Available { spec_version, .. } | Self::Degraded { spec_version, .. } => {
                Some(*spec_version)
            }
            Self::Unavailable { .. } => None,
        }
    }

    pub fn gap_reason(&self) -> Option<&CapabilityGapReason> {
        match self {
            Self::Available { .. } => None,
            Self::Degraded { reason, .. } | Self::Unavailable { reason } => Some(reason),
        }
    }
}

/// How threads are modeled by the platform.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum ThreadModel {
    /// Sub-stream anchored inside a parent space (`(space_id, thread_id)`).
    SubStream,
    /// Dedicated child space with a parent space reference.
    ChildSpace,
}

#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct ThreadSpec {
    pub model: ThreadModel,
    pub can_start_from_message: bool,
    pub can_create_standalone_topic: bool,
    pub supports_broadcast_to_space: bool,
    pub supports_thread_history: bool,
}

#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct ReplyQuoteSpec {
    pub supports_inbound_quote: bool,
    pub supports_outbound_quote: bool,
    pub supports_quote_inside_thread: bool,
    pub degrades_to_prefix_quote: bool,
}

#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct RichTextSpec {
    pub inbound_styles: TextStyleFlags,
    pub outbound_styles: TextStyleFlags,
    pub supports_code_blocks: bool,
    pub supports_lists: bool,
    pub supports_headings: bool,
    pub supports_block_quotes: bool,
    pub supports_dividers: bool,
    pub supports_footer_block: bool,
    pub supports_inline_mentions: bool,
    pub supports_custom_emoji: bool,
}

#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct AttachmentSpec {
    pub readable_kinds: Vec<MediaKind>,
    pub writable_kinds: Vec<MediaKind>,
    pub supports_embedded_rich_media: bool,
    pub supports_voice_transcript: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(type = "number | null"))]
    pub max_upload_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(type = "number | null"))]
    pub max_download_bytes: Option<u64>,
}

#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct CardSpec {
    pub can_extract_inbound: bool,
    pub can_send_outbound: bool,
    pub supports_actions: bool,
    pub supports_fields: bool,
    pub supports_footer: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_actions: Option<u16>,
}

#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct EditSpec {
    pub receives_inbound_edits: bool,
    pub can_edit_text: bool,
    pub can_edit_card: bool,
    /// Minimum edit cadence in milliseconds; the Hub throttles progress updates accordingly.
    pub min_interval_ms: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(type = "number | null"))]
    pub max_window_secs: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_edits_per_message: Option<u32>,
}

#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct DeleteSpec {
    pub receives_inbound_deletes: bool,
    pub can_delete_own_messages: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(type = "number | null"))]
    pub max_window_secs: Option<u64>,
}

#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct ReactionSpec {
    pub receives_inbound_reactions: bool,
    pub can_add_remove_reactions: bool,
    pub supports_custom_emoji: bool,
    pub distinguishes_manual_origin: bool,
}

#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct ReadStateSpec {
    pub receives_inbound_read_watermarks: bool,
    pub can_mark_read_outbound: bool,
    pub reports_unread_count: bool,
}

#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct HistorySpec {
    pub supports_space_history: bool,
    pub supports_get_message: bool,
    pub supports_thread_history: bool,
    pub supports_forward_expand: bool,
    pub supports_platform_search: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(type = "number | null"))]
    pub retention_window_secs: Option<u64>,
}

#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct AudienceSpec {
    pub can_list_spaces: bool,
    pub can_list_members: bool,
    pub reports_member_count: bool,
    pub reports_external_boundary: bool,
    pub receives_membership_events: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cross_app_keys: Vec<IdentityKeyKind>,
}

#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct InteractivitySpec {
    pub card_actions: bool,
    pub slash_commands: bool,
    /// Deadline in milliseconds by which the Hub must answer with [`super::InteractionAck`].
    pub ack_deadline_ms: u32,
    pub supports_in_place_card_update: bool,
}

#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct SignalSpec {
    pub receives_typing: bool,
    pub can_send_typing: bool,
    pub supports_pin_events: bool,
    pub can_open_direct_space: bool,
}

#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct NativeLinkSpec {
    pub space_links: bool,
    pub thread_links: bool,
    pub message_links: bool,
}

/// Classification of the remote tenant/account determined by the plugin itself on connect.
///
/// Hub uses this deterministically (zero platform-specific guessing): only `Enterprise` accounts
/// create/bind an organization entity; `Personal` and `Unknown` accounts NEVER fabricate an org.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Default, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum TenantKind {
    /// Corporate/workplace tenant with real organization membership, departments, and colleagues.
    Enterprise,
    /// Personal / consumer / single-person account without a corporate organization.
    Personal,
    /// Public or interest community workspace (not an employer organization).
    Community,
    /// Plugin could not determine tenant kind (fail-closed: treated as non-enterprise).
    #[default]
    Unknown,
}

/// Structured organization/tenant metadata reported by the plugin in [`ChannelHello`].
#[derive(Clone, PartialEq, Eq, Debug, Default, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct TenantInfo {
    #[serde(default)]
    pub kind: TenantKind,
    /// Opaque remote organization/tenant identifier within the platform (defaults to `realm`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tenant_key: Option<RealmId>,
    /// Human-readable organization name (MUST be `None` when `kind == TenantKind::Personal`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Optional verified corporate email domains (e.g. `["example.com"]`) for deterministic matching.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub verified_domains: Vec<String>,
}

impl TenantInfo {
    pub fn enterprise(tenant_key: impl Into<RealmId>, name: impl Into<String>) -> Self {
        Self {
            kind: TenantKind::Enterprise,
            tenant_key: Some(tenant_key.into()),
            name: Some(name.into()),
            verified_domains: Vec::new(),
        }
    }

    pub fn personal() -> Self {
        Self {
            kind: TenantKind::Personal,
            tenant_key: None,
            name: None,
            verified_domains: Vec::new(),
        }
    }

    pub fn unknown() -> Self {
        Self::default()
    }

    /// Validates tenant classification invariants (Personal accounts MUST NOT fabricate org metadata).
    pub fn validate(&self) -> Result<(), ChannelError> {
        if let Some(key) = &self.tenant_key
            && !is_valid_code_id(key.as_str())
        {
            return Err(ChannelError::invalid_field(
                "tenant.tenant_key",
                "invalid_code_id",
            ));
        }
        if let Some(name) = &self.name {
            if self.kind == TenantKind::Personal {
                return Err(ChannelError::invalid_field(
                    "tenant.name",
                    "personal_account_cannot_declare_org_name",
                ));
            }
            if name.trim().is_empty()
                || name.len() > MAX_TENANT_NAME_BYTES
                || name.bytes().any(|b| b < 0x20 || b == 0x7f)
            {
                return Err(ChannelError::invalid_field("tenant.name", "invalid_text"));
            }
        }
        if self.verified_domains.len() > MAX_VERIFIED_DOMAINS {
            return Err(ChannelError::invalid_field(
                "tenant.verified_domains",
                "too_many_domains",
            ));
        }
        if self.kind == TenantKind::Personal && !self.verified_domains.is_empty() {
            return Err(ChannelError::invalid_field(
                "tenant.verified_domains",
                "personal_account_cannot_declare_verified_domains",
            ));
        }
        for domain in &self.verified_domains {
            let trimmed = domain.trim();
            if trimmed.is_empty()
                || trimmed.len() > MAX_TENANT_NAME_BYTES
                || !trimmed.contains('.')
                || !trimmed
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-'))
            {
                return Err(ChannelError::invalid_field(
                    "tenant.verified_domains",
                    "invalid_domain",
                ));
            }
        }
        Ok(())
    }
}

/// One node in an organization's department hierarchy.
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct DepartmentRef {
    pub id: DepartmentId,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<DepartmentId>,
}

impl DepartmentRef {
    pub fn validate(&self) -> Result<(), ChannelError> {
        if !is_valid_opaque_id(self.id.as_str()) {
            return Err(ChannelError::invalid_field(
                "department.id",
                "invalid_opaque_id",
            ));
        }
        if self.name.trim().is_empty()
            || self.name.len() > MAX_TENANT_NAME_BYTES
            || self.name.bytes().any(|b| b < 0x20 || b == 0x7f)
        {
            return Err(ChannelError::invalid_field(
                "department.name",
                "invalid_text",
            ));
        }
        if let Some(pid) = &self.parent_id
            && !is_valid_opaque_id(pid.as_str())
        {
            return Err(ChannelError::invalid_field(
                "department.parent_id",
                "invalid_opaque_id",
            ));
        }
        Ok(())
    }
}

/// Work location metadata reported by a directory plugin when [`DirectorySpec::provides_work_location`]
/// is declared. All subfields are validated identically to [`OrgMemberProfile::title`].
#[derive(Clone, PartialEq, Eq, Debug, Default, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct WorkLocation {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub city: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub region: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub country_code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub site: Option<String>,
}

fn is_valid_profile_text(value: &str, max_bytes: usize) -> bool {
    value.len() <= max_bytes && !value.bytes().any(|b| b < 0x20 || b == 0x7f)
}

impl WorkLocation {
    /// Returns true when every subfield is either `None` or whitespace-only.
    pub fn is_empty(&self) -> bool {
        [&self.city, &self.region, &self.country_code, &self.site]
            .into_iter()
            .all(|v| v.as_deref().map(str::trim).is_none_or(str::is_empty))
    }

    pub fn validate(&self, field_prefix: &str) -> Result<(), ChannelError> {
        let bounded = [
            ("city", &self.city, MAX_TENANT_NAME_BYTES),
            ("region", &self.region, MAX_TENANT_NAME_BYTES),
            ("country_code", &self.country_code, MAX_COUNTRY_CODE_BYTES),
            ("site", &self.site, MAX_TENANT_NAME_BYTES),
        ];
        for (suffix, value, max_bytes) in bounded {
            if let Some(raw) = value
                && !is_valid_profile_text(raw, max_bytes)
            {
                return Err(ChannelError::invalid_field(
                    format!("{field_prefix}.{suffix}"),
                    "invalid_text",
                ));
            }
        }
        Ok(())
    }
}

/// Bounded organization profile for an enterprise member (department ancestor chain, title,
/// work location, direct manager, and active/departed employment status).
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct OrgMemberProfile {
    /// Ordered root-to-leaf department ancestor chain (capped at [`MAX_DEPT_CHAIN_DEPTH`]).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub department_chain: Vec<DepartmentRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub work_location: Option<WorkLocation>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manager_id: Option<PrincipalId>,
    #[serde(default = "default_true")]
    pub active: bool,
}

const fn default_true() -> bool {
    true
}

impl OrgMemberProfile {
    pub fn validate(&self) -> Result<(), ChannelError> {
        if self.department_chain.len() > MAX_DEPT_CHAIN_DEPTH {
            return Err(ChannelError::invalid_field(
                "org_profile.department_chain",
                "exceeds_max_depth",
            ));
        }
        for dept in &self.department_chain {
            dept.validate()?;
        }
        if let Some(title) = &self.title
            && !is_valid_profile_text(title, MAX_TENANT_NAME_BYTES)
        {
            return Err(ChannelError::invalid_field(
                "org_profile.title",
                "invalid_text",
            ));
        }
        if let Some(loc) = &self.work_location {
            loc.validate("org_profile.work_location")?;
        }
        if let Some(mid) = &self.manager_id
            && !is_valid_opaque_id(mid.as_str())
        {
            return Err(ChannelError::invalid_field(
                "org_profile.manager_id",
                "invalid_opaque_id",
            ));
        }
        Ok(())
    }
}

/// Capability descriptor for bounded, deterministic, resumable organization/contact directory
/// queries (`directory.*`).
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct DirectorySpec {
    /// Supports `directory.self_context` (my org anchor, department chain, managers, direct reports).
    pub supports_self_context: bool,
    /// Supports `directory.people.lookup` (bounded batch colleague/org enrichment by `PrincipalId`).
    pub supports_people_lookup: bool,
    /// Supports `directory.departments.list` (deterministic, resumable cursor pagination).
    pub supports_department_list: bool,
    /// Supports `directory.department_members.list` (deterministic, resumable cursor pagination).
    pub supports_department_members: bool,
    /// Supports `directory.people.search` (on-demand read-only search without local DB ingestion).
    pub supports_search: bool,
    /// Directory entries include reporting-line links (`manager_id` / `direct_reports`).
    pub provides_reporting_line: bool,
    /// Directory populates [`OrgMemberProfile::work_location`] for the synced member.
    #[serde(default)]
    pub provides_work_location: bool,
    /// Maximum items returned per directory page (`1..=MAX_DIRECTORY_PAGE_LIMIT`).
    pub max_page_limit: u32,
}

/// Capability descriptor for native live turn execution views, interactive approval/input prompts,
/// and proactive completion/attention cards (`turns.*`).
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct LiveTurnSpec {
    /// Supports in-place streaming updates during an open turn (`turns.open` / `turns.event` / `turns.close`).
    pub supports_streaming_updates: bool,
    /// Renders structured reasoning, plan checklist, and tool/activity timeline sections.
    pub supports_structured_process: bool,
    /// Renders an interactive fail-closed stop button while the turn is running.
    pub supports_stop_action: bool,
    /// Supports interactive fail-closed approval prompt cards (`turns.prompt_approval` / `turns.settle_approval`).
    pub supports_approval_prompt: bool,
    /// Supports native structured human-input form cards (`turns.prompt_input` / `turns.settle_input`).
    pub supports_human_input_form: bool,
    /// Supports proactive completion/attention notification cards (`turns.notify`).
    pub supports_proactive_notify: bool,
    /// Streaming update throttle cadence applied by the plugin (`MIN_LIVE_TURN_STREAM_INTERVAL_MS..=MAX_LIVE_TURN_STREAM_INTERVAL_MS`).
    pub stream_update_interval_ms: u32,
    /// Optional single-card answer character ceiling before the plugin emits continuation chunks.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_card_answer_chars: Option<u32>,
}

/// Complete, structured capability matrix reported by a `channel.v2` plugin.
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct ChannelCapabilities {
    pub threads: CapabilityState<ThreadSpec>,
    pub reply_quote: CapabilityState<ReplyQuoteSpec>,
    pub rich_text: CapabilityState<RichTextSpec>,
    pub attachments: CapabilityState<AttachmentSpec>,
    pub cards: CapabilityState<CardSpec>,
    pub editing: CapabilityState<EditSpec>,
    pub deletion: CapabilityState<DeleteSpec>,
    pub reactions: CapabilityState<ReactionSpec>,
    pub read_state: CapabilityState<ReadStateSpec>,
    pub history: CapabilityState<HistorySpec>,
    pub audience: CapabilityState<AudienceSpec>,
    pub interactivity: CapabilityState<InteractivitySpec>,
    pub signals: CapabilityState<SignalSpec>,
    pub native_links: CapabilityState<NativeLinkSpec>,
    #[serde(default = "default_directory_unavailable")]
    pub directory: CapabilityState<DirectorySpec>,
    #[serde(default = "default_live_turn_unavailable")]
    pub live_turn: CapabilityState<LiveTurnSpec>,
}

fn default_directory_unavailable() -> CapabilityState<DirectorySpec> {
    CapabilityState::unavailable(CapabilityGapReason::PlatformUnsupported)
}

fn default_live_turn_unavailable() -> CapabilityState<LiveTurnSpec> {
    CapabilityState::unavailable(CapabilityGapReason::PlatformUnsupported)
}

impl ChannelCapabilities {
    /// Returns the gap reason for a domain when it is `Unavailable` or `Degraded`.
    pub fn gap_reason(&self, key: CapabilityKey) -> Option<&CapabilityGapReason> {
        match key {
            CapabilityKey::Threads => self.threads.gap_reason(),
            CapabilityKey::ReplyQuote => self.reply_quote.gap_reason(),
            CapabilityKey::RichText => self.rich_text.gap_reason(),
            CapabilityKey::Attachments => self.attachments.gap_reason(),
            CapabilityKey::Cards => self.cards.gap_reason(),
            CapabilityKey::Editing => self.editing.gap_reason(),
            CapabilityKey::Deletion => self.deletion.gap_reason(),
            CapabilityKey::Reactions => self.reactions.gap_reason(),
            CapabilityKey::ReadState => self.read_state.gap_reason(),
            CapabilityKey::History => self.history.gap_reason(),
            CapabilityKey::Audience => self.audience.gap_reason(),
            CapabilityKey::Interactivity => self.interactivity.gap_reason(),
            CapabilityKey::Signals => self.signals.gap_reason(),
            CapabilityKey::NativeLinks => self.native_links.gap_reason(),
            CapabilityKey::Directory => self.directory.gap_reason(),
            CapabilityKey::LiveTurn => self.live_turn.gap_reason(),
        }
    }

    /// True when the named domain is `Available` or `Degraded`.
    pub fn is_usable(&self, key: CapabilityKey) -> bool {
        match key {
            CapabilityKey::Threads => self.threads.is_usable(),
            CapabilityKey::ReplyQuote => self.reply_quote.is_usable(),
            CapabilityKey::RichText => self.rich_text.is_usable(),
            CapabilityKey::Attachments => self.attachments.is_usable(),
            CapabilityKey::Cards => self.cards.is_usable(),
            CapabilityKey::Editing => self.editing.is_usable(),
            CapabilityKey::Deletion => self.deletion.is_usable(),
            CapabilityKey::Reactions => self.reactions.is_usable(),
            CapabilityKey::ReadState => self.read_state.is_usable(),
            CapabilityKey::History => self.history.is_usable(),
            CapabilityKey::Audience => self.audience.is_usable(),
            CapabilityKey::Interactivity => self.interactivity.is_usable(),
            CapabilityKey::Signals => self.signals.is_usable(),
            CapabilityKey::NativeLinks => self.native_links.is_usable(),
            CapabilityKey::Directory => self.directory.is_usable(),
            CapabilityKey::LiveTurn => self.live_turn.is_usable(),
        }
    }
}

/// Handshake result returned by `hello` (strict exact `protocol_version == 2`).
#[derive(Clone, PartialEq, Debug, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct ChannelHello {
    pub protocol_version: u32,
    pub plugin_id: PluginId,
    pub plugin_version: String,
    pub platform_code: PlatformCode,
    pub profiles: Vec<ProfileDecl>,
    pub account_mode: AccountMode,
    pub realm: RealmId,
    /// Structured tenant/organization classification determined by the plugin on connect.
    #[serde(default)]
    pub tenant: TenantInfo,
    /// Optional organization profile for `self_principal` (only valid when `tenant.kind == Enterprise`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub self_org_profile: Option<OrgMemberProfile>,
    pub self_principal: PrincipalRef,
    pub auth_state: AuthState,
    pub write_policy: WritePolicy,
    pub time_precision_ms: u32,
    pub time_ms: TimestampMs,
    pub limits: ChannelLimits,
    pub capabilities: ChannelCapabilities,
}

impl ChannelHello {
    /// Canonical multi-account identity quadruple uniquely identifying one connected account for
    /// a plugin (`(plugin_id, account_mode, realm, self_principal.id)`).
    pub fn account_identity_key(&self) -> (&PluginId, AccountMode, &RealmId, &PrincipalId) {
        (
            &self.plugin_id,
            self.account_mode,
            &self.realm,
            &self.self_principal.id,
        )
    }

    /// Validates protocol version, identifiers, tenant/org invariants, timestamp bounds,
    /// precision, directory spec limits, and profile declaration against the current system clock.
    pub fn validate(&self) -> Result<(), ChannelError> {
        self.validate_at(TimestampMs::now_utc())
    }

    /// Deterministic validation against an explicit reference clock `now`.
    pub fn validate_at(&self, now: TimestampMs) -> Result<(), ChannelError> {
        if self.protocol_version != CHANNEL_PROTOCOL_VERSION {
            return Err(ChannelError {
                code: ChannelErrorCode::UnsupportedVersion,
                retry: RetryDirective::Never,
                scope: ErrorScope::Connection,
                detail: ErrorDetail::UnsupportedVersion {
                    supported: vec![CHANNEL_PROTOCOL_VERSION],
                },
                platform_raw_code: None,
            });
        }
        if !is_valid_code_id(self.plugin_id.as_str()) {
            return Err(ChannelError::invalid_field("plugin_id", "invalid_code_id"));
        }
        if self.plugin_version.trim().is_empty() {
            return Err(ChannelError::invalid_field("plugin_version", "empty"));
        }
        if !is_valid_code_id(self.platform_code.as_str()) {
            return Err(ChannelError::invalid_field(
                "platform_code",
                "invalid_code_id",
            ));
        }
        if !is_valid_code_id(self.realm.as_str()) {
            return Err(ChannelError::invalid_field("realm", "invalid_code_id"));
        }
        self.tenant.validate()?;
        if let Some(org_profile) = &self.self_org_profile {
            if self.tenant.kind != TenantKind::Enterprise {
                return Err(ChannelError::invalid_field(
                    "self_org_profile",
                    "only_valid_for_enterprise_tenant",
                ));
            }
            org_profile.validate()?;
        }
        if let Some(dir) = self.capabilities.directory.spec()
            && !(1..=MAX_DIRECTORY_PAGE_LIMIT).contains(&dir.max_page_limit)
        {
            return Err(ChannelError::invalid_field(
                "capabilities.directory.max_page_limit",
                "out_of_range",
            ));
        }
        if let Some(lt) = self.capabilities.live_turn.spec() {
            if !(MIN_LIVE_TURN_STREAM_INTERVAL_MS..=MAX_LIVE_TURN_STREAM_INTERVAL_MS)
                .contains(&lt.stream_update_interval_ms)
            {
                return Err(ChannelError::invalid_field(
                    "capabilities.live_turn.stream_update_interval_ms",
                    "out_of_range",
                ));
            }
            if let Some(max_chars) = lt.max_card_answer_chars
                && max_chars == 0
            {
                return Err(ChannelError::invalid_field(
                    "capabilities.live_turn.max_card_answer_chars",
                    "must_be_positive",
                ));
            }
        }
        if !is_valid_opaque_id(self.self_principal.id.as_str()) {
            return Err(ChannelError::invalid_field(
                "self_principal.id",
                "invalid_opaque_id",
            ));
        }
        if !(MIN_TIME_PRECISION_MS..=MAX_TIME_PRECISION_MS).contains(&self.time_precision_ms) {
            return Err(ChannelError::invalid_field(
                "time_precision_ms",
                "out_of_range",
            ));
        }
        if !self.time_ms.is_in_bounds(now) {
            return Err(ChannelError::invalid_field("time_ms", "out_of_bounds"));
        }
        if !self
            .profiles
            .iter()
            .any(|p| p.id == super::CHANNEL_PROFILE_ID)
        {
            return Err(ChannelError::invalid_field(
                "profiles",
                "missing_channel_v2_profile",
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unavail_caps() -> ChannelCapabilities {
        let u = CapabilityGapReason::PlatformUnsupported;
        ChannelCapabilities {
            threads: CapabilityState::unavailable(u.clone()),
            reply_quote: CapabilityState::unavailable(u.clone()),
            rich_text: CapabilityState::unavailable(u.clone()),
            attachments: CapabilityState::unavailable(u.clone()),
            cards: CapabilityState::unavailable(u.clone()),
            editing: CapabilityState::unavailable(u.clone()),
            deletion: CapabilityState::unavailable(u.clone()),
            reactions: CapabilityState::unavailable(u.clone()),
            read_state: CapabilityState::unavailable(u.clone()),
            history: CapabilityState::unavailable(u.clone()),
            audience: CapabilityState::unavailable(u.clone()),
            interactivity: CapabilityState::unavailable(u.clone()),
            signals: CapabilityState::unavailable(u.clone()),
            native_links: CapabilityState::unavailable(u.clone()),
            directory: CapabilityState::unavailable(u.clone()),
            live_turn: CapabilityState::unavailable(u),
        }
    }

    fn sample_hello(tenant: TenantInfo) -> ChannelHello {
        let now = TimestampMs::new(1_796_140_800_000);
        ChannelHello {
            protocol_version: CHANNEL_PROTOCOL_VERSION,
            plugin_id: PluginId::new("example-im"),
            plugin_version: "0.2.0".to_string(),
            platform_code: PlatformCode::new("example_chat"),
            profiles: vec![ProfileDecl {
                id: super::super::CHANNEL_PROFILE_ID.to_string(),
                spec_version: DEFAULT_SPEC_VERSION,
                capabilities: vec!["im.core".to_string()],
            }],
            account_mode: AccountMode::Bot,
            realm: RealmId::new("acme-7f3a"),
            tenant,
            self_org_profile: None,
            self_principal: PrincipalRef::bot("u_bot_1", "Steve Bot"),
            auth_state: AuthState::Ready,
            write_policy: WritePolicy::Allowed,
            time_precision_ms: 1,
            time_ms: now,
            limits: ChannelLimits::default(),
            capabilities: unavail_caps(),
        }
    }

    #[test]
    fn personal_tenant_rejects_org_name_domains_and_self_org_profile() {
        let now = TimestampMs::new(1_796_140_800_000);
        let ok = sample_hello(TenantInfo::personal());
        assert!(ok.validate_at(now).is_ok());

        let mut bad_name = sample_hello(TenantInfo::personal());
        bad_name.tenant.name = Some("Fake Corp".to_string());
        assert_eq!(
            bad_name.validate_at(now).unwrap_err().code,
            ChannelErrorCode::InvalidRequest
        );

        let mut bad_domain = sample_hello(TenantInfo::personal());
        bad_domain.tenant.verified_domains = vec!["example.com".to_string()];
        assert_eq!(
            bad_domain.validate_at(now).unwrap_err().code,
            ChannelErrorCode::InvalidRequest
        );

        let mut bad_profile = sample_hello(TenantInfo::personal());
        bad_profile.self_org_profile = Some(OrgMemberProfile {
            department_chain: Vec::new(),
            title: Some("Engineer".to_string()),
            work_location: None,
            manager_id: None,
            active: true,
        });
        assert_eq!(
            bad_profile.validate_at(now).unwrap_err().code,
            ChannelErrorCode::InvalidRequest
        );
    }

    #[test]
    fn enterprise_tenant_accepts_org_profile_and_enforces_dept_chain_depth() {
        let now = TimestampMs::new(1_796_140_800_000);
        let mut tenant = TenantInfo::enterprise("acme-7f3a", "Acme Corp");
        tenant.verified_domains = vec!["acme.example".to_string()];
        let mut hello = sample_hello(tenant);
        hello.self_org_profile = Some(OrgMemberProfile {
            title: Some("Staff Engineer".to_string()),
            work_location: Some(WorkLocation {
                city: Some("Zurich".to_string()),
                region: None,
                country_code: Some("CH".to_string()),
                site: None,
            }),
            department_chain: vec![DepartmentRef {
                id: DepartmentId::new("dept_root"),
                name: "Engineering".to_string(),
                parent_id: None,
            }],
            manager_id: Some(PrincipalId::new("u_mgr_1")),
            active: true,
        });
        assert!(hello.validate_at(now).is_ok());

        // Exceeding MAX_DEPT_CHAIN_DEPTH fails deterministically.
        hello.self_org_profile.as_mut().unwrap().department_chain = (0..=MAX_DEPT_CHAIN_DEPTH)
            .map(|i| DepartmentRef {
                id: DepartmentId::new(format!("dept_{i}")),
                name: format!("Dept {i}"),
                parent_id: None,
            })
            .collect();
        assert_eq!(
            hello.validate_at(now).unwrap_err().code,
            ChannelErrorCode::InvalidRequest
        );
    }

    #[test]
    fn work_location_validates_control_bytes_lengths_and_defaults() {
        let now = TimestampMs::new(1_796_140_800_000);
        let mut tenant = TenantInfo::enterprise("acme-7f3a", "Acme Corp");
        tenant.verified_domains = vec!["acme.example".to_string()];

        for bad in [
            WorkLocation {
                city: Some("Zurich\nInjected".to_string()),
                ..Default::default()
            },
            WorkLocation {
                region: Some("ZH\x00".to_string()),
                ..Default::default()
            },
            WorkLocation {
                site: Some("Bldg\x1b[31m".to_string()),
                ..Default::default()
            },
            WorkLocation {
                country_code: Some("US\x7f".to_string()),
                ..Default::default()
            },
            WorkLocation {
                city: Some("x".repeat(MAX_TENANT_NAME_BYTES + 1)),
                ..Default::default()
            },
            WorkLocation {
                country_code: Some("x".repeat(MAX_COUNTRY_CODE_BYTES + 1)),
                ..Default::default()
            },
        ] {
            let mut hello = sample_hello(tenant.clone());
            hello.self_org_profile = Some(OrgMemberProfile {
                department_chain: Vec::new(),
                title: None,
                work_location: Some(bad),
                manager_id: None,
                active: true,
            });
            assert_eq!(
                hello.validate_at(now).unwrap_err().code,
                ChannelErrorCode::InvalidRequest
            );
        }

        // Legacy payloads omitting `provides_work_location` and `work_location` deserialize cleanly.
        let spec: DirectorySpec = serde_json::from_str(
            r#"{
                "supports_self_context": true,
                "supports_people_lookup": false,
                "supports_department_list": false,
                "supports_department_members": false,
                "supports_search": false,
                "provides_reporting_line": false,
                "max_page_limit": 50
            }"#,
        )
        .expect("legacy DirectorySpec json");
        assert!(!spec.provides_work_location);

        let profile: OrgMemberProfile =
            serde_json::from_str(r#"{"title": "Engineer"}"#).expect("legacy OrgMemberProfile json");
        assert_eq!(profile.work_location, None);
    }

    #[test]
    fn account_identity_key_distinguishes_multi_account_quadruple() {
        let a = sample_hello(TenantInfo::enterprise("acme-1", "Acme"));
        let mut b = sample_hello(TenantInfo::enterprise("acme-2", "Acme Two"));
        b.realm = RealmId::new("acme-2");
        assert_ne!(a.account_identity_key(), b.account_identity_key());
        assert_eq!(
            a.account_identity_key(),
            (
                &PluginId::new("example-im"),
                AccountMode::Bot,
                &RealmId::new("acme-7f3a"),
                &PrincipalId::new("u_bot_1"),
            )
        );
    }
}
