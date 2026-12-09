//! Unified Hub-side Node-channel operations shared by coordinator MCP tools and approval
//! decisions (`subject_type = "node_action"`). Remote machines ALWAYS operate over the Steve Node
//! channel (never SSH).

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::json;
use steve_modules::decisions::{DecisionCx, DecisionHandler, DecisionOutcome, choice_result};
use steve_modules::{ApiError as ModulesApiError, ApiResult as ModulesApiResult};
use steve_node_api::*;
use steve_store::base::DecisionKind;
use steve_store::{Decision, DecisionRows, Members, NewDecision, Store, StoreError, W, nodes};
use steve_types::ApprovalMode;
use steve_types::devices::{
    MaintenanceLogCategory, MaintenanceLogOutcome, NodeMaintenanceLogEntry,
    NodeMaintenanceLogResponse, NodeReason,
};
use tokio::sync::mpsc;

use crate::bus::Bus;
use crate::error::ApiError;
use crate::wire::modules::Job;

pub use steve_types::NODE_ACTION_SUBJECT;

const DEFAULT_EXEC_TIMEOUT_SECS: u64 = 60;
const MAX_EXEC_TIMEOUT_SECS: u64 = 300;
const DEFAULT_READ_LIMIT: u32 = 32_768;
const MAX_READ_LIMIT: u32 = 128 * 1024;
const DEFAULT_LIST_DIR_LIMIT: u32 = 200;
const MAX_LIST_DIR_LIMIT: u32 = 500;
const DEFAULT_MAINTENANCE_LIMIT: usize = steve_store::nodes::DEFAULT_MAINTENANCE_LOG_LIMIT;
const MAX_MAINTENANCE_LIMIT: usize = steve_store::nodes::MAX_MAINTENANCE_LOG_LIMIT;
const MAX_AUDIT_DETAIL_CHARS: usize = 512;
const MAX_QUESTION_CMD_CHARS: usize = 160;
const EXEC_OUTPUT_CAP_BYTES: u64 = 64 * 1024;
const RPC_TIMEOUT: Duration = Duration::from_secs(30);
const INSTALL_TIMEOUT: Duration = Duration::from_secs(30);
const ACCEPT_WINDOW_MS: i64 = 30_000;
const EXEC_RPC_EXTRA_SECS: u64 = 15;
const POLL_BASE: Duration = Duration::from_millis(50);
const POLL_MAX: Duration = Duration::from_millis(500);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NodeOpError {
    NotFound(String),
    Forbidden(String),
    Offline(String),
    Paused(String),
    UpgradeOnly(String),
    ExecDisabled(String),
    Unsupported(String),
    PolicyDenied(String),
    Invalid(String),
    Conflict(String),
    Internal(String),
}

impl std::fmt::Display for NodeOpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let msg = match self {
            Self::NotFound(s)
            | Self::Forbidden(s)
            | Self::Offline(s)
            | Self::Paused(s)
            | Self::UpgradeOnly(s)
            | Self::ExecDisabled(s)
            | Self::Unsupported(s)
            | Self::PolicyDenied(s)
            | Self::Invalid(s)
            | Self::Conflict(s)
            | Self::Internal(s) => s,
        };
        f.write_str(msg)
    }
}

impl std::error::Error for NodeOpError {}

impl NodeOpError {
    pub fn into_api_error(self) -> ApiError {
        match self {
            Self::NotFound(m) => ApiError::not_found(m),
            Self::Forbidden(m) | Self::ExecDisabled(m) | Self::PolicyDenied(m) => {
                ApiError::Contract(steve_types::Error::new(steve_types::Code::Forbidden, m))
            }
            Self::Offline(m) => {
                ApiError::Contract(steve_types::Error::new(steve_types::Code::Unavailable, m))
            }
            Self::Paused(m) | Self::Conflict(m) => {
                ApiError::Contract(steve_types::Error::new(steve_types::Code::Conflict, m))
            }
            Self::UpgradeOnly(m) => ApiError::Contract(NodeReason::upgrade_required(m)),
            Self::Unsupported(m) => {
                ApiError::Contract(steve_types::Error::new(steve_types::Code::Unsupported, m))
            }
            Self::Invalid(m) => ApiError::bad_request(m),
            Self::Internal(m) => ApiError::internal(m),
        }
    }

    fn from_node_error(err: Error) -> Self {
        match err.code {
            Code::Forbidden | Code::Unauthenticated => Self::Forbidden(err.safe_detail),
            Code::Unavailable
            | Code::OutcomeUnknown
            | Code::Timeout
            | Code::Incompatible
            | Code::Gap => Self::Offline(err.safe_detail),
            Code::Unsupported | Code::NotConfigured => Self::Unsupported(err.safe_detail),
            Code::Busy | Code::Conflict | Code::RateLimited => Self::Conflict(err.safe_detail),
            Code::Invalid | Code::Stale | Code::NotFound | Code::TooLarge => {
                Self::Invalid(err.safe_detail)
            }
            Code::Internal | Code::Exhausted => Self::Internal(err.safe_detail),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum NodeDirResult {
    Listed {
        node: String,
        root: String,
        path: String,
        entries: Vec<FileInfo>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        next: Option<String>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum NodeExecOutcome {
    Executed {
        node: String,
        readonly: bool,
        workspace: String,
        exit_code: Option<i32>,
        stdout: String,
        stderr: String,
        truncated: bool,
    },
    PendingApproval {
        node: String,
        decision_id: String,
        question: String,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum NodeMaintainOutcome {
    Started {
        node: String,
        harness: String,
        action: String,
        operation: String,
        outcome: String,
        detail: String,
    },
    Completed {
        node: String,
        harness: String,
        action: String,
        outcome: String,
        detail: String,
    },
    PendingApproval {
        node: String,
        harness: String,
        action: String,
        decision_id: String,
        question: String,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct NodeFileContent {
    pub node: String,
    pub root: String,
    pub path: String,
    pub offset: u64,
    pub size: u64,
    pub eof: bool,
    pub content: String,
    pub binary: bool,
}

#[derive(Debug, Clone)]
enum PendingNodeAction {
    Exec {
        ws: String,
        actor: String,
        node_id: String,
        root_or_dir: Option<String>,
        command: String,
        timeout_secs: u64,
    },
    HarnessInstall {
        ws: String,
        actor: String,
        node_id: String,
        harness: String,
    },
    HarnessUpgrade {
        ws: String,
        actor: String,
        node_id: String,
        harness: String,
    },
}

impl PendingNodeAction {
    fn ws(&self) -> &str {
        match self {
            Self::Exec { ws, .. }
            | Self::HarnessInstall { ws, .. }
            | Self::HarnessUpgrade { ws, .. } => ws.as_str(),
        }
    }

    fn actor(&self) -> &str {
        match self {
            Self::Exec { actor, .. }
            | Self::HarnessInstall { actor, .. }
            | Self::HarnessUpgrade { actor, .. } => actor.as_str(),
        }
    }

    fn node_id(&self) -> &str {
        match self {
            Self::Exec { node_id, .. }
            | Self::HarnessInstall { node_id, .. }
            | Self::HarnessUpgrade { node_id, .. } => node_id.as_str(),
        }
    }
}

struct ApprovedAction {
    decision_id: String,
    subject_id: String,
}

pub struct NodeOpsService {
    store: Store,
    nodes: Option<Arc<crate::nodes::NodeService>>,
    local_node: Option<Arc<dyn Node>>,
    _bus: Bus,
    harnesses_cache: OnceLock<Arc<crate::api::node_harnesses::Inventory>>,
    runtimes: OnceLock<crate::system::Runtimes>,
    pending: Mutex<HashMap<String, PendingNodeAction>>,
    action_tx: mpsc::UnboundedSender<ApprovedAction>,
}

struct NodeTarget {
    id: String,
    name: String,
    paused: bool,
    upgrade_only: bool,
    node: Option<Arc<dyn Node>>,
}

impl NodeTarget {
    fn require_ready(&self) -> Result<&Arc<dyn Node>, NodeOpError> {
        if self.upgrade_only {
            return Err(NodeOpError::UpgradeOnly(format!(
                "Node '{}' requires upgrade on the Node channel before ordinary operations can run",
                self.name
            )));
        }
        if self.paused {
            return Err(NodeOpError::Paused(format!(
                "Node '{}' is paused; resume it in Devices before running Node operations",
                self.name
            )));
        }
        self.node.as_ref().ok_or_else(|| {
            NodeOpError::Offline(format!(
                "Node '{}' is offline on the Steve Node channel",
                self.name
            ))
        })
    }
}

impl NodeOpsService {
    pub fn new(
        store: Store,
        nodes: Option<Arc<crate::nodes::NodeService>>,
        local_node: Option<Arc<dyn Node>>,
        bus: Bus,
    ) -> (Arc<Self>, Job) {
        let (action_tx, action_rx) = mpsc::unbounded_channel();
        let svc = Arc::new(Self {
            store,
            nodes,
            local_node,
            _bus: bus,
            harnesses_cache: OnceLock::new(),
            runtimes: OnceLock::new(),
            pending: Mutex::new(HashMap::new()),
            action_tx,
        });
        let worker_svc = Arc::downgrade(&svc);
        let job = Job::new("nodes.ops_actions", async move {
            run_approved_worker(worker_svc, action_rx).await;
        });
        (svc, job)
    }

    pub fn bind_caches(
        &self,
        harnesses: Arc<crate::api::node_harnesses::Inventory>,
        runtimes: crate::system::Runtimes,
    ) {
        let _ = self.harnesses_cache.set(harnesses);
        let _ = self.runtimes.set(runtimes);
    }

    pub fn decision_handler(self: &Arc<Self>) -> Box<dyn DecisionHandler> {
        Box::new(NodeActionDecisions(self.clone()))
    }

    fn invalidate_inventory(&self, node_id: &str) {
        if let Some(cache) = self.harnesses_cache.get() {
            cache.invalidate(node_id);
        }
        if node_id == "local"
            && let Some(rt) = self.runtimes.get()
        {
            rt.invalidate();
        }
    }

    async fn record_audit(
        &self,
        node_id: Option<&str>,
        actor: Option<&str>,
        what: &str,
        detail: &str,
    ) {
        let store = self.store.clone();
        let node = node_id.map(str::to_owned);
        let act = actor.map(str::to_owned);
        let what_s = what.to_owned();
        let safe = truncate_audit_detail(detail);
        let node_log = node.clone();
        let act_log = act.clone();
        let what_log = what_s.clone();
        match tokio::task::spawn_blocking(move || {
            store.write::<_, StoreError>(|tx| {
                nodes::audit(
                    tx,
                    node.as_deref(),
                    act.as_deref(),
                    &what_s,
                    Some(&safe),
                    crate::nodes::now(),
                )
            })
        })
        .await
        {
            Ok(Ok(())) => {}
            Ok(Err(err)) => {
                tracing::warn!(
                    node = ?node_log,
                    actor = ?act_log,
                    what = %what_log,
                    error = %err,
                    "failed to persist node_audit entry"
                );
            }
            Err(err) => {
                tracing::warn!(
                    node = ?node_log,
                    actor = ?act_log,
                    what = %what_log,
                    error = %err,
                    "node_audit spawn_blocking task failed"
                );
            }
        }
    }

    async fn resolve_target(
        &self,
        actor: &str,
        ws: &str,
        node_id: &str,
    ) -> Result<NodeTarget, NodeOpError> {
        let trimmed = node_id.trim();
        if trimmed.is_empty() {
            return Err(NodeOpError::Invalid("node_id must not be empty".into()));
        }
        if trimmed == "local" {
            let store = self.store.clone();
            let me = actor.to_string();
            let ws_owned = ws.to_string();
            let (is_admin, is_ws_owner) = tokio::task::spawn_blocking(move || {
                store.read(|r| {
                    Ok::<_, StoreError>((
                        crate::api::is_hub_admin_in_db(r, &me)?,
                        Members::new(r).is_owner(&ws_owned, &me)?,
                    ))
                })
            })
            .await
            .map_err(|e| NodeOpError::Internal(e.to_string()))?
            .map_err(|e| NodeOpError::Internal(e.to_string()))?;
            if !is_admin || !is_ws_owner {
                return Err(NodeOpError::Forbidden(
                    "Only the instance owner owning this workspace may access local Node operations"
                        .into(),
                ));
            }
            let local_remote = self.nodes.as_ref().and_then(|svc| {
                let nid = NodeId::new("local").ok()?;
                svc.fleet.runtime_for("local")?;
                Some(svc.fleet.remote(&nid))
            });
            let (node, upgrade_only) = if let Some(rem) = local_remote {
                let upg = rem.is_upgrade();
                let n = (!upg && rem.ready_generation().is_some()).then_some(rem as Arc<dyn Node>);
                (n, upg)
            } else {
                (self.local_node.clone(), false)
            };
            return Ok(NodeTarget {
                id: "local".into(),
                name: "local".into(),
                paused: false,
                upgrade_only,
                node,
            });
        }

        let store = self.store.clone();
        let nid_owned = trimmed.to_string();
        let ws_owned = ws.to_string();
        let (row, admission) = tokio::task::spawn_blocking(move || {
            store.read(|r| {
                let row = nodes::get(r, &nid_owned)?;
                let admission = match row.as_ref() {
                    Some(n) => {
                        steve_store::node_directory::workspace_admission(r, &n.node_id, &ws_owned)?
                    }
                    None => None,
                };
                Ok::<_, StoreError>((row, admission))
            })
        })
        .await
        .map_err(|e| NodeOpError::Internal(e.to_string()))?
        .map_err(|e| NodeOpError::Internal(e.to_string()))?;
        let Some(row) = row else {
            return Err(NodeOpError::NotFound(format!("Node '{trimmed}' not found")));
        };
        if row.owner != actor {
            return Err(NodeOpError::Forbidden(format!(
                "Only the owner of Node '{}' may operate it",
                row.name
            )));
        }
        if row.revoked_at.is_some() || row.state == "revoked" {
            return Err(NodeOpError::Offline(format!(
                "Node '{}' has been revoked",
                row.name
            )));
        }
        // H1 remote Node workspace isolation: private remote Nodes require an active Node whose
        // owner owns `ws` and no other members belong to `ws`.
        let Some(admission) = admission else {
            return Err(NodeOpError::Offline(format!(
                "Node '{}' is not admitted in this workspace",
                row.name
            )));
        };
        if !admission.owner {
            return Err(NodeOpError::Forbidden(format!(
                "Only the owner of both workspace and Node '{}' may operate it here",
                row.name
            )));
        }
        if admission.shared {
            return Err(NodeOpError::Forbidden(format!(
                "Private remote Node '{}' cannot be accessed from a shared workspace",
                row.name
            )));
        }
        if row.state == "paused" {
            return Err(NodeOpError::Paused(format!(
                "Node '{}' is paused; resume it in Devices before running Node operations",
                row.name
            )));
        }
        if !admission.active {
            return Err(NodeOpError::Offline(format!(
                "Node '{}' is not active (state={})",
                row.name, row.state
            )));
        }
        let (node, upgrade_only) =
            match (self.nodes.as_ref(), NodeId::new(row.node_id.clone()).ok()) {
                (Some(svc), Some(nid)) => {
                    let rem = svc.fleet.remote(&nid);
                    let upg = rem.is_upgrade();
                    let n = if !upg && rem.ready_generation().is_some() {
                        Some(rem as Arc<dyn Node>)
                    } else {
                        None
                    };
                    (n, upg)
                }
                _ => (None, false),
            };
        Ok(NodeTarget {
            id: row.node_id,
            name: row.name,
            paused: false,
            upgrade_only,
            node,
        })
    }

    async fn probe_caps(&self, node: &Arc<dyn Node>) -> Result<Capabilities, NodeOpError> {
        tokio::time::timeout(RPC_TIMEOUT, node.probe(false))
            .await
            .map_err(|_| NodeOpError::Offline("Node capability probe timed out".into()))?
            .map_err(NodeOpError::from_node_error)
    }

    pub async fn list_roots(
        &self,
        actor: &str,
        ws: &str,
        node_id: &str,
    ) -> Result<Vec<RootInfo>, NodeOpError> {
        let t0 = Instant::now();
        let res = async {
            let target = self.resolve_target(actor, ws, node_id).await?;
            let node = target.require_ready()?;
            let caps = self.probe_caps(node).await?;
            self.record_audit(
                Some(&target.id),
                Some(actor),
                "node.read_roots",
                &format!("roots={}", caps.roots.len()),
            )
            .await;
            Ok(caps.roots)
        }
        .await;
        observe("list_roots", t0, &res);
        res
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn list_dir(
        &self,
        actor: &str,
        ws: &str,
        node_id: &str,
        root: Option<&str>,
        path: Option<&str>,
        limit: Option<u32>,
    ) -> Result<NodeDirResult, NodeOpError> {
        let t0 = Instant::now();
        let res = async {
            let target = self.resolve_target(actor, ws, node_id).await?;
            let node = target.require_ready()?;
            let caps = self.probe_caps(node).await?;
            let resolved = resolve_root_path(&caps.roots, root, path)?;
            let page_limit = limit
                .unwrap_or(DEFAULT_LIST_DIR_LIMIT)
                .clamp(1, MAX_LIST_DIR_LIMIT);
            let page = tokio::time::timeout(
                RPC_TIMEOUT,
                node.list_root(
                    resolved.clone(),
                    PageRequest {
                        cursor: None,
                        limit: page_limit,
                    },
                ),
            )
            .await
            .map_err(|_| NodeOpError::Offline("Node list_root timed out".into()))?
            .map_err(NodeOpError::from_node_error)?;
            self.record_audit(
                Some(&target.id),
                Some(actor),
                "node.list_dir",
                &format!(
                    "root={} rel={} entries={}",
                    resolved.root.as_str(),
                    resolved.rel.as_str(),
                    page.items.len()
                ),
            )
            .await;
            Ok(NodeDirResult::Listed {
                node: target.id,
                root: resolved.root.as_str().to_string(),
                path: resolved.rel.as_str().to_string(),
                entries: page.items,
                next: page.next.map(|c| c.as_str().to_string()),
            })
        }
        .await;
        observe("list_dir", t0, &res);
        res
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn read_file(
        &self,
        actor: &str,
        ws: &str,
        node_id: &str,
        root: Option<&str>,
        path: &str,
        offset: Option<u64>,
        limit: Option<u32>,
    ) -> Result<NodeFileContent, NodeOpError> {
        let t0 = Instant::now();
        let res = async {
            if path.trim().is_empty() {
                return Err(NodeOpError::Invalid("file path is required".into()));
            }
            let target = self.resolve_target(actor, ws, node_id).await?;
            let node = target.require_ready()?;
            let caps = self.probe_caps(node).await?;
            let resolved = resolve_root_path(&caps.roots, root, Some(path))?;
            if resolved.rel.as_str().is_empty() {
                return Err(NodeOpError::Invalid(
                    "relative file path must not be empty".into(),
                ));
            }
            let max = limit.unwrap_or(DEFAULT_READ_LIMIT).clamp(1, MAX_READ_LIMIT);
            let off = offset.unwrap_or(0);
            let chunk = tokio::time::timeout(
                RPC_TIMEOUT,
                node.read_file(FileRead {
                    path: FileAddress::Root(resolved.clone()),
                    expected: None,
                    offset: off,
                    max,
                }),
            )
            .await
            .map_err(|_| NodeOpError::Offline("Node read_file timed out".into()))?
            .map_err(NodeOpError::from_node_error)?;
            self.record_audit(
                Some(&target.id),
                Some(actor),
                "node.read_file",
                &format!(
                    "root={} path={} offset={} bytes={}",
                    resolved.root.as_str(),
                    resolved.rel.as_str(),
                    off,
                    chunk.bytes.len()
                ),
            )
            .await;
            let (content, binary) = match String::from_utf8(chunk.bytes.clone()) {
                Ok(text) => (text, false),
                Err(_) => (
                    base64::Engine::encode(
                        &base64::engine::general_purpose::STANDARD,
                        &chunk.bytes,
                    ),
                    true,
                ),
            };
            Ok(NodeFileContent {
                node: target.id,
                root: resolved.root.as_str().to_string(),
                path: resolved.rel.as_str().to_string(),
                offset: off,
                size: chunk.bytes.len() as u64,
                eof: chunk.eof,
                content,
                binary,
            })
        }
        .await;
        observe("read_file", t0, &res);
        res
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn exec(
        &self,
        actor: &str,
        ws: &str,
        node_id: &str,
        root_or_dir: Option<&str>,
        command: &str,
        readonly: bool,
        timeout_secs: Option<u64>,
        approved: bool,
    ) -> Result<NodeExecOutcome, NodeOpError> {
        let t0 = Instant::now();
        let res = self
            .exec_inner(
                actor,
                ws,
                node_id,
                root_or_dir,
                command,
                readonly,
                timeout_secs,
                approved,
            )
            .await;
        observe(if readonly { "exec_readonly" } else { "exec" }, t0, &res);
        res
    }

    #[allow(clippy::too_many_arguments)]
    async fn exec_inner(
        &self,
        actor: &str,
        ws: &str,
        node_id: &str,
        root_or_dir: Option<&str>,
        command: &str,
        readonly: bool,
        timeout_secs: Option<u64>,
        approved: bool,
    ) -> Result<NodeExecOutcome, NodeOpError> {
        if command.trim().is_empty() || command.contains('\0') {
            return Err(NodeOpError::Invalid("command must not be empty".into()));
        }
        let target = self.resolve_target(actor, ws, node_id).await?;
        let node = target.require_ready()?;
        let caps = self.probe_caps(node).await?;
        if caps.capacity.execs == 0 {
            self.record_audit(
                Some(&target.id),
                Some(actor),
                "node.exec_refused",
                &format!("reason=exec_disabled readonly={readonly}"),
            )
            .await;
            return Err(NodeOpError::ExecDisabled(format!(
                "Node '{}' has exec_allowed=false in its host policy.json",
                target.name
            )));
        }
        if readonly && !caps.supports_exec_readonly_sandbox() {
            self.record_audit(
                Some(&target.id),
                Some(actor),
                "node.exec_refused",
                "reason=readonly_sandbox_unsupported",
            )
            .await;
            return Err(NodeOpError::Unsupported(format!(
                "Node '{}' does not support fail-closed read-only exec sandbox ({FEATURE_EXEC_READONLY_SANDBOX})",
                target.name
            )));
        }

        let secs = timeout_secs
            .unwrap_or(DEFAULT_EXEC_TIMEOUT_SECS)
            .clamp(1, MAX_EXEC_TIMEOUT_SECS);
        if !readonly && !approved {
            let mode = self.workspace_approval_mode(ws).await?;
            if mode == ApprovalMode::Ask {
                let preview = preview_command(command);
                let question = steve_i18n::t!(
                    "hub.node_action.question_exec",
                    node = target.name,
                    command = preview
                );
                let decision_id = self
                    .open_approval_decision(
                        ws,
                        &question,
                        Some(command.to_string()),
                        PendingNodeAction::Exec {
                            ws: ws.to_string(),
                            actor: actor.to_string(),
                            node_id: target.id.clone(),
                            root_or_dir: root_or_dir.map(str::to_owned),
                            command: command.to_string(),
                            timeout_secs: secs,
                        },
                        &target.id,
                        actor,
                        &format!("op=exec cmd={preview}"),
                    )
                    .await?;
                return Ok(NodeExecOutcome::PendingApproval {
                    node: target.id,
                    decision_id,
                    question,
                });
            }
        }

        let (resource, kind) = match root_or_dir.map(str::trim).filter(|s| !s.is_empty()) {
            Some(dir_spec) => {
                let dir = resolve_root_path(&caps.roots, Some(dir_spec), None)?;
                (
                    format!("nodeop:exec:{}:{}", target.id, root_digest(&dir)),
                    PrepareKind::Existing { dir },
                )
            }
            None => (
                format!("nodeop:scratch:{}:{ws}", target.id),
                PrepareKind::Scratch,
            ),
        };

        let workspace = prepare_node_workspace(node, resource, kind).await?;
        let op_id = OperationId::new(format!("op_nexec_{}", uuid::Uuid::new_v4().simple()))
            .map_err(|e| NodeOpError::Internal(e.to_string()))?;
        let now_ms = crate::nodes::now();
        let deadline_ms = now_ms + (secs as i64) * 1_000;
        let policy = ExecutionPolicy {
            revision: Revision::new("node-op-v1").expect("static revision"),
            permissions: if readonly {
                PermissionMode::Plan
            } else {
                PermissionMode::Ask
            },
            sandbox: if readonly {
                SandboxRequirement::Required {
                    guarantees: vec![SANDBOX_FS_READONLY.into()],
                }
            } else {
                SandboxRequirement::None
            },
            readable: vec![],
            network: NetworkScope::Unrestricted,
            tools: GrantId::new("hub").expect("static grant"),
        };
        let cmd = Command {
            id: op_id.clone(),
            issued_at: Timestamp(now_ms),
            accept_before: Timestamp(now_ms + ACCEPT_WINDOW_MS),
            grant: GrantId::new("hub").expect("static grant"),
            body: ExecSpec {
                workspace: workspace.clone(),
                command: command.to_string(),
                cwd: None,
                policy,
                limits: Limits {
                    deadline: Timestamp(deadline_ms),
                    offline_until: Timestamp(deadline_ms),
                    max_output_bytes: EXEC_OUTPUT_CAP_BYTES,
                    max_tokens: None,
                    max_cost: None,
                },
                env: vec![],
                secrets: vec![],
                unsandboxed: false,
                env_mode: ExecEnvMode::Minimal,
            },
        };
        let mut receipt = tokio::time::timeout(RPC_TIMEOUT, node.exec(cmd))
            .await
            .map_err(|_| NodeOpError::Offline("Node exec submission timed out".into()))?
            .map_err(NodeOpError::from_node_error)?;

        let wait_limit = Duration::from_secs(secs + EXEC_RPC_EXTRA_SECS);
        let until = Instant::now() + wait_limit;
        let backoff = backoff_policy();
        let mut attempt = 0u32;
        while !receipt.state.is_finished() {
            if Instant::now() >= until {
                return Err(NodeOpError::Offline(
                    "Node exec did not finish before timeout".into(),
                ));
            }
            let delay = backoff
                .sample_delay(attempt)
                .min(until.saturating_duration_since(Instant::now()));
            attempt = attempt.saturating_add(1);
            tokio::time::sleep(delay).await;
            receipt = tokio::time::timeout(RPC_TIMEOUT, node.operation(op_id.clone()))
                .await
                .map_err(|_| NodeOpError::Offline("Node exec status poll timed out".into()))?
                .map_err(NodeOpError::from_node_error)?;
        }

        let what = if readonly {
            "node.exec_readonly"
        } else {
            "node.exec"
        };
        let cmd_preview = preview_command(command);
        match receipt.state {
            Observed::Finished {
                outcome: Outcome::Succeeded,
                result: Some(OperationResult::Exec(res)),
                ..
            } => {
                self.record_audit(
                    Some(&target.id),
                    Some(actor),
                    what,
                    &format!(
                        "exit={:?} truncated={} cmd={cmd_preview}",
                        res.exit_code, res.truncated
                    ),
                )
                .await;
                Ok(NodeExecOutcome::Executed {
                    node: target.id,
                    readonly,
                    workspace: workspace.id.as_str().to_string(),
                    exit_code: res.exit_code,
                    stdout: res.stdout,
                    stderr: res.stderr,
                    truncated: res.truncated,
                })
            }
            Observed::Finished { outcome, error, .. } => {
                let err_msg = error
                    .as_ref()
                    .map(|e| e.safe_detail.clone())
                    .unwrap_or_else(|| format!("command ended with {outcome:?}"));
                self.record_audit(
                    Some(&target.id),
                    Some(actor),
                    what,
                    &format!("outcome={outcome:?} err={err_msg} cmd={cmd_preview}"),
                )
                .await;
                Err(error
                    .map(NodeOpError::from_node_error)
                    .unwrap_or_else(|| NodeOpError::Internal(err_msg)))
            }
            other => {
                self.record_audit(
                    Some(&target.id),
                    Some(actor),
                    what,
                    &format!("state={:?} cmd={cmd_preview}", other.state_name()),
                )
                .await;
                Err(NodeOpError::Offline(format!(
                    "exec ended in {}",
                    other.state_name()
                )))
            }
        }
    }

    pub async fn install_harness(
        &self,
        actor: &str,
        ws: &str,
        node_id: &str,
        harness: &str,
        approved: bool,
    ) -> Result<NodeMaintainOutcome, NodeOpError> {
        let t0 = Instant::now();
        let res = self
            .maintain_harness(actor, ws, node_id, harness, true, approved)
            .await;
        observe("harness_install", t0, &res);
        res
    }

    pub async fn upgrade_harness(
        &self,
        actor: &str,
        ws: &str,
        node_id: &str,
        harness: &str,
        approved: bool,
    ) -> Result<NodeMaintainOutcome, NodeOpError> {
        let t0 = Instant::now();
        let res = self
            .maintain_harness(actor, ws, node_id, harness, false, approved)
            .await;
        observe("harness_upgrade", t0, &res);
        res
    }

    async fn maintain_harness(
        &self,
        actor: &str,
        ws: &str,
        node_id: &str,
        harness: &str,
        is_install: bool,
        approved: bool,
    ) -> Result<NodeMaintainOutcome, NodeOpError> {
        let spec = steve_harness_spec::builtin(harness)
            .ok_or_else(|| NodeOpError::Invalid(format!("unknown harness '{harness}'")))?;
        if is_install && spec.components.is_empty() {
            return Err(NodeOpError::Unsupported(format!(
                "harness '{}' has no managed components for Node installation",
                harness
            )));
        }
        let target = self.resolve_target(actor, ws, node_id).await?;
        let node = target.require_ready()?;
        let caps = self.probe_caps(node).await?;
        if caps.capacity.execs == 0 {
            self.record_audit(
                Some(&target.id),
                Some(actor),
                if is_install {
                    "node.harness_install_refused"
                } else {
                    "node.harness_upgrade_refused"
                },
                &format!("harness={harness} reason=exec_disabled"),
            )
            .await;
            return Err(NodeOpError::ExecDisabled(format!(
                "Node '{}' has exec_allowed=false in host policy.json",
                target.name
            )));
        }
        // Check cached upgradable components BEFORE opening an approval card in Ask mode so we
        // never ask the owner to approve a no-op/unready upgrade.
        let upgrade_plan = if is_install {
            None
        } else {
            Some(collect_upgrade_plan(node, harness, &target.name).await?)
        };
        let action_name = if is_install { "install" } else { "upgrade" };
        if !approved && self.workspace_approval_mode(ws).await? == ApprovalMode::Ask {
            let question = if is_install {
                steve_i18n::t!(
                    "hub.node_action.question_harness_install",
                    node = target.name,
                    harness = harness
                )
            } else {
                steve_i18n::t!(
                    "hub.node_action.question_harness_upgrade",
                    node = target.name,
                    harness = harness
                )
            };
            let action = if is_install {
                PendingNodeAction::HarnessInstall {
                    ws: ws.to_string(),
                    actor: actor.to_string(),
                    node_id: target.id.clone(),
                    harness: harness.to_string(),
                }
            } else {
                PendingNodeAction::HarnessUpgrade {
                    ws: ws.to_string(),
                    actor: actor.to_string(),
                    node_id: target.id.clone(),
                    harness: harness.to_string(),
                }
            };
            let decision_id = self
                .open_approval_decision(
                    ws,
                    &question,
                    None,
                    action,
                    &target.id,
                    actor,
                    &format!("op={action_name} harness={harness}"),
                )
                .await?;
            return Ok(NodeMaintainOutcome::PendingApproval {
                node: target.id,
                harness: harness.to_string(),
                action: action_name.to_string(),
                decision_id,
                question,
            });
        }

        let now_ms = crate::nodes::now();
        let op_id = OperationId::new(format!(
            "op_n{}_{}",
            action_name,
            uuid::Uuid::new_v4().simple()
        ))
        .map_err(|e| NodeOpError::Internal(e.to_string()))?;
        let receipt = if is_install {
            let cmd = Command {
                id: op_id,
                issued_at: Timestamp(now_ms),
                accept_before: Timestamp(now_ms + ACCEPT_WINDOW_MS),
                grant: GrantId::new("instance_owner").expect("static grant"),
                body: InstallHarness {
                    harness: harness.to_string(),
                },
            };
            tokio::time::timeout(INSTALL_TIMEOUT, node.install_harness(cmd))
                .await
                .map_err(|_| NodeOpError::Offline("Node harness install timed out".into()))?
                .map_err(NodeOpError::from_node_error)?
        } else {
            let (versions, self_update) = upgrade_plan.expect("checked above");
            let cmd = Command {
                id: op_id,
                issued_at: Timestamp(now_ms),
                accept_before: Timestamp(now_ms + ACCEPT_WINDOW_MS),
                grant: GrantId::new("instance_owner").expect("static grant"),
                body: UpgradeHarness {
                    harness: harness.to_string(),
                    versions,
                    self_update,
                },
            };
            tokio::time::timeout(INSTALL_TIMEOUT, node.upgrade_harness(cmd))
                .await
                .map_err(|_| NodeOpError::Offline("Node harness upgrade timed out".into()))?
                .map_err(NodeOpError::from_node_error)?
        };
        let what = if is_install {
            "node.harness_install"
        } else {
            "node.harness_upgrade"
        };
        let state_name = receipt.state.state_name().to_string();
        let op_str = receipt.operation.to_string();
        let detail = format!("harness={harness} state={state_name:?} op={op_str}");
        match receipt.state {
            Observed::Finished {
                outcome: Outcome::Succeeded,
                ..
            } => {
                self.invalidate_inventory(&target.id);
                self.record_audit(Some(&target.id), Some(actor), what, &detail)
                    .await;
                Ok(NodeMaintainOutcome::Completed {
                    node: target.id,
                    harness: harness.to_string(),
                    action: action_name.to_string(),
                    outcome: state_name,
                    detail,
                })
            }
            Observed::Finished { outcome, error, .. } => {
                self.invalidate_inventory(&target.id);
                let err_msg = error
                    .as_ref()
                    .map(|e| e.safe_detail.clone())
                    .unwrap_or_else(|| format!("harness {action_name} ended with {outcome:?}"));
                self.record_audit(
                    Some(&target.id),
                    Some(actor),
                    what,
                    &format!("{detail} outcome={outcome:?} err={err_msg}"),
                )
                .await;
                Err(error
                    .map(NodeOpError::from_node_error)
                    .unwrap_or_else(|| NodeOpError::Internal(err_msg)))
            }
            _ => {
                // Still accepted/running on Node: report `Started` instead of `Completed` and wait
                // for completion before invalidating cached inventory.
                self.record_audit(Some(&target.id), Some(actor), what, &detail)
                    .await;
                Ok(NodeMaintainOutcome::Started {
                    node: target.id,
                    harness: harness.to_string(),
                    action: action_name.to_string(),
                    operation: op_str,
                    outcome: state_name,
                    detail,
                })
            }
        }
    }

    pub async fn maintenance_log(
        &self,
        actor: &str,
        ws: &str,
        node_id: Option<&str>,
        limit: Option<u32>,
    ) -> Result<NodeMaintenanceLogResponse, NodeOpError> {
        let t0 = Instant::now();
        let res = async {
            let store = self.store.clone();
            let me = actor.to_string();
            let ws_owned = ws.to_string();
            let (is_admin, is_ws_owner) = tokio::task::spawn_blocking(move || {
                store.read(|r| {
                    Ok::<_, StoreError>((
                        crate::api::is_hub_admin_in_db(r, &me)?,
                        Members::new(r).is_owner(&ws_owned, &me)?,
                    ))
                })
            })
            .await
            .map_err(|e| NodeOpError::Internal(e.to_string()))?
            .map_err(|e| NodeOpError::Internal(e.to_string()))?;
            if !is_admin || !is_ws_owner {
                return Err(NodeOpError::Forbidden(steve_i18n::t!(
                    "hub.nodes.maintenance_owner_only"
                )));
            }
            let normalized_node = match node_id.map(str::trim).filter(|s| !s.is_empty()) {
                Some(raw) => Some(self.resolve_target(actor, ws, raw).await?.id),
                None => None,
            };
            let page_limit = limit
                .map(|v| v as usize)
                .unwrap_or(DEFAULT_MAINTENANCE_LIMIT)
                .clamp(1, MAX_MAINTENANCE_LIMIT);
            let store = self.store.clone();
            let ws_for_read = ws.to_string();
            let actor_for_read = actor.to_string();
            let rows = tokio::task::spawn_blocking(move || {
                store.read(|r| {
                    let allowed = match normalized_node {
                        Some(id) => vec![id],
                        None => {
                            let mut ids = Vec::new();
                            if is_admin {
                                ids.push("local".to_owned());
                            }
                            for entry in
                                steve_store::node_directory::workspace_nodes_for_inspection(
                                    r,
                                    &ws_for_read,
                                )?
                            {
                                let owned = nodes::get(r, &entry.id)?
                                    .is_some_and(|row| row.owner == actor_for_read);
                                let admitted = steve_store::node_directory::workspace_admission(
                                    r,
                                    &entry.id,
                                    &ws_for_read,
                                )?
                                .is_some_and(|a| a.active && a.owner && !a.shared);
                                if owned && admitted {
                                    ids.push(entry.id);
                                }
                            }
                            ids
                        }
                    };
                    nodes::list_maintenance_log_for_nodes(r, &allowed, page_limit)
                })
            })
            .await
            .map_err(|e| NodeOpError::Internal(e.to_string()))?
            .map_err(|e| NodeOpError::Internal(e.to_string()))?;
            let entries = rows
                .into_iter()
                .map(|r| NodeMaintenanceLogEntry {
                    id: r.id,
                    at: r.at,
                    node_id: r.node_id,
                    node_name: r.node_name,
                    actor: r.actor,
                    category: MaintenanceLogCategory::parse(&r.category),
                    action: r.action,
                    target: r.target,
                    outcome: MaintenanceLogOutcome::parse(&r.outcome),
                    summary: r.summary,
                    detail: r.detail,
                })
                .collect();
            Ok(NodeMaintenanceLogResponse { entries })
        }
        .await;
        observe("maintenance_log", t0, &res);
        res
    }

    async fn workspace_approval_mode(&self, ws: &str) -> Result<ApprovalMode, NodeOpError> {
        let store = self.store.clone();
        let ws_owned = ws.to_string();
        let policy = tokio::task::spawn_blocking(move || {
            store.read(|r| steve_store::approval::policy(r, &ws_owned))
        })
        .await
        .map_err(|e| NodeOpError::Internal(e.to_string()))?
        .map_err(|e| NodeOpError::Internal(e.to_string()))?;
        Ok(policy.mode)
    }

    #[allow(clippy::too_many_arguments)]
    async fn open_approval_decision(
        &self,
        ws: &str,
        question: &str,
        draft: Option<String>,
        action: PendingNodeAction,
        node_id: &str,
        actor: &str,
        audit_detail: &str,
    ) -> Result<String, NodeOpError> {
        let subject_id = format!("na_{}", uuid::Uuid::new_v4().simple());
        self.pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(subject_id.clone(), action);

        let new_decision = NewDecision {
            workspace_id: ws.to_string(),
            kind: DecisionKind::Approve.code().to_string(),
            subject_type: NODE_ACTION_SUBJECT.to_string(),
            subject_id: subject_id.clone(),
            item_id: None,
            session_id: None,
            question: question.to_string(),
            question_template: None,
            draft,
            options: Some(vec!["yes".to_string(), "no".to_string()]),
            requested_by: "steve".to_string(),
            source: None,
            wait: None,
            card: None,
        };
        let store = self.store.clone();
        let node_owned = node_id.to_string();
        let actor_owned = actor.to_string();
        let audit_owned = audit_detail.to_string();
        let opened = tokio::task::spawn_blocking(move || {
            store.write::<_, StoreError>(|tx| {
                let d = DecisionRows(tx).open(&new_decision)?;
                nodes::audit(
                    tx,
                    Some(&node_owned),
                    Some(&actor_owned),
                    "node.action_requested",
                    Some(&truncate_audit_detail(&format!(
                        "decision={} {audit_owned}",
                        d.id
                    ))),
                    crate::nodes::now(),
                )?;
                Ok(d)
            })
        })
        .await;
        match opened {
            Ok(Ok(d)) => Ok(d.id),
            Ok(Err(e)) => {
                self.pending
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&subject_id);
                Err(NodeOpError::Internal(e.to_string()))
            }
            Err(e) => {
                self.pending
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&subject_id);
                Err(NodeOpError::Internal(e.to_string()))
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn has_pending(&self, subject_id: &str) -> bool {
        self.pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains_key(subject_id)
    }

    #[cfg(test)]
    pub(crate) async fn open_test_exec_decision(
        &self,
        ws: &str,
        actor: &str,
        node_id: &str,
        command: &str,
    ) -> Result<String, NodeOpError> {
        let question = format!("Approve running command on node “{node_id}”: `{command}`");
        self.open_approval_decision(
            ws,
            &question,
            Some(command.to_string()),
            PendingNodeAction::Exec {
                ws: ws.to_string(),
                actor: actor.to_string(),
                node_id: node_id.to_string(),
                root_or_dir: None,
                command: command.to_string(),
                timeout_secs: DEFAULT_EXEC_TIMEOUT_SECS,
            },
            node_id,
            actor,
            &format!("op=exec cmd={command}"),
        )
        .await
    }
}

async fn collect_upgrade_plan(
    node: &Arc<dyn Node>,
    harness: &str,
    target_name: &str,
) -> Result<(std::collections::BTreeMap<String, String>, Vec<String>), NodeOpError> {
    let report = tokio::time::timeout(INSTALL_TIMEOUT, node.harness_updates(false))
        .await
        .map_err(|_| NodeOpError::Offline("Node harness update check timed out".into()))?
        .map_err(NodeOpError::from_node_error)?;
    let mut versions = std::collections::BTreeMap::new();
    let mut self_update = Vec::new();
    if let Some(info) = report
        .harnesses
        .iter()
        .find(|h| same_id(&h.harness, harness))
    {
        for comp in &info.components {
            if !comp.can_upgrade {
                continue;
            }
            if comp.upgrade_method == UpgradeMethod::SelfUpdate {
                self_update.push(comp.id.clone());
            } else if comp.state == ComponentUpdateState::Available
                && let Some(latest) = &comp.latest
            {
                versions.insert(comp.id.clone(), latest.clone());
            }
        }
    }
    if versions.is_empty() && self_update.is_empty() {
        if !report.checking {
            let _ = tokio::time::timeout(INSTALL_TIMEOUT, node.harness_updates(true)).await;
            return Err(NodeOpError::Conflict(format!(
                "No cached upgradable components found for '{harness}' on Node '{target_name}'; started a fresh update check on the Node",
            )));
        }
        return Err(NodeOpError::Conflict(format!(
            "Harness update check for '{harness}' on Node '{target_name}' is still running; retry shortly",
        )));
    }
    Ok((versions, self_update))
}

struct NodeActionDecisions(Arc<NodeOpsService>);

impl DecisionHandler for NodeActionDecisions {
    fn resolve(
        &self,
        tx: &mut W<'_>,
        cx: &DecisionCx,
        d: &Decision,
    ) -> ModulesApiResult<DecisionOutcome> {
        let approved = match cx.choice {
            "yes" => true,
            "no" => false,
            _ => return Err(ModulesApiError::invalid("choice")),
        };
        if d.workspace_id != cx.ws {
            return Err(ModulesApiError::forbidden(
                "node action decision belongs to another workspace",
            ));
        }
        if !Members::new(tx).is_owner(cx.ws, cx.actor)? {
            return Err(ModulesApiError::forbidden(
                "only the workspace owner may answer a node action card",
            ));
        }
        // Peek BEFORE removing so authorization failures or DB write errors leave `pending` intact.
        let Some(action) = self
            .0
            .pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&d.subject_id)
            .cloned()
        else {
            return Ok(DecisionOutcome::Expired(json!({ "expired": true })));
        };
        if action.ws() != cx.ws {
            return Err(ModulesApiError::forbidden("node action workspace mismatch"));
        }
        let node_id = action.node_id();
        if approved {
            if action.actor() != cx.actor {
                return Err(ModulesApiError::forbidden(
                    "only the requesting owner may answer this node action card",
                ));
            }
            if node_id == "local" {
                if !crate::api::is_hub_admin_in_db(tx, cx.actor)? {
                    return Err(ModulesApiError::forbidden(
                        "only the instance owner may answer local node action cards",
                    ));
                }
            } else {
                let owned = nodes::get(tx, node_id)?.is_some_and(|row| row.owner == cx.actor);
                if !owned {
                    return Err(ModulesApiError::forbidden(
                        "only the Node owner may answer this node action card",
                    ));
                }
                let admitted =
                    steve_store::node_directory::workspace_admission(tx, node_id, cx.ws)?
                        .is_some_and(|a| a.active && a.owner && !a.shared);
                if !admitted {
                    return Err(ModulesApiError::forbidden(
                        "remote Node is not admitted for this workspace",
                    ));
                }
            }
        }
        let what = if approved {
            "node.action_approved"
        } else {
            "node.action_denied"
        };
        nodes::audit(
            tx,
            Some(node_id),
            Some(cx.actor),
            what,
            Some(&format!("decision={}", d.id)),
            crate::nodes::now(),
        )
        .map_err(|e| ModulesApiError::Internal(e.to_string()))?;

        let mut res = choice_result(cx);
        res["approved"] = json!(approved);
        res["node"] = json!(node_id);
        if approved {
            // Keep `action` in `pending` until `run_approved_worker` acquires the DB write lock
            // after this transaction commits (or aborts) and verifies `status == Resolved` +
            // `approved == true`. If this transaction rolls back, `pending` stays untouched and
            // nothing executes.
            let _ = self.0.action_tx.send(ApprovedAction {
                decision_id: d.id.clone(),
                subject_id: d.subject_id.clone(),
            });
        } else {
            self.0
                .pending
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&d.subject_id);
        }
        Ok(res.into())
    }

    fn before_undo(&self, _: &mut W<'_>, _: &Decision) -> ModulesApiResult<()> {
        Err(ModulesApiError::rule(steve_i18n::t!(
            "hub.node_action.not_undoable"
        )))
    }

    fn expire(&self, tx: &mut W<'_>, d: &Decision) -> ModulesApiResult<()> {
        if let Some(action) = self
            .0
            .pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&d.subject_id)
        {
            nodes::audit(
                tx,
                Some(action.node_id()),
                None,
                "node.action_expired",
                Some(&format!("decision={}", d.id)),
                crate::nodes::now(),
            )
            .map_err(|e| ModulesApiError::Internal(e.to_string()))?;
        }
        Ok(())
    }
}

async fn run_approved_worker(
    weak: std::sync::Weak<NodeOpsService>,
    mut rx: mpsc::UnboundedReceiver<ApprovedAction>,
) {
    while let Some(item) = rx.recv().await {
        let Some(svc) = weak.upgrade() else { break };
        // Serialize after the resolving write transaction by acquiring the writer lock and
        // re-reading the committed decision row (matches `vault::use` commit-after discipline).
        let store = svc.store.clone();
        let decision_id = item.decision_id.clone();
        let committed = tokio::task::spawn_blocking(move || {
            store.write::<_, StoreError>(|w| DecisionRows(w).get(&decision_id))
        })
        .await;
        let d = match committed {
            Ok(Ok(Some(d))) => d,
            Ok(Ok(None)) => {
                tracing::warn!(
                    decision = %item.decision_id,
                    "skipping node_action execution: decision row not found after commit check"
                );
                continue;
            }
            Ok(Err(err)) => {
                tracing::warn!(
                    decision = %item.decision_id,
                    error = %err,
                    "skipping node_action execution: failed to re-read decision after commit"
                );
                continue;
            }
            Err(err) => {
                tracing::warn!(
                    decision = %item.decision_id,
                    error = %err,
                    "skipping node_action execution: commit-check task failed"
                );
                continue;
            }
        };
        let is_committed_approval = d.status == steve_types::DecisionStatus::Resolved
            && d.subject_type == NODE_ACTION_SUBJECT
            && d.subject_id == item.subject_id
            && d.result.get("approved").and_then(|v| v.as_bool()) == Some(true)
            && d.result.get("choice").and_then(|v| v.as_str()) == Some("yes");
        if !is_committed_approval {
            tracing::warn!(
                decision = %item.decision_id,
                status = ?d.status,
                "skipping node_action execution: decision not committed as approved"
            );
            continue;
        }
        let Some(action) = svc
            .pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&item.subject_id)
        else {
            continue;
        };
        if action.ws() != d.workspace_id {
            tracing::warn!(
                decision = %item.decision_id,
                "skipping node_action execution: workspace mismatch"
            );
            continue;
        }
        let result_json = match action {
            PendingNodeAction::Exec {
                ws,
                actor,
                node_id,
                root_or_dir,
                command,
                timeout_secs,
            } => {
                match svc
                    .exec(
                        &actor,
                        &ws,
                        &node_id,
                        root_or_dir.as_deref(),
                        &command,
                        false,
                        Some(timeout_secs),
                        true,
                    )
                    .await
                {
                    Ok(NodeExecOutcome::Executed {
                        exit_code,
                        stdout,
                        stderr,
                        truncated,
                        ..
                    }) => json!({
                        "ok": true,
                        "exit_code": exit_code,
                        "stdout": stdout,
                        "stderr": stderr,
                        "truncated": truncated,
                    }),
                    Ok(NodeExecOutcome::PendingApproval { .. }) => json!({ "ok": false }),
                    Err(e) => json!({ "ok": false, "error": e.to_string() }),
                }
            }
            PendingNodeAction::HarnessInstall {
                ws,
                actor,
                node_id,
                harness,
            } => match svc
                .install_harness(&actor, &ws, &node_id, &harness, true)
                .await
            {
                Ok(out) => serde_json::to_value(out).unwrap_or_else(|_| json!({ "ok": true })),
                Err(e) => json!({ "ok": false, "error": e.to_string() }),
            },
            PendingNodeAction::HarnessUpgrade {
                ws,
                actor,
                node_id,
                harness,
            } => match svc
                .upgrade_harness(&actor, &ws, &node_id, &harness, true)
                .await
            {
                Ok(out) => serde_json::to_value(out).unwrap_or_else(|_| json!({ "ok": true })),
                Err(e) => json!({ "ok": false, "error": e.to_string() }),
            },
        };
        // Merge execution details into `decisions.result` so `choice`, `approved`, and `node`
        // recorded at approval time are preserved on settled decision views.
        let store = svc.store.clone();
        let decision_id = item.decision_id.clone();
        let merge_res = tokio::task::spawn_blocking(move || {
            store.decisions().merge_result(&decision_id, &result_json)
        })
        .await;
        match merge_res {
            Ok(Ok(_)) => {}
            Ok(Err(err)) => {
                tracing::warn!(
                    decision = %item.decision_id,
                    error = %err,
                    "failed to merge node_action execution result"
                );
            }
            Err(err) => {
                tracing::warn!(
                    decision = %item.decision_id,
                    error = %err,
                    "node_action merge_result task failed"
                );
            }
        }
    }
}

fn observe<T>(op: &'static str, t0: Instant, res: &Result<T, NodeOpError>) {
    let outcome = match res {
        Ok(_) => "ok",
        Err(NodeOpError::Offline(_) | NodeOpError::Paused(_) | NodeOpError::UpgradeOnly(_)) => {
            "unavailable"
        }
        Err(
            NodeOpError::ExecDisabled(_) | NodeOpError::PolicyDenied(_) | NodeOpError::Forbidden(_),
        ) => "denied",
        Err(NodeOpError::Unsupported(_)) => "unsupported",
        Err(NodeOpError::Invalid(_) | NodeOpError::NotFound(_) | NodeOpError::Conflict(_)) => {
            "invalid"
        }
        Err(NodeOpError::Internal(_)) => "error",
    };
    ::metrics::counter!("steve_hub_node_ops_total", "op" => op, "outcome" => outcome).increment(1);
    ::metrics::histogram!("steve_hub_node_ops_duration_seconds", "op" => op)
        .record(t0.elapsed().as_secs_f64());
}

fn resolve_root_path(
    roots: &[RootInfo],
    root: Option<&str>,
    path: Option<&str>,
) -> Result<RootPath, NodeOpError> {
    if roots.is_empty() {
        return Err(NodeOpError::Unsupported(
            "Node advertises no allowed workspace/file roots".into(),
        ));
    }
    let clean_rel = |raw: &str| -> Result<RelPath, NodeOpError> {
        let trimmed = raw.trim().trim_matches('/');
        RelPath::new(trimmed.to_string())
            .map_err(|e| NodeOpError::Invalid(format!("invalid relative path: {e}")))
    };
    match root.map(str::trim).filter(|s| !s.is_empty()) {
        Some(spec) => {
            if let Some(found) = roots
                .iter()
                .find(|r| r.id.as_str() == spec || r.display == spec)
            {
                let rel = clean_rel(path.unwrap_or(""))?;
                return Ok(RootPath {
                    root: found.id.clone(),
                    rel,
                });
            }
            if let Some(found) = roots
                .iter()
                .filter(|r| {
                    let disp = r.display.trim_end_matches('/');
                    !disp.is_empty()
                        && spec
                            .strip_prefix(disp)
                            .is_some_and(|rest| rest.starts_with('/'))
                })
                .max_by_key(|r| r.display.trim_end_matches('/').len())
            {
                let disp = found.display.trim_end_matches('/');
                let base_rel = spec[disp.len()..].trim_matches('/');
                let combined = match path
                    .map(|p| p.trim().trim_matches('/'))
                    .filter(|p| !p.is_empty())
                {
                    Some(p) if !base_rel.is_empty() => format!("{base_rel}/{p}"),
                    Some(p) => p.to_string(),
                    None => base_rel.to_string(),
                };
                return Ok(RootPath {
                    root: found.id.clone(),
                    rel: clean_rel(&combined)?,
                });
            }
            Err(NodeOpError::Invalid(format!(
                "unknown root '{spec}'; call list_roots first"
            )))
        }
        None => {
            if roots.len() == 1 {
                let rel = clean_rel(path.unwrap_or(""))?;
                Ok(RootPath {
                    root: roots[0].id.clone(),
                    rel,
                })
            } else {
                Err(NodeOpError::Invalid(
                    "Node has multiple roots; specify root id or display path".into(),
                ))
            }
        }
    }
}

fn root_digest(dir: &RootPath) -> String {
    use sha2::Digest as _;
    let h = sha2::Sha256::digest(format!("{}\0{}", dir.root.as_str(), dir.rel.as_str()));
    hex::encode(h)[..16].to_string()
}

fn backoff_policy() -> steve_runtime::policy::Backoff {
    steve_runtime::policy::Backoff {
        base: POLL_BASE,
        max: POLL_MAX,
        factor: 2,
        jitter: steve_runtime::policy::Jitter::Equal,
        attempts: None,
        reset_after: None,
    }
}

async fn prepare_node_workspace(
    node: &Arc<dyn Node>,
    resource: String,
    kind: PrepareKind,
) -> Result<WorkspaceRef, NodeOpError> {
    let op_id = OperationId::new(format!("op_nprep_{}", uuid::Uuid::new_v4().simple()))
        .map_err(|e| NodeOpError::Internal(e.to_string()))?;
    let now_ms = crate::nodes::now();
    let cmd = Command {
        id: op_id.clone(),
        issued_at: Timestamp(now_ms),
        accept_before: Timestamp(now_ms + ACCEPT_WINDOW_MS),
        grant: GrantId::new("hub").expect("static grant"),
        body: Prepare { resource, kind },
    };
    let until = Instant::now() + RPC_TIMEOUT;
    let backoff = backoff_policy();
    let mut receipt = loop {
        match tokio::time::timeout(RPC_TIMEOUT, node.prepare_workspace(cmd.clone())).await {
            Ok(Err(e)) if e.code == Code::Busy && Instant::now() < until => {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            Ok(other) => break other.map_err(NodeOpError::from_node_error)?,
            Err(_) => {
                return Err(NodeOpError::Offline(
                    "Node prepare_workspace timed out".into(),
                ));
            }
        }
    };
    let mut attempt = 0u32;
    while !receipt.state.is_finished() {
        if Instant::now() >= until {
            return Err(NodeOpError::Offline(
                "Node prepare_workspace did not complete in time".into(),
            ));
        }
        let delay = backoff
            .sample_delay(attempt)
            .min(until.saturating_duration_since(Instant::now()));
        attempt = attempt.saturating_add(1);
        tokio::time::sleep(delay).await;
        receipt = tokio::time::timeout(RPC_TIMEOUT, node.operation(op_id.clone()))
            .await
            .map_err(|_| NodeOpError::Offline("Node prepare_workspace poll timed out".into()))?
            .map_err(NodeOpError::from_node_error)?;
    }
    match receipt.state {
        Observed::Finished {
            result: Some(OperationResult::Workspace(v)),
            ..
        } => Ok(v.workspace),
        Observed::Finished { error: Some(e), .. } => Err(NodeOpError::from_node_error(e)),
        other => Err(NodeOpError::Internal(format!(
            "workspace prepare ended in {}",
            other.state_name()
        ))),
    }
}

fn preview_command(cmd: &str) -> String {
    let flat: String = cmd.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut out = String::new();
    for ch in flat.chars().take(MAX_QUESTION_CMD_CHARS) {
        out.push(ch);
    }
    if flat.chars().count() > MAX_QUESTION_CMD_CHARS {
        out.push_str("...");
    }
    truncate_audit_detail(&out)
}

fn truncate_audit_detail(raw: &str) -> String {
    raw.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(MAX_AUDIT_DETAIL_CHARS)
        .collect()
}

fn same_id(a: &str, b: &str) -> bool {
    a == b
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use steve_modules::Caller;
    use steve_node_api::testkit::FakeNode;
    use steve_store::Store;

    struct MaintFakeNode(Arc<FakeNode>);

    impl Node for MaintFakeNode {
        fn id(&self) -> &NodeId {
            self.0.id()
        }
    }

    #[async_trait]
    impl SessionExecutor for MaintFakeNode {
        async fn open_session(&self, c: Command<OpenSession>) -> ApiResult<Receipt> {
            self.0.open_session(c).await
        }
        async fn configure_session(&self, c: Command<ConfigureSession>) -> ApiResult<Receipt> {
            self.0.configure_session(c).await
        }
        async fn start_turn(&self, c: Command<TurnSpec>) -> ApiResult<Receipt> {
            self.0.start_turn(c).await
        }
        async fn session(&self, id: SessionId) -> ApiResult<SessionView> {
            self.0.session(id).await
        }
        async fn release_session(&self, c: Command<SessionId>) -> ApiResult<Receipt> {
            self.0.release_session(c).await
        }
        async fn cancel_subtask(&self, c: CancelSubtask) -> ApiResult<bool> {
            self.0.cancel_subtask(c).await
        }
    }

    #[async_trait]
    impl JobExecutor for MaintFakeNode {
        async fn start_job(&self, c: Command<JobSpec>) -> ApiResult<Receipt> {
            self.0.start_job(c).await
        }
    }

    #[async_trait]
    impl ExecutionControl for MaintFakeNode {
        async fn operation(&self, id: OperationId) -> ApiResult<Receipt> {
            self.0.operation(id).await
        }
        async fn cancel(&self, c: Command<Cancel>) -> ApiResult<Receipt> {
            self.0.cancel(c).await
        }
        async fn abandon(&self, c: Command<Abandon>) -> ApiResult<Receipt> {
            self.0.abandon(c).await
        }
        async fn recover(&self, c: Command<Recover>) -> ApiResult<Receipt> {
            self.0.recover(c).await
        }
        async fn resolve_permission(&self, c: Command<PermissionResolution>) -> ApiResult<Receipt> {
            self.0.resolve_permission(c).await
        }
        async fn snapshot(&self, page: PageRequest) -> ApiResult<Snapshot> {
            self.0.snapshot(page).await
        }
        async fn streams(&self) -> ApiResult<Vec<StreamHead>> {
            self.0.streams().await
        }
        async fn replay(&self, from: Watermark, max_bytes: u32) -> ApiResult<EventBatch> {
            self.0.replay(from, max_bytes).await
        }
        async fn acknowledge(&self, ack: EventAck) -> ApiResult<()> {
            self.0.acknowledge(ack).await
        }
    }

    #[async_trait]
    impl WorkspaceExecutor for MaintFakeNode {
        async fn prepare_workspace(&self, c: Command<Prepare>) -> ApiResult<Receipt> {
            self.0.prepare_workspace(c).await
        }
        async fn workspace(&self, w: WorkspaceRef) -> ApiResult<WorkspaceView> {
            self.0.workspace(w).await
        }
        async fn tidy_workspace(&self, c: Command<Tidy>) -> ApiResult<Receipt> {
            self.0.tidy_workspace(c).await
        }
        async fn git_facts(&self, q: GitQuery) -> ApiResult<GitFacts> {
            self.0.git_facts(q).await
        }
        async fn git_apply(&self, c: Command<GitApply>) -> ApiResult<Receipt> {
            self.0.git_apply(c).await
        }
        async fn exec(&self, c: Command<ExecSpec>) -> ApiResult<Receipt> {
            self.0.exec(c).await
        }
        async fn list_dir(&self, path: PathRef, page: PageRequest) -> ApiResult<Page<FileInfo>> {
            self.0.list_dir(path, page).await
        }
        async fn list_root(&self, at: RootPath, page: PageRequest) -> ApiResult<Page<FileInfo>> {
            self.0.list_root(at, page).await
        }
        async fn read_file(&self, q: FileRead) -> ApiResult<ReadChunk> {
            self.0.read_file(q).await
        }
        async fn scan(&self, c: Command<ScanSpec>) -> ApiResult<Receipt> {
            self.0.scan(c).await
        }
        async fn scan_page(&self, scan: OperationId, page: PageRequest) -> ApiResult<ScanPage> {
            self.0.scan_page(scan, page).await
        }
    }

    #[async_trait]
    impl Discovery for MaintFakeNode {
        fn execution_generation(&self) -> Option<u64> {
            self.0.execution_generation()
        }
        fn is_upgrade_only(&self) -> bool {
            self.0.is_upgrade_only()
        }
        fn cached_capabilities(&self) -> Option<Capabilities> {
            self.0.cached_capabilities()
        }
        async fn set_session_capacity(&self, sessions: u32) -> ApiResult<()> {
            self.0.set_session_capacity(sessions).await
        }
        async fn probe(&self, fresh: bool) -> ApiResult<Capabilities> {
            self.0.probe(fresh).await
        }
        async fn install_harness(&self, c: Command<InstallHarness>) -> ApiResult<Receipt> {
            Ok(Receipt {
                operation: c.id,
                state: Observed::Running,
            })
        }
        async fn harness_updates(&self, _fresh: bool) -> ApiResult<HarnessUpdateReport> {
            Ok(HarnessUpdateReport {
                node: self.0.id().clone(),
                checking: false,
                harnesses: vec![HarnessUpdateInfo {
                    harness: "codex".into(),
                    name: "Codex".into(),
                    components: vec![HarnessComponentUpdate {
                        id: "cli".into(),
                        name: "Codex CLI".into(),
                        package: Some("@openai/codex".into()),
                        managed: true,
                        source: ComponentInstallSource::SteveManaged,
                        upgrade_method: UpgradeMethod::SteveManaged,
                        upgrade_command: None,
                        can_upgrade: true,
                        state: ComponentUpdateState::Available,
                        installed: Some("1.0.0".into()),
                        minimum: None,
                        requirement_met: None,
                        latest: Some("2.0.0".into()),
                        checked: None,
                        reason: None,
                    }],
                    can_upgrade: true,
                    requirement_met: None,
                    active_sessions: 0,
                    blocked_reason: None,
                    operation: None,
                }],
            })
        }
        async fn upgrade_harness(&self, c: Command<UpgradeHarness>) -> ApiResult<Receipt> {
            assert!(!c.body.versions.is_empty() || !c.body.self_update.is_empty());
            Ok(Receipt {
                operation: c.id,
                state: Observed::Running,
            })
        }
        async fn history(&self, page: PageRequest) -> ApiResult<Page<HistoryEntry>> {
            self.0.history(page).await
        }
        async fn import_history(&self, c: Command<HistoryImport>) -> ApiResult<Receipt> {
            self.0.import_history(c).await
        }
        async fn import_page(
            &self,
            import: OperationId,
            page: PageRequest,
        ) -> ApiResult<ImportedPage> {
            self.0.import_page(import, page).await
        }
        async fn locate(&self, source: HistoryRef) -> ApiResult<HistoryLocation> {
            self.0.locate(source).await
        }
        async fn resume_probe(&self, req: ResumeProbeRequest) -> ApiResult<ResumeProbeResponse> {
            self.0.resume_probe(req).await
        }
        async fn vitals(&self) -> ApiResult<NodeVitals> {
            self.0.vitals().await
        }
        async fn host(&self) -> ApiResult<HostInfo> {
            self.0.host().await
        }
    }

    fn setup_service(
        fake: &Arc<FakeNode>,
    ) -> (
        tempfile::TempDir,
        Store,
        Arc<NodeOpsService>,
        steve_runtime::Task,
        String,
        String,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let caches = Arc::new(steve_runtime::cache::Caches::new(Default::default()));
        let bus = Bus::new(caches);
        let store = Store::open(
            dir.path().join("steve.sqlite3"),
            crate::wire::store::BusPublisher(bus.clone()),
        )
        .unwrap();
        store.ensure_workspace().unwrap();
        let owner_id = store
            .users()
            .create("owner", "Owner", None, "owner")
            .unwrap();
        let guest_id = store
            .users()
            .create("guest", "Guest", None, "member")
            .unwrap();
        let (ops, job) = NodeOpsService::new(
            store.clone(),
            None,
            Some(Arc::new(MaintFakeNode(fake.clone())) as Arc<dyn Node>),
            bus,
        );
        let handle = job.spawn();
        (dir, store, ops, handle, owner_id, guest_id)
    }

    fn set_ws_mode(store: &Store, owner_id: &str, mode: ApprovalMode) {
        store
            .write(|tx| {
                let policy = steve_store::approval::policy(tx, steve_store::WS)?;
                steve_store::approval::set(
                    tx,
                    steve_store::WS,
                    owner_id,
                    policy.revision,
                    mode,
                    policy.preauthorized,
                )
            })
            .unwrap();
    }

    #[tokio::test]
    async fn node_ops_reads_exec_policies_install_and_audit() {
        let fake = FakeNode::new("local");
        fake.set_roots(vec![RootInfo {
            id: RootId::new("work").unwrap(),
            display: "~/work".into(),
            access: RootAccess::ReadWrite,
        }]);
        fake.put_file("work", "repo/README.md", b"# Hello Node\n");
        let (_dir, store, ops, worker, owner_id, guest_id) = setup_service(&fake);

        // Non-owner is refused on local read and unified maintenance log.
        let denied = ops
            .list_roots(&guest_id, steve_store::WS, "local")
            .await
            .unwrap_err();
        assert!(matches!(denied, NodeOpError::Forbidden(_)));
        let log_denied = ops
            .maintenance_log(&guest_id, steve_store::WS, Some("local"), Some(10))
            .await
            .unwrap_err();
        assert!(matches!(log_denied, NodeOpError::Forbidden(_)));

        // Direct read_roots / list_dir / read_file work over Node channel and audit.
        let roots = ops
            .list_roots(&owner_id, steve_store::WS, "local")
            .await
            .unwrap();
        assert_eq!(roots.len(), 1);
        let listed = ops
            .list_dir(
                &owner_id,
                steve_store::WS,
                "local",
                Some("work"),
                Some("repo"),
                None,
            )
            .await
            .unwrap();
        let NodeDirResult::Listed { entries, .. } = listed;
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].path.as_str(), "repo/README.md");
        let file = ops
            .read_file(
                &owner_id,
                steve_store::WS,
                "local",
                Some("work"),
                "repo/README.md",
                None,
                None,
            )
            .await
            .unwrap();
        assert_eq!(file.content, "# Hello Node\n");

        // exec_allowed=false fails fast WITHOUT opening any approval card, even in Ask mode.
        let err = ops
            .exec(
                &owner_id,
                steve_store::WS,
                "local",
                None,
                "touch should-not-run",
                false,
                None,
                false,
            )
            .await
            .unwrap_err();
        assert!(matches!(err, NodeOpError::ExecDisabled(_)));
        assert!(store.decisions().open(steve_store::WS).unwrap().is_empty());

        // Turn exec_allowed=true; without FEATURE_EXEC_READONLY_SANDBOX, readonly exec fails closed.
        fake.set_capacity(Capacity {
            sessions: 4,
            jobs: 0,
            execs: 1,
        });
        let ro_unsup = ops
            .exec(
                &owner_id,
                steve_store::WS,
                "local",
                None,
                "ls -la",
                true,
                None,
                false,
            )
            .await
            .unwrap_err();
        assert!(matches!(ro_unsup, NodeOpError::Unsupported(_)));

        // Enable FEATURE_EXEC_READONLY_SANDBOX -> readonly exec runs immediately with SANDBOX_FS_READONLY + Minimal env.
        fake.set_features(vec![FEATURE_EXEC_READONLY_SANDBOX.into()]);
        fake.answer_exec(ExecResult {
            exit_code: Some(0),
            stdout: "ok-ro\n".into(),
            stderr: String::new(),
            truncated: false,
        });
        let ro_ok = ops
            .exec(
                &owner_id,
                steve_store::WS,
                "local",
                Some("work"),
                "ls -la",
                true,
                None,
                false,
            )
            .await
            .unwrap();
        assert!(matches!(
            ro_ok,
            NodeExecOutcome::Executed {
                readonly: true,
                exit_code: Some(0),
                ..
            }
        ));
        let sent_reqs = fake.exec_requests();
        assert_eq!(sent_reqs.len(), 1);
        assert_eq!(
            sent_reqs[0].policy.sandbox,
            SandboxRequirement::Required {
                guarantees: vec![SANDBOX_FS_READONLY.into()]
            }
        );
        assert_eq!(sent_reqs[0].env_mode, ExecEnvMode::Minimal);

        // Mutating exec in Ask mode opens a decision card (`yes`/`no`) and waits until owner approves.
        let pending = ops
            .exec(
                &owner_id,
                steve_store::WS,
                "local",
                None,
                "echo ok && touch x",
                false,
                None,
                false,
            )
            .await
            .unwrap();
        let NodeExecOutcome::PendingApproval { decision_id, .. } = pending else {
            panic!("expected PendingApproval in Ask mode");
        };
        assert_eq!(fake.exec_requests().len(), 1);

        fake.answer_exec(ExecResult {
            exit_code: Some(0),
            stdout: "mutated\n".into(),
            stderr: String::new(),
            truncated: false,
        });
        let handler = ops.decision_handler();
        let d = store.decisions().get(&decision_id).unwrap().unwrap();
        assert_eq!(d.options, vec!["yes", "no"]);

        // Non-owner is rejected with Forbidden and pending entry stays intact.
        let guest_res = store.write::<_, steve_modules::ApiError>(|tx| {
            let cx = DecisionCx {
                ws: steve_store::WS,
                actor: &guest_id,
                choice: "yes",
                text: "",
            };
            handler.resolve(tx, &cx, &d)
        });
        assert!(matches!(
            guest_res,
            Err(steve_modules::ApiError::Forbidden(_))
        ));
        assert!(ops.has_pending(&d.subject_id));

        // Rolled-back transaction after `handler.resolve("yes")` must NOT execute or clear pending.
        let rolled_back: std::result::Result<(), steve_modules::ApiError> = store.write(|tx| {
            let cx = DecisionCx {
                ws: steve_store::WS,
                actor: &owner_id,
                choice: "yes",
                text: "",
            };
            let _ = handler.resolve(tx, &cx, &d)?;
            Err(steve_modules::ApiError::conflict("simulated rollback"))
        });
        assert!(rolled_back.is_err());
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert_eq!(
            fake.exec_requests().len(),
            1,
            "rolled-back approval must not execute command"
        );
        assert!(
            ops.has_pending(&d.subject_id),
            "rolled-back approval must keep pending entry"
        );

        // Committed owner approval runs background exec and merges result preserving `choice`/`approved`/`node`.
        let caller = Caller {
            ws: steve_store::WS.into(),
            me: owner_id.clone(),
        };
        store
            .write::<_, steve_modules::ApiError>(|tx| {
                let cx = DecisionCx {
                    ws: &caller.ws,
                    actor: &caller.me,
                    choice: "yes",
                    text: "",
                };
                let outcome = handler.resolve(tx, &cx, &d)?;
                let steve_modules::decisions::DecisionOutcome::Resolved(v) = outcome else {
                    panic!("expected Resolved");
                };
                steve_modules::decisions::complete_answer(
                    tx,
                    &d,
                    &cx,
                    &v,
                    Some(&steve_store::DecisionUndo::Domain),
                )?;
                Ok(())
            })
            .unwrap();

        for _ in 0..80 {
            let cur = store.decisions().get(&decision_id).unwrap().unwrap();
            if cur.result.get("ok") == Some(&json!(true)) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert_eq!(fake.exec_requests().len(), 2);
        assert_eq!(
            fake.exec_requests()[1].policy.sandbox,
            SandboxRequirement::None
        );
        assert_eq!(fake.exec_requests()[1].env_mode, ExecEnvMode::Minimal);
        let merged = store.decisions().get(&decision_id).unwrap().unwrap();
        assert_eq!(merged.result["choice"], "yes");
        assert_eq!(merged.result["approved"], true);
        assert_eq!(merged.result["node"], "local");
        assert_eq!(merged.result["ok"], true);
        assert_eq!(merged.result["stdout"], "mutated\n");
        assert!(!ops.has_pending(&d.subject_id));

        // Auto mode executes mutating exec immediately without creating a decision card.
        set_ws_mode(&store, &owner_id, ApprovalMode::Auto);
        fake.answer_exec(ExecResult {
            exit_code: Some(0),
            stdout: "auto\n".into(),
            stderr: String::new(),
            truncated: false,
        });
        let auto_ok = ops
            .exec(
                &owner_id,
                steve_store::WS,
                "local",
                None,
                "touch auto_ok",
                false,
                None,
                false,
            )
            .await
            .unwrap();
        assert!(matches!(
            auto_ok,
            NodeExecOutcome::Executed {
                readonly: false,
                ..
            }
        ));

        // Harness install/upgrade honor Ask (card + deny audit) and Auto (`Started` for Running receipt).
        set_ws_mode(&store, &owner_id, ApprovalMode::Ask);
        // Upgrade with no cached upgradable components fails fast in Ask mode without opening a card.
        let no_upg = ops
            .upgrade_harness(&owner_id, steve_store::WS, "local", "claude-code", false)
            .await
            .unwrap_err();
        assert!(
            matches!(no_upg, NodeOpError::Conflict(_)),
            "expected Conflict when harness has no cached updates, got {no_upg:?}"
        );
        assert!(
            store.decisions().open(steve_store::WS).unwrap().is_empty(),
            "upgrade precheck failure must not open an approval card"
        );

        let install_pending = ops
            .install_harness(&owner_id, steve_store::WS, "local", "codex", false)
            .await
            .unwrap();
        let NodeMaintainOutcome::PendingApproval { decision_id, .. } = install_pending else {
            panic!("expected PendingApproval for install in Ask mode");
        };
        let d_install = store.decisions().get(&decision_id).unwrap().unwrap();
        store
            .write::<_, steve_modules::ApiError>(|tx| {
                let cx = DecisionCx {
                    ws: steve_store::WS,
                    actor: &owner_id,
                    choice: "no",
                    text: "",
                };
                let outcome = handler.resolve(tx, &cx, &d_install)?;
                let steve_modules::decisions::DecisionOutcome::Resolved(v) = outcome else {
                    panic!("expected Resolved deny");
                };
                steve_modules::decisions::complete_answer(
                    tx,
                    &d_install,
                    &cx,
                    &v,
                    Some(&steve_store::DecisionUndo::Domain),
                )?;
                Ok(())
            })
            .unwrap();
        assert!(!ops.has_pending(&d_install.subject_id));

        set_ws_mode(&store, &owner_id, ApprovalMode::Auto);
        let upgrade_ok = ops
            .upgrade_harness(&owner_id, steve_store::WS, "local", "codex", false)
            .await
            .unwrap();
        assert!(matches!(
            upgrade_ok,
            NodeMaintainOutcome::Started {
                action,
                harness,
                ..
            } if action == "upgrade" && harness == "codex"
        ));

        // Unified maintenance log returns entries across node_maintenance_log and node_audit.
        let maint = ops
            .maintenance_log(&owner_id, steve_store::WS, Some("local"), Some(50))
            .await
            .unwrap();
        assert!(!maint.entries.is_empty());
        assert!(
            maint
                .entries
                .iter()
                .any(|r| r.action == "node.action_denied")
        );
        assert!(
            maint
                .entries
                .iter()
                .any(|r| r.action == "node.harness_upgrade")
        );
        let direct_rows = store
            .read(|r| nodes::list_maintenance_log(r, Some("local"), 50))
            .unwrap();
        assert_eq!(direct_rows.len(), maint.entries.len());

        worker.stop();
    }

    #[tokio::test]
    async fn resolve_target_enforces_h1_shared_workspace_isolation_and_actor_match() {
        let fake = FakeNode::new("local");
        let (_dir, store, ops, worker, owner_id, _guest_id) = setup_service(&fake);
        let second_owner = store
            .users()
            .create("owner2", "Owner Two", None, "owner")
            .unwrap();
        // Register an active private remote Node owned by `owner_id`.
        store
            .write::<_, StoreError>(|tx| {
                nodes::create_pairing_as(tx, "code_h1", &owner_id, 1, 9_999_999, true)?;
                nodes::claim_pairing(
                    tx,
                    "code_h1",
                    &nodes::NewNode {
                        node_id: "n_priv_1",
                        name: "private-box",
                        pubkey: &[7u8; 32],
                        fingerprint: "fp_h1_1",
                    },
                    2,
                )?;
                Ok(())
            })
            .unwrap();

        // `default` workspace is shared (has guest + second_owner) -> H1 forbids accessing `n_priv_1`.
        let shared_err = ops
            .list_roots(&owner_id, steve_store::WS, "n_priv_1")
            .await
            .unwrap_err();
        assert!(
            matches!(shared_err, NodeOpError::Forbidden(_)),
            "expected H1 Forbidden on shared workspace, got {shared_err:?}"
        );

        // Solo workspace owned exclusively by `owner_id` passes H1 admission (Offline since unlinked).
        let solo_ws = store
            .workspaces()
            .create(
                &steve_store::NewWorkspace {
                    name: "Solo".into(),
                    description: None,
                    item_prefix: Some("SL".into()),
                },
                &owner_id,
            )
            .unwrap()
            .id;
        let solo_err = ops
            .list_roots(&owner_id, &solo_ws, "n_priv_1")
            .await
            .unwrap_err();
        assert!(
            matches!(solo_err, NodeOpError::Offline(_)),
            "expected Offline (admitted) in solo workspace, got {solo_err:?}"
        );

        // A second workspace owner cannot approve a `node_action` requested by `owner_id`.
        let dec_id = ops
            .open_test_exec_decision(steve_store::WS, &owner_id, "local", "echo hi")
            .await
            .unwrap();
        let d = store.decisions().get(&dec_id).unwrap().unwrap();
        let handler = ops.decision_handler();
        let wrong_actor = store.write::<_, steve_modules::ApiError>(|tx| {
            let cx = DecisionCx {
                ws: steve_store::WS,
                actor: &second_owner,
                choice: "yes",
                text: "",
            };
            handler.resolve(tx, &cx, &d)
        });
        assert!(matches!(
            wrong_actor,
            Err(steve_modules::ApiError::Forbidden(_))
        ));
        assert!(ops.has_pending(&d.subject_id));

        // Wrong workspace caller is refused with Forbidden without dropping `pending`.
        let wrong_ws = store.write::<_, steve_modules::ApiError>(|tx| {
            let cx = DecisionCx {
                ws: &solo_ws,
                actor: &owner_id,
                choice: "yes",
                text: "",
            };
            handler.resolve(tx, &cx, &d)
        });
        assert!(matches!(
            wrong_ws,
            Err(steve_modules::ApiError::Forbidden(_))
        ));
        assert!(ops.has_pending(&d.subject_id));

        // P2-3: Another workspace owner may still deny ("no") the card so demotion cannot wedge it.
        let co_owner_deny = store
            .write::<_, steve_modules::ApiError>(|tx| {
                let cx = DecisionCx {
                    ws: steve_store::WS,
                    actor: &second_owner,
                    choice: "no",
                    text: "",
                };
                handler.resolve(tx, &cx, &d)
            })
            .expect("co-owner may deny pending node_action");
        assert!(matches!(co_owner_deny, DecisionOutcome::Resolved(_)));
        assert!(!ops.has_pending(&d.subject_id));

        // P2-3: Missing `pending` entry (simulated restart) settles cleanly as Expired for yes/no.
        for choice in ["yes", "no"] {
            let outcome = store
                .write::<_, steve_modules::ApiError>(|tx| {
                    let cx = DecisionCx {
                        ws: steve_store::WS,
                        actor: &owner_id,
                        choice,
                        text: "",
                    };
                    handler.resolve(tx, &cx, &d)
                })
                .expect("missing pending resolves to Expired");
            match outcome {
                DecisionOutcome::Expired(v) => assert_eq!(v["expired"], true),
                _ => panic!("expected Expired for choice={choice}"),
            }
        }

        worker.stop();
    }

    #[tokio::test]
    async fn maintenance_log_unfiltered_enforces_h1_isolation_ownership_and_sql_limit() {
        let fake = FakeNode::new("local");
        let (_dir, store, ops, worker, owner_id, _guest_id) = setup_service(&fake);
        // `other_owner`: regular instance user (`role = "member"`, NOT hub admin) who owns a
        // separate remote node `n_other` and their own workspace `other_ws`.
        let other_owner = store
            .users()
            .create("other_owner_sub", "Other Owner", None, "member")
            .unwrap();
        let other_ws = store
            .workspaces()
            .create(
                &steve_store::NewWorkspace {
                    name: "Other Solo".into(),
                    description: None,
                    item_prefix: Some("OT".into()),
                },
                &other_owner,
            )
            .unwrap()
            .id;
        let solo_ws = store
            .workspaces()
            .create(
                &steve_store::NewWorkspace {
                    name: "Solo Logs".into(),
                    description: None,
                    item_prefix: Some("LG".into()),
                },
                &owner_id,
            )
            .unwrap()
            .id;

        store
            .write::<_, StoreError>(|tx| {
                // `n_mine`: active private remote node owned by `owner_id`.
                nodes::create_pairing_as(tx, "code_mine", &owner_id, 1, 9_999_999, true)?;
                nodes::claim_pairing(
                    tx,
                    "code_mine",
                    &nodes::NewNode {
                        node_id: "n_mine",
                        name: "my-box",
                        pubkey: &[3u8; 32],
                        fingerprint: "fp_mine",
                    },
                    2,
                )?;
                // `n_other`: active private remote node owned by `other_owner`.
                nodes::create_pairing_as(tx, "code_other", &other_owner, 1, 9_999_999, true)?;
                nodes::claim_pairing(
                    tx,
                    "code_other",
                    &nodes::NewNode {
                        node_id: "n_other",
                        name: "other-box",
                        pubkey: &[4u8; 32],
                        fingerprint: "fp_other",
                    },
                    3,
                )?;
                // Older permitted rows on `local` and `n_mine`.
                nodes::append_maintenance_log(
                    tx,
                    nodes::NewMaintenanceLog {
                        at: 100,
                        node_id: "local",
                        actor: &owner_id,
                        category: "exec",
                        action: "readonly",
                        target: None,
                        outcome: "ok",
                        summary: "local older",
                        detail: Some("cmd=uptime"),
                    },
                )?;
                nodes::append_maintenance_log(
                    tx,
                    nodes::NewMaintenanceLog {
                        at: 200,
                        node_id: "n_mine",
                        actor: &owner_id,
                        category: "exec",
                        action: "readonly",
                        target: None,
                        outcome: "ok",
                        summary: "mine entry",
                        detail: Some("cmd=uname"),
                    },
                )?;
                // Many NEWER rows on `n_other` and `n_mine` that would crowd out `local` if LIMIT ran before filter.
                for i in 0..5 {
                    nodes::append_maintenance_log(
                        tx,
                        nodes::NewMaintenanceLog {
                            at: 1000 + i,
                            node_id: "n_other",
                            actor: &other_owner,
                            category: "exec",
                            action: "readonly",
                            target: None,
                            outcome: "ok",
                            summary: "other secret",
                            detail: Some("cmd=secret-other"),
                        },
                    )?;
                }
                nodes::audit(
                    tx,
                    Some("n_other"),
                    Some(&other_owner),
                    "node.audit_other",
                    Some("secret-audit"),
                    2000,
                )?;
                Ok(())
            })
            .unwrap();

        // Shared workspace (`default` has owner + guest + other_owner): only `local` is returned,
        // and `limit=2` is NOT emptied by newer `n_other` / `n_mine` rows.
        let shared = ops
            .maintenance_log(&owner_id, steve_store::WS, None, Some(2))
            .await
            .expect("shared workspace maintenance_log(None)");
        assert!(
            !shared.entries.is_empty(),
            "newer foreign rows must not crowd out local rows"
        );
        assert!(
            shared.entries.iter().all(|e| e.node_id == "local"),
            "shared workspace must only expose local node logs: {:?}",
            shared.entries
        );
        assert!(shared.entries.iter().any(|e| e.summary == "local older"));

        // Solo workspace owned exclusively by `owner_id`: returns `local` + `n_mine`, never `n_other`,
        // and `limit=2` fills with allowed rows despite newer `n_other` entries.
        let solo = ops
            .maintenance_log(&owner_id, &solo_ws, None, Some(2))
            .await
            .expect("solo workspace maintenance_log(None)");
        assert_eq!(solo.entries.len(), 2, "{:?}", solo.entries);
        assert!(
            solo.entries.iter().all(|e| e.node_id != "n_other"),
            "foreign node logs leaked: {:?}",
            solo.entries
        );
        assert_eq!(solo.entries[0].node_id, "n_mine");
        assert_eq!(solo.entries[1].node_id, "local");

        // Non-admin workspace owner is still refused on `maintenance_log(None)`.
        let non_admin = ops
            .maintenance_log(&other_owner, &other_ws, None, Some(10))
            .await
            .unwrap_err();
        assert!(matches!(non_admin, NodeOpError::Forbidden(_)));

        worker.stop();
    }

    #[test]
    fn resolve_root_path_prefers_longest_display_prefix() {
        let roots = vec![
            RootInfo {
                id: RootId::new("home").unwrap(),
                display: "/srv/dev".into(),
                access: RootAccess::ReadOnly,
            },
            RootInfo {
                id: RootId::new("proj").unwrap(),
                display: "/srv/dev/work/app".into(),
                access: RootAccess::ReadWrite,
            },
        ];
        let resolved =
            resolve_root_path(&roots, Some("/srv/dev/work/app/src"), Some("main.rs")).unwrap();
        assert_eq!(resolved.root.as_str(), "proj");
        assert_eq!(resolved.rel.as_str(), "src/main.rs");
    }
}
