//! Hosting-platform-neutral contracts for automated change-request (PR/MR) review, rework,
//! and merge pipelines.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

use crate::raw::RawJson;

/// Pipeline lifecycle stage of a tracked change request.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum ChangeRequestStage {
    WaitingCi,
    Reviewing,
    UpdatingBranch,
    Reworking,
    Escalated,
    Commented,
    Merged,
    Closed,
}

impl ChangeRequestStage {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::WaitingCi => "waiting_ci",
            Self::Reviewing => "reviewing",
            Self::UpdatingBranch => "updating_branch",
            Self::Reworking => "reworking",
            Self::Escalated => "escalated",
            Self::Commented => "commented",
            Self::Merged => "merged",
            Self::Closed => "closed",
        }
    }
}

impl fmt::Display for ChangeRequestStage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for ChangeRequestStage {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "waiting_ci" => Ok(Self::WaitingCi),
            "reviewing" => Ok(Self::Reviewing),
            "updating_branch" => Ok(Self::UpdatingBranch),
            "reworking" => Ok(Self::Reworking),
            "escalated" => Ok(Self::Escalated),
            "commented" => Ok(Self::Commented),
            "merged" => Ok(Self::Merged),
            "closed" => Ok(Self::Closed),
            other => Err(format!("unknown change request stage: {other}")),
        }
    }
}

/// Three-tier review finding severity. Only [`ReviewSeverity::Blocking`] blocks merge.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum ReviewSeverity {
    Blocking,
    ShouldFix,
    Followup,
}

impl ReviewSeverity {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Blocking => "blocking",
            Self::ShouldFix => "should_fix",
            Self::Followup => "followup",
        }
    }
}

/// Verification status of an item raised in an earlier review round.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum PriorItemStatus {
    Fixed,
    NotFixed,
    Superseded,
}

/// Disposition entry when verifying prior-round review comments item by item.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct PriorItemCheck {
    pub item: String,
    pub status: PriorItemStatus,
    #[serde(default)]
    pub note: String,
}

/// A single structured review finding.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct ReviewFinding {
    pub severity: ReviewSeverity,
    pub title: String,
    pub detail: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub location: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub suggestion: Option<String>,
    #[serde(default)]
    pub reproduced: bool,
}

/// Structured output delivered by the independent reviewer Bot for one head commit.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct ReviewVerdict {
    #[serde(default)]
    pub head_sha: String,
    pub summary: String,
    pub findings: Vec<ReviewFinding>,
    #[serde(default)]
    pub prior_items: Vec<PriorItemCheck>,
    #[serde(default)]
    pub ui_checked: bool,
    #[serde(default)]
    pub reproduced_checks: Vec<String>,
}

impl ReviewVerdict {
    /// Deterministic merge blocker predicate: only `blocking` findings block merge.
    pub fn has_blocking(&self) -> bool {
        self.findings
            .iter()
            .any(|f| f.severity == ReviewSeverity::Blocking)
    }

    pub fn blocking_findings(&self) -> impl Iterator<Item = &ReviewFinding> {
        self.findings
            .iter()
            .filter(|f| f.severity == ReviewSeverity::Blocking)
    }

    pub fn should_fix_findings(&self) -> impl Iterator<Item = &ReviewFinding> {
        self.findings
            .iter()
            .filter(|f| f.severity == ReviewSeverity::ShouldFix)
    }

    pub fn followup_findings(&self) -> impl Iterator<Item = &ReviewFinding> {
        self.findings
            .iter()
            .filter(|f| f.severity == ReviewSeverity::Followup)
    }
}

/// Repo-level or project-level declarative pre-merge check rule.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum PreMergeCheckRule {
    /// Verifies that numbered entries inside a lock file (such as database migrations) append
    /// monotonically relative to the target branch without collisions or gaps.
    MonotonicLockFile {
        name: String,
        path: String,
        line_regex: String,
    },
    /// Injects extra review requirements when matching repository file paths are modified.
    ReviewRequirement {
        name: String,
        path_globs: Vec<String>,
        instruction: String,
    },
}

/// Deterministic evaluation outcome for one configured pre-merge check.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct PreMergeCheckResult {
    pub name: String,
    pub passed: bool,
    pub detail: String,
    pub blocking_rework: bool,
}

/// One persisted timeline event of a change request's automated review/merge lifecycle.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct ChangeRequestTimelineEntry {
    pub id: String,
    pub cr_id: String,
    pub stage: ChangeRequestStage,
    pub event_code: String,
    pub summary: String,
    pub detail: RawJson,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head_sha: Option<String>,
    pub actor: String,
    pub created: i64,
}

/// Current pipeline projection for a change request displayed in Steve UI and APIs.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct ChangeRequestPipelineView {
    pub cr_id: String,
    pub platform: String,
    pub stage: ChangeRequestStage,
    pub head_sha: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reviewed_head_sha: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review_item_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reviewer_bot_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin_item_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_rework_item_id: Option<String>,
    pub rework_rounds: u32,
    pub max_rework_rounds: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    pub updated: i64,
}

/// Combined state and timeline response for change-request inspection APIs.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct ChangeRequestTimelineResponse {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<ChangeRequestPipelineView>,
    #[serde(default)]
    pub timeline: Vec<ChangeRequestTimelineEntry>,
}
