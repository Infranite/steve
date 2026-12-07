//! Group 8 owns events and reasons for flows, flow runs, signals and calendars.
//! Associated ID labels (FlowId, FlowRunId, SignalId, CalendarId) are all defined centrally in `id.rs`.

use crate::*;
use serde::{Deserialize, Serialize};

/// Canonical outcome class of a signal / flow run.
///
/// - `Failed`: Steve itself hit an internal error (bug, DB error, unexpected failure).
/// - `Blocked`: an external environment precondition is not met (Node offline/updating,
///   harness missing/outdated/unauthenticated, connection needs reauthorization).
/// - `Ignored`: intentionally skipped with a structured [`SignalSkipReason`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum SignalOutcome {
    Pending,
    Need,
    Failed,
    Blocked,
    Item,
    Linked,
    Digest,
    Ignored,
    Recorded,
}

impl SignalOutcome {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Need => "need",
            Self::Failed => "failed",
            Self::Blocked => "blocked",
            Self::Item => "item",
            Self::Linked => "linked",
            Self::Digest => "digest",
            Self::Ignored => "ignored",
            Self::Recorded => "recorded",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "pending" => Some(Self::Pending),
            "need" => Some(Self::Need),
            "failed" => Some(Self::Failed),
            "blocked" => Some(Self::Blocked),
            "item" => Some(Self::Item),
            "linked" => Some(Self::Linked),
            "digest" => Some(Self::Digest),
            "ignored" => Some(Self::Ignored),
            "recorded" => Some(Self::Recorded),
            _ => None,
        }
    }
}

/// Structured classification for why a signal was deterministically skipped (`outcome = ignored`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum SignalSkipReason {
    /// The external object changed or became obsolete before/during handling
    /// (e.g. PR merged/closed/draft/head changed, issue closed).
    TargetStale,
    /// A deterministic rule or policy intentionally skipped handling
    /// (e.g. paired PR exists, release-only PR, repo scope policy, flow ignore step).
    RuleSkipped,
}

impl SignalSkipReason {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::TargetStale => "target_stale",
            Self::RuleSkipped => "rule_skipped",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "target_stale" => Some(Self::TargetStale),
            "rule_skipped" => Some(Self::RuleSkipped),
            _ => None,
        }
    }
}

/// External precondition category when a signal/run is `blocked`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum SignalBlockKind {
    /// Execution Node is offline, unreachable, or currently updating.
    NodeUnavailable,
    /// Model harness CLI or adapter is missing, outdated, unauthenticated, or failed probe.
    HarnessUnavailable,
    /// Connected external account/integration needs reauthorization or is paused/revoked.
    ConnectionUnavailable,
    /// Other external environment precondition is not met.
    Environment,
}

impl SignalBlockKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::NodeUnavailable => "node_unavailable",
            Self::HarnessUnavailable => "harness_unavailable",
            Self::ConnectionUnavailable => "connection_unavailable",
            Self::Environment => "environment",
        }
    }
}

/// Typed navigation destination where the owner can resolve a `blocked` precondition.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum SignalRepairTarget {
    /// Devices / Node runtime & harness setup page.
    Devices,
    /// External account / source connection page.
    Connections,
    /// Model & router settings page.
    Models,
}

/// Structured environment-block metadata attached to a `blocked` run/signal.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct SignalBlocker {
    pub kind: SignalBlockKind,
    /// Stable machine-readable reason code (e.g. `cli_too_old`, `auth_required`, `local_node_updating`).
    pub code: String,
    /// Direct repair destination for the UI.
    pub repair: SignalRepairTarget,
    /// Optional source adapter key when `repair == Connections` (e.g. `github_app`, `imap`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub adapter: Option<String>,
    /// Optional harness identifier for deduplicated summaries.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness: Option<String>,
    /// Optional node name/id for deduplicated summaries.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node: Option<String>,
}

impl SignalBlocker {
    pub fn local_node_updating() -> Self {
        Self {
            kind: SignalBlockKind::NodeUnavailable,
            code: "local_node_updating".into(),
            repair: SignalRepairTarget::Devices,
            adapter: None,
            harness: None,
            node: None,
        }
    }

    pub fn node_unavailable(code: impl Into<String>, node: Option<String>) -> Self {
        Self {
            kind: SignalBlockKind::NodeUnavailable,
            code: code.into(),
            repair: SignalRepairTarget::Devices,
            adapter: None,
            harness: None,
            node,
        }
    }

    pub fn harness_unavailable(
        code: impl Into<String>,
        harness: Option<String>,
        node: Option<String>,
    ) -> Self {
        Self {
            kind: SignalBlockKind::HarnessUnavailable,
            code: code.into(),
            repair: SignalRepairTarget::Devices,
            adapter: None,
            harness,
            node,
        }
    }

    pub fn connection_unavailable(code: impl Into<String>, adapter: Option<String>) -> Self {
        Self {
            kind: SignalBlockKind::ConnectionUnavailable,
            code: code.into(),
            repair: SignalRepairTarget::Connections,
            adapter,
            harness: None,
            node: None,
        }
    }
}

/// Complete server-side aggregated signal counts across the requested window (never truncated by `MAX_LIST`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct SignalStats {
    pub total: i64,
    pub need: i64,
    pub failed: i64,
    pub blocked: i64,
    pub item: i64,
    pub linked: i64,
    pub quiet: i64,
}

/// Server-side aggregated failed & blocked counts for a single flow in the requested window.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct FlowSignalCounts {
    pub flow_id: String,
    pub failed: i64,
    pub blocked: i64,
}

/// Server-side deduplicated summary of `blocked` signals sharing the same environment precondition.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct BlockedSignalGroup {
    pub count: i64,
    pub label: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub reason: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocker: Option<SignalBlocker>,
    pub latest: i64,
}

/// Effective status of a connector-facing flow run computed from `flow_runs.status` and `outcome`.
#[derive(
    Clone,
    Copy,
    Debug,
    PartialEq,
    Eq,
    Hash,
    Serialize,
    Deserialize,
    strum::AsRefStr,
    strum::EnumString,
)]
#[serde(rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum ConnectorRunStatus {
    Running,
    Waiting,
    Done,
    Skipped,
    Failed,
    Cancelled,
}

reasons! {
    pub enum CalendarReason = "calendar" {
        NotIcs = not_ics [Invalid] (),
        Paused = paused [Conflict] (),
        Subscribed = subscribed [Conflict] (),
        FreeBusyOnly = free_busy_only [Invalid] (),
    }
    retired {}
}

pub const REASONS: &[ReasonSet] = &[CalendarReason::SET];

#[derive(Clone, Debug, PartialEq, Eq, Serialize, strum::EnumCount)]
#[serde(tag = "type")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum AutomationEvent {
    #[serde(rename = "signal")]
    Signal { id: SignalId, ws: WorkspaceId },
    #[serde(rename = "flow")]
    Flow { id: FlowId, ws: WorkspaceId },
    #[serde(rename = "run")]
    Run {
        id: FlowRunId,
        flow_id: FlowId,
        ws: WorkspaceId,
    },
    #[serde(rename = "calendar")]
    Calendar { id: CalendarId, ws: WorkspaceId },
}

impl Scoped for AutomationEvent {
    fn scope(&self) -> Scope {
        match self {
            Self::Signal { ws, .. } => Scope::Ws(ws.clone()),
            Self::Flow { ws, .. } => Scope::Ws(ws.clone()),
            Self::Run { ws, .. } => Scope::Ws(ws.clone()),
            Self::Calendar { ws, .. } => Scope::Ws(ws.clone()),
        }
    }
}

impl AutomationEvent {
    /// The public SSE tag for this domain event.
    pub fn wire_type(&self) -> &'static str {
        match self {
            Self::Signal { .. } => "signal",
            Self::Flow { .. } => "flow",
            Self::Run { .. } => "run",
            Self::Calendar { .. } => "calendar",
        }
    }
}

impl AutomationEvent {
    pub fn entity_id(&self) -> Option<&str> {
        match self {
            Self::Signal { id, .. } => Some(id.as_str()),
            Self::Flow { id, .. } => Some(id.as_str()),
            Self::Run { id, .. } => Some(id.as_str()),
            Self::Calendar { id, .. } => Some(id.as_str()),
        }
    }
}
