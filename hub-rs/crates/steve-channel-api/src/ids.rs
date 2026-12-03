//! Strongly-typed remote identifiers, timestamps, principals, and message locators for
//! `channel.v2`.
//!
//! All identifiers in this module are **remote/external** identifiers scoped to a plugin
//! connection's `realm` (never Hub-minted internal IDs such as `spc_...`, `cm_...`, or `fp:...`).
//! Remote space IDs are named [`RemoteSpaceId`] so they never collide with `steve_types::SpaceId`.

use std::fmt;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use super::{
    HUB_INTERNAL_ID_PREFIX, MAX_CURSOR_BYTES, MAX_FUTURE_SKEW_MS, MAX_IDEMPOTENCY_KEY_BYTES,
    MAX_OPAQUE_ID_BYTES, MAX_REALM_CODE_BYTES, MIN_TIMESTAMP_MS,
};

macro_rules! id_newtype {
    ($(#[$meta:meta])* $name:ident) => {
        $(#[$meta])*
        #[derive(Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Debug, Serialize, Deserialize)]
        #[cfg_attr(test, derive(ts_rs::TS))]
        #[serde(transparent)]
        pub struct $name(String);

        impl $name {
            pub fn new(value: impl Into<String>) -> Self {
                Self(value.into())
            }

            pub fn as_str(&self) -> &str {
                &self.0
            }

            pub fn is_empty(&self) -> bool {
                self.0.is_empty()
            }
        }

        impl From<String> for $name {
            fn from(value: String) -> Self {
                Self(value)
            }
        }

        impl From<&str> for $name {
            fn from(value: &str) -> Self {
                Self(value.to_owned())
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                self.0.fmt(f)
            }
        }
    };
}

id_newtype!(
    /// Stable plugin identifier (1–64 bytes of `[a-z0-9._-]`).
    PluginId
);
id_newtype!(
    /// Metadata-only platform code (1–64 bytes of `[a-z0-9._-]`). Core logic MUST NOT branch on it.
    PlatformCode
);
id_newtype!(
    /// Stable tenant/workspace namespace at the remote platform (1–64 bytes of `[a-z0-9._-]`).
    RealmId
);
id_newtype!(
    /// Remote conversation container identifier (DM, self-note, group, channel, or forum).
    RemoteSpaceId
);
id_newtype!(
    /// Remote thread or topic identifier inside or linked to a space.
    ThreadId
);
id_newtype!(
    /// Stable per-connection delivery identifier of a message.
    MessageSourceId
);
id_newtype!(
    /// Canonical platform message identifier, when the platform assigns one.
    PlatformMessageId
);
id_newtype!(
    /// Opaque media asset identifier resolved out-of-band via the media channel.
    AssetId
);
id_newtype!(
    /// Stable deduplication identifier of an inbound event envelope.
    EventId
);
id_newtype!(
    /// Opaque resumable stream position token.
    SyncCursor
);
id_newtype!(
    /// Caller-supplied write deduplication key (1–128 bytes of `[A-Za-z0-9._:-]`).
    IdempotencyKey
);
id_newtype!(
    /// Stable identifier of an interactive card button, select menu, or action.
    ActionId
);
id_newtype!(
    /// Per-callback identifier used to acknowledge an interaction within its deadline.
    InteractionId
);
id_newtype!(
    /// Platform identifier of a placed reaction, when needed to remove it.
    ReactionId
);
id_newtype!(
    /// Primary remote identifier of a human user, bot, or system principal within a realm.
    PrincipalId
);
id_newtype!(
    /// Active subscription handle returned by `changes.subscribe`.
    SubscriptionId
);
id_newtype!(
    /// Opaque token identifying a merged-forward bundle that can be expanded on demand.
    ForwardExpandRef
);
id_newtype!(
    /// Opaque remote organization department identifier within a tenant.
    DepartmentId
);
id_newtype!(
    /// Stable per-turn identifier for live turn streaming (`turns.open` / `turns.event` / `turns.close`).
    TurnId
);
id_newtype!(
    /// Stable identifier for a fail-closed interactive approval or structured human-input prompt.
    PromptRequestId
);

/// UTC Unix timestamp in milliseconds.
#[derive(
    Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Debug, Default, Serialize, Deserialize,
)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(transparent)]
pub struct TimestampMs(#[cfg_attr(test, ts(type = "number"))] pub i64);

impl TimestampMs {
    pub const fn new(ms: i64) -> Self {
        Self(ms)
    }

    pub fn now_utc() -> Self {
        let ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(MIN_TIMESTAMP_MS, |d| d.as_millis() as i64);
        Self(ms)
    }

    pub const fn as_i64(self) -> i64 {
        self.0
    }

    /// True when the timestamp is within protocol bounds (`[2000-01-01, now + 24h]`).
    pub fn is_in_bounds(self, now: TimestampMs) -> bool {
        self.0 >= MIN_TIMESTAMP_MS && self.0 <= now.0.saturating_add(MAX_FUTURE_SKEW_MS)
    }
}

/// Validates a general remote opaque identifier (`1..=256` bytes, no ASCII control chars, never
/// starting with the reserved Hub prefix `fp:`).
pub fn is_valid_opaque_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= MAX_OPAQUE_ID_BYTES
        && !value.starts_with(HUB_INTERNAL_ID_PREFIX)
        && value.bytes().all(|b| b >= 0x20 && b != 0x7f)
}

/// Validates an opaque identifier that is placed directly into a single URL path segment (such as
/// `/v2/media/{asset_id}` or proxied avatar asset IDs): must satisfy [`is_valid_opaque_id`],
/// must not be `.` or `..`, and must not contain whitespace, path separators (`/`, `\`),
/// query/fragment delimiters (`?`, `#`), or percent escapes (`%`).
pub fn is_valid_path_segment_id(value: &str) -> bool {
    is_valid_opaque_id(value)
        && value != "."
        && value != ".."
        && !value
            .chars()
            .any(|c| c.is_whitespace() || matches!(c, '/' | '\\' | '?' | '#' | '%'))
}

/// Validates a resumable stream position token (`1..=1024` bytes, no ASCII control chars).
pub fn is_valid_sync_cursor(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= MAX_CURSOR_BYTES
        && value.bytes().all(|b| b >= 0x20 && b != 0x7f)
}

/// Validates `plugin_id`, `platform_code`, or `realm` (`1..=64` bytes of `[a-z0-9._-]`).
pub fn is_valid_code_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= MAX_REALM_CODE_BYTES
        && value.bytes().all(|b| {
            b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'_' | b'-')
        })
}

/// Validates a write idempotency key (`1..=128` bytes of `[A-Za-z0-9._:-]`).
pub fn is_valid_idempotency_key(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= MAX_IDEMPOTENCY_KEY_BYTES
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'-'))
}

/// Kind of cross-application identity correlation key.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Debug, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum IdentityKeyKind {
    /// Cross-app union ID issued by the same platform tenant.
    UnionId,
    /// Verified email address.
    Email,
    /// Platform-wide global handle (e.g. MXID or global user ID).
    GlobalHandle,
    /// Tenant-scoped human user ID shared across connections in the same tenant.
    TenantUserId,
}

/// One stable cross-application correlation key for a principal.
#[derive(Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Debug, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct IdentityKey {
    pub kind: IdentityKeyKind,
    pub value: String,
}

impl IdentityKey {
    pub fn new(kind: IdentityKeyKind, value: impl Into<String>) -> Self {
        Self {
            kind,
            value: value.into(),
        }
    }
}

/// What kind of actor a principal represents.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum PrincipalKind {
    Human,
    Bot,
    System,
    ExternalGuest,
    Unknown,
}

/// Provenance of a resolved principal display name across the plugin's 4-tier fallback chain.
///
/// Used by Hub's persisted roster (`channel_names`) for monotonic precedence updates so lower-tier
/// fallbacks never overwrite authoritative directory names, and so Hub/UI never relies on
/// platform-specific opaque ID prefix regexes.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum NameResolutionSource {
    /// Tier 1: authoritative organization/contact directory lookup.
    Directory,
    /// Tier 2: author or `@mention` display name carried directly inside a message payload.
    MessageInline,
    /// Tier 3: persistent bounded LRU roster (`name-book.json` / Hub `channel_names`).
    CachedRoster,
    /// Tier 4a: lazy resumable space member pagination.
    MemberScan,
    /// Tier 4b: bounded surrounding-window `@mention` scan.
    MentionWindow,
    /// Display name could not be resolved; UI renders neutral fallback.
    Unresolved,
}

impl NameResolutionSource {
    /// Monotonic confidence rank used when merging display names into the Hub roster:
    /// `Directory > MemberScan > MessageInline > MentionWindow > CachedRoster > Unresolved`.
    pub const fn priority_rank(self) -> u8 {
        match self {
            Self::Directory => 5,
            Self::MemberScan => 4,
            Self::MessageInline => 3,
            Self::MentionWindow => 2,
            Self::CachedRoster => 1,
            Self::Unresolved => 0,
        }
    }
}

/// Strongly-typed reference to a user, bot, or system actor on the remote platform.
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct PrincipalRef {
    pub id: PrincipalId,
    pub kind: PrincipalKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name_source: Option<NameResolutionSource>,
    /// Direct public HTTPS avatar URL, when the upstream platform serves a cookie-free URL.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub avatar_url: Option<String>,
    /// Opaque media asset id resolved via `media.download`, when avatar bytes require authenticated
    /// proxy download through the plugin/gateway.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub avatar_asset_id: Option<AssetId>,
    #[serde(default)]
    pub is_external: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cross_app_keys: Vec<IdentityKey>,
}

impl PrincipalRef {
    pub fn human(id: impl Into<PrincipalId>, display_name: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            kind: PrincipalKind::Human,
            display_name: Some(display_name.into()),
            name_source: None,
            avatar_url: None,
            avatar_asset_id: None,
            is_external: false,
            cross_app_keys: Vec::new(),
        }
    }

    pub fn bot(id: impl Into<PrincipalId>, display_name: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            kind: PrincipalKind::Bot,
            display_name: Some(display_name.into()),
            name_source: None,
            avatar_url: None,
            avatar_asset_id: None,
            is_external: false,
            cross_app_keys: Vec::new(),
        }
    }

    pub fn system(id: impl Into<PrincipalId>) -> Self {
        Self {
            id: id.into(),
            kind: PrincipalKind::System,
            display_name: None,
            name_source: None,
            avatar_url: None,
            avatar_asset_id: None,
            is_external: false,
            cross_app_keys: Vec::new(),
        }
    }

    pub fn with_name_source(mut self, source: NameResolutionSource) -> Self {
        self.name_source = Some(source);
        self
    }

    pub fn with_cross_app_key(mut self, key: IdentityKey) -> Self {
        if !self.cross_app_keys.contains(&key) {
            self.cross_app_keys.push(key);
        }
        self
    }

    pub fn with_external(mut self, external: bool) -> Self {
        self.is_external = external;
        self
    }

    /// Readable label for deterministic Layer-2 fallback rendering.
    pub fn readable_label(&self) -> &str {
        self.display_name
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| self.id.as_str())
    }
}

/// Identifies a message on the remote platform by `source_id`, `platform_id`, or both.
///
/// Every method in `channel.v2` that targets a message MUST resolve either identifier so
/// source-only adapters and platform-ID adapters share one contract.
#[derive(Clone, PartialEq, Eq, Hash, Debug, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct MessageLocator {
    pub space_id: RemoteSpaceId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_id: Option<MessageSourceId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub platform_id: Option<PlatformMessageId>,
}

impl MessageLocator {
    pub fn from_source(
        space_id: impl Into<RemoteSpaceId>,
        source_id: impl Into<MessageSourceId>,
    ) -> Self {
        Self {
            space_id: space_id.into(),
            source_id: Some(source_id.into()),
            platform_id: None,
        }
    }

    pub fn from_platform(
        space_id: impl Into<RemoteSpaceId>,
        platform_id: impl Into<PlatformMessageId>,
    ) -> Self {
        Self {
            space_id: space_id.into(),
            source_id: None,
            platform_id: Some(platform_id.into()),
        }
    }

    pub fn both(
        space_id: impl Into<RemoteSpaceId>,
        source_id: impl Into<MessageSourceId>,
        platform_id: impl Into<PlatformMessageId>,
    ) -> Self {
        Self {
            space_id: space_id.into(),
            source_id: Some(source_id.into()),
            platform_id: Some(platform_id.into()),
        }
    }

    /// True when `space_id` is valid and at least one of `source_id` / `platform_id` is present
    /// and valid.
    pub fn is_valid(&self) -> bool {
        if !is_valid_opaque_id(self.space_id.as_str()) {
            return false;
        }
        let has_any = self.source_id.is_some() || self.platform_id.is_some();
        let src_ok = self
            .source_id
            .as_ref()
            .is_none_or(|id| is_valid_opaque_id(id.as_str()));
        let plat_ok = self
            .platform_id
            .as_ref()
            .is_none_or(|id| is_valid_opaque_id(id.as_str()));
        has_any && src_ok && plat_ok
    }

    /// True if both locators refer to the same message within the same space via either key.
    pub fn matches(&self, other: &Self) -> bool {
        if self.space_id != other.space_id {
            return false;
        }
        let same_src = matches!(
            (&self.source_id, &other.source_id),
            (Some(a), Some(b)) if a == b
        );
        let same_plat = matches!(
            (&self.platform_id, &other.platform_id),
            (Some(a), Some(b)) if a == b
        );
        same_src || same_plat
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn name_resolution_source_priority_is_strictly_ordered() {
        let chain = [
            NameResolutionSource::Unresolved,
            NameResolutionSource::CachedRoster,
            NameResolutionSource::MentionWindow,
            NameResolutionSource::MessageInline,
            NameResolutionSource::MemberScan,
            NameResolutionSource::Directory,
        ];
        for pair in chain.windows(2) {
            assert!(
                pair[0].priority_rank() < pair[1].priority_rank(),
                "{:?} should rank below {:?}",
                pair[0],
                pair[1]
            );
        }
    }

    #[test]
    fn department_id_validates_as_opaque_id() {
        let dept = DepartmentId::new("dept_eng_42");
        assert!(is_valid_opaque_id(dept.as_str()));
        assert!(!is_valid_opaque_id("fp:dept_forbidden"));
        let p = PrincipalRef::human("u_1", "Ada").with_name_source(NameResolutionSource::Directory);
        assert_eq!(p.name_source, Some(NameResolutionSource::Directory));
    }

    #[test]
    fn path_segment_id_rejects_dot_segments_and_separators() {
        assert!(is_valid_path_segment_id("a.c.oc_1.a2V5"));
        assert!(is_valid_path_segment_id("img_v3_001-ok"));
        for bad in [
            "",
            ".",
            "..",
            "../admin",
            "a/b",
            "a\\b",
            "a?b=1",
            "a#frag",
            "a%2fb",
            "has space",
            "fp:reserved",
            "ctrl\nchar",
        ] {
            assert!(
                !is_valid_path_segment_id(bad),
                "expected path segment rejection for {bad:?}"
            );
        }
    }
}
