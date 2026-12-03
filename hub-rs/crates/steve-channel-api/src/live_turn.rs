//! Platform-agnostic live turn execution, interactive approval/input prompts, and proactive
//! completion/attention notification contracts for `channel.v2`.
//!
//! Architectural boundary ("platform rendering lives with the plugin"):
//! - The Hub emits only typed, platform-agnostic execution lifecycle events (`turns.open`,
//!   `turns.event`, `turns.close`, `turns.prompt_approval`, `turns.settle_approval`,
//!   `turns.prompt_input`, `turns.settle_input`, `turns.notify`).
//! - Each IM plugin owns native layout, streaming update throttling (e.g. 1,000 ms), loading
//!   indicators, long-answer continuation, card-failure fallback, callback pre-validation, and
//!   graceful shutdown terminalization.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use super::capabilities::AccountMode;
use super::error::ChannelError;
use super::events::InteractionEvent;
use super::ids::{
    ActionId, IdempotencyKey, MessageLocator, PrincipalId, PrincipalRef, PromptRequestId, ThreadId,
    TimestampMs, TurnId, is_valid_code_id, is_valid_idempotency_key, is_valid_opaque_id,
};
use super::outbound::{DegradationCode, OutboundTarget};
use super::{
    MAX_HUMAN_INPUT_ANSWER_BYTES, MAX_HUMAN_INPUT_ANSWER_CHARS, MAX_HUMAN_INPUT_OPTIONS,
    MAX_HUMAN_INPUT_QUESTIONS, MAX_PROACTIVE_SUMMARY_CHARS, MAX_TEXT_BYTES_CEILING,
    MAX_TURN_ERROR_CHARS, MAX_TURN_PLAN_ITEMS, MIN_HUMAN_INPUT_OPTIONS,
};

/// Standard platform-agnostic [`ActionId`] values for live-turn interactive callbacks carried in
/// [`InteractionEvent`].
pub const ACTION_TURN_STOP: &str = "steve.turn.stop";
pub const ACTION_APPROVAL_DECIDE: &str = "steve.approval.decide";
pub const ACTION_HUMAN_INPUT_SUBMIT: &str = "steve.human_input.submit";
pub const ACTION_HUMAN_INPUT_CANCEL: &str = "steve.human_input.cancel";

const KEY_TURN_ID: &str = "turn_id";
const KEY_REQUEST_ID: &str = "request_id";
const KEY_DECISION: &str = "decision";
const KEY_SELECTED_PREFIX: &str = "sel:";
const KEY_TEXT_PREFIX: &str = "txt:";

const DECISION_ALLOW_ONCE: &str = "allow_once";
const DECISION_DENY: &str = "deny";

/// Terminal outcome of a live turn execution.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum TurnTerminalStatus {
    Completed,
    Failed,
    Blocked,
    Cancelled,
    Limited,
}

/// Platform-agnostic semantic category of a tool call or runtime activity projected into a live
/// turn's execution timeline. Plugins map these categories to native icons/labels.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Default, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum ToolCategory {
    Read,
    Write,
    Edit,
    Search,
    Shell,
    Web,
    Send,
    Subtask,
    Workflow,
    Compaction,
    Retry,
    Hook,
    Command,
    Goal,
    #[default]
    Other,
}

/// Execution state of one activity entry in a live turn's process timeline.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum ActivityStatus {
    Running,
    Succeeded,
    Failed,
    Cancelled,
}

/// Status of one plan / todo item displayed in a live turn.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum TurnPlanStatus {
    Pending,
    InProgress,
    Completed,
    Failed,
}

/// One structured plan / todo entry in a live turn.
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct TurnPlanItem {
    pub content: String,
    pub status: TurnPlanStatus,
}

/// Compact token and context usage metrics rendered in a live turn's metadata footer.
#[derive(Clone, PartialEq, Eq, Debug, Default, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct TurnUsage {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(type = "number | null"))]
    pub elapsed_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(type = "number | null"))]
    pub context_used: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(type = "number | null"))]
    pub context_window: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(type = "number | null"))]
    pub input_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(type = "number | null"))]
    pub cache_read_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(type = "number | null"))]
    pub cache_write_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(type = "number | null"))]
    pub output_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(type = "number | null"))]
    pub reasoning_tokens: Option<u64>,
}

/// Optional attribution footer metadata applied when closing a live turn.
#[derive(Clone, PartialEq, Eq, Debug, Default, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct TurnFooter {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signature: Option<String>,
    #[serde(default)]
    pub show_ai_mark: bool,
}

/// Incremental platform-agnostic execution event emitted during an open live turn.
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TurnEvent {
    /// Appends reasoning/thinking text to the turn's collapsible process panel.
    ReasoningDelta { text: String },
    /// Appends streaming assistant output preview prior to committing a finalized answer.
    AnswerDelta { text: String },
    /// Replaces the current plan / todo checklist snapshot.
    PlanReplaced { items: Vec<TurnPlanItem> },
    /// Records the start of a tool call or runtime activity (command, retry, compaction, subtask).
    ActivityStarted {
        activity_id: String,
        #[serde(default)]
        category: ToolCategory,
        name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        detail: Option<String>,
    },
    /// Updates detail text for an already-running activity.
    ActivityUpdated { activity_id: String, detail: String },
    /// Marks a running activity finished with status, optional duration, detail, or error.
    ActivityFinished {
        activity_id: String,
        status: ActivityStatus,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(type = "number | null"))]
        duration_ms: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        detail: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    /// Commits a finalized assistant answer body into the turn's main answer section.
    AnswerCommitted { markdown: String },
    /// Updates context/token usage figures shown in the turn's footer.
    UsageUpdated { usage: TurnUsage },
}

impl TurnEvent {
    /// Validates structural bounds of one incremental turn event.
    pub fn validate(&self) -> Result<(), ChannelError> {
        match self {
            Self::ReasoningDelta { text } | Self::AnswerDelta { text } => {
                if text.len() > MAX_TEXT_BYTES_CEILING {
                    return Err(ChannelError::invalid_field(
                        "event.text",
                        "exceeds_max_bytes",
                    ));
                }
            }
            Self::PlanReplaced { items } => {
                if items.len() > MAX_TURN_PLAN_ITEMS {
                    return Err(ChannelError::invalid_field(
                        "event.items",
                        "exceeds_max_plan_items",
                    ));
                }
            }
            Self::ActivityStarted {
                activity_id, name, ..
            } => {
                if !is_valid_opaque_id(activity_id) {
                    return Err(ChannelError::invalid_field(
                        "event.activity_id",
                        "invalid_opaque_id",
                    ));
                }
                if name.trim().is_empty() {
                    return Err(ChannelError::invalid_field("event.name", "empty"));
                }
            }
            Self::ActivityUpdated { activity_id, .. }
            | Self::ActivityFinished { activity_id, .. } => {
                if !is_valid_opaque_id(activity_id) {
                    return Err(ChannelError::invalid_field(
                        "event.activity_id",
                        "invalid_opaque_id",
                    ));
                }
            }
            Self::AnswerCommitted { markdown } => {
                if markdown.len() > MAX_TEXT_BYTES_CEILING {
                    return Err(ChannelError::invalid_field(
                        "event.markdown",
                        "exceeds_max_bytes",
                    ));
                }
            }
            Self::UsageUpdated { .. } => {}
        }
        Ok(())
    }
}

/// Request to open a new live execution view for a turn (`turns.open`).
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct OpenTurnReq {
    pub turn_id: TurnId,
    pub idempotency_key: IdempotencyKey,
    pub expected_sender: PrincipalId,
    pub expected_mode: AccountMode,
    pub target: OutboundTarget,
    pub requester: PrincipalRef,
    #[serde(default)]
    pub can_stop: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub locale: Option<String>,
}

impl OpenTurnReq {
    pub fn validate(&self) -> Result<(), ChannelError> {
        if !is_valid_opaque_id(self.turn_id.as_str()) {
            return Err(ChannelError::invalid_field("turn_id", "invalid_opaque_id"));
        }
        if !is_valid_idempotency_key(self.idempotency_key.as_str()) {
            return Err(ChannelError::invalid_field(
                "idempotency_key",
                "invalid_idempotency_key",
            ));
        }
        if !is_valid_opaque_id(self.expected_sender.as_str()) {
            return Err(ChannelError::invalid_field(
                "expected_sender",
                "invalid_opaque_id",
            ));
        }
        if !is_valid_opaque_id(self.target.space_id.as_str()) {
            return Err(ChannelError::invalid_field(
                "target.space_id",
                "invalid_opaque_id",
            ));
        }
        if !is_valid_opaque_id(self.requester.id.as_str()) {
            return Err(ChannelError::invalid_field(
                "requester.id",
                "invalid_opaque_id",
            ));
        }
        Ok(())
    }
}

/// Anchor receipt returned when a live turn opens (`turns.open`).
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct TurnHandle {
    pub turn_id: TurnId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub locator: Option<MessageLocator>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread_id: Option<ThreadId>,
    pub started_at: TimestampMs,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub degradations: Vec<DegradationCode>,
}

/// Request to push one sequenced incremental event into an active turn (`turns.event`).
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct TurnEventReq {
    pub turn_id: TurnId,
    pub seq: u64,
    pub event: TurnEvent,
}

impl TurnEventReq {
    pub fn validate(&self) -> Result<(), ChannelError> {
        if !is_valid_opaque_id(self.turn_id.as_str()) {
            return Err(ChannelError::invalid_field("turn_id", "invalid_opaque_id"));
        }
        if self.seq == 0 {
            return Err(ChannelError::invalid_field("seq", "must_be_positive"));
        }
        self.event.validate()
    }
}

/// Request to finalize and close an open live turn (`turns.close`).
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct CloseTurnReq {
    pub turn_id: TurnId,
    pub idempotency_key: IdempotencyKey,
    pub expected_sender: PrincipalId,
    pub expected_mode: AccountMode,
    pub status: TurnTerminalStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub final_markdown: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<TurnUsage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub footer: Option<TurnFooter>,
}

impl CloseTurnReq {
    pub fn validate(&self) -> Result<(), ChannelError> {
        if !is_valid_opaque_id(self.turn_id.as_str()) {
            return Err(ChannelError::invalid_field("turn_id", "invalid_opaque_id"));
        }
        if !is_valid_idempotency_key(self.idempotency_key.as_str()) {
            return Err(ChannelError::invalid_field(
                "idempotency_key",
                "invalid_idempotency_key",
            ));
        }
        if !is_valid_opaque_id(self.expected_sender.as_str()) {
            return Err(ChannelError::invalid_field(
                "expected_sender",
                "invalid_opaque_id",
            ));
        }
        if let Some(md) = &self.final_markdown
            && md.len() > MAX_TEXT_BYTES_CEILING
        {
            return Err(ChannelError::invalid_field(
                "final_markdown",
                "exceeds_max_bytes",
            ));
        }
        if let Some(err) = &self.error
            && err.chars().count() > MAX_TURN_ERROR_CHARS
        {
            return Err(ChannelError::invalid_field("error", "exceeds_max_chars"));
        }
        Ok(())
    }
}

/// Terminal receipt returned when a live turn closes (`turns.close`).
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct TurnReceipt {
    pub turn_id: TurnId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub primary_locator: Option<MessageLocator>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub continuation_locators: Vec<MessageLocator>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread_id: Option<ThreadId>,
    pub closed_at: TimestampMs,
    #[serde(default)]
    pub answer_truncated_in_card: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub degradations: Vec<DegradationCode>,
}

/// User choice on an interactive approval prompt.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum ApprovalDecisionKind {
    AllowOnce,
    Deny,
}

/// Terminal state written back to an approval card (`turns.settle_approval`).
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum ApprovalOutcome {
    Approved,
    Denied,
    Cancelled,
    Unavailable,
}

/// Request to post a fail-closed interactive approval prompt bound to `(space, requester, message)`
/// (`turns.prompt_approval`).
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct PromptApprovalReq {
    pub request_id: PromptRequestId,
    pub idempotency_key: IdempotencyKey,
    pub expected_sender: PrincipalId,
    pub expected_mode: AccountMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<TurnId>,
    pub target: OutboundTarget,
    pub requester: PrincipalRef,
    pub tool_name: String,
    pub reason: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rule_note: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub locale: Option<String>,
}

impl PromptApprovalReq {
    pub fn validate(&self) -> Result<(), ChannelError> {
        if !is_valid_opaque_id(self.request_id.as_str()) {
            return Err(ChannelError::invalid_field(
                "request_id",
                "invalid_opaque_id",
            ));
        }
        if !is_valid_idempotency_key(self.idempotency_key.as_str()) {
            return Err(ChannelError::invalid_field(
                "idempotency_key",
                "invalid_idempotency_key",
            ));
        }
        if !is_valid_opaque_id(self.expected_sender.as_str()) {
            return Err(ChannelError::invalid_field(
                "expected_sender",
                "invalid_opaque_id",
            ));
        }
        if !is_valid_opaque_id(self.target.space_id.as_str()) {
            return Err(ChannelError::invalid_field(
                "target.space_id",
                "invalid_opaque_id",
            ));
        }
        if !is_valid_opaque_id(self.requester.id.as_str()) {
            return Err(ChannelError::invalid_field(
                "requester.id",
                "invalid_opaque_id",
            ));
        }
        if self.tool_name.trim().is_empty() {
            return Err(ChannelError::invalid_field("tool_name", "empty"));
        }
        if self.reason.trim().is_empty() {
            return Err(ChannelError::invalid_field("reason", "empty"));
        }
        Ok(())
    }
}

/// Request to update an approval card in place to its terminal state (`turns.settle_approval`).
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct SettleApprovalReq {
    pub request_id: PromptRequestId,
    pub idempotency_key: IdempotencyKey,
    pub expected_sender: PrincipalId,
    pub expected_mode: AccountMode,
    pub target: MessageLocator,
    pub tool_name: String,
    pub outcome: ApprovalOutcome,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub locale: Option<String>,
}

impl SettleApprovalReq {
    pub fn validate(&self) -> Result<(), ChannelError> {
        if !is_valid_opaque_id(self.request_id.as_str()) {
            return Err(ChannelError::invalid_field(
                "request_id",
                "invalid_opaque_id",
            ));
        }
        if !is_valid_idempotency_key(self.idempotency_key.as_str()) {
            return Err(ChannelError::invalid_field(
                "idempotency_key",
                "invalid_idempotency_key",
            ));
        }
        if !is_valid_opaque_id(self.expected_sender.as_str()) {
            return Err(ChannelError::invalid_field(
                "expected_sender",
                "invalid_opaque_id",
            ));
        }
        if self.tool_name.trim().is_empty() {
            return Err(ChannelError::invalid_field("tool_name", "empty"));
        }
        Ok(())
    }
}

/// One selectable choice inside a [`HumanInputQuestion`].
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct HumanInputOption {
    pub value: String,
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

/// One structured question inside a native human-input form card (`1..=3` questions per prompt).
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct HumanInputQuestion {
    pub id: String,
    pub prompt: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub options: Vec<HumanInputOption>,
    #[serde(default)]
    pub multi_select: bool,
    #[serde(default = "default_true")]
    pub allow_free_text: bool,
    #[serde(default = "default_true")]
    pub required: bool,
}

const fn default_true() -> bool {
    true
}

/// Terminal state written back to a human-input form card (`turns.settle_input`).
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum HumanInputOutcome {
    Submitted,
    Cancelled,
    TimedOut,
    Unavailable,
}

/// Request to post a fail-closed structured human-input form (`turns.prompt_input`).
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct PromptHumanInputReq {
    pub request_id: PromptRequestId,
    pub idempotency_key: IdempotencyKey,
    pub expected_sender: PrincipalId,
    pub expected_mode: AccountMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<TurnId>,
    pub target: OutboundTarget,
    pub requester: PrincipalRef,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    pub questions: Vec<HumanInputQuestion>,
    pub timeout_secs: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub locale: Option<String>,
}

impl PromptHumanInputReq {
    pub fn validate(&self) -> Result<(), ChannelError> {
        if !is_valid_opaque_id(self.request_id.as_str()) {
            return Err(ChannelError::invalid_field(
                "request_id",
                "invalid_opaque_id",
            ));
        }
        if !is_valid_idempotency_key(self.idempotency_key.as_str()) {
            return Err(ChannelError::invalid_field(
                "idempotency_key",
                "invalid_idempotency_key",
            ));
        }
        if !is_valid_opaque_id(self.expected_sender.as_str()) {
            return Err(ChannelError::invalid_field(
                "expected_sender",
                "invalid_opaque_id",
            ));
        }
        if !is_valid_opaque_id(self.target.space_id.as_str()) {
            return Err(ChannelError::invalid_field(
                "target.space_id",
                "invalid_opaque_id",
            ));
        }
        if !is_valid_opaque_id(self.requester.id.as_str()) {
            return Err(ChannelError::invalid_field(
                "requester.id",
                "invalid_opaque_id",
            ));
        }
        if self.questions.is_empty() || self.questions.len() > MAX_HUMAN_INPUT_QUESTIONS {
            return Err(ChannelError::invalid_field(
                "questions",
                "question_count_out_of_range",
            ));
        }
        if self.timeout_secs == 0 {
            return Err(ChannelError::invalid_field(
                "timeout_secs",
                "must_be_positive",
            ));
        }
        let mut seen = std::collections::HashSet::with_capacity(self.questions.len());
        for q in &self.questions {
            if !is_valid_code_id(&q.id) || !seen.insert(q.id.as_str()) {
                return Err(ChannelError::invalid_field(
                    "questions.id",
                    "invalid_or_duplicate_question_id",
                ));
            }
            if q.prompt.trim().is_empty() {
                return Err(ChannelError::invalid_field("questions.prompt", "empty"));
            }
            if q.options.is_empty() && !q.allow_free_text {
                return Err(ChannelError::invalid_field(
                    "questions.options",
                    "no_input_mechanism",
                ));
            }
            if !q.options.is_empty()
                && !(MIN_HUMAN_INPUT_OPTIONS..=MAX_HUMAN_INPUT_OPTIONS).contains(&q.options.len())
            {
                return Err(ChannelError::invalid_field(
                    "questions.options",
                    "option_count_out_of_range",
                ));
            }
            let mut opt_values = std::collections::HashSet::with_capacity(q.options.len());
            for opt in &q.options {
                if opt.value.trim().is_empty()
                    || opt.label.trim().is_empty()
                    || !opt_values.insert(opt.value.as_str())
                {
                    return Err(ChannelError::invalid_field(
                        "questions.options",
                        "invalid_or_duplicate_option",
                    ));
                }
            }
        }
        Ok(())
    }
}

/// Request to update a human-input form card in place to its terminal state (`turns.settle_input`).
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct SettleHumanInputReq {
    pub request_id: PromptRequestId,
    pub idempotency_key: IdempotencyKey,
    pub expected_sender: PrincipalId,
    pub expected_mode: AccountMode,
    pub target: MessageLocator,
    pub outcome: HumanInputOutcome,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub locale: Option<String>,
}

impl SettleHumanInputReq {
    pub fn validate(&self) -> Result<(), ChannelError> {
        if !is_valid_opaque_id(self.request_id.as_str()) {
            return Err(ChannelError::invalid_field(
                "request_id",
                "invalid_opaque_id",
            ));
        }
        if !is_valid_idempotency_key(self.idempotency_key.as_str()) {
            return Err(ChannelError::invalid_field(
                "idempotency_key",
                "invalid_idempotency_key",
            ));
        }
        if !is_valid_opaque_id(self.expected_sender.as_str()) {
            return Err(ChannelError::invalid_field(
                "expected_sender",
                "invalid_opaque_id",
            ));
        }
        Ok(())
    }
}

/// Tone/intent of a proactive out-of-band notification card (`turns.notify`).
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum ProactiveNotifyKind {
    Completion,
    Attention,
}

/// Request to send a proactive completion or attention notification (`turns.notify`).
///
/// The Hub's durable outbox resolves `target` and `mention` strictly from the task/conversation
/// binding (never from model-supplied IDs).
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct ProactiveNotifyReq {
    pub idempotency_key: IdempotencyKey,
    pub expected_sender: PrincipalId,
    pub expected_mode: AccountMode,
    pub target: OutboundTarget,
    pub kind: ProactiveNotifyKind,
    pub summary: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mention: Option<PrincipalRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub locale: Option<String>,
}

impl ProactiveNotifyReq {
    pub fn validate(&self) -> Result<(), ChannelError> {
        if !is_valid_idempotency_key(self.idempotency_key.as_str()) {
            return Err(ChannelError::invalid_field(
                "idempotency_key",
                "invalid_idempotency_key",
            ));
        }
        if !is_valid_opaque_id(self.expected_sender.as_str()) {
            return Err(ChannelError::invalid_field(
                "expected_sender",
                "invalid_opaque_id",
            ));
        }
        if !is_valid_opaque_id(self.target.space_id.as_str()) {
            return Err(ChannelError::invalid_field(
                "target.space_id",
                "invalid_opaque_id",
            ));
        }
        let trimmed = self.summary.trim();
        if trimmed.is_empty() || trimmed.chars().count() > MAX_PROACTIVE_SUMMARY_CHARS {
            return Err(ChannelError::invalid_field(
                "summary",
                "empty_or_exceeds_max_chars",
            ));
        }
        if let Some(m) = &self.mention
            && !is_valid_opaque_id(m.id.as_str())
        {
            return Err(ChannelError::invalid_field(
                "mention.id",
                "invalid_opaque_id",
            ));
        }
        Ok(())
    }
}

/// Structured answer for a single question returned via `ACTION_HUMAN_INPUT_SUBMIT`.
#[derive(Clone, PartialEq, Eq, Debug, Default, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct HumanInputAnswer {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub selected: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub free_text: Option<String>,
}

/// Typed representation of standard live-turn actions encoded inside [`InteractionEvent`].
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum InteractionAction {
    TurnStop {
        turn_id: TurnId,
    },
    ApprovalDecide {
        request_id: PromptRequestId,
        decision: ApprovalDecisionKind,
    },
    HumanInputSubmit {
        request_id: PromptRequestId,
        answers: BTreeMap<String, HumanInputAnswer>,
    },
    HumanInputCancel {
        request_id: PromptRequestId,
    },
}

impl InteractionAction {
    /// Encodes this typed action into `(action_id, values)` for [`InteractionEvent`].
    pub fn to_action_and_values(&self) -> (ActionId, BTreeMap<String, String>) {
        let mut values = BTreeMap::new();
        match self {
            Self::TurnStop { turn_id } => {
                values.insert(KEY_TURN_ID.to_owned(), turn_id.as_str().to_owned());
                (ActionId::new(ACTION_TURN_STOP), values)
            }
            Self::ApprovalDecide {
                request_id,
                decision,
            } => {
                values.insert(KEY_REQUEST_ID.to_owned(), request_id.as_str().to_owned());
                values.insert(
                    KEY_DECISION.to_owned(),
                    match decision {
                        ApprovalDecisionKind::AllowOnce => DECISION_ALLOW_ONCE.to_owned(),
                        ApprovalDecisionKind::Deny => DECISION_DENY.to_owned(),
                    },
                );
                (ActionId::new(ACTION_APPROVAL_DECIDE), values)
            }
            Self::HumanInputSubmit {
                request_id,
                answers,
            } => {
                values.insert(KEY_REQUEST_ID.to_owned(), request_id.as_str().to_owned());
                for (qid, ans) in answers {
                    for (idx, sel) in ans.selected.iter().enumerate() {
                        values.insert(format!("{KEY_SELECTED_PREFIX}{qid}:{idx}"), sel.clone());
                    }
                    if let Some(txt) = &ans.free_text {
                        values.insert(format!("{KEY_TEXT_PREFIX}{qid}"), txt.clone());
                    }
                }
                (ActionId::new(ACTION_HUMAN_INPUT_SUBMIT), values)
            }
            Self::HumanInputCancel { request_id } => {
                values.insert(KEY_REQUEST_ID.to_owned(), request_id.as_str().to_owned());
                (ActionId::new(ACTION_HUMAN_INPUT_CANCEL), values)
            }
        }
    }

    /// Attempts to decode a standard live-turn action from an inbound [`InteractionEvent`].
    ///
    /// Returns `None` if `event.action_id` is not one of the four live-turn actions (e.g. a
    /// custom card button), or `Some(Err(...))` if a live-turn action has malformed payload values.
    pub fn from_interaction_event(event: &InteractionEvent) -> Option<Result<Self, ChannelError>> {
        match event.action_id.as_str() {
            ACTION_TURN_STOP => Some(Self::parse_turn_stop(&event.values)),
            ACTION_APPROVAL_DECIDE => Some(Self::parse_approval_decide(&event.values)),
            ACTION_HUMAN_INPUT_SUBMIT => Some(Self::parse_human_input_submit(&event.values)),
            ACTION_HUMAN_INPUT_CANCEL => Some(Self::parse_human_input_cancel(&event.values)),
            _ => None,
        }
    }

    fn parse_turn_stop(values: &BTreeMap<String, String>) -> Result<Self, ChannelError> {
        let Some(turn_id) = values.get(KEY_TURN_ID) else {
            return Err(ChannelError::invalid_field("values.turn_id", "missing"));
        };
        if !is_valid_opaque_id(turn_id) {
            return Err(ChannelError::invalid_field(
                "values.turn_id",
                "invalid_opaque_id",
            ));
        }
        Ok(Self::TurnStop {
            turn_id: TurnId::new(turn_id.clone()),
        })
    }

    fn parse_approval_decide(values: &BTreeMap<String, String>) -> Result<Self, ChannelError> {
        let Some(request_id) = values.get(KEY_REQUEST_ID) else {
            return Err(ChannelError::invalid_field("values.request_id", "missing"));
        };
        if !is_valid_opaque_id(request_id) {
            return Err(ChannelError::invalid_field(
                "values.request_id",
                "invalid_opaque_id",
            ));
        }
        let decision = match values.get(KEY_DECISION).map(String::as_str) {
            Some(DECISION_ALLOW_ONCE) => ApprovalDecisionKind::AllowOnce,
            Some(DECISION_DENY) => ApprovalDecisionKind::Deny,
            _ => return Err(ChannelError::invalid_field("values.decision", "invalid")),
        };
        Ok(Self::ApprovalDecide {
            request_id: PromptRequestId::new(request_id.clone()),
            decision,
        })
    }

    fn parse_human_input_submit(values: &BTreeMap<String, String>) -> Result<Self, ChannelError> {
        let Some(request_id) = values.get(KEY_REQUEST_ID) else {
            return Err(ChannelError::invalid_field("values.request_id", "missing"));
        };
        if !is_valid_opaque_id(request_id) {
            return Err(ChannelError::invalid_field(
                "values.request_id",
                "invalid_opaque_id",
            ));
        }
        let mut selected_indexed: BTreeMap<String, Vec<(usize, String)>> = BTreeMap::new();
        let mut answers: BTreeMap<String, HumanInputAnswer> = BTreeMap::new();
        for (k, v) in values {
            if let Some(rest) = k.strip_prefix(KEY_SELECTED_PREFIX) {
                let Some((qid, idx_str)) = rest.rsplit_once(':') else {
                    return Err(ChannelError::invalid_field("values.sel", "malformed_key"));
                };
                if !is_valid_code_id(qid) {
                    return Err(ChannelError::invalid_field(
                        "values.sel",
                        "invalid_question_id",
                    ));
                }
                let idx: usize = idx_str
                    .parse()
                    .map_err(|_| ChannelError::invalid_field("values.sel", "invalid_index"))?;
                selected_indexed
                    .entry(qid.to_owned())
                    .or_default()
                    .push((idx, v.clone()));
            } else if let Some(qid) = k.strip_prefix(KEY_TEXT_PREFIX) {
                if !is_valid_code_id(qid) {
                    return Err(ChannelError::invalid_field(
                        "values.txt",
                        "invalid_question_id",
                    ));
                }
                if v.chars().count() > MAX_HUMAN_INPUT_ANSWER_CHARS
                    || v.len() > MAX_HUMAN_INPUT_ANSWER_BYTES
                {
                    return Err(ChannelError::invalid_field(
                        "values.txt",
                        "exceeds_max_answer_length",
                    ));
                }
                answers.entry(qid.to_owned()).or_default().free_text = Some(v.clone());
            }
        }
        for (qid, mut pairs) in selected_indexed {
            pairs.sort_by_key(|(idx, _)| *idx);
            answers.entry(qid).or_default().selected =
                pairs.into_iter().map(|(_, val)| val).collect();
        }
        Ok(Self::HumanInputSubmit {
            request_id: PromptRequestId::new(request_id.clone()),
            answers,
        })
    }

    fn parse_human_input_cancel(values: &BTreeMap<String, String>) -> Result<Self, ChannelError> {
        let Some(request_id) = values.get(KEY_REQUEST_ID) else {
            return Err(ChannelError::invalid_field("values.request_id", "missing"));
        };
        if !is_valid_opaque_id(request_id) {
            return Err(ChannelError::invalid_field(
                "values.request_id",
                "invalid_opaque_id",
            ));
        }
        Ok(Self::HumanInputCancel {
            request_id: PromptRequestId::new(request_id.clone()),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ChannelErrorCode, DEFAULT_HUMAN_INPUT_TIMEOUT_SECS, InteractionId, RemoteSpaceId};

    fn sample_event(action: &InteractionAction) -> InteractionEvent {
        let (action_id, values) = action.to_action_and_values();
        InteractionEvent {
            interaction_id: InteractionId::new("int_1"),
            deadline_ms: 2_500,
            space_id: RemoteSpaceId::new("sp_1"),
            thread_id: None,
            target: MessageLocator::from_source("sp_1", "msg_1"),
            actor: PrincipalRef::human("u_1", "Alice"),
            action_id,
            values,
        }
    }

    #[test]
    fn interaction_action_round_trips_all_variants() {
        let stop = InteractionAction::TurnStop {
            turn_id: TurnId::new("turn_42"),
        };
        assert_eq!(
            InteractionAction::from_interaction_event(&sample_event(&stop))
                .unwrap()
                .unwrap(),
            stop
        );

        let approve = InteractionAction::ApprovalDecide {
            request_id: PromptRequestId::new("apr_9"),
            decision: ApprovalDecisionKind::AllowOnce,
        };
        assert_eq!(
            InteractionAction::from_interaction_event(&sample_event(&approve))
                .unwrap()
                .unwrap(),
            approve
        );

        let mut answers = BTreeMap::new();
        answers.insert(
            "q1".to_owned(),
            HumanInputAnswer {
                selected: vec!["opt_a".to_owned(), "opt_b".to_owned()],
                free_text: Some("extra notes".to_owned()),
            },
        );
        let submit = InteractionAction::HumanInputSubmit {
            request_id: PromptRequestId::new("ask_7"),
            answers,
        };
        assert_eq!(
            InteractionAction::from_interaction_event(&sample_event(&submit))
                .unwrap()
                .unwrap(),
            submit
        );

        let cancel = InteractionAction::HumanInputCancel {
            request_id: PromptRequestId::new("ask_7"),
        };
        assert_eq!(
            InteractionAction::from_interaction_event(&sample_event(&cancel))
                .unwrap()
                .unwrap(),
            cancel
        );
    }

    #[test]
    fn human_input_validation_enforces_question_and_option_bounds() {
        let mut req = PromptHumanInputReq {
            request_id: PromptRequestId::new("ask_1"),
            idempotency_key: IdempotencyKey::new("idem-ask-1"),
            expected_sender: PrincipalId::new("u_bot"),
            expected_mode: AccountMode::Bot,
            turn_id: Some(TurnId::new("turn_1")),
            target: OutboundTarget::main_timeline("sp_1"),
            requester: PrincipalRef::human("u_owner", "Owner"),
            title: Some("Clarify".to_owned()),
            questions: vec![HumanInputQuestion {
                id: "q1".to_owned(),
                prompt: "Pick mode".to_owned(),
                options: vec![
                    HumanInputOption {
                        value: "a".to_owned(),
                        label: "Option A".to_owned(),
                        description: None,
                    },
                    HumanInputOption {
                        value: "b".to_owned(),
                        label: "Option B".to_owned(),
                        description: None,
                    },
                ],
                multi_select: false,
                allow_free_text: true,
                required: true,
            }],
            timeout_secs: DEFAULT_HUMAN_INPUT_TIMEOUT_SECS,
            locale: Some("zh-CN".to_owned()),
        };
        assert!(req.validate().is_ok());

        // Single option (< MIN_HUMAN_INPUT_OPTIONS) fails deterministically.
        req.questions[0].options.pop();
        assert_eq!(
            req.validate().unwrap_err().code,
            ChannelErrorCode::InvalidRequest
        );

        // > MAX_HUMAN_INPUT_QUESTIONS fails deterministically.
        req.questions[0].options.push(HumanInputOption {
            value: "b".to_owned(),
            label: "Option B".to_owned(),
            description: None,
        });
        for i in 2..=4 {
            let mut q = req.questions[0].clone();
            q.id = format!("q{i}");
            req.questions.push(q);
        }
        assert_eq!(
            req.validate().unwrap_err().code,
            ChannelErrorCode::InvalidRequest
        );
    }

    #[test]
    fn proactive_notify_enforces_summary_cap() {
        let mut req = ProactiveNotifyReq {
            idempotency_key: IdempotencyKey::new("idem-notify-1"),
            expected_sender: PrincipalId::new("u_bot"),
            expected_mode: AccountMode::Bot,
            target: OutboundTarget::main_timeline("sp_1"),
            kind: ProactiveNotifyKind::Completion,
            summary: "All tests passed.".to_owned(),
            mention: Some(PrincipalRef::human("u_owner", "Owner")),
            locale: None,
        };
        assert!(req.validate().is_ok());

        req.summary = "x".repeat(MAX_PROACTIVE_SUMMARY_CHARS + 1);
        assert_eq!(
            req.validate().unwrap_err().code,
            ChannelErrorCode::InvalidRequest
        );
    }
}
