//! Strongly-typed error taxonomy for `channel.v2`, with lossless conversion to
//! [`steve_types::Error`].
//!
//! Zero natural-language prose drives Hub control flow: every failure carries a canonical
//! [`ChannelErrorCode`], explicit [`RetryDirective`], [`ErrorScope`], and typed [`ErrorDetail`].

use std::fmt;

use serde::{Deserialize, Serialize};

use super::capabilities::{AccountMode, CapabilityGapReason, CapabilityKey};

/// Canonical error classification across all `channel.v2` operations.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum ChannelErrorCode {
    AuthExpired,
    AuthRevoked,
    SessionLocked,
    AccountChanged,
    PermissionDenied,
    WriteForbidden,
    TargetForbidden,
    SpaceNotFound,
    ThreadNotFound,
    MessageNotFound,
    MessageNotEditable,
    NotSpaceMember,
    SpaceArchived,
    ContentTooLarge,
    AttachmentInvalid,
    UnsupportedContent,
    RateLimited,
    UpstreamUnavailable,
    NetworkTimeout,
    CallbackDeadlineMissed,
    IdempotencyConflict,
    CursorUnknown,
    CursorTooOld,
    CapabilityUnsupported,
    InvalidRequest,
    NotReady,
    UnsupportedVersion,
    InternalError,
}

impl ChannelErrorCode {
    /// Stable bounded code string suitable for metrics labels and wire diagnostics.
    pub const fn as_code(self) -> &'static str {
        match self {
            Self::AuthExpired => "auth_expired",
            Self::AuthRevoked => "auth_revoked",
            Self::SessionLocked => "session_locked",
            Self::AccountChanged => "account_changed",
            Self::PermissionDenied => "permission_denied",
            Self::WriteForbidden => "write_forbidden",
            Self::TargetForbidden => "target_forbidden",
            Self::SpaceNotFound => "space_not_found",
            Self::ThreadNotFound => "thread_not_found",
            Self::MessageNotFound => "message_not_found",
            Self::MessageNotEditable => "message_not_editable",
            Self::NotSpaceMember => "not_space_member",
            Self::SpaceArchived => "space_archived",
            Self::ContentTooLarge => "content_too_large",
            Self::AttachmentInvalid => "attachment_invalid",
            Self::UnsupportedContent => "unsupported_content",
            Self::RateLimited => "rate_limited",
            Self::UpstreamUnavailable => "upstream_unavailable",
            Self::NetworkTimeout => "network_timeout",
            Self::CallbackDeadlineMissed => "callback_deadline_missed",
            Self::IdempotencyConflict => "idempotency_conflict",
            Self::CursorUnknown => "cursor_unknown",
            Self::CursorTooOld => "cursor_too_old",
            Self::CapabilityUnsupported => "capability_unsupported",
            Self::InvalidRequest => "invalid_request",
            Self::NotReady => "not_ready",
            Self::UnsupportedVersion => "unsupported_version",
            Self::InternalError => "internal_error",
        }
    }

    /// Corresponding JSON-RPC 2.0 wire error code (§8 of `protocol.rs`).
    pub const fn json_rpc_code(self) -> i64 {
        match self {
            Self::InvalidRequest => -32602,
            Self::CapabilityUnsupported => -32601,
            Self::InternalError => -32603,
            Self::NotReady => -32000,
            Self::UnsupportedVersion => -32001,
            Self::AuthExpired => -32002,
            Self::AuthRevoked => -32003,
            Self::SessionLocked => -32004,
            Self::AccountChanged => -32005,
            Self::WriteForbidden => -32006,
            Self::RateLimited => -32007,
            Self::SpaceNotFound => -32008,
            Self::PermissionDenied => -32009,
            Self::CursorUnknown => -32010,
            Self::CursorTooOld => -32011,
            Self::ContentTooLarge => -32012,
            Self::IdempotencyConflict => -32013,
            Self::UpstreamUnavailable => -32014,
            Self::NetworkTimeout => -32015,
            Self::TargetForbidden => -32016,
            Self::ThreadNotFound => -32017,
            Self::MessageNotFound => -32018,
            Self::MessageNotEditable => -32019,
            Self::NotSpaceMember => -32020,
            Self::SpaceArchived => -32021,
            Self::AttachmentInvalid => -32022,
            Self::UnsupportedContent => -32023,
            Self::CallbackDeadlineMissed => -32024,
        }
    }
}

/// Deterministic retry guidance attached to every [`ChannelError`].
#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RetryDirective {
    Never,
    AfterMs {
        #[cfg_attr(test, ts(type = "number"))]
        delay_ms: u64,
    },
    Backoff,
}

/// Blast radius of a [`ChannelError`].
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum ErrorScope {
    Operation,
    TargetSpace,
    Connection,
}

/// Typed structured details carried alongside a [`ChannelErrorCode`].
#[derive(Clone, PartialEq, Eq, Debug, Default, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ErrorDetail {
    #[default]
    None,
    MissingScope {
        scope_code: String,
    },
    LimitExceeded {
        limit_name: String,
        #[cfg_attr(test, ts(type = "number"))]
        max_value: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(type = "number | null"))]
        actual_value: Option<u64>,
    },
    RateLimited {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(type = "number | null"))]
        retry_after_ms: Option<u64>,
    },
    UnsupportedCapability {
        capability: CapabilityKey,
        reason: CapabilityGapReason,
    },
    UnsupportedVersion {
        supported: Vec<u32>,
    },
    AccountMismatch {
        expected_mode: AccountMode,
        actual_mode: AccountMode,
    },
    InvalidField {
        field: String,
        reason_code: String,
    },
    CallbackExpired {
        deadline_ms: u32,
        #[cfg_attr(test, ts(type = "number"))]
        elapsed_ms: u64,
    },
}

/// Canonical typed error returned by every [`super::ChannelDriver`] operation.
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct ChannelError {
    pub code: ChannelErrorCode,
    pub retry: RetryDirective,
    pub scope: ErrorScope,
    #[serde(default)]
    pub detail: ErrorDetail,
    /// Optional raw platform diagnostic code for logs only; never shown verbatim as UI copy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub platform_raw_code: Option<String>,
}

impl ChannelError {
    pub fn capability_unsupported(capability: CapabilityKey, reason: CapabilityGapReason) -> Self {
        Self {
            code: ChannelErrorCode::CapabilityUnsupported,
            retry: RetryDirective::Never,
            scope: ErrorScope::Operation,
            detail: ErrorDetail::UnsupportedCapability { capability, reason },
            platform_raw_code: None,
        }
    }

    pub fn missing_permission(scope_code: impl Into<String>) -> Self {
        Self {
            code: ChannelErrorCode::PermissionDenied,
            retry: RetryDirective::Never,
            scope: ErrorScope::Operation,
            detail: ErrorDetail::MissingScope {
                scope_code: scope_code.into(),
            },
            platform_raw_code: None,
        }
    }

    pub fn account_changed(expected_mode: AccountMode, actual_mode: AccountMode) -> Self {
        Self {
            code: ChannelErrorCode::AccountChanged,
            retry: RetryDirective::Never,
            scope: ErrorScope::Connection,
            detail: ErrorDetail::AccountMismatch {
                expected_mode,
                actual_mode,
            },
            platform_raw_code: None,
        }
    }

    pub fn idempotency_conflict() -> Self {
        Self::simple(
            ChannelErrorCode::IdempotencyConflict,
            RetryDirective::Never,
            ErrorScope::Operation,
        )
    }

    pub fn write_forbidden() -> Self {
        Self::simple(
            ChannelErrorCode::WriteForbidden,
            RetryDirective::Never,
            ErrorScope::Connection,
        )
    }

    pub fn target_forbidden() -> Self {
        Self::simple(
            ChannelErrorCode::TargetForbidden,
            RetryDirective::Never,
            ErrorScope::TargetSpace,
        )
    }

    pub fn rate_limited(retry_after_ms: Option<u64>) -> Self {
        Self {
            code: ChannelErrorCode::RateLimited,
            retry: match retry_after_ms {
                Some(delay_ms) => RetryDirective::AfterMs { delay_ms },
                None => RetryDirective::Backoff,
            },
            scope: ErrorScope::Operation,
            detail: ErrorDetail::RateLimited { retry_after_ms },
            platform_raw_code: None,
        }
    }

    pub fn limit_exceeded(
        code: ChannelErrorCode,
        limit_name: impl Into<String>,
        max_value: u64,
        actual_value: Option<u64>,
    ) -> Self {
        Self {
            code,
            retry: RetryDirective::Never,
            scope: ErrorScope::Operation,
            detail: ErrorDetail::LimitExceeded {
                limit_name: limit_name.into(),
                max_value,
                actual_value,
            },
            platform_raw_code: None,
        }
    }

    pub fn invalid_field(field: impl Into<String>, reason_code: impl Into<String>) -> Self {
        Self {
            code: ChannelErrorCode::InvalidRequest,
            retry: RetryDirective::Never,
            scope: ErrorScope::Operation,
            detail: ErrorDetail::InvalidField {
                field: field.into(),
                reason_code: reason_code.into(),
            },
            platform_raw_code: None,
        }
    }

    pub fn simple(code: ChannelErrorCode, retry: RetryDirective, scope: ErrorScope) -> Self {
        Self {
            code,
            retry,
            scope,
            detail: ErrorDetail::None,
            platform_raw_code: None,
        }
    }

    pub fn with_platform_raw_code(mut self, raw: impl Into<String>) -> Self {
        self.platform_raw_code = Some(raw.into());
        self
    }
}

impl From<ChannelError> for steve_types::Error {
    fn from(err: ChannelError) -> Self {
        use steve_types::{Code, Params, Retry};
        let code = match err.code {
            ChannelErrorCode::InvalidRequest
            | ChannelErrorCode::AttachmentInvalid
            | ChannelErrorCode::UnsupportedContent => Code::Invalid,
            ChannelErrorCode::AuthExpired | ChannelErrorCode::AuthRevoked => Code::Unauthenticated,
            ChannelErrorCode::PermissionDenied
            | ChannelErrorCode::WriteForbidden
            | ChannelErrorCode::TargetForbidden
            | ChannelErrorCode::NotSpaceMember
            | ChannelErrorCode::SpaceArchived => Code::Forbidden,
            ChannelErrorCode::SpaceNotFound
            | ChannelErrorCode::ThreadNotFound
            | ChannelErrorCode::MessageNotFound => Code::NotFound,
            ChannelErrorCode::IdempotencyConflict
            | ChannelErrorCode::AccountChanged
            | ChannelErrorCode::MessageNotEditable => Code::Conflict,
            ChannelErrorCode::CursorUnknown | ChannelErrorCode::CursorTooOld => Code::Stale,
            ChannelErrorCode::ContentTooLarge => Code::TooLarge,
            ChannelErrorCode::CapabilityUnsupported => Code::Unsupported,
            ChannelErrorCode::UnsupportedVersion => Code::Incompatible,
            ChannelErrorCode::SessionLocked => Code::Busy,
            ChannelErrorCode::RateLimited => Code::RateLimited,
            ChannelErrorCode::NotReady | ChannelErrorCode::UpstreamUnavailable => Code::Unavailable,
            ChannelErrorCode::NetworkTimeout | ChannelErrorCode::CallbackDeadlineMissed => {
                Code::Timeout
            }
            ChannelErrorCode::InternalError => Code::Internal,
        };
        let retry = match err.retry {
            RetryDirective::Never => Retry::Never,
            RetryDirective::AfterMs { delay_ms } => Retry::Later {
                after_ms: Some(delay_ms),
            },
            RetryDirective::Backoff => Retry::Later { after_ms: None },
        };
        Self {
            code,
            retry,
            reason: None,
            params: Params::default(),
            safe_detail: err.code.as_code().to_owned(),
            gateway: None,
        }
    }
}

impl fmt::Display for ChannelError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "channel.v2 error {}", self.code.as_code())?;
        if let Some(raw) = &self.platform_raw_code {
            write!(f, " (raw={raw})")?;
        }
        Ok(())
    }
}

impl std::error::Error for ChannelError {}
