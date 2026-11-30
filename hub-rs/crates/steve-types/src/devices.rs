//! Group 4 owns events and reasons for devices, nodes, clients and release holds.
//! Associated ID labels (DeviceId, NodeId, ClientId, UserId) are all defined centrally in `id.rs`.

use crate::*;
use serde::Serialize;

reasons! {
    pub enum NodeReason = "node" {
        Downgrade = downgrade [Invalid] (),
        OperationNotFound = operation_not_found [Invalid] (),
        SessionNotOpen = session_not_open [Invalid] (),
        WorkspaceBindingConflict = workspace_binding_conflict [Conflict] (),
        ToolRefused = tool_refused [Internal] (),
        InvalidHarnessUpdateState = invalid_harness_update_state [Conflict] (),
        UpgradeRequired = upgrade_required [Conflict] (),
        LocalNodeUpdating = local_node_updating [Unavailable] (),
        DirectoryMissing = directory_missing [NotFound] (),
    }
    retired { }
}
reasons! {
    pub enum NodeStopReason = "node_stop" {
        Deadline = deadline [Stale] (),
        JobDeadline = job_deadline [Stale] (),
        HubUnreachable = hub_unreachable [Unavailable] (),
        OutputLimit = output_limit [Exhausted] (),
        FrameTooLarge = frame_too_large [Exhausted] (),
        IngressStalled = ingress_stalled [Busy] (secs),
        JournalBudget = journal_budget [Exhausted] (),
        JournalFails = journal_fails [Internal] (),
        NotRecorded = not_recorded [Internal] (),
        HarnessGone = harness_gone [Unavailable] (),
        AdapterExited = adapter_exited [Unavailable] (),
        StoppedByNode = stopped_by_node [Internal] (),
        HarnessIdle = harness_idle [Stale] (),
        ResearchBudget = research_budget [Exhausted] (),
    }
    retired { }
}
reasons! {
    pub enum SessionOpenReason = "session_open" {
        MissingSessionId = missing_session_id [Unsupported] (),
        ModeUnresolvable = mode_unresolvable [Unsupported] (cause),
        ModeApplyFailed = mode_apply_failed [Unsupported] (mode, cause),
        ModelApplyFailed = model_apply_failed [Unsupported] (model, cause),
        ModelMismatch = model_mismatch [Unsupported] (requested, actual),
        EffortApplyFailed = effort_apply_failed [Unsupported] (requested, applied, cause),
        EffortMismatch = effort_mismatch [Unsupported] (requested, expected, actual),
    }
    retired { }
}
pub const REASONS: &[ReasonSet] = &[NodeReason::SET, NodeStopReason::SET, SessionOpenReason::SET];

/// Whether a Node's live link serves normal protocol work or only the frozen upgrade channel.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum NodeLinkMode {
    #[default]
    Normal,
    UpgradeOnly,
}

/// Which peer runs the older application protocol when a link is in upgrade-only mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum NodeProtocolOlder {
    Node,
    Hub,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum NodeOfflineReason {
    AwaitingConfirmation,
    Revoked,
    ProtocolMismatch,
    HandshakeFailed,
    NeverConnected,
    Unreachable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct NodeOffline {
    pub reason: NodeOfflineReason,
    /// Unix milliseconds of the last observation (or when the link became expected).
    pub since: i64,
    pub duration_ms: i64,
}

/// Strongly-typed reason explaining why an installed or configured harness is unavailable.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum HarnessDegradedReason {
    AuthenticationRequired,
    AdapterMissing,
    /// Underlying harness CLI is detected, but its ACP adapter package or command is not installed.
    AdapterPackageMissing,
    CommandNotInServicePath,
    InitializeFailed,
    SessionUnavailable,
    /// One or more installed components are below the required minimum version.
    VersionOutdated,
    /// Host runtime prerequisite (e.g. Node.js) is missing or incompatible with managed components.
    RuntimeIncompatible,
    /// Last managed installation attempt failed on this Node.
    InstallFailed,
    /// Installation or upgrade is currently running on this Node.
    Installing,
    /// Availability has not been confirmed yet (unprobed or interrupted installer).
    ProbeUnknown,
}

/// How a harness exposes subagents over ACP.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum SubagentCapability {
    /// No subagent delegation protocol or tool surface observed.
    #[default]
    None,
    /// Subagents observed via harness-specific tool calls (e.g. `Agent`, `invoke_subagent`, `subagent`).
    ToolFallback,
    /// Standard ACP RFD #1992 subagent child sessions (`subagent_update` + routed child `sessionId`).
    AcpRfd,
}

/// How a harness exposes background tasks over ACP.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum BackgroundTaskCapability {
    /// No background task observation over ACP.
    #[default]
    None,
    /// Background tasks observed via harness-specific tool calls (e.g. `Bash(run_in_background)`, `run_command`/`manage_task`).
    ToolFallback,
    /// Native ACP async task updates (`async_task_*`).
    AcpAsyncTasks,
}

/// Token / usage attribution granularity reported by a harness.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum UsageAttribution {
    /// Only context window usage (`used`/`size`), no per-turn token accounting.
    ContextOnly,
    /// Turn-level `Main` usage without per-subtask attribution.
    #[default]
    TurnLevel,
    /// Turn-level `Main` plus model-level `All` aggregate covering subagents.
    TurnAndModelAll,
    /// Separate per-subtask token attribution (`UsageScope::Subtask`) additive to `Main`.
    SubtaskScoped,
}

/// How a harness resumes an existing session over ACP.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum ResumeCapability {
    #[default]
    None,
    SessionLoad,
}

/// How a harness's CLI and/or ACP adapter can be upgraded on a Node.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum UpgradeCapability {
    /// Steve manages and upgrades npm-distributed CLI and/or ACP adapter packages.
    ManagedNpm,
    /// Installed/upgraded via an external package manager or vendor updater (e.g. `uv`, app bundle).
    ExternalManaged,
    /// No automated upgrade path is declared or verified.
    #[default]
    Manual,
}

/// Runtime capabilities of a harness adapter, owned by `steve-acp::adapter`.
/// Hub business logic and Web inspect these capability flags rather than branching on harness names.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, serde::Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct AdapterCapabilities {
    pub subagents: SubagentCapability,
    /// Individual subagent cancellation is supported natively over ACP (e.g. `session/cancel(childId)`).
    #[serde(default)]
    pub subagent_cancel: bool,
    pub background_tasks: BackgroundTaskCapability,
    /// Individual background task cancellation is supported natively over ACP.
    #[serde(default)]
    pub background_task_cancel: bool,
    /// Child tool calls carry parent linkage (child `sessionId` or `parentToolUseId`) for nested UI rendering.
    #[serde(default)]
    pub child_tool_nesting: bool,
    pub usage_attribution: UsageAttribution,
    pub resume: ResumeCapability,
    /// Reserved upgrade strategy capability for Node-side harness upgrades.
    #[serde(default)]
    pub upgrade: UpgradeCapability,
    /// How this harness adapter maps Steve's canonical [`crate::ReasoningEffort`].
    #[serde(default)]
    pub effort_mode: crate::EffortMode,
    /// True only for harnesses verified empirically against real local runs.
    #[serde(default)]
    pub verified: bool,
}

/// Observation status of one Node's harness probe report (`GET /api/node-harnesses`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum NodeHarnessReportState {
    Reported,
    #[default]
    Unreported,
    Offline,
    Unsupported,
    Failed,
    UpgradeRequired,
}

/// Managed setup state mirrored on a Node's harness probe view.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum NodeHarnessSetupState {
    NotInstalled,
    Installing,
    Ready,
    Unavailable,
    Unknown,
}

/// Integrity evidence for one expected managed harness component.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum NodeHarnessComponentStatus {
    Installed,
    Missing,
    Unknown,
}

/// Another executable discovered outside the managed prefix (read-only evidence).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, serde::Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct NodeHarnessDetectedView {
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub version: Option<String>,
}

/// One expected managed component inside [`NodeHarnessSetupView`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, serde::Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct NodeHarnessComponentView {
    pub id: String,
    pub name: String,
    pub package: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub path: Option<String>,
    pub status: NodeHarnessComponentStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub detected: Option<NodeHarnessDetectedView>,
}

/// Component discovery and controlled setup view on [`NodeHarnessView`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, serde::Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct NodeHarnessSetupView {
    pub state: NodeHarnessSetupState,
    pub components: Vec<NodeHarnessComponentView>,
    pub can_install: bool,
    /// Typed Node-level policy or maintenance blocker preventing installation right now.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub blocked_reason: Option<HarnessUpgradeBlockReason>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub help: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub error: Option<String>,
}

/// Read-only HTTP view of one harness observed on a single Node (`GET /api/node-harnesses`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, serde::Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct NodeHarnessView {
    pub id: String,
    pub name: String,
    pub available: Option<bool>,
    pub version: String,
    pub adapter_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub default_model: Option<String>,
    pub models: Vec<String>,
    pub degraded_reason: Option<HarnessDegradedReason>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub install_hint: Option<String>,
    /// True when the harness is installed, partially installed, or explicitly configured on the Node.
    #[serde(default)]
    pub installed: bool,
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub missing_command: Option<MissingCommandDiagnostic>,
    pub setup: Option<NodeHarnessSetupView>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub capabilities: Option<AdapterCapabilities>,
}

/// Read-only HTTP view of one Node's harness probe report.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, serde::Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct NodeHarnessReportView {
    pub state: NodeHarnessReportState,
    pub checked_at: Option<i64>,
    pub attempted_at: Option<i64>,
    pub stale: bool,
    pub refreshing: bool,
    pub error: Option<String>,
    /// Whether this Node's local execution policy (`policy.json` `"exec"`) permits remote commands
    /// and one-click adapter installs/upgrades. `None` before the Node has been probed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub exec_allowed: Option<bool>,
    pub harnesses: Vec<NodeHarnessView>,
}

/// Response body of `GET /api/node-harnesses`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, serde::Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct NodeHarnessesResponse {
    pub nodes: std::collections::BTreeMap<String, NodeHarnessReportView>,
}

/// Response body of `GET /api/node-harnesses/{id}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, serde::Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct NodeHarnessRefreshResponse {
    pub node_id: String,
    pub report: NodeHarnessReportView,
}

/// Response body of `POST /api/node-harnesses/{id}/{harness}/install`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, serde::Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct InstallNodeHarnessResponse {
    pub accepted: bool,
    pub operation: String,
}

/// Where a service definition's `PATH` was captured from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum ServicePathSource {
    InteractiveLogin,
    Login,
    ProcessEnv,
    DefaultFallback,
}

/// Strongly-typed reason emitted by `steve node doctor` for service environment mismatches.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum ServiceEnvDiagnosticReason {
    CommandNotInServicePath,
}

/// Strongly-typed diagnosis explaining why a harness adapter command could not be started.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum MissingCommandKind {
    /// The adapter executable (or its `node` interpreter) is absent from the service `PATH`,
    /// but was found on the user's login shell `$PATH`. Refreshing the service environment fixes it.
    /// The default, so a Node that predates `kind` still decodes on this Hub (no protocol bump).
    #[default]
    CommandNotInServicePath,
    /// The underlying harness CLI (`detect_bins`) is present, but the ACP adapter package or
    /// binary required by the harness spec is not installed.
    AdapterPackageMissing,
    /// Neither the ACP adapter nor any underlying harness CLI binary was found on the service
    /// or login shell `PATH`.
    BothMissing,
}

/// Diagnostic evidence when a harness adapter command cannot be resolved or started.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, serde::Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct MissingCommandDiagnostic {
    /// Deterministic diagnosis derived from the harness spec (`command` kind and `detect_bins`).
    #[serde(default)]
    pub kind: MissingCommandKind,
    /// Executable name or path the Node attempted to start (for example `agy`, `openma-pi-acp`, `node`).
    pub command: String,
    /// Expected npm package of the missing ACP adapter when the harness spec uses an npm command
    /// (for example `@openma/pi-acp`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub adapter_package: Option<String>,
    /// Underlying harness CLI binary discovered via `detect_bins` (for example `pi`, `claude`, `cursor`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub detected_cli: Option<String>,
    /// Full executable path of `detected_cli` on the running service `PATH`, when present there.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub cli_service_path: Option<String>,
    /// `PATH` currently active in the running Node service process.
    pub service_path: String,
    /// Full executable path found via the user's login shell `$PATH` when absent from `service_path`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub login_shell_path: Option<String>,
    /// Login shell inspected to resolve `login_shell_path` (for example `/bin/zsh`), when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub login_shell: Option<String>,
    /// Operator command to refresh the service environment (for example `steve node refresh-env`).
    pub refresh_command: String,
}

/// Structured command-vs-PATH mismatch reported by `steve node doctor`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, serde::Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct ServiceCommandDiagnostic {
    pub reason: ServiceEnvDiagnosticReason,
    pub harness: String,
    pub command: String,
    pub service_path: String,
    pub login_shell_path: String,
    pub refresh_command: String,
}

pub const LOGIN_SHELL_PATH_BEGIN: &str = "__STEVE_LOGIN_PATH_BEGIN__";
pub const LOGIN_SHELL_PATH_END: &str = "__STEVE_LOGIN_PATH_END__";
/// Upper bound on each shell startup invocation while probing the user's `PATH`, so a slow or
/// misconfigured interactive rc file falls back promptly instead of hanging setup or probes.
pub const LOGIN_SHELL_PROBE_TIMEOUT_SECS: u64 = 5;

/// Whether `shell` supports `-l -i -c` so interactive rc files (such as `~/.zshrc`) load alongside
/// login profiles during `PATH` capture.
pub fn shell_supports_interactive_login(shell: &std::path::Path) -> bool {
    shell
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.eq_ignore_ascii_case("zsh") || n.eq_ignore_ascii_case("bash"))
}

/// Shell snippet executed via `<shell> -l [-i] -c <script>` to emit `$PATH` framed by sentinels so
/// profile banners or MOTD output cannot corrupt the captured value.
pub fn login_shell_path_script(shell: &std::path::Path) -> String {
    let is_fish = shell
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.eq_ignore_ascii_case("fish"));
    if is_fish {
        format!(
            "printf '\\n%s\\n%s\\n%s\\n' '{LOGIN_SHELL_PATH_BEGIN}' (string join : $PATH) '{LOGIN_SHELL_PATH_END}'"
        )
    } else {
        format!(
            "printf '\\n%s\\n%s\\n%s\\n' '{LOGIN_SHELL_PATH_BEGIN}' \"$PATH\" '{LOGIN_SHELL_PATH_END}'"
        )
    }
}

/// Extracts the `PATH` printed by [`login_shell_path_script`], ignoring any startup noise before
/// the start sentinel or after the end sentinel.
pub fn extract_login_shell_path(stdout: &str) -> Option<String> {
    let lines: Vec<&str> = stdout.lines().map(|l| l.trim_end_matches('\r')).collect();
    let end_idx = lines.iter().rposition(|l| *l == LOGIN_SHELL_PATH_END)?;
    let start_idx = lines[..end_idx]
        .iter()
        .rposition(|l| *l == LOGIN_SHELL_PATH_BEGIN)?;
    if end_idx != start_idx + 2 {
        return None;
    }
    let path = lines[start_idx + 1].trim();
    if path.is_empty() || path.contains(['\0', '\n', '\r']) {
        return None;
    }
    Some(path.to_owned())
}

pub const NODE_FILE_ACCESS_SOCKET: &str = "services/node-file-access.sock";
pub const NODE_BOOT_SERVICE_ENV: &str = "STEVE_NODE_BOOT_SERVICE";

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum FileAccessStatus {
    Granted,
    Missing,
    #[default]
    Unknown,
    NotApplicable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum ProtectedLocation {
    Desktop,
    Documents,
    Downloads,
    Volume,
    ProtectedLibrary,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, serde::Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct ProtectedAccess {
    pub location: ProtectedLocation,
    pub status: FileAccessStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub path: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, serde::Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct FileAccessReport {
    pub status: FileAccessStatus,
    #[serde(default)]
    pub full_disk_access: FileAccessStatus,
    #[serde(default)]
    pub locations: Vec<ProtectedAccess>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub executable_path: Option<String>,
}

impl FileAccessReport {
    pub fn unknown() -> Self {
        Self {
            status: FileAccessStatus::Unknown,
            full_disk_access: FileAccessStatus::Unknown,
            locations: Vec::new(),
            executable_path: None,
        }
    }

    pub fn not_applicable() -> Self {
        Self {
            status: FileAccessStatus::NotApplicable,
            full_disk_access: FileAccessStatus::NotApplicable,
            locations: Vec::new(),
            executable_path: None,
        }
    }
}

/// Default worktree disk floor (10 GiB), shared by the Hub's disk policy and the colocated Node.
pub const DEFAULT_DISK_FLOOR_BYTES: u64 = 10 << 30;
/// Filename inside `<data>/node/` storing the loopback link config written by `steve-hub`.
pub const LOCAL_SERVICE_LINK_FILE: &str = "service.json";
/// Filename inside `<data>/node/` storing the running `steve-node --local-node` PID and version.
pub const LOCAL_SERVICE_PID_FILE: &str = "service.pid";

fn default_disk_floor_bytes() -> u64 {
    DEFAULT_DISK_FLOOR_BYTES
}

/// Typed loopback link configuration written by `steve-hub` (`<data>/node/service.json`)
/// and read by `steve-node --local-node`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, serde::Deserialize)]
pub struct LocalServiceLink {
    pub hub_url: String,
    pub hub_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hub_key: Option<String>,
    #[serde(default = "default_disk_floor_bytes")]
    pub disk_floor: u64,
}

/// Typed PID and build version record written by `steve-node --local-node`
/// (`<data>/node/service.pid`).
///
/// Format: line 1 is the decimal PID (> 0), optional line 2 is the binary version.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalServicePid {
    pub pid: u32,
    pub version: Option<String>,
}

impl LocalServicePid {
    pub fn parse(text: &str) -> Option<Self> {
        let mut lines = text.lines();
        let pid = lines
            .next()
            .and_then(|l| l.trim().parse::<u32>().ok())
            .filter(|p| *p > 0)?;
        let version = lines
            .next()
            .map(|l| l.trim().to_owned())
            .filter(|v| !v.is_empty());
        Some(Self { pid, version })
    }

    pub fn format(&self) -> String {
        match self.version.as_deref().filter(|v| !v.is_empty()) {
            Some(version) => format!("{}\n{version}\n", self.pid),
            None => format!("{}\n", self.pid),
        }
    }
}

/// Status of the colocated local service Node while waiting to replace an older build.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, serde::Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct LocalNodeUpdating {
    /// Active turns currently finishing on the older local Node before it is replaced.
    pub running: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, strum::EnumCount)]
#[serde(tag = "type")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum DevicesEvent {
    #[serde(rename = "release.hold")]
    ReleaseHold { hold: Option<RawJson> },
    #[serde(rename = "local_node.updating")]
    LocalNodeUpdating { updating: Option<LocalNodeUpdating> },
    #[serde(rename = "device")]
    Device { id: DeviceId },
    #[serde(rename = "node")]
    Node { id: NodeId, user: UserId },
    #[serde(rename = "client")]
    Client { id: ClientId, user: UserId },
}

impl Scoped for DevicesEvent {
    fn scope(&self) -> Scope {
        // The owner's devices and presence are installation-wide state on a single-user Hub.
        Scope::Hub
    }
}

impl DevicesEvent {
    /// The public SSE tag for this domain event.
    pub fn wire_type(&self) -> &'static str {
        match self {
            Self::ReleaseHold { .. } => "release.hold",
            Self::LocalNodeUpdating { .. } => "local_node.updating",
            Self::Device { .. } => "device",
            Self::Node { .. } => "node",
            Self::Client { .. } => "client",
        }
    }
}

impl DevicesEvent {
    pub fn entity_id(&self) -> Option<&str> {
        match self {
            Self::ReleaseHold { .. } | Self::LocalNodeUpdating { .. } => None,
            Self::Device { id, .. } => Some(id.as_str()),
            Self::Node { id, .. } => Some(id.as_str()),
            Self::Client { id, .. } => Some(id.as_str()),
        }
    }
}

/// Machine observations from the Hub's in-memory telemetry recorder.
#[derive(Debug, Default, Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct VitalsResponse {
    pub nodes: std::collections::BTreeMap<String, NodeVitalsDay>,
}

#[derive(Debug, Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct NodeVitalsDay {
    pub latest: NodeVitalsLatest,
    pub series: Vec<NodeVitalsPoint>,
    pub gaps: Vec<VitalsGap>,
    pub sampling: VitalsSampling,
    pub tokens: VitalsTokens,
}

/// Live process counters preserved on [`NodeVitalsLatest`].
#[derive(Debug, Clone, PartialEq, Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct NodeProcessVitals {
    pub cpu_seconds: f64,
    pub resident_bytes: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub disk_read_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub disk_written_bytes: Option<u64>,
}

/// Live CPU, memory, and disk-write snapshot for one active session on a Node.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct NodeSessionVitals {
    pub session_id: SessionId,
    pub cpu_seconds: f64,
    pub resident_bytes: u64,
    pub disk_written_bytes: u64,
}

/// `at` is the Hub receipt time. `sampled_at` is the Node's local sample time.
#[derive(Debug, Clone, Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct NodeVitalsLatest {
    pub at: i64,
    pub sampled_at: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub cpus: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub load: Option<[f64; 3]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub mem_total: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub mem_available: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub network: Option<NetworkRate>,
    pub roots: Vec<VitalsRoot>,
    pub sessions: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub process: Option<NodeProcessVitals>,
    #[serde(default)]
    pub adapter_disk_written_bytes: u64,
    #[serde(default)]
    pub session_vitals: Vec<NodeSessionVitals>,
    pub rtt_ms: Option<i64>,
}

#[derive(Debug, Clone, Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct VitalsRoot {
    pub root: String,
    pub display: String,
    pub free: u64,
    pub total: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub inodes_free: Option<u64>,
}

#[derive(Debug, Clone, Copy, Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct NodeVitalsPoint {
    pub at: i64,
    pub load: Option<f64>,
    pub mem: Option<f64>,
    pub rtt: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub network: Option<NetworkRate>,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct NetworkRate {
    pub rx_bytes_per_second: f64,
    pub tx_bytes_per_second: f64,
}

#[derive(Debug, Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct VitalsGap {
    pub from: i64,
    pub to: i64,
}

#[derive(Debug, Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct VitalsSampling {
    pub interval_ms: i64,
    pub stale_after_ms: i64,
    pub now: i64,
}

#[derive(Debug, Default, Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct VitalsTokens {
    pub per_minute: i64,
    pub today: i64,
    #[serde(default)]
    pub total_cost_usd: f64,
    #[serde(default)]
    pub today_cost_usd: f64,
}

/// How a harness component binary was installed on a Node, determined from its resolved path.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum ComponentInstallSource {
    SteveManaged,
    HomebrewCask,
    HomebrewFormula,
    NpmGlobal,
    Standalone,
    #[default]
    External,
}

/// Official upgrade mechanism resolved for a component on a Node.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum UpgradeMethod {
    SteveManaged,
    HomebrewCask,
    HomebrewFormula,
    NpmGlobal,
    SelfUpdate,
    #[default]
    Unsupported,
}

/// Version comparison state of one harness component on a Node.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum ComponentUpdateState {
    Unchecked,
    Current,
    Available,
    /// Official self-updater is supported, but the harness provides no separate check-only registry.
    CheckOnUpgrade,
    CheckFailed,
    Unsupported,
    NotInstalled,
}

/// How a per-harness auto-upgrade override relates to the Node-level default.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum HarnessAutoUpgradeMode {
    Inherit,
    On,
    Off,
}

/// Hub-owned automatic harness upgrade settings for one Node (owner-only, default off).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, serde::Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct HarnessAutoUpgradePolicy {
    #[serde(default)]
    pub enabled: bool,
    /// Harness id -> explicit override; absent inherits `enabled`.
    #[serde(default)]
    pub harnesses: std::collections::BTreeMap<String, bool>,
}

impl HarnessAutoUpgradePolicy {
    /// Effective auto-upgrade setting for `harness`.
    pub fn effective(&self, harness: &str) -> bool {
        self.harnesses.get(harness).copied().unwrap_or(self.enabled)
    }

    /// Apply a mode change for one harness (`Inherit` removes its explicit override).
    pub fn set_harness_mode(&mut self, harness: String, mode: HarnessAutoUpgradeMode) {
        match mode {
            HarnessAutoUpgradeMode::Inherit => {
                self.harnesses.remove(&harness);
            }
            HarnessAutoUpgradeMode::On => {
                self.harnesses.insert(harness, true);
            }
            HarnessAutoUpgradeMode::Off => {
                self.harnesses.insert(harness, false);
            }
        }
    }
}

/// Request body for `PUT /api/node-harness-updates/{node}/auto-upgrade`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct SetHarnessAutoUpgrade {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub enabled: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub harness: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub mode: Option<HarnessAutoUpgradeMode>,
}

/// Who triggered a harness upgrade run on the Hub.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum HarnessUpgradeTrigger {
    #[default]
    Manual,
    Auto,
}

/// Safe error attached to a finished harness upgrade receipt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, serde::Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct HarnessUpgradeError {
    pub code: String,
    pub safe_detail: String,
}

/// Observed state of a harness upgrade operation receipt over HTTP.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, serde::Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum HarnessUpgradeReceiptState {
    Accepted,
    Running,
    Waiting,
    Unknown {
        reason: String,
    },
    Finished {
        outcome: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(optional))]
        error: Option<HarnessUpgradeError>,
    },
}

/// Operation receipt for one harness upgrade, mirrored from `steve_node_api::Receipt`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, serde::Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct HarnessUpgradeReceipt {
    pub operation: String,
    pub state: HarnessUpgradeReceiptState,
}

/// Strongly-typed, i18n-keyed reason explaining why a component cannot be upgraded or failed to check.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, serde::Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(tag = "code", rename_all = "snake_case")]
pub enum ComponentUpdateReason {
    /// Component binary is not installed on this Node.
    NotInstalled,
    /// Harness is configured via a custom manifest command.
    CustomManifest,
    /// Managed prefix or package escapes `<home>/adapters` via a symlink.
    SymlinkEscape,
    /// Installed through a package manager without a verified Node upgrader (e.g. `pnpm`, `yarn`, `bun`, `uv`, `nix`).
    PackageManagerUnsupported { manager: String },
    /// Installation path or prefix is not writable by the Node service user.
    ReadOnlyPath,
    /// Homebrew upgrade has not been verified for this harness.
    HomebrewUnverified,
    /// No verified official one-click upgrade command for this installation.
    UnverifiedUpgrader,
    /// Custom or system-wrapped external install path (e.g. root-owned wrapper).
    CustomInstallPath,
    /// Required tool is missing on the Node service PATH (`npm`, `brew`).
    ToolMissing { tool: String },
    /// Node.js runtime prerequisite failed for managed npm packages.
    NodeRuntimeIncompatible,
    /// Querying the npm registry failed.
    NpmRegistryFailed,
    /// Querying Homebrew metadata failed.
    BrewInfoFailed,
    /// Homebrew metadata did not contain a parseable version.
    BrewVersionMissing,
}

impl ComponentUpdateReason {
    /// Stable snake_case code string for telemetry and error detail payloads.
    pub fn code(&self) -> &'static str {
        match self {
            Self::NotInstalled => "not_installed",
            Self::CustomManifest => "custom_manifest",
            Self::SymlinkEscape => "symlink_escape",
            Self::PackageManagerUnsupported { .. } => "package_manager_unsupported",
            Self::ReadOnlyPath => "read_only_path",
            Self::HomebrewUnverified => "homebrew_unverified",
            Self::UnverifiedUpgrader => "unverified_upgrader",
            Self::CustomInstallPath => "custom_install_path",
            Self::ToolMissing { .. } => "tool_missing",
            Self::NodeRuntimeIncompatible => "node_runtime_incompatible",
            Self::NpmRegistryFailed => "npm_registry_failed",
            Self::BrewInfoFailed => "brew_info_failed",
            Self::BrewVersionMissing => "brew_version_missing",
        }
    }
}

/// Strongly-typed, i18n-keyed reason explaining why upgrades are currently blocked on a harness or Node.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, serde::Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum HarnessUpgradeBlockReason {
    ExecDenied,
    NodeUpgradeInProgress,
    NodeRemoving,
    MaintenanceBusy,
    AlreadyRunning,
}

/// HTTP view of one harness component's update state on a Node.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, serde::Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct HarnessComponentUpdateView {
    pub id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub package: Option<String>,
    pub managed: bool,
    #[serde(default)]
    pub source: ComponentInstallSource,
    #[serde(default)]
    pub upgrade_method: UpgradeMethod,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub upgrade_command: Option<String>,
    #[serde(default)]
    pub can_upgrade: bool,
    pub state: ComponentUpdateState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub installed: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub latest: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub checked: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub reason: Option<ComponentUpdateReason>,
}

/// HTTP view of one harness's update state on a Node.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, serde::Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct HarnessUpdateView {
    pub harness: String,
    pub name: String,
    pub components: Vec<HarnessComponentUpdateView>,
    pub can_upgrade: bool,
    #[serde(default)]
    pub active_sessions: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub blocked_reason: Option<HarnessUpgradeBlockReason>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub operation: Option<HarnessUpgradeReceipt>,
}

/// HTTP view of a Node's harness update report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, serde::Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct HarnessUpdateReportView {
    pub node: String,
    pub checking: bool,
    pub harnesses: Vec<HarnessUpdateView>,
}

/// Response body of `GET /api/node-harness-updates/{node}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, serde::Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct HarnessUpdatesResponse {
    pub report: Option<HarnessUpdateReportView>,
    pub at: i64,
    pub runs: std::collections::BTreeMap<String, HarnessUpgradeReceipt>,
    #[serde(default)]
    pub retryable_unknown: Vec<String>,
    #[serde(default)]
    pub auto_upgrade: HarnessAutoUpgradePolicy,
    pub error: Option<String>,
    pub code: Option<String>,
}

/// Response body of `POST /api/node-harness-updates/{node}/{harness}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, serde::Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct UpgradeHarnessResponse {
    pub receipt: HarnessUpgradeReceipt,
}

/// Filename of a Node's owner-controlled execution policy ceiling inside `$STEVE_HOME`.
pub const NODE_POLICY_FILE: &str = "policy.json";
/// Subdirectory inside `$STEVE_HOME` holding the Node's policy IPC socket and pending requests.
pub const NODE_POLICY_DIR: &str = "node/policy";
/// Unix domain socket path relative to `$STEVE_HOME` for local CLI policy queries/approvals.
pub const NODE_POLICY_SOCKET: &str = "node/policy/policy.sock";
/// Persisted pending host-confirmation requests relative to `$STEVE_HOME`.
pub const NODE_POLICY_REQUESTS_FILE: &str = "node/policy/requests.json";
/// Default expiration window for a Hub-initiated policy change proposal (15 minutes).
pub const NODE_POLICY_REQUEST_TTL_MS: i64 = 15 * 60 * 1000;
/// Maximum number of concurrent pending host-confirmation policy requests stored on a Node.
pub const NODE_POLICY_MAX_PENDING_REQUESTS: usize = 16;
/// Enrolled WebAuthn passkeys authorized for policy relaxation on this Node, relative to `$STEVE_HOME`.
pub const NODE_POLICY_PASSKEYS_FILE: &str = "node/policy/passkeys.json";
/// Pending host-confirmation passkey enrollment requests relative to `$STEVE_HOME`.
pub const NODE_POLICY_PASSKEY_REQUESTS_FILE: &str = "node/policy/passkey_requests.json";
/// Authoritative local policy & passkey audit trail relative to `$STEVE_HOME`.
pub const NODE_POLICY_AUDIT_FILE: &str = "node/policy/audit.json";
/// Expiration window for a Node-issued WebAuthn registration or relaxation challenge (60 seconds).
pub const NODE_POLICY_CHALLENGE_TTL_MS: i64 = 60_000;
/// Maximum number of enrolled passkeys (plus pending enrollments) on a single Node.
pub const NODE_POLICY_MAX_PASSKEYS: usize = 16;
/// Maximum number of concurrent in-memory policy relaxation challenges on a single Node.
pub const NODE_POLICY_MAX_PENDING_CHALLENGES: usize = 32;
/// Maximum number of local policy audit entries retained in `node/policy/audit.json` and `HostInfo`.
pub const NODE_POLICY_AUDIT_MAX_ENTRIES: usize = 200;
/// Maximum character length of a passkey label.
pub const NODE_POLICY_PASSKEY_LABEL_MAX_CHARS: usize = 60;

fn default_policy_true() -> bool {
    true
}

/// Maximum permission mode allowed by a Node's `policy.json` ceiling.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, serde::Deserialize,
)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum NodePolicyPermission {
    Plan,
    Ask,
    AcceptEdits,
    #[default]
    Auto,
    FullAccess,
}

impl NodePolicyPermission {
    pub const ALL: [Self; 5] = [
        Self::Plan,
        Self::Ask,
        Self::AcceptEdits,
        Self::Auto,
        Self::FullAccess,
    ];

    pub const fn default_ceiling() -> Self {
        Self::Auto
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Plan => "plan",
            Self::Ask => "ask",
            Self::AcceptEdits => "accept_edits",
            Self::Auto => "auto",
            Self::FullAccess => "full_access",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "plan" => Some(Self::Plan),
            "ask" => Some(Self::Ask),
            "accept_edits" => Some(Self::AcceptEdits),
            "auto" => Some(Self::Auto),
            "full_access" => Some(Self::FullAccess),
            _ => None,
        }
    }
}

/// Direction of a single-field policy change relative to the active ceiling.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum NodePolicyChangeDirection {
    NoOp,
    Tighten,
    Widen,
}

/// Typed identifier of one field in `policy.json`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum NodePolicyKey {
    MaxPermissions,
    FullNetwork,
    Exec,
    Jobs,
}

impl NodePolicyKey {
    pub const ALL: [Self; 4] = [
        Self::MaxPermissions,
        Self::FullNetwork,
        Self::Exec,
        Self::Jobs,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::MaxPermissions => "max_permissions",
            Self::FullNetwork => "full_network",
            Self::Exec => "exec",
            Self::Jobs => "jobs",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "max_permissions" => Some(Self::MaxPermissions),
            "full_network" => Some(Self::FullNetwork),
            "exec" => Some(Self::Exec),
            "jobs" => Some(Self::Jobs),
            _ => None,
        }
    }
}

/// Clear validation error when parsing `key=value` assignments for `steve node policy set`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NodePolicyParseError {
    MissingEquals(String),
    UnknownKey { key: String },
    InvalidBool { key: NodePolicyKey, value: String },
    InvalidPermission { value: String },
}

impl std::fmt::Display for NodePolicyParseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::MissingEquals(raw) => write!(
                f,
                "invalid assignment `{raw}`: expected <key>=<value> (for example `exec=on` or `max_permissions=auto`)"
            ),
            Self::UnknownKey { key } => write!(
                f,
                "unknown policy key `{key}`: valid keys are max_permissions, full_network, exec, jobs"
            ),
            Self::InvalidBool { key, value } => write!(
                f,
                "invalid value `{value}` for `{}`: expected on, off, true, or false",
                key.as_str()
            ),
            Self::InvalidPermission { value } => write!(
                f,
                "invalid value `{value}` for `max_permissions`: valid values are plan, ask, accept_edits, auto, full_access"
            ),
        }
    }
}

impl std::error::Error for NodePolicyParseError {}

/// Single-field change to `policy.json`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, serde::Deserialize)]
#[serde(tag = "key", content = "value", rename_all = "snake_case")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum NodePolicyChange {
    MaxPermissions(NodePolicyPermission),
    FullNetwork(bool),
    Exec(bool),
    Jobs(bool),
}

fn parse_policy_bool(key: NodePolicyKey, raw: &str) -> Result<bool, NodePolicyParseError> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "on" | "true" => Ok(true),
        "off" | "false" => Ok(false),
        _ => Err(NodePolicyParseError::InvalidBool {
            key,
            value: raw.trim().to_owned(),
        }),
    }
}

impl NodePolicyChange {
    /// Parse a CLI `<key>=<value>` assignment with strict key and value validation.
    pub fn parse_assignment(raw: &str) -> Result<Self, NodePolicyParseError> {
        let Some((k, v)) = raw.split_once('=') else {
            return Err(NodePolicyParseError::MissingEquals(raw.to_owned()));
        };
        let key_trimmed = k.trim();
        let Some(key) = NodePolicyKey::parse(key_trimmed) else {
            return Err(NodePolicyParseError::UnknownKey {
                key: key_trimmed.to_owned(),
            });
        };
        let val_trimmed = v.trim();
        match key {
            NodePolicyKey::MaxPermissions => NodePolicyPermission::parse(val_trimmed)
                .map(Self::MaxPermissions)
                .ok_or_else(|| NodePolicyParseError::InvalidPermission {
                    value: val_trimmed.to_owned(),
                }),
            NodePolicyKey::FullNetwork => {
                parse_policy_bool(key, val_trimmed).map(Self::FullNetwork)
            }
            NodePolicyKey::Exec => parse_policy_bool(key, val_trimmed).map(Self::Exec),
            NodePolicyKey::Jobs => parse_policy_bool(key, val_trimmed).map(Self::Jobs),
        }
    }

    pub const fn key(self) -> NodePolicyKey {
        match self {
            Self::MaxPermissions(_) => NodePolicyKey::MaxPermissions,
            Self::FullNetwork(_) => NodePolicyKey::FullNetwork,
            Self::Exec(_) => NodePolicyKey::Exec,
            Self::Jobs(_) => NodePolicyKey::Jobs,
        }
    }

    pub const fn cli_value(self) -> &'static str {
        match self {
            Self::MaxPermissions(mode) => mode.as_str(),
            Self::FullNetwork(v) | Self::Exec(v) | Self::Jobs(v) => {
                if v {
                    "on"
                } else {
                    "off"
                }
            }
        }
    }

    pub fn cli_assignment(self) -> String {
        format!("{}={}", self.key().as_str(), self.cli_value())
    }

    pub fn cli_command(self) -> String {
        format!("steve node policy set {}", self.cli_assignment())
    }

    /// Update ONLY the field targeted by this change without touching any other field.
    pub fn apply(&self, target: &mut NodePolicyView) {
        match *self {
            Self::MaxPermissions(mode) => target.max_permissions = mode,
            Self::FullNetwork(v) => target.full_network = v,
            Self::Exec(v) => target.exec = v,
            Self::Jobs(v) => target.jobs = v,
        }
    }

    pub fn matches(&self, current: &NodePolicyView) -> bool {
        match *self {
            Self::MaxPermissions(mode) => current.max_permissions == mode,
            Self::FullNetwork(v) => current.full_network == v,
            Self::Exec(v) => current.exec == v,
            Self::Jobs(v) => current.jobs == v,
        }
    }

    /// Classify whether applying this change tightens (safe direction) or widens `current`.
    pub fn direction_from(&self, current: &NodePolicyView) -> NodePolicyChangeDirection {
        match *self {
            Self::MaxPermissions(target) => match target.cmp(&current.max_permissions) {
                std::cmp::Ordering::Less => NodePolicyChangeDirection::Tighten,
                std::cmp::Ordering::Equal => NodePolicyChangeDirection::NoOp,
                std::cmp::Ordering::Greater => NodePolicyChangeDirection::Widen,
            },
            Self::FullNetwork(v) => match (current.full_network, v) {
                (true, false) => NodePolicyChangeDirection::Tighten,
                (false, true) => NodePolicyChangeDirection::Widen,
                _ => NodePolicyChangeDirection::NoOp,
            },
            Self::Exec(v) => match (current.exec, v) {
                (true, false) => NodePolicyChangeDirection::Tighten,
                (false, true) => NodePolicyChangeDirection::Widen,
                _ => NodePolicyChangeDirection::NoOp,
            },
            Self::Jobs(v) => match (current.jobs, v) {
                (true, false) => NodePolicyChangeDirection::Tighten,
                (false, true) => NodePolicyChangeDirection::Widen,
                _ => NodePolicyChangeDirection::NoOp,
            },
        }
    }
}

/// Forward-compatible read-only representation of a Node's active `policy.json` ceiling.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, serde::Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct NodePolicyView {
    #[serde(default = "NodePolicyPermission::default_ceiling")]
    pub max_permissions: NodePolicyPermission,
    #[serde(default = "default_policy_true")]
    pub full_network: bool,
    #[serde(default)]
    pub exec: bool,
    #[serde(default)]
    pub jobs: bool,
}

impl Default for NodePolicyView {
    fn default() -> Self {
        Self {
            max_permissions: NodePolicyPermission::default_ceiling(),
            full_network: true,
            exec: false,
            jobs: false,
        }
    }
}

impl NodePolicyView {
    pub fn unlimited() -> Self {
        Self {
            max_permissions: NodePolicyPermission::FullAccess,
            full_network: true,
            exec: true,
            jobs: true,
        }
    }

    pub const fn value_str(&self, key: NodePolicyKey) -> &'static str {
        match key {
            NodePolicyKey::MaxPermissions => self.max_permissions.as_str(),
            NodePolicyKey::FullNetwork => {
                if self.full_network {
                    "on"
                } else {
                    "off"
                }
            }
            NodePolicyKey::Exec => {
                if self.exec {
                    "on"
                } else {
                    "off"
                }
            }
            NodePolicyKey::Jobs => {
                if self.jobs {
                    "on"
                } else {
                    "off"
                }
            }
        }
    }
}

/// Strict on-disk representation of `policy.json`: rejects unknown fields or typos instead of
/// silently reverting to defaults.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NodePolicyFile {
    #[serde(default = "NodePolicyPermission::default_ceiling")]
    pub max_permissions: NodePolicyPermission,
    #[serde(default = "default_policy_true")]
    pub full_network: bool,
    #[serde(default)]
    pub exec: bool,
    #[serde(default)]
    pub jobs: bool,
}

impl Default for NodePolicyFile {
    fn default() -> Self {
        NodePolicyView::default().into()
    }
}

impl NodePolicyFile {
    pub fn unlimited() -> Self {
        NodePolicyView::unlimited().into()
    }
}

impl From<NodePolicyFile> for NodePolicyView {
    fn from(f: NodePolicyFile) -> Self {
        Self {
            max_permissions: f.max_permissions,
            full_network: f.full_network,
            exec: f.exec,
            jobs: f.jobs,
        }
    }
}

impl From<NodePolicyView> for NodePolicyFile {
    fn from(v: NodePolicyView) -> Self {
        Self {
            max_permissions: v.max_permissions,
            full_network: v.full_network,
            exec: v.exec,
            jobs: v.jobs,
        }
    }
}

/// Lifecycle state of a Hub-proposed policy change awaiting local host confirmation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum NodePolicyRequestStatus {
    Pending,
    Approved,
    Rejected,
    Expired,
    Cancelled,
}

/// Pending or resolved policy change proposal visible on the Node host and Devices UI.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, serde::Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct NodePolicyRequestView {
    pub request_id: String,
    pub change: NodePolicyChange,
    pub status: NodePolicyRequestStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub requested_by: Option<String>,
    pub created_at: i64,
    pub expires_at: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub resolved_at: Option<i64>,
}

/// Metadata for one WebAuthn passkey enrolled on a Node for policy relaxation (no secret key material).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, serde::Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct NodePolicyPasskeyView {
    pub id: String,
    pub label: String,
    pub rp_id: String,
    pub origin: String,
    pub fingerprint: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub enrolled_by: Option<String>,
    pub enrolled_at: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub last_used_at: Option<i64>,
}

/// Pending host-confirmation passkey enrollment visible on the Node host and Devices UI.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, serde::Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct NodePolicyPasskeyEnrollmentView {
    pub request_id: String,
    pub key_id: String,
    pub label: String,
    pub rp_id: String,
    pub origin: String,
    pub fingerprint: String,
    pub status: NodePolicyRequestStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub requested_by: Option<String>,
    pub created_at: i64,
    pub expires_at: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub resolved_at: Option<i64>,
}

/// On-disk record of an enrolled passkey stored inside `<STEVE_HOME>/node/policy/passkeys.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, serde::Deserialize)]
pub struct StoredNodePolicyPasskey {
    pub meta: NodePolicyPasskeyView,
    pub passkey_json: String,
}

/// On-disk record of a pending passkey enrollment stored inside `<STEVE_HOME>/node/policy/passkey_requests.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, serde::Deserialize)]
pub struct StoredPendingPasskeyEnrollment {
    pub view: NodePolicyPasskeyEnrollmentView,
    pub passkey_json: String,
}

/// Kind of event recorded in `<STEVE_HOME>/node/policy/audit.json`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum NodePolicyAuditAction {
    Relax,
    Tighten,
    PasskeyEnroll,
    PasskeyRevoke,
}

/// Execution path taken for a policy or passkey audit event.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum NodePolicyAuditPath {
    WebPasskey,
    WebDirect,
    HostApprove,
    HostCli,
}

/// Structured audit record emitted by a Node for every policy change, passkey enrollment, or revocation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, serde::Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct NodePolicyAuditEntry {
    pub id: String,
    pub at: i64,
    pub action: NodePolicyAuditAction,
    pub path: NodePolicyAuditPath,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub actor: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub passkey_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub passkey_label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub passkey_fingerprint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub key: Option<NodePolicyKey>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub from_value: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub to_value: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub summary: Option<String>,
}

/// One entry in `GET /api/nodes/{id}/maintenance-log` ("维护与自动记录").
#[derive(Debug, Clone, PartialEq, Eq, Serialize, serde::Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct NodeMaintenanceLogEntry {
    pub id: String,
    pub at: i64,
    pub what: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub actor: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub actor_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub detail: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub policy: Option<NodePolicyAuditEntry>,
}

/// Response body of `GET /api/nodes/{id}/maintenance-log`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, serde::Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct NodeMaintenanceLogResponse {
    pub entries: Vec<NodeMaintenanceLogEntry>,
}

/// Exact policy change summary cryptographically bound into a Node-issued WebAuthn challenge.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, serde::Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct NodePolicyChallengeSummary {
    pub version: u32,
    pub node_id: String,
    pub key: NodePolicyKey,
    pub from_value: String,
    pub to_value: String,
    pub issued_at: i64,
    pub expires_at: i64,
    pub nonce: String,
}

impl NodePolicyChallengeSummary {
    /// Deterministic newline-delimited payload whose SHA-256 digest becomes the WebAuthn challenge.
    pub fn canonical_payload(&self) -> String {
        format!(
            "steve-node-policy-challenge-v1\nnode_id={}\nkey={}\nfrom={}\nto={}\nissued_at={}\nexpires_at={}\nnonce={}",
            self.node_id,
            self.key.as_str(),
            self.from_value,
            self.to_value,
            self.issued_at,
            self.expires_at,
            self.nonce
        )
    }
}

/// Current policy ceiling, pending local-confirmation requests, passkeys, and audit trail reported by a Node.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, serde::Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct NodePolicyState {
    #[serde(default)]
    pub policy: NodePolicyView,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pending_requests: Vec<NodePolicyRequestView>,
    #[serde(default)]
    pub configurable: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub reload_error: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub passkey_supported: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub passkeys: Vec<NodePolicyPasskeyView>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pending_passkey_enrollments: Vec<NodePolicyPasskeyEnrollmentView>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub recent_audit: Vec<NodePolicyAuditEntry>,
}

/// Request body of `POST /api/nodes/{id}/policy-requests`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, serde::Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct CreateNodePolicyRequest {
    pub change: NodePolicyChange,
}

/// Request body of `POST /api/nodes/{id}/policy/tighten`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, serde::Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct TightenNodePolicyRequest {
    pub change: NodePolicyChange,
}

/// Request body of `POST /api/nodes/{id}/policy/relax/start`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, serde::Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct RelaxNodePolicyStartRequest {
    pub change: NodePolicyChange,
}

/// Request body of `POST /api/nodes/{id}/policy/relax/finish`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, serde::Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct RelaxNodePolicyFinishRequest {
    pub challenge_id: String,
    pub change: NodePolicyChange,
    pub assertion: RawJson,
}

/// Request body of `POST /api/nodes/{id}/policy/passkeys/register/start`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, serde::Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct RegisterNodePasskeyStartRequest {
    pub label: String,
}

/// Request body of `POST /api/nodes/{id}/policy/passkeys/register/finish`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, serde::Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct RegisterNodePasskeyFinishRequest {
    pub challenge_id: String,
    pub credential: RawJson,
}

/// Wire payload sent from Hub to Node for `node.policy_request`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, serde::Deserialize)]
pub struct NodePolicyChangeRequest {
    pub change: NodePolicyChange,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requested_by: Option<String>,
}

/// Wire payload sent from Hub to Node for `node.policy_tighten`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, serde::Deserialize)]
pub struct NodePolicyTightenRequest {
    pub change: NodePolicyChange,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requested_by: Option<String>,
}

/// Wire payload sent from Hub to Node for `node.policy_relax_start`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, serde::Deserialize)]
pub struct NodePolicyRelaxStartRequest {
    pub change: NodePolicyChange,
    pub origin: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requested_by: Option<String>,
}

/// Node-generated WebAuthn assertion challenge bound to a specific policy relaxation summary.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, serde::Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct NodePolicyRelaxChallenge {
    pub challenge_id: String,
    pub summary: NodePolicyChallengeSummary,
    pub options: RawJson,
    pub expires_at: i64,
}

/// Wire payload sent from Hub to Node for `node.policy_relax_finish`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, serde::Deserialize)]
pub struct NodePolicyRelaxFinishRequest {
    pub challenge_id: String,
    pub change: NodePolicyChange,
    pub origin: String,
    pub assertion: RawJson,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requested_by: Option<String>,
}

/// Wire payload sent from Hub to Node for `node.policy_passkey_register_start`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, serde::Deserialize)]
pub struct NodePolicyPasskeyRegisterStartRequest {
    pub label: String,
    pub rp_id: String,
    pub origin: String,
    pub user_id: String,
    pub user_display: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requested_by: Option<String>,
}

/// Node-generated WebAuthn registration challenge for enrolling a policy passkey.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, serde::Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct NodePolicyPasskeyRegisterChallenge {
    pub challenge_id: String,
    pub key_id: String,
    pub options: RawJson,
    pub expires_at: i64,
}

/// Wire payload sent from Hub to Node for `node.policy_passkey_register_finish`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, serde::Deserialize)]
pub struct NodePolicyPasskeyRegisterFinishRequest {
    pub challenge_id: String,
    pub origin: String,
    pub credential: RawJson,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requested_by: Option<String>,
}

/// Wire payload sent from Hub to Node for `node.policy_passkey_revoke`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, serde::Deserialize)]
pub struct NodePolicyPasskeyRevokeRequest {
    pub key_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requested_by: Option<String>,
}

/// Outcome of approving or rejecting pending policy/passkey requests or revoking passkeys locally on the Node host.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, serde::Deserialize)]
pub struct LocalPolicyDecisionOutcome {
    pub state: NodePolicyState,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub resolved: Vec<NodePolicyRequestView>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub resolved_passkeys: Vec<NodePolicyPasskeyEnrollmentView>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub revoked_passkeys: Vec<NodePolicyPasskeyView>,
}

/// Typed IPC request over `<STEVE_HOME>/node/policy/policy.sock` between local CLI and running Node.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, serde::Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum LocalPolicyRpc {
    Show,
    Reload,
    Approve {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_id: Option<String>,
        #[serde(default)]
        all: bool,
    },
    Reject {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_id: Option<String>,
        #[serde(default)]
        all: bool,
    },
    RevokePasskey {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        key_id: Option<String>,
        #[serde(default)]
        all: bool,
    },
}

/// Typed IPC response over `<STEVE_HOME>/node/policy/policy.sock`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, serde::Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum LocalPolicyRpcResponse {
    Ok {
        state: NodePolicyState,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        resolved: Vec<NodePolicyRequestView>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        resolved_passkeys: Vec<NodePolicyPasskeyEnrollmentView>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        revoked_passkeys: Vec<NodePolicyPasskeyView>,
    },
    Error {
        code: Code,
        message: String,
    },
}

#[cfg(test)]
mod login_shell_path_tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn login_shell_path_script_and_extractor_ignore_startup_noise() {
        let zsh_script = login_shell_path_script(Path::new("/bin/zsh"));
        assert!(zsh_script.contains("\"$PATH\""));
        assert!(zsh_script.contains(LOGIN_SHELL_PATH_BEGIN));
        assert!(zsh_script.contains(LOGIN_SHELL_PATH_END));

        let fish_script = login_shell_path_script(Path::new("/opt/homebrew/bin/fish"));
        assert!(fish_script.contains("string join : $PATH"));

        let noisy = format!(
            "Welcome to macOS!\r\nwarning: nvm loaded\n\n{LOGIN_SHELL_PATH_BEGIN}\r\n/Users/example/.local/bin:/opt/homebrew/bin:/usr/bin:/bin\r\n{LOGIN_SHELL_PATH_END}\nbye\n"
        );
        assert_eq!(
            extract_login_shell_path(&noisy).as_deref(),
            Some("/Users/example/.local/bin:/opt/homebrew/bin:/usr/bin:/bin")
        );
        assert_eq!(extract_login_shell_path("no markers at all"), None);
        assert_eq!(
            extract_login_shell_path(&format!(
                "{LOGIN_SHELL_PATH_BEGIN}\n   \n{LOGIN_SHELL_PATH_END}\n"
            )),
            None
        );
        assert_eq!(
            extract_login_shell_path(&format!(
                "{LOGIN_SHELL_PATH_BEGIN}\nline1\nline2\n{LOGIN_SHELL_PATH_END}\n"
            )),
            None
        );
        assert!(shell_supports_interactive_login(Path::new("/bin/zsh")));
        assert!(shell_supports_interactive_login(Path::new(
            "/opt/homebrew/bin/bash"
        )));
        assert!(!shell_supports_interactive_login(Path::new("/bin/sh")));
        assert!(!shell_supports_interactive_login(Path::new(
            "/opt/homebrew/bin/fish"
        )));
    }

    #[test]
    fn local_service_link_and_pid_round_trip() {
        let link = LocalServiceLink {
            hub_url: "http://127.0.0.1:18703".into(),
            hub_id: "hub_test".into(),
            hub_key: Some("deadbeef".into()),
            disk_floor: DEFAULT_DISK_FLOOR_BYTES,
        };
        let raw = serde_json::to_string(&link).unwrap();
        assert_eq!(
            serde_json::from_str::<LocalServiceLink>(&raw).unwrap(),
            link
        );

        // Older link file without disk_floor falls back to DEFAULT_DISK_FLOOR_BYTES.
        let minimal: LocalServiceLink =
            serde_json::from_str(r#"{"hub_url":"http://127.0.0.1:8443","hub_id":"h1"}"#).unwrap();
        assert_eq!(minimal.disk_floor, DEFAULT_DISK_FLOOR_BYTES);
        assert_eq!(minimal.hub_key, None);

        let pid_with_ver = LocalServicePid {
            pid: 4242,
            version: Some("0.14.0".into()),
        };
        assert_eq!(
            LocalServicePid::parse(&pid_with_ver.format()),
            Some(pid_with_ver)
        );
        assert_eq!(
            LocalServicePid::parse("4242\n"),
            Some(LocalServicePid {
                pid: 4242,
                version: None,
            })
        );
        assert_eq!(LocalServicePid::parse("0\n0.14.0\n"), None);
        assert_eq!(LocalServicePid::parse(""), None);
    }

    #[test]
    fn node_policy_parsing_single_field_apply_and_strict_vs_wire() {
        assert_eq!(
            NodePolicyChange::parse_assignment("exec=on").unwrap(),
            NodePolicyChange::Exec(true)
        );
        assert_eq!(
            NodePolicyChange::parse_assignment("exec = false ").unwrap(),
            NodePolicyChange::Exec(false)
        );
        assert_eq!(
            NodePolicyChange::parse_assignment("max_permissions=full_access").unwrap(),
            NodePolicyChange::MaxPermissions(NodePolicyPermission::FullAccess)
        );
        assert_eq!(
            NodePolicyChange::parse_assignment("full_network=off").unwrap(),
            NodePolicyChange::FullNetwork(false)
        );
        assert_eq!(
            NodePolicyChange::parse_assignment("jobs=true").unwrap(),
            NodePolicyChange::Jobs(true)
        );

        assert!(matches!(
            NodePolicyChange::parse_assignment("exec"),
            Err(NodePolicyParseError::MissingEquals(_))
        ));
        assert!(matches!(
            NodePolicyChange::parse_assignment("bogus=on"),
            Err(NodePolicyParseError::UnknownKey { .. })
        ));
        assert!(matches!(
            NodePolicyChange::parse_assignment("exec=maybe"),
            Err(NodePolicyParseError::InvalidBool {
                key: NodePolicyKey::Exec,
                ..
            })
        ));
        assert!(matches!(
            NodePolicyChange::parse_assignment("max_permissions=bypassPermissions"),
            Err(NodePolicyParseError::InvalidPermission { .. })
        ));

        let mut view = NodePolicyView {
            max_permissions: NodePolicyPermission::Ask,
            full_network: false,
            exec: false,
            jobs: true,
        };
        NodePolicyChange::Exec(true).apply(&mut view);
        assert_eq!(
            view,
            NodePolicyView {
                max_permissions: NodePolicyPermission::Ask,
                full_network: false,
                exec: true,
                jobs: true,
            }
        );

        assert!(
            serde_json::from_str::<NodePolicyFile>(r#"{"max_permission":"auto"}"#).is_err(),
            "disk file must reject unknown keys"
        );
        let wire: NodePolicyView = serde_json::from_str(r#"{"exec":true,"__future":123}"#)
            .expect("wire view ignores unknown fields");
        assert!(wire.exec);
        assert_eq!(wire.max_permissions, NodePolicyPermission::Auto);
        assert!(wire.full_network);
        assert!(!wire.jobs);
    }

    #[test]
    fn node_policy_direction_and_challenge_summary() {
        let cur = NodePolicyView {
            max_permissions: NodePolicyPermission::Auto,
            full_network: true,
            exec: false,
            jobs: true,
        };
        assert_eq!(
            NodePolicyChange::Exec(true).direction_from(&cur),
            NodePolicyChangeDirection::Widen
        );
        assert_eq!(
            NodePolicyChange::Exec(false).direction_from(&cur),
            NodePolicyChangeDirection::NoOp
        );
        assert_eq!(
            NodePolicyChange::FullNetwork(false).direction_from(&cur),
            NodePolicyChangeDirection::Tighten
        );
        assert_eq!(
            NodePolicyChange::Jobs(false).direction_from(&cur),
            NodePolicyChangeDirection::Tighten
        );
        assert_eq!(
            NodePolicyChange::MaxPermissions(NodePolicyPermission::FullAccess).direction_from(&cur),
            NodePolicyChangeDirection::Widen
        );
        assert_eq!(
            NodePolicyChange::MaxPermissions(NodePolicyPermission::AcceptEdits)
                .direction_from(&cur),
            NodePolicyChangeDirection::Tighten
        );
        assert_eq!(
            NodePolicyChange::MaxPermissions(NodePolicyPermission::Plan).direction_from(&cur),
            NodePolicyChangeDirection::Tighten
        );
        assert_eq!(
            NodePolicyChange::MaxPermissions(NodePolicyPermission::Auto).direction_from(&cur),
            NodePolicyChangeDirection::NoOp
        );

        let summary = NodePolicyChallengeSummary {
            version: 1,
            node_id: "n-1".into(),
            key: NodePolicyKey::Exec,
            from_value: cur.value_str(NodePolicyKey::Exec).into(),
            to_value: "on".into(),
            issued_at: 1000,
            expires_at: 61_000,
            nonce: "abc".into(),
        };
        assert_eq!(
            summary.canonical_payload(),
            "steve-node-policy-challenge-v1\nnode_id=n-1\nkey=exec\nfrom=off\nto=on\nissued_at=1000\nexpires_at=61000\nnonce=abc"
        );
    }
}
