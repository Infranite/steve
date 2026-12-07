//! Project <-> Node execution bindings and repository access verification facts.
use serde::{Deserialize, Serialize};

use crate::{DecisionId, Millis, NodeId, ProjectId, WorkspaceId};

/// Decision `subject_type` for periodic/manual repository access verification alerts.
pub const PROJECT_NODE_ACCESS_ALERT_SUBJECT: &str = "project_node_access_alert";
/// Decision `subject_type` for Steve/API-proposed Project <-> Node bindings awaiting owner confirmation.
pub const PROJECT_NODE_BINDING_PROPOSAL_SUBJECT: &str = "project_node_binding_proposal";
/// Allowed owner action choices on a [`PROJECT_NODE_ACCESS_ALERT_SUBJECT`] decision card.
pub const PROJECT_NODE_ACCESS_ALERT_OPTIONS: [&str; 2] = ["recheck", "unbind"];
/// Allowed owner action choices on a [`PROJECT_NODE_BINDING_PROPOSAL_SUBJECT`] decision card.
pub const PROJECT_NODE_BINDING_PROPOSAL_OPTIONS: [&str; 2] = ["confirm", "reject"];

/// Lifecycle state of a Project <-> Node binding.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum ProjectNodeBindingStatus {
    /// Confirmed and healthy: eligible for dispatch (`Bot Nodes ∩ Project Nodes`).
    Active,
    /// Access verification or periodic re-check failed; excluded from dispatch until restored.
    Invalid,
    /// Proposed (for example by Steve) and awaiting workspace-owner confirmation.
    Proposed,
}

impl ProjectNodeBindingStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Invalid => "invalid",
            Self::Proposed => "proposed",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "active" => Some(Self::Active),
            "invalid" => Some(Self::Invalid),
            "proposed" => Some(Self::Proposed),
            _ => None,
        }
    }
}

/// How a bound Node accesses the project's repository or directory.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum ProjectNodeBindingMode {
    /// Existing checkout directory on the bound Node (`path` required).
    Directory,
    /// Portable Git checkout managed on the bound Node using `projects.remote_url`.
    RemoteGit,
}

impl ProjectNodeBindingMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Directory => "directory",
            Self::RemoteGit => "remote_git",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "directory" => Some(Self::Directory),
            "remote_git" => Some(Self::RemoteGit),
            _ => None,
        }
    }
}

/// Deterministic repository/directory access verification fact recorded on a binding.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum ProjectNodeAccessStatus {
    /// No active verification probe has recorded an outcome yet.
    Unknown,
    /// Last verification probe confirmed the Node can access the repository or directory.
    Verified,
    /// Last verification probe confirmed access was denied or missing.
    Denied,
    /// Last verification probe could not complete due to an environment or transport error.
    Error,
}

impl ProjectNodeAccessStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Unknown => "unknown",
            Self::Verified => "verified",
            Self::Denied => "denied",
            Self::Error => "error",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "unknown" => Some(Self::Unknown),
            "verified" => Some(Self::Verified),
            "denied" => Some(Self::Denied),
            "error" => Some(Self::Error),
            _ => None,
        }
    }
}

/// Typed machine-readable failure code recorded when repository or directory access fails.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum ProjectNodeAccessReason {
    AuthFailed,
    RepoNotFound,
    DirMissing,
    OutsideRoots,
    NodeExecDisabled,
    NodeOffline,
    NodeUnauthorized,
    GitUnavailable,
    NetworkError,
    Timeout,
    RemoteMissing,
    UnsupportedNode,
    InvalidTarget,
    Unknown,
}

impl ProjectNodeAccessReason {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::AuthFailed => "auth_failed",
            Self::RepoNotFound => "repo_not_found",
            Self::DirMissing => "dir_missing",
            Self::OutsideRoots => "outside_roots",
            Self::NodeExecDisabled => "node_exec_disabled",
            Self::NodeOffline => "node_offline",
            Self::NodeUnauthorized => "node_unauthorized",
            Self::GitUnavailable => "git_unavailable",
            Self::NetworkError => "network_error",
            Self::Timeout => "timeout",
            Self::RemoteMissing => "remote_missing",
            Self::UnsupportedNode => "unsupported_node",
            Self::InvalidTarget => "invalid_target",
            Self::Unknown => "unknown",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "auth_failed" => Some(Self::AuthFailed),
            "repo_not_found" => Some(Self::RepoNotFound),
            "dir_missing" => Some(Self::DirMissing),
            "outside_roots" => Some(Self::OutsideRoots),
            "node_exec_disabled" => Some(Self::NodeExecDisabled),
            "node_offline" => Some(Self::NodeOffline),
            "node_unauthorized" => Some(Self::NodeUnauthorized),
            "git_unavailable" => Some(Self::GitUnavailable),
            "network_error" => Some(Self::NetworkError),
            "timeout" => Some(Self::Timeout),
            "remote_missing" => Some(Self::RemoteMissing),
            "unsupported_node" => Some(Self::UnsupportedNode),
            "invalid_target" => Some(Self::InvalidTarget),
            "unknown" => Some(Self::Unknown),
            _ => None,
        }
    }
}

/// Persisted Project <-> Node binding row.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct ProjectNodeBinding {
    pub project_id: ProjectId,
    pub workspace_id: WorkspaceId,
    pub node_id: NodeId,
    pub status: ProjectNodeBindingStatus,
    pub mode: ProjectNodeBindingMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional = nullable))]
    pub path: Option<String>,
    pub access_status: ProjectNodeAccessStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional = nullable))]
    pub access_reason: Option<ProjectNodeAccessReason>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional = nullable))]
    pub access_detail: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional = nullable))]
    pub verified_at: Option<Millis>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional = nullable))]
    pub next_check_at: Option<Millis>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional = nullable))]
    pub proposed_by: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional = nullable))]
    pub proposed_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional = nullable))]
    pub decision_id: Option<DecisionId>,
    pub created: Millis,
    pub updated: Millis,
}

/// One visible workspace Node alongside its current binding to a project, if any.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct ProjectNodeCandidate {
    pub id: NodeId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional = nullable))]
    pub name: Option<String>,
    pub local: bool,
    pub online: bool,
    pub bound: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional = nullable))]
    pub binding: Option<ProjectNodeBinding>,
}

/// Response payload for `GET /api/projects/{id}/nodes`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct ProjectNodeBindingsResponse {
    pub project_id: ProjectId,
    pub editable: bool,
    pub bindings: Vec<ProjectNodeBinding>,
    /// Bindings whose Node is no longer visible/authorized in this workspace (still removable by id).
    pub unavailable_bindings: usize,
    /// Stale/unavailable remote bindings visible only to workspace owners (`editable == true`) so
    /// they can inspect or prune them; non-owners receive an empty list to prevent Node enumeration.
    #[serde(default)]
    pub stale_bindings: Vec<ProjectNodeBinding>,
    pub candidates: Vec<ProjectNodeCandidate>,
}

/// Response payload for `POST /api/projects/{id}/nodes/prune`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct PruneProjectNodeBindingsResponse {
    pub project_id: ProjectId,
    pub removed: Vec<NodeId>,
}

/// Request body for `PUT /api/projects/{id}/nodes/{node_id}`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct UpsertProjectNodeBindingRequest {
    pub mode: ProjectNodeBindingMode,
    #[serde(default)]
    #[cfg_attr(test, ts(optional = nullable))]
    pub path: Option<String>,
}

/// Input contract for proposing a Project <-> Node binding (MCP tool `steve_project_bind_propose`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct ProposeProjectNodeBindingRequest {
    pub mode: ProjectNodeBindingMode,
    #[serde(default)]
    #[cfg_attr(test, ts(optional = nullable))]
    pub path: Option<String>,
    #[serde(default)]
    #[cfg_attr(test, ts(optional = nullable))]
    pub reason: Option<String>,
}
