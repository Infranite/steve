//! Shared contract types for Steve's goals (`#1206`).

use crate::{DecisionId, ItemId, PartyId, SourceRef};
use serde::{Deserialize, Serialize};
use std::str::FromStr;

/// Unix epoch timestamp in milliseconds.
pub type UnixMs = i64;

/// Wake-ups of one goal within 60 seconds coalesce into a single planning turn because
/// CI runs, merges, and deploy webhooks often arrive in tight bursts.
pub const GOAL_TICK_COALESCE_MS: i64 = 60_000;

/// Default stale threshold (24 hours) when the member has too few closed party/member
/// waits to compute a reliable personal p90 duration.
pub const STEP_STALE_DEFAULT_MS: i64 = 24 * 60 * 60 * 1000;

/// Minimum closed wait samples required before replacing `STEP_STALE_DEFAULT_MS` with
/// the member's observed p90 duration.
pub const STEP_STALE_MIN_SAMPLES: usize = 5;

/// Span-of-control limit on simultaneously active Steve goals per owner.
pub const STEVE_ACTIVE_GOALS_MAX: usize = 7;

/// Maximum number of child steps allowed on a single Steve goal before splitting.
pub const GOAL_STEPS_MAX: usize = 12;

/// Maximum visible collapsed goal rows shown in the left "Steve is working on" group
/// before revealing an expansion toggle.
pub const STEVE_GOALS_VISIBLE_MAX: usize = 3;

/// Number of preview steps displayed on a collapsed goal row.
pub const STEP_PREVIEW_PER_GOAL: usize = 1;

/// `decisions.subject_type` used when Steve proposes a newly discovered goal to the owner.
pub const GOAL_PROPOSAL_SUBJECT_TYPE: &str = "goal_proposal";

/// Maximum recent wake-up/state-change log entries returned for a goal detail view.
pub const GOAL_LOG_LIMIT: usize = 50;

/// Who executes a to-do item (`todos.assignee`). Visibility stays controlled by `owner`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum TodoAssignee {
    #[default]
    Owner,
    Steve,
}

impl TodoAssignee {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Owner => "owner",
            Self::Steve => "steve",
        }
    }
}

impl FromStr for TodoAssignee {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim() {
            "owner" => Ok(Self::Owner),
            "steve" => Ok(Self::Steve),
            other => Err(format!("invalid todo assignee `{other}`")),
        }
    }
}

/// Durable wait condition attached to a goal step (`todo_waits`).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", content = "ref", rename_all = "snake_case")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum StepWait {
    Item(ItemId),
    Decision(DecisionId),
    Time(UnixMs),
    Party(PartyId),
    Source(Box<SourceRef>),
}

impl StepWait {
    pub const fn kind(&self) -> &'static str {
        match self {
            Self::Item(_) => "item",
            Self::Decision(_) => "decision",
            Self::Time(_) => "time",
            Self::Party(_) => "party",
            Self::Source(_) => "source",
        }
    }

    pub fn ref_str(&self) -> String {
        match self {
            Self::Item(id) => id.as_str().to_owned(),
            Self::Decision(id) => id.as_str().to_owned(),
            Self::Time(ts) => ts.to_string(),
            Self::Party(id) => id.as_str().to_owned(),
            Self::Source(source) => serde_json::to_string(source).unwrap_or_default(),
        }
    }

    pub fn from_parts(kind: &str, value: &str) -> Result<Self, String> {
        let value = value.trim();
        match kind.trim() {
            "item" if !value.is_empty() => Ok(Self::Item(ItemId::from(value))),
            "decision" if !value.is_empty() => Ok(Self::Decision(DecisionId::from(value))),
            "time" => value
                .parse::<i64>()
                .map(Self::Time)
                .map_err(|_| format!("invalid time wait ref `{value}`")),
            "party" if !value.is_empty() => Ok(Self::Party(PartyId::from(value))),
            "source" if !value.is_empty() => serde_json::from_str::<SourceRef>(value)
                .map(|s| Self::Source(Box::new(s)))
                .map_err(|err| format!("invalid source wait ref `{value}`: {err}")),
            other => Err(format!("invalid step wait (`{other}`, `{value}`)")),
        }
    }
}

/// Persisted `todo_waits` row paired with an optional resolved display label.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct StepWaitRow {
    pub wait: StepWait,
    pub since: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
}

/// Derived execution state of a goal step computed deterministically at read time.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "state", content = "value", rename_all = "snake_case")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum StepState {
    NotStarted,
    Running,
    Waiting,
    NeedsOwner,
    Stuck,
    WaitingUntil(UnixMs),
    WaitingOn(PartyId),
    Done,
    Cancelled,
}

impl StepState {
    pub const fn is_terminal(&self) -> bool {
        matches!(self, Self::Done | Self::Cancelled)
    }

    pub const fn is_exception(&self) -> bool {
        matches!(self, Self::Stuck | Self::NeedsOwner | Self::Cancelled)
    }

    /// Sort priority for "exceptions first: Stuck, NeedsOwner, Cancelled".
    pub const fn exception_rank(&self) -> u8 {
        match self {
            Self::Stuck => 0,
            Self::NeedsOwner => 1,
            Self::Cancelled => 2,
            Self::Running => 3,
            Self::Waiting | Self::WaitingUntil(_) | Self::WaitingOn(_) => 4,
            Self::NotStarted => 5,
            Self::Done => 6,
        }
    }

    pub const fn metric_label(&self) -> &'static str {
        match self {
            Self::NotStarted => "not_started",
            Self::Running => "running",
            Self::Waiting => "waiting",
            Self::NeedsOwner => "needs_owner",
            Self::Stuck => "stuck",
            Self::WaitingUntil(_) => "waiting_until",
            Self::WaitingOn(_) => "waiting_on",
            Self::Done => "done",
            Self::Cancelled => "cancelled",
        }
    }
}

/// Cause recorded on a conversation turn (`thread_reply_tasks.turn_cause` & `McpCx`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum TurnCause {
    #[default]
    UserMessage,
    GoalTick,
}

impl TurnCause {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::UserMessage => "user_message",
            Self::GoalTick => "goal_tick",
        }
    }
}

impl FromStr for TurnCause {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim() {
            "user_message" => Ok(Self::UserMessage),
            "goal_tick" => Ok(Self::GoalTick),
            other => Err(format!("invalid turn cause `{other}`")),
        }
    }
}

/// Resolved snapshot of a single goal step exposed in `GoalSummary`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct GoalStepPreview {
    pub id: String,
    pub text: String,
    pub state: StepState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub item_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub item_title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decision_id: Option<String>,
    #[serde(default)]
    pub waits: Vec<StepWaitRow>,
    pub updated_at: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub done_via: Option<String>,
}

/// Derived progress, exception counts, and ordered step snapshots for one Steve goal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct GoalSummary {
    pub goal_id: String,
    pub done_steps: usize,
    pub total_steps: usize,
    pub needs_owner_count: usize,
    pub stuck_count: usize,
    pub cancelled_count: usize,
    pub top_state: StepState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preview_step: Option<GoalStepPreview>,
    #[serde(default)]
    pub steps: Vec<GoalStepPreview>,
}

/// Audit/wake-up log line attached to a Steve goal's detail panel.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct GoalLogEntry {
    pub id: String,
    pub at: i64,
    pub target_id: String,
    pub kind: String,
    pub actor: String,
    pub summary: String,
}
