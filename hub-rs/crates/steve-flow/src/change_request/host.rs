//! Platform-neutral hosting plugin trait (`ChangeRequestHost`) and registry (`ChangeRequestHosts`).

use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use super::error::ChangeRequestError;

/// Host trust classification of a change request's author.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ChangeRequestAuthorAssociation {
    Owner,
    Member,
    Collaborator,
    Contributor,
    FirstTimer,
    FirstTimeContributor,
    Mannequin,
    #[default]
    None,
}

impl ChangeRequestAuthorAssociation {
    /// Parses a hosting-platform `author_association` string; unknown values fail closed to `None`.
    pub fn parse_github(raw: Option<&str>) -> Self {
        match raw.map(str::trim).map(str::to_ascii_uppercase).as_deref() {
            Some("OWNER") => Self::Owner,
            Some("MEMBER") => Self::Member,
            Some("COLLABORATOR") => Self::Collaborator,
            Some("CONTRIBUTOR") => Self::Contributor,
            Some("FIRST_TIMER") => Self::FirstTimer,
            Some("FIRST_TIME_CONTRIBUTOR") => Self::FirstTimeContributor,
            Some("MANNEQUIN") => Self::Mannequin,
            _ => Self::None,
        }
    }

    pub fn is_maintainer(self) -> bool {
        matches!(self, Self::Owner | Self::Member | Self::Collaborator)
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Owner => "owner",
            Self::Member => "member",
            Self::Collaborator => "collaborator",
            Self::Contributor => "contributor",
            Self::FirstTimer => "first_timer",
            Self::FirstTimeContributor => "first_time_contributor",
            Self::Mannequin => "mannequin",
            Self::None => "none",
        }
    }
}

/// Per-repository configuration for automated review & merge.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RepoReviewConfig {
    pub enabled: bool,
    pub auto_review_merge: bool,
    pub required_checks: Vec<String>,
    pub reviewer_bot_id: Option<String>,
    pub project_id: Option<String>,
    pub default_branch: String,
    pub allow_external_pr_review: bool,
}

/// Live metadata of a change request fetched directly from the hosting platform.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveChangeRequest {
    pub cr_id: String,
    pub repo_id: String,
    pub repo_name: String,
    pub number: i64,
    pub title: String,
    pub url: String,
    /// `open` | `closed`
    pub state: String,
    pub merged: bool,
    pub is_draft: bool,
    pub head_sha: String,
    pub head_branch: String,
    pub base_branch: String,
    pub default_branch: String,
    /// `none` | `pending` | `passed` | `failed`
    pub ci_state: String,
    /// `None` = passed or not applicable; `Some(reason)` = specific failing/pending check detail.
    pub required_check_detail: Option<String>,
    pub project_id: Option<String>,
    pub is_fork: bool,
    pub author_login: Option<String>,
    pub author_association: ChangeRequestAuthorAssociation,
}

/// Health of required CI checks on the target branch (e.g. `main`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BranchCiHealth {
    pub branch: String,
    pub head_sha: Option<String>,
    pub healthy: bool,
    pub state: String,
    pub detail: String,
}

/// Live branch comparison between target branch (`base_branch`) and PR head.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct BranchComparison {
    pub behind_by: u64,
    pub ahead_by: u64,
    pub changed_files: Vec<String>,
}

/// Comment on a change request fetched from the hosting platform.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChangeRequestComment {
    pub id: String,
    pub author: String,
    pub body: String,
    pub created_at: String,
}

/// Receipt of posting a comment to the hosting platform.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PostedComment {
    pub id: String,
    pub url: String,
}

/// Merge strategy applied by `ChangeRequestHost::merge`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MergeMethod {
    Merge,
}

impl MergeMethod {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Merge => "merge",
        }
    }
}

/// Head-pinned merge parameters sent to the hosting plugin.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergeRequest {
    pub expected_head_sha: String,
    pub method: MergeMethod,
    pub commit_title: Option<String>,
    pub commit_message: Option<String>,
}

/// Result of a head-pinned merge call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergeOutcome {
    pub merged: bool,
    pub sha: Option<String>,
    pub conflict: Option<String>,
}

/// Result of requesting the hosting platform to merge target branch updates into the PR branch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateBranchOutcome {
    pub updated: bool,
    pub new_head_sha: Option<String>,
    pub message: String,
}

/// Steve origin/author item associated with a change request (`None` when opened externally).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkedItemInfo {
    pub item_id: String,
    pub bot_id: Option<String>,
    pub harness: Option<String>,
    pub project_id: Option<String>,
    pub link_source: Option<String>,
}

impl LinkedItemInfo {
    /// Only explicit links (`steve`, `rework`, `branch`, `manual`) authorize automated
    /// review/rework; untrusted free-text PR body `ref` links or unknown sources fail closed.
    pub fn is_trusted_for_automation(&self) -> bool {
        matches!(
            self.link_source.as_deref(),
            Some("steve" | "rework" | "branch" | "manual")
        )
    }
}

/// Hosting-platform capability contract implemented by plugins such as `steve-github`.
#[async_trait]
pub trait ChangeRequestHost: Send + Sync {
    /// Platform identifier matching `ChangeRequestEventPayload.platform` (e.g. `"github"`).
    fn platform(&self) -> &'static str;

    async fn repo_config(
        &self,
        ws: &str,
        repo_id: &str,
    ) -> Result<RepoReviewConfig, ChangeRequestError>;

    async fn get_live_cr(
        &self,
        ws: &str,
        cr_id: &str,
    ) -> Result<LiveChangeRequest, ChangeRequestError>;

    async fn get_target_branch_ci(
        &self,
        ws: &str,
        repo_id: &str,
        branch: &str,
    ) -> Result<BranchCiHealth, ChangeRequestError>;

    async fn compare_with_target(
        &self,
        ws: &str,
        repo_id: &str,
        base_branch: &str,
        head_sha: &str,
    ) -> Result<BranchComparison, ChangeRequestError>;

    async fn read_repo_file(
        &self,
        ws: &str,
        repo_id: &str,
        git_ref: &str,
        path: &str,
    ) -> Result<Option<String>, ChangeRequestError>;

    async fn list_comments(
        &self,
        ws: &str,
        cr_id: &str,
    ) -> Result<Vec<ChangeRequestComment>, ChangeRequestError>;

    async fn post_comment(
        &self,
        ws: &str,
        cr_id: &str,
        body: &str,
    ) -> Result<PostedComment, ChangeRequestError>;

    async fn update_branch(
        &self,
        ws: &str,
        cr_id: &str,
        expected_head_sha: &str,
    ) -> Result<UpdateBranchOutcome, ChangeRequestError>;

    async fn merge(
        &self,
        ws: &str,
        cr_id: &str,
        req: MergeRequest,
    ) -> Result<MergeOutcome, ChangeRequestError>;

    async fn find_linked_item(
        &self,
        ws: &str,
        cr_id: &str,
    ) -> Result<Option<LinkedItemInfo>, ChangeRequestError>;

    async fn link_item(
        &self,
        ws: &str,
        cr_id: &str,
        item_id: &str,
        role: &str,
    ) -> Result<(), ChangeRequestError>;
}

/// Registry of hosting platform plugins attached to [`crate::FlowCx`].
#[derive(Clone, Default)]
pub struct ChangeRequestHosts(HashMap<&'static str, Arc<dyn ChangeRequestHost>>);

impl ChangeRequestHosts {
    pub fn add(&mut self, host: Arc<dyn ChangeRequestHost>) {
        self.0.insert(host.platform(), host);
    }

    pub fn get(&self, platform: &str) -> Result<Arc<dyn ChangeRequestHost>, ChangeRequestError> {
        self.0
            .get(platform)
            .cloned()
            .ok_or_else(|| ChangeRequestError::HostNotRegistered(platform.to_string()))
    }
}
