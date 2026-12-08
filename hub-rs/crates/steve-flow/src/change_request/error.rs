//! Typed error contract for the platform-neutral change-request automation engine.

use thiserror::Error;

/// Errors returned by hosting-platform adapters and deterministic pipeline orchestration.
#[derive(Debug, Error)]
pub enum ChangeRequestError {
    #[error("change request host `{0}` is not registered")]
    HostNotRegistered(String),

    #[error("change request target not found: {0}")]
    NotFound(String),

    #[error("unauthorized hosting platform operation: {0}")]
    Unauthorized(String),

    #[error("change request conflict: {0}")]
    Conflict(String),

    #[error("invalid review verdict: {0}")]
    InvalidVerdict(String),

    #[error("pre-merge gate `{gate}` failed: {detail}")]
    GateFailed { gate: &'static str, detail: String },

    #[error("invalid repository pre-merge configuration: {0}")]
    ConfigError(String),

    #[error("storage error: {0}")]
    Store(String),

    #[error("core orchestrator error: {0}")]
    Core(String),

    #[error("hosting provider error: {0}")]
    Provider(String),
}

impl From<steve_store::StoreError> for ChangeRequestError {
    fn from(e: steve_store::StoreError) -> Self {
        Self::Store(e.to_string())
    }
}

impl From<serde_json::Error> for ChangeRequestError {
    fn from(e: serde_json::Error) -> Self {
        Self::InvalidVerdict(e.to_string())
    }
}

impl From<regex::Error> for ChangeRequestError {
    fn from(e: regex::Error) -> Self {
        Self::ConfigError(e.to_string())
    }
}
