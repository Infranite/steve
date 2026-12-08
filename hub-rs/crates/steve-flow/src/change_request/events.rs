//! Platform-neutral event names, normalized payloads, and named workflow constants.

use serde::{Deserialize, Serialize};

/// Canonical event source name for hosting-platform-neutral change-request events.
pub const SOURCE: &str = "change_request";

pub const CHECKS_PASSED: &str = "change_request.checks_passed";
pub const CHECKS_FAILED: &str = "change_request.checks_failed";
pub const UPDATED: &str = "change_request.updated";
pub const MERGED: &str = "change_request.merged";
pub const CLOSED: &str = "change_request.closed";

/// Maximum automatic rework rounds allowed for a single change request before escalating to owner.
pub const MAX_REWORK_ROUNDS: u32 = 3;

/// Wait node timeout waiting for the independent reviewer Bot item to finish.
pub const REVIEW_WAIT_TIMEOUT: &str = "2h";

/// Maximum repository file size (in bytes) fetched for deterministic pre-merge checks or `AGENTS.md`.
pub const MAX_PRE_MERGE_FILE_BYTES: usize = 256 * 1024;

/// Maximum prior CR comments included in the reviewer prompt for item-by-item verification.
pub const MAX_PRIOR_COMMENTS_IN_PROMPT: usize = 30;

/// Maximum changed file paths inspected for pre-merge checks and included in the reviewer prompt.
pub const MAX_CHANGED_FILES_IN_PROMPT: usize = 200;

/// Maximum review/rework comments kept in the prompt summary per entry.
pub const MAX_COMMENT_CHARS_IN_PROMPT: usize = 2000;

pub const REVIEW_SOURCE_LABEL: &str = "PR 评审";
pub const AUTOMATION_SOURCE_REVIEW: &str = "change_request.review";

pub const REWORK_SOURCE_LABEL: &str = "PR 返工";
pub const AUTOMATION_SOURCE_REWORK: &str = "change_request.rework";

pub const FOLLOWUP_SOURCE_LABEL: &str = "合并后跟进";
pub const AUTOMATION_SOURCE_FOLLOWUP: &str = "change_request.followup";

pub const ESCALATION_SUBJECT_TYPE: &str = "change_request";

/// Normalized payload attached by hosting platform plugins alongside platform-specific fields.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChangeRequestEventPayload {
    pub platform: String,
    pub cr_id: String,
    pub repo_id: String,
    pub repo_name: String,
    pub number: i64,
    pub title: String,
    pub url: String,
    pub head_sha: String,
    pub head_branch: String,
    pub base_branch: String,
    pub default_branch: String,
    pub is_draft: bool,
    pub ci_state: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin_item_id: Option<String>,
}
