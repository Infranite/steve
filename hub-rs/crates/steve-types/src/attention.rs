//! Shared contract types for the two-column first-screen attention model (`#1205`).

use serde::{Deserialize, Serialize};

/// Minimum away duration (30 minutes) before displaying the away summary line.
/// Absences shorter than one meeting do not need recovery context.
pub const AWAY_SUMMARY_MIN_GAP_MS: i64 = 30 * 60 * 1000;

/// Live operational state of the workspace Digest Bot binding (`GET /api/digest/bot`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum DigestState {
    Unbound,
    Running,
    Paused { reason: String },
}

/// Response from `PUT /api/me/attention/seen`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct AttentionSeenResponse {
    pub seen_at: i64,
}

/// Typed away-summary counts returned by `GET /api/me/attention/since`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct AttentionSinceResponse {
    pub seen_at: Option<i64>,
    pub now: i64,
    pub away_ms: i64,
    pub show: bool,
    pub done_count: u64,
    pub new_todos_count: u64,
    pub inferred_todos_count: u64,
    pub new_decisions_count: u64,
}

/// Explicit reason attached when dropping a todo via `POST /api/digest/todos/{id}`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum TodoDropReason {
    NotMine,
}

impl TodoDropReason {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::NotMine => "not_mine",
        }
    }
}
