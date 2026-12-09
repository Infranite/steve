//! Strongly-typed read contracts for the Item / Session workbench (`GET /api/items/{id}/workflow`
//! and `GET /api/items/{id}/git`).

use serde::{Deserialize, Serialize};

/// Execution status of a dynamic script workflow run.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum ItemWorkflowRunStatus {
    Running,
    Paused,
    Completed,
    Failed,
    Cancelled,
    Superseded,
}

/// Machine-readable reason why a dynamic script workflow run is paused.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum ItemWorkflowPauseReason {
    ScriptFault,
    InfrastructureFault,
    NonDeterministicReplay,
    BudgetExhausted,
    PlacementBlocked,
    ReviewGateBlocked,
    OwnerPaused,
    CoordinatorPaused,
}

/// Execution status of a single workflow call node.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum ItemWorkflowCallStatus {
    Queued,
    Dispatched,
    Completed,
    Failed,
    Cancelled,
}

/// Execution status of one attempt for a workflow call.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum ItemWorkflowAttemptStatus {
    Blocked,
    Dispatched,
    Closing,
    Succeeded,
    Failed,
    Cancelled,
}

/// Why the Hub independent final review gate is currently blocking closure.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "code", rename_all = "snake_case")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum ItemWorkflowReviewGateFailure {
    MissingReview,
    NotApproved,
    SameBotAsWorker {
        bot_id: String,
    },
    StaleReview {
        review_dispatched_revision: i64,
        latest_work_settled_revision: i64,
    },
    ActiveWorkRemaining,
}

/// Verdict of the Hub-authoritative 4-rule independent final review gate.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum ItemWorkflowReviewGate {
    NotRequired,
    Verified {
        review_call_id: String,
    },
    Blocked {
        reason: ItemWorkflowReviewGateFailure,
    },
}

/// Origin kind of one session-layer subtask projected onto item views.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum SessionSubtaskOrigin {
    Subagent,
    BackgroundTask,
    NativeWorkflow,
}

/// Lifecycle state of one session-layer subtask projected onto item views.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum SessionSubtaskStatus {
    Queued,
    Running,
    NeedsYou,
    Done,
    Failed,
    Cancelled,
}

/// Reported monetary cost for one session-layer subtask (`UsageScope::Subtask`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct SessionSubtaskMoney {
    pub decimal: String,
    pub currency: String,
}

/// Optional per-subtask token/cost metrics explicitly reported by the harness; never fabricated.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct SessionSubtaskUsage {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub input: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub output: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub cache_read: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub cache_write: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub reasoning: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub total_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub context_used: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub context_limit: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub cost: Option<SessionSubtaskMoney>,
}

/// Read-only summary of one session-layer subagent, background task, or native workflow run.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct SessionSubtaskSummary {
    pub id: String,
    pub origin: SessionSubtaskOrigin,
    pub status: SessionSubtaskStatus,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub actor: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub progress: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub summary: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub error: Option<String>,
    #[serde(default)]
    pub can_cancel: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub duration_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub started_at: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub updated_at: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub usage: Option<SessionSubtaskUsage>,
}

/// Session-layer subtasks belonging to a workflow child item's session.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct ItemWorkflowChildSession {
    pub session_id: String,
    pub status: String,
    pub subtasks: Vec<SessionSubtaskSummary>,
}

/// Read projection of a dynamic workflow call node.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct ItemWorkflowCall {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub phase: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub title: Option<String>,
    pub prompt_preview: String,
    pub occurrence: i64,
    pub is_review: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub mutex_key: Option<String>,
    pub status: ItemWorkflowCallStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub result_preview: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub review_approved: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub git_head: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub settled_at_revision: Option<i64>,
    pub created_at: i64,
    pub updated_at: i64,
}

/// Read projection of one execution attempt for a workflow call.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct ItemWorkflowAttempt {
    pub id: String,
    pub call_id: String,
    pub attempt_no: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub child_item_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub child_title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub child_progress: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub child_plan_done: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub child_plan_total: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub bot_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub harness: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub model: Option<String>,
    pub status: ItemWorkflowAttemptStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub error_code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub error_message: Option<String>,
    pub created_at: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub settled_at: Option<i64>,
    #[serde(default)]
    pub child_sessions: Vec<ItemWorkflowChildSession>,
}

/// Read snapshot of the active (or most recent non-superseded) workflow run for an item cycle.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct ItemWorkflowRun {
    pub id: String,
    pub parent_item_id: String,
    pub parent_cycle: i64,
    pub goal_version: i64,
    pub status: ItemWorkflowRunStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub pause_reason: Option<ItemWorkflowPauseReason>,
    pub active_script_version: i64,
    pub run_revision: i64,
    pub single_session_override: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub review_verified_call_id: Option<String>,
    pub cycle_attempts_used: i64,
    pub cycle_attempts_limit: i64,
    pub script_versions_used: i64,
    pub script_versions_limit: i64,
    pub review_gate: ItemWorkflowReviewGate,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub decision_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub result_preview: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
    pub calls: Vec<ItemWorkflowCall>,
    pub attempts: Vec<ItemWorkflowAttempt>,
}

/// Response body of `GET /api/items/{id}/workflow`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct ItemWorkflowResponse {
    pub run: Option<ItemWorkflowRun>,
}

/// Machine-readable availability status of an item's live Git inspection.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum ItemGitStatus {
    Ready,
    NoWorkspace,
    NoRepo,
    NoBranch,
    Offline,
    NodeOutdated,
    Unavailable,
}

/// Change kind of a file inside an item's branch diff.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum ItemGitFileStatus {
    Added,
    Modified,
    Deleted,
    Renamed,
}

/// One commit on the item's branch ahead of its base branch.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct ItemGitCommit {
    pub hash: String,
    pub abbrev: String,
    pub subject: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub body: Option<String>,
    pub author: String,
    pub at: i64,
}

/// One file's bounded summary entry in the item's branch diff.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct ItemGitDiffFile {
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub old_path: Option<String>,
    pub status: ItemGitFileStatus,
    pub added: u32,
    pub removed: u32,
    pub binary: bool,
}

/// Response body of `GET /api/items/{id}/git`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct ItemGitResponse {
    pub status: ItemGitStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub branch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub base: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub worktree: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub head: Option<String>,
    pub dirty: bool,
    pub dirty_files: u32,
    pub merged: bool,
    pub commits: Vec<ItemGitCommit>,
    pub total_commits: u32,
    pub omitted_commits: u32,
    pub files: Vec<ItemGitDiffFile>,
    pub total_files: u32,
    pub omitted_files: u32,
    pub total_added: u64,
    pub total_removed: u64,
    pub truncated: bool,
}

/// Machine-readable availability status of a single-file diff read (`GET /api/items/{id}/git/diff`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum ItemGitFileDiffStatus {
    Ready,
    NotFound,
    NoWorkspace,
    NoRepo,
    NoBranch,
    Offline,
    NodeOutdated,
    Unavailable,
}

/// Response body of `GET /api/items/{id}/git/diff`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct ItemGitFileDiffResponse {
    pub status: ItemGitFileDiffStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub reason: Option<String>,
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub old_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub change: Option<ItemGitFileStatus>,
    pub added: u32,
    pub removed: u32,
    pub binary: bool,
    pub patch: String,
    pub truncated: bool,
}
