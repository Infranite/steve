//! Owner permission policy and its change event. Applied mode belongs to the session runtime, not this policy.

use crate::*;
use serde::{Deserialize, Serialize};

pub const REASONS: &[ReasonSet] = &[];

#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum ApprovalMode {
    #[default]
    Ask,
    Auto,
    FullAccess,
}

impl ApprovalMode {
    pub const ALL: [Self; 3] = [Self::Ask, Self::Auto, Self::FullAccess];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ask => "ask",
            Self::Auto => "auto",
            Self::FullAccess => "full_access",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "ask" => Some(Self::Ask),
            "auto" => Some(Self::Auto),
            "full_access" => Some(Self::FullAccess),
            _ => None,
        }
    }
}

/// Actor identifier recorded on item timelines and audit entries for routine Bot actions that
/// ran under a workspace pre-authorization without opening a per-action approval card.
pub const PREAUTHORIZED_APPROVAL_ACTOR: &str = "steve:preauthorized";

/// Item timeline entry kind for visible, non-folded pre-authorized execution traces.
pub const PREAUTHORIZED_TIMELINE_KIND: &str = "preauthorized";

/// Named routine Bot action classes that the workspace owner may pre-authorize so execution
/// proceeds without a per-action approval card while still leaving a visible item trace.
/// Credential, sandbox, and permission changes are intentionally absent and always ask the owner.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum PreauthorizedActionClass {
    /// Pushing a branch (and opening a PR) to a linked public repository.
    PublicRepoPush,
    /// Merging a ready pull request in a repository configured as a plugin library store.
    PluginRepoMerge,
    /// Installing or upgrading a plugin from an already-configured plugin store.
    PluginInstall,
}

impl PreauthorizedActionClass {
    pub const ALL: [Self; 3] = [
        Self::PublicRepoPush,
        Self::PluginRepoMerge,
        Self::PluginInstall,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::PublicRepoPush => "public_repo_push",
            Self::PluginRepoMerge => "plugin_repo_merge",
            Self::PluginInstall => "plugin_install",
        }
    }

    pub const fn trace_code(self) -> &'static str {
        match self {
            Self::PublicRepoPush => "preauthorized.public_repo_push",
            Self::PluginRepoMerge => "preauthorized.plugin_repo_merge",
            Self::PluginInstall => "preauthorized.plugin_install",
        }
    }

    pub fn from_trace_code(code: &str) -> Option<Self> {
        match code {
            "preauthorized.public_repo_push" => Some(Self::PublicRepoPush),
            "preauthorized.plugin_repo_merge" => Some(Self::PluginRepoMerge),
            "preauthorized.plugin_install" => Some(Self::PluginInstall),
            _ => None,
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "public_repo_push" => Some(Self::PublicRepoPush),
            "plugin_repo_merge" => Some(Self::PluginRepoMerge),
            "plugin_install" => Some(Self::PluginInstall),
            _ => None,
        }
    }
}

/// Named, owner-editable workspace pre-authorization switches for routine Bot actions
/// (all default to allowed; turning a switch off restores the per-action approval card).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct RoutinePreauthorizations {
    pub public_repo_push: bool,
    pub plugin_repo_merge: bool,
    pub plugin_install: bool,
}

impl Default for RoutinePreauthorizations {
    fn default() -> Self {
        Self {
            public_repo_push: true,
            plugin_repo_merge: true,
            plugin_install: true,
        }
    }
}

/// Typed Bot action kind evaluated deterministically against [`RoutinePreauthorizations`].
/// Classification depends strictly on the action variant and verified target metadata, never on
/// free-form prompt, title, or command text.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BotActionKind {
    /// Pushing a non-default item branch (and optionally opening a PR) in a linked repository.
    PushBranch { public_repo: bool },
    /// Merging a ready pull request in a linked repository.
    MergePullRequest { plugin_repo: bool },
    /// Installing or upgrading a plugin from a plugin store.
    InstallPlugin { configured_store: bool },
    /// Accessing, injecting, creating, or modifying credentials/secrets (always asks).
    CredentialAccess,
    /// Modifying or widening sandbox boundaries or execution isolation (always asks).
    SandboxChange,
    /// Modifying permissions, grants, or approval policies (always asks).
    PermissionChange,
    /// Any other tool, release, or free-form approval request (always asks).
    Other,
}

/// Deterministic approval gate verdict for a typed [`BotActionKind`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PreauthorizationVerdict {
    /// Allowed to execute without an approval card under this named pre-authorization class
    /// (must still leave a visible trace on the item).
    Preauthorized(PreauthorizedActionClass),
    /// Must open a per-action owner approval card.
    RequireApproval,
}

impl RoutinePreauthorizations {
    pub const fn allows(&self, class: PreauthorizedActionClass) -> bool {
        match class {
            PreauthorizedActionClass::PublicRepoPush => self.public_repo_push,
            PreauthorizedActionClass::PluginRepoMerge => self.plugin_repo_merge,
            PreauthorizedActionClass::PluginInstall => self.plugin_install,
        }
    }

    /// Deterministically evaluates whether `action` may run without a per-action approval card.
    /// Sensitive classes (`CredentialAccess`, `SandboxChange`, `PermissionChange`, `Other`) and
    /// out-of-scope targets always return [`PreauthorizationVerdict::RequireApproval`].
    pub const fn evaluate(&self, action: BotActionKind) -> PreauthorizationVerdict {
        let class = match action {
            BotActionKind::PushBranch { public_repo: true } => {
                Some(PreauthorizedActionClass::PublicRepoPush)
            }
            BotActionKind::MergePullRequest { plugin_repo: true } => {
                Some(PreauthorizedActionClass::PluginRepoMerge)
            }
            BotActionKind::InstallPlugin {
                configured_store: true,
            } => Some(PreauthorizedActionClass::PluginInstall),
            BotActionKind::PushBranch { public_repo: false }
            | BotActionKind::MergePullRequest { plugin_repo: false }
            | BotActionKind::InstallPlugin {
                configured_store: false,
            }
            | BotActionKind::CredentialAccess
            | BotActionKind::SandboxChange
            | BotActionKind::PermissionChange
            | BotActionKind::Other => None,
        };
        match class {
            Some(c) if self.allows(c) => PreauthorizationVerdict::Preauthorized(c),
            _ => PreauthorizationVerdict::RequireApproval,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct ApprovalPolicy {
    pub mode: ApprovalMode,
    #[serde(default)]
    pub preauthorized: RoutinePreauthorizations,
    pub revision: i64,
    // No actor until the owner has changed the default.
    pub actor: Option<UserId>,
}

/// Spec-derived permission capabilities for a harness discovered across Nodes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct PermissionHarnessSupport {
    pub id: String,
    pub name: String,
    pub ready: Option<bool>,
    pub auto: bool,
    pub auto_mode: Option<String>,
    pub full_access: bool,
    pub full_access_mode: Option<String>,
    pub nested_sandbox: bool,
}

/// Workspace permission policy view (`GET /api/permission-policy`, `PUT /api/permission-policy`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct PermissionPolicyView {
    pub policy: ApprovalPolicy,
    pub editable: bool,
    pub harnesses: Vec<PermissionHarnessSupport>,
    /// Display names of known harnesses whose spec declares `nested_sandbox = false`.
    pub unconfined_harnesses: Vec<String>,
}

/// Effective status of a session's harness under the workspace permission policy.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum SessionPermissionStatus {
    Applied,
    Pending,
    Unsupported,
    Refused,
}

/// Per-session permission state (`GET /api/permission-policy/sessions/{id}`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct SessionPermissionView {
    pub policy: ApprovalMode,
    pub status: SessionPermissionStatus,
    pub target: Option<String>,
    pub native_id: Option<String>,
    pub applied: Option<String>,
    pub desired: Option<String>,
    pub refused: Option<String>,
    pub unknown: bool,
    pub released: bool,
}

/// Actor identifier stored on audit events and decisions settled by「替我审批」.
pub const DELEGATED_APPROVAL_ACTOR: &str = "steve:delegated_approval";
/// Default minimum model confidence percentage required before「替我审批」acts automatically.
pub const DEFAULT_DELEGATED_MIN_CONFIDENCE_PCT: u8 = 80;
/// Lowest configurable confidence percentage for「替我审批」.
pub const MIN_DELEGATED_CONFIDENCE_PCT: u8 = 50;
/// Highest configurable confidence percentage for「替我审批」.
pub const MAX_DELEGATED_CONFIDENCE_PCT: u8 = 99;
/// Consecutive evaluation failures before the circuit breaker trips and escalates to the owner.
pub const DEFAULT_DELEGATED_CONSECUTIVE_ERRORS_LIMIT: u32 = 3;

/// Decision categories that「替我审批」can evaluate when enabled by the workspace owner.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum DelegatedApprovalCategory {
    ToolCall,
    Question,
    Action,
    Stall,
    Acceptance,
}

impl DelegatedApprovalCategory {
    pub const ALL: [Self; 5] = [
        Self::ToolCall,
        Self::Question,
        Self::Action,
        Self::Stall,
        Self::Acceptance,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ToolCall => "tool_call",
            Self::Question => "question",
            Self::Action => "action",
            Self::Stall => "stall",
            Self::Acceptance => "acceptance",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "tool_call" => Some(Self::ToolCall),
            "question" => Some(Self::Question),
            "action" => Some(Self::Action),
            "stall" => Some(Self::Stall),
            "acceptance" => Some(Self::Acceptance),
            _ => None,
        }
    }
}

/// Per-category opt-in flags for「替我审批」.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct DelegatedApprovalCategories {
    pub tool_call: bool,
    pub question: bool,
    pub action: bool,
    pub stall: bool,
    pub acceptance: bool,
}

impl Default for DelegatedApprovalCategories {
    fn default() -> Self {
        Self {
            tool_call: true,
            question: true,
            action: false,
            stall: true,
            acceptance: true,
        }
    }
}

impl DelegatedApprovalCategories {
    pub const fn allows(&self, category: DelegatedApprovalCategory) -> bool {
        match category {
            DelegatedApprovalCategory::ToolCall => self.tool_call,
            DelegatedApprovalCategory::Question => self.question,
            DelegatedApprovalCategory::Action => self.action,
            DelegatedApprovalCategory::Stall => self.stall,
            DelegatedApprovalCategory::Acceptance => self.acceptance,
        }
    }
}

/// Workspace-scoped「替我审批」policy (Layer 2 over open owner decision cards).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct DelegatedApprovalPolicy {
    pub enabled: bool,
    pub min_confidence_pct: u8,
    pub categories: DelegatedApprovalCategories,
    pub revision: i64,
    // No actor until the owner has updated the policy.
    pub actor: Option<UserId>,
}

impl Default for DelegatedApprovalPolicy {
    fn default() -> Self {
        Self {
            enabled: false,
            min_confidence_pct: DEFAULT_DELEGATED_MIN_CONFIDENCE_PCT,
            categories: DelegatedApprovalCategories::default(),
            revision: 0,
            actor: None,
        }
    }
}

/// Circuit breaker state for「替我审批」after consecutive evaluator failures.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct DelegatedApprovalBreaker {
    pub tripped: bool,
    pub consecutive_errors: u32,
    pub limit: u32,
    pub last_error: Option<String>,
    pub tripped_at: Option<i64>,
}

impl Default for DelegatedApprovalBreaker {
    fn default() -> Self {
        Self {
            tripped: false,
            consecutive_errors: 0,
            limit: DEFAULT_DELEGATED_CONSECUTIVE_ERRORS_LIMIT,
            last_error: None,
            tripped_at: None,
        }
    }
}

/// Outcome recorded in the persistent single-attempt ledger for each evaluated decision card.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum DelegatedApprovalOutcome {
    Approved,
    Rejected,
    Escalated,
    BlockedRedLine,
    Error,
}

impl DelegatedApprovalOutcome {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Approved => "approved",
            Self::Rejected => "rejected",
            Self::Escalated => "escalated",
            Self::BlockedRedLine => "blocked_red_line",
            Self::Error => "error",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "approved" => Some(Self::Approved),
            "rejected" => Some(Self::Rejected),
            "escalated" => Some(Self::Escalated),
            "blocked_red_line" => Some(Self::BlockedRedLine),
            "error" => Some(Self::Error),
            _ => None,
        }
    }
}

/// Audit record for one decision card evaluated (or blocked/escalated) by「替我审批」.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct DelegatedApprovalRecord {
    pub decision_id: String,
    pub item_id: Option<String>,
    pub category: DelegatedApprovalCategory,
    pub outcome: DelegatedApprovalOutcome,
    pub choice: Option<String>,
    pub confidence_pct: Option<u8>,
    pub reason: String,
    pub rule_code: Option<String>,
    pub model: Option<String>,
    pub created_at: i64,
}

/// Aggregate counters rendered alongside the「替我审批」settings panel.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct DelegatedApprovalStats {
    pub approved: u64,
    pub rejected: u64,
    pub escalated: u64,
    pub blocked_red_line: u64,
    pub errors: u64,
}

/// Full「替我审批」workspace view (`GET/PUT /api/permission-policy/delegated`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct DelegatedApprovalView {
    pub policy: DelegatedApprovalPolicy,
    pub editable: bool,
    pub breaker: DelegatedApprovalBreaker,
    pub stats: DelegatedApprovalStats,
    pub recent: Vec<DelegatedApprovalRecord>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, strum::EnumCount)]
#[serde(tag = "type")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum AutonomyEvent {
    #[serde(rename = "approval_policy")]
    ApprovalPolicy {
        ws: WorkspaceId,
        policy: ApprovalPolicy,
    },
    #[serde(rename = "delegated_approval_policy")]
    DelegatedApprovalPolicy {
        ws: WorkspaceId,
        policy: DelegatedApprovalPolicy,
    },
}

impl Scoped for AutonomyEvent {
    fn scope(&self) -> Scope {
        match self {
            Self::ApprovalPolicy { ws, .. } | Self::DelegatedApprovalPolicy { ws, .. } => {
                Scope::Ws(ws.clone())
            }
        }
    }
}

impl AutonomyEvent {
    pub fn wire_type(&self) -> &'static str {
        match self {
            Self::ApprovalPolicy { .. } => "approval_policy",
            Self::DelegatedApprovalPolicy { .. } => "delegated_approval_policy",
        }
    }

    pub fn entity_id(&self) -> Option<&str> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_preauthorizations_allow_three_routine_classes_and_block_sensitive_actions() {
        let p = RoutinePreauthorizations::default();
        assert_eq!(
            p.evaluate(BotActionKind::PushBranch { public_repo: true }),
            PreauthorizationVerdict::Preauthorized(PreauthorizedActionClass::PublicRepoPush)
        );
        assert_eq!(
            p.evaluate(BotActionKind::MergePullRequest { plugin_repo: true }),
            PreauthorizationVerdict::Preauthorized(PreauthorizedActionClass::PluginRepoMerge)
        );
        assert_eq!(
            p.evaluate(BotActionKind::InstallPlugin {
                configured_store: true
            }),
            PreauthorizationVerdict::Preauthorized(PreauthorizedActionClass::PluginInstall)
        );

        // Out-of-scope targets and sensitive actions always require an approval card.
        for action in [
            BotActionKind::PushBranch { public_repo: false },
            BotActionKind::MergePullRequest { plugin_repo: false },
            BotActionKind::InstallPlugin {
                configured_store: false,
            },
            BotActionKind::CredentialAccess,
            BotActionKind::SandboxChange,
            BotActionKind::PermissionChange,
            BotActionKind::Other,
        ] {
            assert_eq!(
                p.evaluate(action),
                PreauthorizationVerdict::RequireApproval,
                "{action:?} must require approval"
            );
        }
    }

    #[test]
    fn disabling_each_preauthorization_switch_restores_approval_requirement() {
        let mut p = RoutinePreauthorizations {
            public_repo_push: false,
            ..RoutinePreauthorizations::default()
        };
        assert_eq!(
            p.evaluate(BotActionKind::PushBranch { public_repo: true }),
            PreauthorizationVerdict::RequireApproval
        );
        assert_eq!(
            p.evaluate(BotActionKind::MergePullRequest { plugin_repo: true }),
            PreauthorizationVerdict::Preauthorized(PreauthorizedActionClass::PluginRepoMerge)
        );

        p.plugin_repo_merge = false;
        assert_eq!(
            p.evaluate(BotActionKind::MergePullRequest { plugin_repo: true }),
            PreauthorizationVerdict::RequireApproval
        );
        assert_eq!(
            p.evaluate(BotActionKind::InstallPlugin {
                configured_store: true
            }),
            PreauthorizationVerdict::Preauthorized(PreauthorizedActionClass::PluginInstall)
        );

        p.plugin_install = false;
        assert_eq!(
            p.evaluate(BotActionKind::InstallPlugin {
                configured_store: true
            }),
            PreauthorizationVerdict::RequireApproval
        );
    }
}
