//! The ports. Hub → Node: one trait per face, so a Hub module gets only the face it needs (the
//! knowledge sync gets [`WorkspaceExecutor`], never [`SessionExecutor`]). Node → Hub: [`EventSink`],
//! [`HubTools`], [`HubFiles`], [`HubSecrets`], each bound by the wiring to one authenticated Node.
//!
//! Every argument is owned and serializable, every method async. An instance is bound to one Node: a
//! port never routes by what is inside its arguments. Commands are idempotent by their operation id.
//!
//! Dropping a returned future: before its first poll nothing was sent; after the receipt came back it
//! only stops waiting; in between the outcome is unknown, so ask ([`ExecutionControl::operation`])
//! instead of guessing. An implementation never ties the work it starts to the caller's future.

use async_trait::async_trait;

use crate::blob::*;
use crate::common::*;
use crate::discovery::*;
use crate::events::*;
use crate::harness_updates::*;
use crate::ids::*;
use crate::run::*;
use crate::tools::*;
use crate::workspace::*;
use crate::{
    NodePolicyChangeRequest, NodePolicyPasskeyRegisterChallenge,
    NodePolicyPasskeyRegisterFinishRequest, NodePolicyPasskeyRegisterStartRequest,
    NodePolicyPasskeyRevokeRequest, NodePolicyRelaxChallenge, NodePolicyRelaxFinishRequest,
    NodePolicyRelaxStartRequest, NodePolicyState, NodePolicyTightenRequest,
};

#[async_trait]
pub trait SessionExecutor: Send + Sync {
    /// Start (or restart after a release) the harness context. Finished with
    /// [`OperationResult::Session`].
    async fn open_session(&self, c: Command<OpenSession>) -> ApiResult<Receipt>;
    async fn configure_session(&self, c: Command<ConfigureSession>) -> ApiResult<Receipt>;
    /// Run one attempt of a turn. `busy` while another attempt of the session runs; the same attempt
    /// under another operation id is a `conflict`, never a second run.
    async fn start_turn(&self, c: Command<TurnSpec>) -> ApiResult<Receipt>;
    async fn session(&self, id: SessionId) -> ApiResult<SessionView>;
    /// Stop an idle harness process; the Steve session goes on (open it again to continue).
    async fn release_session(&self, c: Command<SessionId>) -> ApiResult<Receipt>;
    /// Cancel a single active subtask (e.g. an ACP RFD subagent child session) without cancelling
    /// the parent turn. Returns `Ok(true)` if the cancel signal was sent to the harness,
    /// `Ok(false)` if the subtask is no longer active or not cancellable.
    async fn cancel_subtask(&self, _c: CancelSubtask) -> ApiResult<bool> {
        Err(Error::new(
            Code::Unsupported,
            "subtask cancellation unsupported",
        ))
    }
}

#[async_trait]
pub trait JobExecutor: Send + Sync {
    /// Finished with [`OperationResult::Execution`].
    async fn start_job(&self, c: Command<JobSpec>) -> ApiResult<Receipt>;
}

/// Lifecycle of anything a Node accepted, by its operation id. The Hub's control plane only.
#[async_trait]
pub trait ExecutionControl: Send + Sync {
    async fn operation(&self, id: OperationId) -> ApiResult<Receipt>;
    /// An intent: the answer says it was taken; the end comes as the operation's own final state
    /// (which may be a normal finish that came first).
    async fn cancel(&self, c: Command<Cancel>) -> ApiResult<Receipt>;
    /// Give up an `unknown` execution once its processes are confirmed gone ([`Abandon`]).
    async fn abandon(&self, c: Command<Abandon>) -> ApiResult<Receipt>;
    /// Explicitly retire an unknown control operation; never implicitly re-executes it.
    async fn recover(&self, c: Command<Recover>) -> ApiResult<Receipt>;
    /// Applies only to the request still waiting with this attempt and action digest; anything else
    /// is `stale`.
    async fn resolve_permission(&self, c: Command<PermissionResolution>) -> ApiResult<Receipt>;
    /// Every accepted operation with its state, and the stream heads, as of one moment: a page with
    /// no cursor takes a new snapshot, the following pages continue that same one.
    async fn snapshot(&self, page: PageRequest) -> ApiResult<Snapshot>;
    /// Where every stream stands.
    async fn streams(&self) -> ApiResult<Vec<StreamHead>>;
    /// Events after `from` (exclusive), at most `max_bytes` encoded; `gap` past retention.
    async fn replay(&self, from: Watermark, max_bytes: u32) -> ApiResult<EventBatch>;
    async fn acknowledge(&self, ack: EventAck) -> ApiResult<()>;
}

#[async_trait]
pub trait WorkspaceExecutor: Send + Sync {
    /// Finished with [`OperationResult::Workspace`]. Same key, same workspace.
    async fn prepare_workspace(&self, c: Command<Prepare>) -> ApiResult<Receipt>;
    async fn workspace(&self, w: WorkspaceRef) -> ApiResult<WorkspaceView>;
    /// Refused while an execution uses it or when it changed since `expected`.
    async fn tidy_workspace(&self, c: Command<Tidy>) -> ApiResult<Receipt>;
    async fn git_facts(&self, q: GitQuery) -> ApiResult<GitFacts>;
    /// Applied only if HEAD still is `expected_head`; a push only over `expected_remote`.
    async fn git_apply(&self, c: Command<GitApply>) -> ApiResult<Receipt>;
    async fn exec(&self, c: Command<ExecSpec>) -> ApiResult<Receipt>;
    async fn list_dir(&self, path: PathRef, page: PageRequest) -> ApiResult<Page<FileInfo>>;
    /// Browse an allowed root (choosing a project directory).
    async fn list_root(&self, at: RootPath, page: PageRequest) -> ApiResult<Page<FileInfo>>;
    async fn read_file(&self, q: FileRead) -> ApiResult<ReadChunk>;
    /// Immutable delivery transfer. A Node without it fails closed, never falls back to `read_file`.
    async fn read_delivery(&self, _q: FileRead) -> ApiResult<DeliveryChunk> {
        Err(Error::new(
            Code::Unsupported,
            "strict delivery reads unsupported",
        ))
    }
    /// Current-execution delivery; a Node without it fails closed without a filesystem fallback.
    async fn read_execution_delivery(&self, _q: ExecutionDeliveryRead) -> ApiResult<DeliveryChunk> {
        Err(Error::new(
            Code::Unsupported,
            "execution-scoped delivery reads unsupported",
        ))
    }
    /// Strict, execution-scoped artifact read. Unsupported peers must never fall back to a
    /// general filesystem read (which can follow links and does not bind an execution view).
    async fn read_artifact(&self, _q: ArtifactRead) -> ApiResult<ReadChunk> {
        Err(Error::new(
            Code::Unsupported,
            "execution-scoped artifact reads unsupported",
        ))
    }
    /// Scan a tree; read its pages under the scan's operation id.
    async fn scan(&self, c: Command<ScanSpec>) -> ApiResult<Receipt>;
    async fn scan_page(&self, scan: OperationId, page: PageRequest) -> ApiResult<ScanPage>;
    /// Browse directories on the colocated Node (owner-only project chooser).
    async fn browse_dir(&self, _q: BrowseDirRequest) -> ApiResult<BrowseDirResponse> {
        Err(Error::new(
            Code::Unsupported,
            "host directory browsing unsupported",
        ))
    }
    /// Inspect a directory on the colocated Node (existence, git status, top-level files, READMEs).
    async fn describe_dir(&self, _q: DescribeDirRequest) -> ApiResult<DescribeDirResponse> {
        Err(Error::new(
            Code::Unsupported,
            "host directory inspection unsupported",
        ))
    }
    /// Canonicalize and check whether a path is a directory on the colocated Node.
    async fn path_check(&self, _q: PathCheckRequest) -> ApiResult<PathCheckResponse> {
        Err(Error::new(Code::Unsupported, "host path check unsupported"))
    }
    /// Validate and preview a new project destination on the colocated Node.
    async fn project_setup_preview(
        &self,
        _q: ProjectSetupPreviewRequest,
    ) -> ApiResult<ProjectSetupPreview> {
        Err(Error::new(
            Code::Unsupported,
            "host project setup unsupported",
        ))
    }
    /// Start provisioning a new empty or cloned project directory on the colocated Node.
    async fn project_setup_start(
        &self,
        _c: Command<ProjectSetupRequest>,
    ) -> ApiResult<ProjectSetupStatus> {
        Err(Error::new(
            Code::Unsupported,
            "host project setup unsupported",
        ))
    }
    /// Query the state of a running or finished project setup operation.
    async fn project_setup_status(&self, _op: OperationId) -> ApiResult<ProjectSetupStatus> {
        Err(Error::new(
            Code::Unsupported,
            "host project setup unsupported",
        ))
    }
    /// Measure worktree, scratch, trash, and orphan disk usage on the colocated Node.
    async fn disk_inspect(&self, _q: DiskInspectRequest) -> ApiResult<DiskInspectResponse> {
        Err(Error::new(
            Code::Unsupported,
            "workspace disk inspection unsupported",
        ))
    }
    /// Reclaim trash, closed worktrees, and rebuildable caches on the colocated Node.
    async fn disk_reclaim(&self, _q: DiskReclaimRequest) -> ApiResult<DiskReclaimResponse> {
        Err(Error::new(
            Code::Unsupported,
            "workspace disk reclamation unsupported",
        ))
    }
    /// List tools exposed by a library `stdio` MCP server hosted in the colocated Node's sandbox.
    async fn mcp_stdio_list(&self, _server: McpStdioServer) -> ApiResult<Vec<McpStdioTool>> {
        Err(Error::new(
            Code::Unsupported,
            "node-hosted stdio MCP unsupported",
        ))
    }
    /// Call a tool on a library `stdio` MCP server hosted in the colocated Node's sandbox.
    async fn mcp_stdio_call(&self, _req: McpStdioCallRequest) -> ApiResult<McpStdioCallResponse> {
        Err(Error::new(
            Code::Unsupported,
            "node-hosted stdio MCP unsupported",
        ))
    }
    /// Close idle, updated, or deleted library `stdio` MCP servers hosted on the colocated Node.
    async fn mcp_stdio_sweep(&self, _req: McpStdioSweepRequest) -> ApiResult<()> {
        Err(Error::new(
            Code::Unsupported,
            "node-hosted stdio MCP unsupported",
        ))
    }
}

#[async_trait]
pub trait Discovery: Send + Sync {
    fn observes_execution(&self) -> bool {
        self.execution_generation().is_some()
    }

    /// The current observable connection. A new connection never proves what happened in the gap.
    fn execution_generation(&self) -> Option<u64> {
        Some(0)
    }

    /// True when the Node is currently linked only on the frozen upgrade channel (protocol mismatch).
    fn is_upgrade_only(&self) -> bool {
        false
    }

    /// Capabilities last observed on the live link generation, if already probed.
    /// Returns `None` when no cached probe exists yet (callers may fall back to [`Self::probe`]).
    fn cached_capabilities(&self) -> Option<Capabilities> {
        None
    }

    /// The frozen upgrade channel's minimal discovery; no ordinary capability payload crosses it.
    /// This must not fall back to a harness probe on an incompatible link.
    async fn probe_build(&self) -> ApiResult<crate::upgrade_v1::ProbeBuildResponse> {
        Err(Error::new(
            Code::Unsupported,
            "minimal build discovery unsupported",
        ))
    }
    /// Idempotently replace the active-turn capacity (1–256). Running turns are never interrupted;
    /// lowering it defers new starts until enough finish. The Hub persists the setting and reapplies
    /// it before dispatching turns, including after reconnect/restart. Workspace-only Nodes refuse.
    async fn set_session_capacity(&self, sessions: u32) -> ApiResult<()>;
    async fn probe(&self, fresh: bool) -> ApiResult<Capabilities>;
    /// Stage the Hub's release on this Node ([`NodeUpgrade`]) when
    /// [`Discovery::probe_build`] reports it as upgradable.
    async fn upgrade_stage(&self, _u: NodeUpgrade) -> ApiResult<NodeUpgradeState> {
        Err(Error::new(
            Code::Unsupported,
            "this node is upgraded by its operator",
        ))
    }
    async fn upgrade_switch(&self, _s: UpgradeSwitch) -> ApiResult<NodeUpgradeState> {
        Err(Error::new(
            Code::Unsupported,
            "this node is upgraded by its operator",
        ))
    }
    /// The state of an upgrade this Node knows (`invalid` for one it does not).
    async fn upgrade_status(&self, _operation: OperationId) -> ApiResult<NodeUpgradeState> {
        Err(Error::new(
            Code::Unsupported,
            "this node is upgraded by its operator",
        ))
    }
    /// Begin removing this Node from its machine ([`NodeRemove`]). Only a Node that advertises
    /// [`FEATURE_NODE_REMOVE`] does; any other is removed by its operator on that machine.
    async fn remove_begin(&self, _r: NodeRemove) -> ApiResult<NodeRemoveState> {
        Err(Error::new(
            Code::Unsupported,
            "this node is removed by its operator",
        ))
    }
    /// Confirm (or give up) a removal that is `ready` ([`RemoveCommit`]).
    async fn remove_commit(&self, _c: RemoveCommit) -> ApiResult<NodeRemoveState> {
        Err(Error::new(
            Code::Unsupported,
            "this node is removed by its operator",
        ))
    }
    /// The state of a removal this Node knows (`invalid` for one it does not).
    async fn remove_status(&self, _operation: OperationId) -> ApiResult<NodeRemoveState> {
        Err(Error::new(
            Code::Unsupported,
            "this node is removed by its operator",
        ))
    }
    /// Asynchronous, journaled setup. Retrying the same command reads its receipt. Only an
    /// authenticated, colocated Hub owner may request it; remote Nodes remain operator-managed.
    async fn install_harness(&self, _c: Command<InstallHarness>) -> ApiResult<Receipt> {
        Err(Error::new(
            Code::Unsupported,
            "controlled harness installation unsupported",
        ))
    }
    /// Component checks on this Node, separate from ACP/provider probing. `fresh` starts one
    /// background check; the reply is a snapshot, not a promise that the check has finished.
    async fn harness_updates(&self, _fresh: bool) -> ApiResult<HarnessUpdateReport> {
        Err(Error::new(Code::Unsupported, "harness updates unsupported"))
    }
    /// Journaled upgrade of installed, managed components only. The authenticated instance
    /// owner may target a separate Node; the Node's own exec ceiling still applies.
    async fn upgrade_harness(&self, _c: Command<UpgradeHarness>) -> ApiResult<Receipt> {
        Err(Error::new(Code::Unsupported, "harness updates unsupported"))
    }
    async fn history(&self, page: PageRequest) -> ApiResult<Page<HistoryEntry>>;
    async fn import_history(&self, c: Command<HistoryImport>) -> ApiResult<Receipt>;
    async fn import_page(&self, import: OperationId, page: PageRequest) -> ApiResult<ImportedPage>;
    /// Where an entry of [`Discovery::history`] (or `session:<id>`, a harness session) is. A key
    /// the Node did not list is `invalid`.
    async fn locate(&self, source: HistoryRef) -> ApiResult<HistoryLocation>;
    /// Probe working directory, transcript metadata, and state environment variables for resuming
    /// a harness session on this Node without the Hub reading the Node's filesystem.
    async fn resume_probe(&self, _req: ResumeProbeRequest) -> ApiResult<ResumeProbeResponse> {
        Err(Error::new(
            Code::Unsupported,
            "session resume probe unsupported",
        ))
    }
    /// How the machine is doing now (B3); a Node that cannot say answers `unsupported`.
    async fn vitals(&self) -> ApiResult<NodeVitals> {
        Err(Error::new(Code::Unsupported, "vitals"))
    }
    /// What machine this is ([`HostInfo`]); a Node that cannot say answers `unsupported`.
    async fn host(&self) -> ApiResult<HostInfo> {
        Err(Error::new(Code::Unsupported, "host"))
    }
    /// Propose a single-field change to this Node's local `policy.json` ceiling for host
    /// confirmation; never changes `policy.json` without local host approval.
    async fn request_policy_change(
        &self,
        _req: NodePolicyChangeRequest,
    ) -> ApiResult<NodePolicyState> {
        Err(Error::new(
            Code::Unsupported,
            "remote policy change requests unsupported",
        ))
    }
    /// Cancel an existing pending host-confirmation policy change proposal.
    async fn cancel_policy_change(&self, _request_id: String) -> ApiResult<NodePolicyState> {
        Err(Error::new(
            Code::Unsupported,
            "remote policy change requests unsupported",
        ))
    }
    /// Immediately apply a safe-direction (tightening) single-field policy change without host confirmation or passkey.
    async fn tighten_policy(&self, _req: NodePolicyTightenRequest) -> ApiResult<NodePolicyState> {
        Err(Error::new(
            Code::Unsupported,
            "remote policy tightening unsupported",
        ))
    }
    /// Issue a single-use Node WebAuthn challenge bound to a widening policy change summary.
    async fn start_policy_relax(
        &self,
        _req: NodePolicyRelaxStartRequest,
    ) -> ApiResult<NodePolicyRelaxChallenge> {
        Err(Error::new(
            Code::Unsupported,
            "passkey policy relaxation unsupported",
        ))
    }
    /// Verify a WebAuthn assertion on the Node against enrolled passkey public keys and apply the widening change.
    async fn finish_policy_relax(
        &self,
        _req: NodePolicyRelaxFinishRequest,
    ) -> ApiResult<NodePolicyState> {
        Err(Error::new(
            Code::Unsupported,
            "passkey policy relaxation unsupported",
        ))
    }
    /// Issue a WebAuthn registration challenge to enroll a passkey for this Node (requires local host confirmation on finish).
    async fn start_policy_passkey_register(
        &self,
        _req: NodePolicyPasskeyRegisterStartRequest,
    ) -> ApiResult<NodePolicyPasskeyRegisterChallenge> {
        Err(Error::new(
            Code::Unsupported,
            "passkey policy enrollment unsupported",
        ))
    }
    /// Verify a WebAuthn registration credential on the Node and queue it for local host confirmation.
    async fn finish_policy_passkey_register(
        &self,
        _req: NodePolicyPasskeyRegisterFinishRequest,
    ) -> ApiResult<NodePolicyState> {
        Err(Error::new(
            Code::Unsupported,
            "passkey policy enrollment unsupported",
        ))
    }
    /// Revoke an enrolled policy passkey on this Node immediately.
    async fn revoke_policy_passkey(
        &self,
        _req: NodePolicyPasskeyRevokeRequest,
    ) -> ApiResult<NodePolicyState> {
        Err(Error::new(
            Code::Unsupported,
            "passkey policy revocation unsupported",
        ))
    }
}

/// All faces of one Node.
pub trait Node:
    SessionExecutor + JobExecutor + ExecutionControl + WorkspaceExecutor + Discovery
{
    fn id(&self) -> &NodeId;
}

// ── Node → Hub ──

/// Where a Node's facts go. Returns once the Hub durably committed them (events, projections and what
/// follows from them in one transaction), with the watermarks to acknowledge.
#[async_trait]
pub trait EventSink: Send + Sync {
    async fn commit(&self, batch: EventBatch) -> ApiResult<EventAck>;
}

#[async_trait]
pub trait HubTools: Send + Sync {
    /// The tools of a running execution (what its calls are checked against).
    async fn catalog(&self, execution: ExecutionRef) -> ApiResult<Catalog>;
    /// The tools a session of this Node lists, with or without a running attempt: a harness lists
    /// them when it connects, before the session's first turn. Calls still need the attempt.
    async fn session_catalog(&self, session: SessionId) -> ApiResult<Catalog>;
    async fn call(&self, q: ToolCall) -> ApiResult<ToolResult>;
    async fn call_status(&self, key: ToolKey) -> ApiResult<ToolResult>;
    async fn cancel_call(&self, key: ToolKey) -> ApiResult<ToolResult>;
}

#[async_trait]
pub trait HubFiles: Send + Sync {
    /// Completed assistant Markdown, before the turn releases its execution workspace. The Hub
    /// derives placement and audience from the authenticated Node and execution ledger.
    async fn capture_reply(&self, _q: ReplyCapture) -> ApiResult<String> {
        Err(Error::new(Code::Unsupported, "reply capture unsupported"))
    }

    async fn fetch(
        &self,
        access: FileAccess,
        id: ArtifactId,
        offset: u64,
        max: u32,
    ) -> ApiResult<ReadChunk>;
    async fn begin_upload(&self, b: BeginUpload) -> ApiResult<Transfer>;
    /// Checks the offset and the chunk's digest.
    async fn upload(&self, chunk: BlobChunk) -> ApiResult<Transfer>;
    async fn upload_status(&self, transfer: TransferId) -> ApiResult<TransferState>;
    /// Checks size and hash, then keeps it; finishing again answers the same artifact.
    async fn finish_upload(&self, transfer: TransferId) -> ApiResult<ArtifactRef>;
    async fn abort_upload(&self, transfer: TransferId) -> ApiResult<TransferState>;
}

/// Secrets for one operation (a push token, a vault value for a command). The Node takes each
/// [`SecretRef`] of a command it accepted, under that command's operation id, right before using
/// it. One-shot and short-lived: a second take, or one after the operation ended, is `stale`; a
/// secret given to another operation (or to another Node) is `denied`. The bytes are never
/// journaled, logged, put in an event or a result, on either side.
#[async_trait]
pub trait HubSecrets: Send + Sync {
    async fn take(&self, operation: OperationId, id: String) -> ApiResult<SecretBytes>;
}
