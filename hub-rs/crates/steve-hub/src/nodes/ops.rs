//! Unified Hub-side Node-channel operations shared by coordinator MCP tools, HTTP endpoints,
//! and approval decisions (`subject_type = "node_action"`). Remote machines ALWAYS operate over
//! the Steve Node channel (never SSH).

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use steve_modules::decisions::{DecisionCx, DecisionHandler, DecisionOutcome, choice_result};
use steve_modules::{ApiError as ModulesApiError, ApiResult as ModulesApiResult};
use steve_node_api::*;
use steve_store::base::DecisionKind;
use steve_store::{
    Decision, DecisionRows, NewDecision, Store, StoreError, UserRows, W, node_directory, nodes,
};
use steve_types::ApprovalMode;
use steve_types::devices::{
    HarnessLoginMode, HarnessLoginStatusKind, HarnessLoginView, NodeMaintenanceRecord,
    NodeMaintenanceResponse, NodeReason,
};
use tokio::sync::mpsc;

use crate::bus::Bus;
use crate::error::ApiError;
use crate::wire::modules::Job;

pub const NODE_ACTION_SUBJECT: &str = "node_action";

const DEFAULT_EXEC_TIMEOUT_SECS: u64 = 60;
const MAX_EXEC_TIMEOUT_SECS: u64 = 300;
const DEFAULT_READ_LIMIT: u32 = 32_768;
const MAX_READ_LIMIT: u32 = 128 * 1024;
const DEFAULT_LIST_DIR_LIMIT: u32 = 200;
const MAX_LIST_DIR_LIMIT: u32 = 500;
const DEFAULT_MAINTENANCE_LIMIT: u32 = 50;
const MAX_MAINTENANCE_LIMIT: u32 = 200;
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

struct ApprovedAction {
    decision_id: String,
    action: PendingNodeAction,
}

pub struct NodeOpsService {
    store: Store,
    nodes: Option<Arc<crate::nodes::NodeService>>,
    local_node: Option<Arc<dyn Node>>,
    _bus: Bus,
    harnesses_cache: OnceLock<crate::api::node_harnesses::Inventory>,
    runtimes: OnceLock<crate::system::Runtimes>,
    pending: Mutex<HashMap<String, PendingNodeAction>>,
    action_tx: mpsc::UnboundedSender<ApprovedAction>,
}

struct NodeTarget {
    id: String,
    name: String,
    os_hint: Option<String>,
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
        harnesses: crate::api::node_harnesses::Inventory,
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

    fn record_audit(&self, node_id: Option<&str>, actor: Option<&str>, what: &str, detail: &str) {
        let store = self.store.clone();
        let node = node_id.map(str::to_owned);
        let act = actor.map(str::to_owned);
        let what_s = what.to_owned();
        let safe = sanitize_audit_detail(detail);
        let _ = store.write::<_, StoreError>(|tx| {
            nodes::audit(
                tx,
                node.as_deref(),
                act.as_deref(),
                &what_s,
                Some(&safe),
                crate::nodes::now(),
            )
        });
    }

    async fn resolve_target(&self, actor: &str, node_id: &str) -> Result<NodeTarget, NodeOpError> {
        let trimmed = node_id.trim();
        if trimmed.is_empty() {
            return Err(NodeOpError::Invalid("node_id must not be empty".into()));
        }
        if trimmed == "local" {
            let store = self.store.clone();
            let me = actor.to_string();
            let is_owner = tokio::task::spawn_blocking(move || {
                store.read(|r| {
                    Ok::<_, StoreError>(UserRows(r).first_owner()?.as_deref() == Some(me.as_str()))
                })
            })
            .await
            .map_err(|e| NodeOpError::Internal(e.to_string()))?
            .map_err(|e| NodeOpError::Internal(e.to_string()))?;
            if !is_owner {
                return Err(NodeOpError::Forbidden(
                    "Only the instance owner may access local Node operations".into(),
                ));
            }
            let local_remote = self.nodes.as_ref().and_then(|svc| {
                let nid = NodeId::new("local").ok()?;
                svc.fleet.runtime_for("local")?;
                Some(svc.fleet.remote(&nid))
            });
            let (node, upgrade_only) = if let Some(rem) = local_remote {
                let upg = rem.is_upgrade();
                let n = (!upg && rem.ready_generation().is_some()).then(|| rem as Arc<dyn Node>);
                (n, upg)
            } else {
                (self.local_node.clone(), false)
            };
            return Ok(NodeTarget {
                id: "local".into(),
                name: "local".into(),
                os_hint: Some(std::env::consts::OS.into()),
                paused: false,
                upgrade_only,
                node,
            });
        }

        let store = self.store.clone();
        let nid_owned = trimmed.to_string();
        let row = tokio::task::spawn_blocking(move || store.read(|r| nodes::get(r, &nid_owned)))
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
        let os_hint = row.host.as_deref().and_then(parse_host_os);
        let paused = row.state == "paused";
        let (node, upgrade_only) =
            match (self.nodes.as_ref(), NodeId::new(row.node_id.clone()).ok()) {
                (Some(svc), Some(nid)) => {
                    let rem = svc.fleet.remote(&nid);
                    let upg = rem.is_upgrade();
                    let n = if !paused && !upg && rem.ready_generation().is_some() {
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
            os_hint,
            paused,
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
        node_id: &str,
    ) -> Result<Vec<RootInfo>, NodeOpError> {
        let t0 = Instant::now();
        let res = async {
            let target = self.resolve_target(actor, node_id).await?;
            let node = target.require_ready()?;
            let caps = self.probe_caps(node).await?;
            self.record_audit(
                Some(&target.id),
                Some(actor),
                "node.read_roots",
                &format!("roots={}", caps.roots.len()),
            );
            Ok(caps.roots)
        }
        .await;
        observe("list_roots", t0, &res);
        res
    }

    pub async fn list_dir(
        &self,
        actor: &str,
        node_id: &str,
        root: Option<&str>,
        path: Option<&str>,
        limit: Option<u32>,
    ) -> Result<NodeDirResult, NodeOpError> {
        let t0 = Instant::now();
        let res = async {
            let target = self.resolve_target(actor, node_id).await?;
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
            );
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
            let target = self.resolve_target(actor, node_id).await?;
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
            );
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
        let target = self.resolve_target(actor, node_id).await?;
        let node = target.require_ready()?;
        let caps = self.probe_caps(node).await?;
        if caps.capacity.execs == 0 {
            self.record_audit(
                Some(&target.id),
                Some(actor),
                "node.exec_refused",
                &format!("reason=exec_disabled readonly={readonly}"),
            );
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
            );
            return Err(NodeOpError::Unsupported(format!(
                "Node '{}' does not support fail-closed read-only exec sandbox ({FEATURE_EXEC_READONLY_SANDBOX})",
                target.name
            )));
        }

        let secs = timeout_secs
            .unwrap_or(DEFAULT_EXEC_TIMEOUT_SECS)
            .clamp(1, MAX_EXEC_TIMEOUT_SECS);
        if !readonly && !approved {
            let mode = self.workspace_approval_mode(ws)?;
            if mode == ApprovalMode::Ask {
                let preview = preview_command(command);
                let question = steve_i18n::t!(
                    "hub.node_action.question_exec",
                    node = target.name,
                    command = preview
                );
                let decision_id = self.open_approval_decision(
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
                )?;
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
                );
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
                );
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
                );
                Err(NodeOpError::Offline(format!(
                    "exec ended in {}",
                    other.state_name()
                )))
            }
        }
    }

    pub async fn start_harness_login(
        &self,
        actor: &str,
        _ws: &str,
        node_id: &str,
        harness: &str,
    ) -> Result<HarnessLoginView, NodeOpError> {
        let t0 = Instant::now();
        let res = self
            .start_harness_login_inner(actor, node_id, harness)
            .await;
        observe("harness_login_start", t0, &res);
        res
    }

    async fn start_harness_login_inner(
        &self,
        actor: &str,
        node_id: &str,
        harness: &str,
    ) -> Result<HarnessLoginView, NodeOpError> {
        let spec = steve_harness_spec::builtin(harness)
            .ok_or_else(|| NodeOpError::Invalid(format!("unknown harness '{harness}'")))?;
        let auth_flow = spec.properties.auth_flow.clone().unwrap_or_default();
        let target = self.resolve_target(actor, node_id).await?;

        let mut os = target
            .os_hint
            .clone()
            .unwrap_or_else(|| "linux".to_string());
        let caps = if !target.paused && !target.upgrade_only {
            if let Some(node) = &target.node {
                if let Ok(Ok(host)) = tokio::time::timeout(RPC_TIMEOUT, node.host()).await
                    && !host.os.trim().is_empty()
                {
                    os = host.os;
                }
                self.probe_caps(node).await.ok()
            } else {
                None
            }
        } else {
            None
        };

        let fallback_view = |reason: String| HarnessLoginView {
            node: target.id.clone(),
            harness: harness.to_string(),
            mode: HarnessLoginMode::CliCommand,
            status: HarnessLoginStatusKind::CliFallback,
            operation: None,
            verification_url: None,
            user_code: None,
            cli_command: auth_flow.command_for_os(&os).map(str::to_owned),
            note: auth_flow.note.clone(),
            message: Some(reason),
            updated: crate::nodes::now(),
        };

        let Some(node) = target.node.as_ref() else {
            let reason = if target.upgrade_only {
                "Node requires upgrade on the Node channel; run the CLI login command directly on the host"
            } else if target.paused {
                "Node is paused; run the CLI login command directly on the host or resume Node"
            } else {
                "Node is offline on the Node channel; run the CLI login command directly on the host"
            };
            self.record_audit(
                Some(&target.id),
                Some(actor),
                "node.harness_login_cli_fallback",
                &format!("harness={harness} os={os} reason=not_connected"),
            );
            return Ok(fallback_view(reason.into()));
        };

        let caps = caps.ok_or_else(|| {
            NodeOpError::Offline(format!("Node '{}' failed capability probe", target.name))
        })?;
        let exec_allowed = caps.capacity.execs > 0;
        if !exec_allowed || !caps.supports_harness_login() || !auth_flow.supports_device_flow() {
            let reason = if !exec_allowed {
                "exec_allowed=false on this Node; run the CLI sign-in command directly on that host"
            } else if !caps.supports_harness_login() {
                "Node version does not advertise harness-login-v1; run the CLI sign-in command directly on that host"
            } else {
                "This harness requires interactive CLI sign-in on the host (no headless Device Flow)"
            };
            self.record_audit(
                Some(&target.id),
                Some(actor),
                "node.harness_login_cli_fallback",
                &format!(
                    "harness={harness} os={os} exec_allowed={exec_allowed} supports_rpc={} device_flow={}",
                    caps.supports_harness_login(),
                    auth_flow.supports_device_flow()
                ),
            );
            return Ok(fallback_view(reason.into()));
        }

        let op_id = OperationId::new(format!("login_{}", uuid::Uuid::new_v4().simple()))
            .map_err(|e| NodeOpError::Internal(e.to_string()))?;
        match tokio::time::timeout(
            RPC_TIMEOUT,
            node.start_harness_login(StartHarnessLogin {
                harness: harness.to_string(),
                operation: op_id,
            }),
        )
        .await
        {
            Ok(Ok(state)) => {
                self.record_audit(
                    Some(&target.id),
                    Some(actor),
                    "node.harness_login_start",
                    &format!(
                        "harness={harness} op={} phase={:?}",
                        state.operation, state.phase
                    ),
                );
                if state.phase == HarnessLoginPhase::Succeeded {
                    self.invalidate_inventory(&target.id);
                }
                Ok(login_state_to_view(&target.id, state))
            }
            Ok(Err(e)) if matches!(e.code, Code::Unsupported | Code::Forbidden) => {
                self.record_audit(
                    Some(&target.id),
                    Some(actor),
                    "node.harness_login_cli_fallback",
                    &format!("harness={harness} os={os} node_refused={:?}", e.code),
                );
                Ok(fallback_view(e.safe_detail))
            }
            Ok(Err(e)) => Err(NodeOpError::from_node_error(e)),
            Err(_) => Err(NodeOpError::Offline(
                "Node harness login start timed out".into(),
            )),
        }
    }

    pub async fn harness_login_status(
        &self,
        actor: &str,
        node_id: &str,
        harness: &str,
        operation: &str,
    ) -> Result<HarnessLoginView, NodeOpError> {
        let t0 = Instant::now();
        let res = async {
            let op = OperationId::new(operation.to_string())
                .map_err(|e| NodeOpError::Invalid(format!("invalid operation id: {e}")))?;
            let target = self.resolve_target(actor, node_id).await?;
            let node = target.require_ready()?;
            let state = tokio::time::timeout(RPC_TIMEOUT, node.harness_login_status(op))
                .await
                .map_err(|_| NodeOpError::Offline("Node login status poll timed out".into()))?
                .map_err(NodeOpError::from_node_error)?;
            if !same_id(&state.harness, harness) {
                return Err(NodeOpError::Invalid(
                    "operation belongs to a different harness".into(),
                ));
            }
            if state.phase == HarnessLoginPhase::Succeeded {
                self.invalidate_inventory(&target.id);
                self.record_audit(
                    Some(&target.id),
                    Some(actor),
                    "node.harness_login_done",
                    &format!("harness={harness} op={operation}"),
                );
            }
            Ok(login_state_to_view(&target.id, state))
        }
        .await;
        observe("harness_login_status", t0, &res);
        res
    }

    pub async fn cancel_harness_login(
        &self,
        actor: &str,
        node_id: &str,
        harness: &str,
        operation: &str,
    ) -> Result<HarnessLoginView, NodeOpError> {
        let t0 = Instant::now();
        let res = async {
            let op = OperationId::new(operation.to_string())
                .map_err(|e| NodeOpError::Invalid(format!("invalid operation id: {e}")))?;
            let target = self.resolve_target(actor, node_id).await?;
            let node = target.require_ready()?;
            let state = tokio::time::timeout(RPC_TIMEOUT, node.cancel_harness_login(op))
                .await
                .map_err(|_| NodeOpError::Offline("Node login cancel timed out".into()))?
                .map_err(NodeOpError::from_node_error)?;
            if !same_id(&state.harness, harness) {
                return Err(NodeOpError::Invalid(
                    "operation belongs to a different harness".into(),
                ));
            }
            self.record_audit(
                Some(&target.id),
                Some(actor),
                "node.harness_login_cancel",
                &format!("harness={harness} op={operation}"),
            );
            Ok(login_state_to_view(&target.id, state))
        }
        .await;
        observe("harness_login_cancel", t0, &res);
        res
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
        let target = self.resolve_target(actor, node_id).await?;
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
            );
            return Err(NodeOpError::ExecDisabled(format!(
                "Node '{}' has exec_allowed=false in host policy.json",
                target.name
            )));
        }
        let action_name = if is_install { "install" } else { "upgrade" };
        if !approved && self.workspace_approval_mode(ws)? == ApprovalMode::Ask {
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
            let decision_id = self.open_approval_decision(
                ws,
                &question,
                None,
                action,
                &target.id,
                actor,
                &format!("op={action_name} harness={harness}"),
            )?;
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
                        "No cached upgradable components found for '{harness}' on Node '{}'; started a fresh update check on the Node",
                        target.name
                    )));
                }
                return Err(NodeOpError::Conflict(format!(
                    "Harness update check for '{harness}' on Node '{}' is still running; retry shortly",
                    target.name
                )));
            }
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
        self.invalidate_inventory(&target.id);
        let what = if is_install {
            "node.harness_install"
        } else {
            "node.harness_upgrade"
        };
        let detail = format!(
            "harness={harness} state={:?} op={}",
            receipt.state.state_name(),
            receipt.operation
        );
        self.record_audit(Some(&target.id), Some(actor), what, &detail);
        Ok(NodeMaintainOutcome::Completed {
            node: target.id,
            harness: harness.to_string(),
            action: action_name.to_string(),
            outcome: receipt.state.state_name().to_string(),
            detail,
        })
    }

    pub async fn maintenance_log(
        &self,
        actor: &str,
        node_id: &str,
        before_id: Option<i64>,
        limit: Option<u32>,
    ) -> Result<NodeMaintenanceResponse, NodeOpError> {
        let t0 = Instant::now();
        let res = async {
            let target = self.resolve_target(actor, node_id).await?;
            let page_limit = limit
                .unwrap_or(DEFAULT_MAINTENANCE_LIMIT)
                .clamp(1, MAX_MAINTENANCE_LIMIT);
            let store = self.store.clone();
            let nid = target.id.clone();
            let rows = tokio::task::spawn_blocking(move || {
                store.read(|r| node_directory::list_audit(r, Some(&nid), before_id, page_limit))
            })
            .await
            .map_err(|e| NodeOpError::Internal(e.to_string()))?
            .map_err(|e| NodeOpError::Internal(e.to_string()))?;
            let next_before_id = (rows.len() as u32 == page_limit)
                .then(|| rows.last().map(|r| r.id))
                .flatten();
            let records = rows
                .into_iter()
                .map(|r| NodeMaintenanceRecord {
                    id: r.id,
                    at: r.at,
                    node_id: r.node_id,
                    actor: r.actor,
                    what: r.what,
                    safe_detail: r.safe_detail,
                })
                .collect();
            Ok(NodeMaintenanceResponse {
                node: target.id,
                records,
                next_before_id,
            })
        }
        .await;
        observe("maintenance_log", t0, &res);
        res
    }

    fn workspace_approval_mode(&self, ws: &str) -> Result<ApprovalMode, NodeOpError> {
        let policy = self
            .store
            .read(|r| steve_store::approval::policy(r, ws))
            .map_err(|e| NodeOpError::Internal(e.to_string()))?;
        Ok(policy.mode)
    }

    #[allow(clippy::too_many_arguments)]
    fn open_approval_decision(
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
            .unwrap()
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
            options: Some(vec!["approve".to_string(), "deny".to_string()]),
            requested_by: "steve".to_string(),
            source: None,
            wait: None,
        };
        let opened = self.store.write::<_, StoreError>(|tx| {
            let d = DecisionRows(tx).open(&new_decision)?;
            nodes::audit(
                tx,
                Some(node_id),
                Some(actor),
                "node.action_requested",
                Some(&sanitize_audit_detail(&format!(
                    "decision={} {audit_detail}",
                    d.id
                ))),
                crate::nodes::now(),
            )?;
            Ok(d)
        });
        match opened {
            Ok(d) => Ok(d.id),
            Err(e) => {
                self.pending.lock().unwrap().remove(&subject_id);
                Err(NodeOpError::Internal(e.to_string()))
            }
        }
    }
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
            "approve" => true,
            "deny" => false,
            _ => return Err(ModulesApiError::invalid("choice")),
        };
        let Some(action) = self.0.pending.lock().unwrap().remove(&d.subject_id) else {
            return Ok(DecisionOutcome::Expired(json!({ "expired": true })));
        };
        let node_id = match &action {
            PendingNodeAction::Exec { node_id, .. }
            | PendingNodeAction::HarnessInstall { node_id, .. }
            | PendingNodeAction::HarnessUpgrade { node_id, .. } => node_id.as_str(),
        };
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
        res["node"] = json!(node_id);
        if approved {
            let _ = self.0.action_tx.send(ApprovedAction {
                decision_id: d.id.clone(),
                action,
            });
        }
        Ok(res.into())
    }

    fn before_undo(&self, _: &mut W<'_>, _: &Decision) -> ModulesApiResult<()> {
        Err(ModulesApiError::rule(steve_i18n::t!(
            "hub.node_action.not_undoable"
        )))
    }

    fn expire(&self, tx: &mut W<'_>, d: &Decision) -> ModulesApiResult<()> {
        if let Some(action) = self.0.pending.lock().unwrap().remove(&d.subject_id) {
            let node_id = match &action {
                PendingNodeAction::Exec { node_id, .. }
                | PendingNodeAction::HarnessInstall { node_id, .. }
                | PendingNodeAction::HarnessUpgrade { node_id, .. } => node_id.as_str(),
            };
            nodes::audit(
                tx,
                Some(node_id),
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
        let result_json = match item.action {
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
        let _ = svc
            .store
            .decisions()
            .set_result(&item.decision_id, &result_json);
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

fn login_state_to_view(node_id: &str, state: HarnessLoginState) -> HarnessLoginView {
    let status = match state.phase {
        HarnessLoginPhase::Pending => HarnessLoginStatusKind::Pending,
        HarnessLoginPhase::WaitingUser => HarnessLoginStatusKind::WaitingUser,
        HarnessLoginPhase::Succeeded => HarnessLoginStatusKind::Succeeded,
        HarnessLoginPhase::Failed => HarnessLoginStatusKind::Failed,
        HarnessLoginPhase::Cancelled => HarnessLoginStatusKind::Cancelled,
    };
    HarnessLoginView {
        node: node_id.to_string(),
        harness: state.harness,
        mode: HarnessLoginMode::DeviceFlow,
        status,
        operation: Some(state.operation.as_str().to_string()),
        verification_url: state.verification_url,
        user_code: state.user_code,
        cli_command: None,
        note: None,
        message: state.message,
        updated: state.updated.0,
    }
}

fn parse_host_os(raw_host: &str) -> Option<String> {
    let v: Value = serde_json::from_str(raw_host).ok()?;
    v.get("os")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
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
            if let Some(found) = roots.iter().find(|r| {
                let disp = r.display.trim_end_matches('/');
                !disp.is_empty()
                    && spec
                        .strip_prefix(disp)
                        .is_some_and(|rest| rest.starts_with('/'))
            }) {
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
    sanitize_audit_detail(&out)
}

pub(crate) fn sanitize_audit_detail(raw: &str) -> String {
    let flat: String = raw
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let mut redacted_tokens = Vec::new();
    for tok in flat.split(' ') {
        if let Some((k, _)) = tok.split_once('=') {
            let kl = k.to_ascii_lowercase();
            if kl.contains("token")
                || kl.contains("secret")
                || kl.contains("password")
                || kl.contains("apikey")
                || kl.contains("api_key")
            {
                redacted_tokens.push(format!("{k}=[REDACTED]"));
                continue;
            }
        }
        if tok.starts_with("sk-")
            || tok.starts_with("ghp_")
            || tok.starts_with("xoxb-")
            || tok.starts_with("AKIA")
        {
            redacted_tokens.push("[REDACTED]".to_string());
        } else {
            redacted_tokens.push(tok.to_string());
        }
    }
    let joined = redacted_tokens.join(" ");
    joined.chars().take(MAX_AUDIT_DETAIL_CHARS).collect()
}

pub(crate) async fn audit_install_outcome(
    store: Store,
    node_id: &str,
    actor: &str,
    what: &str,
    detail: &str,
) {
    let nid = node_id.to_string();
    let act = actor.to_string();
    let what_s = what.to_string();
    let safe = sanitize_audit_detail(detail);
    let _ = tokio::task::spawn_blocking(move || {
        store.write::<_, StoreError>(|tx| {
            nodes::audit(
                tx,
                Some(&nid),
                Some(&act),
                &what_s,
                Some(&safe),
                crate::nodes::now(),
            )
        })
    })
    .await;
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
    use steve_store::{Store, node_directory};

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
                        latest: Some("2.0.0".into()),
                        checked: None,
                        reason: None,
                    }],
                    can_upgrade: true,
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
        async fn start_harness_login(
            &self,
            req: StartHarnessLogin,
        ) -> ApiResult<HarnessLoginState> {
            self.0.start_harness_login(req).await
        }
        async fn harness_login_status(
            &self,
            operation: OperationId,
        ) -> ApiResult<HarnessLoginState> {
            self.0.harness_login_status(operation).await
        }
        async fn cancel_harness_login(
            &self,
            operation: OperationId,
        ) -> ApiResult<HarnessLoginState> {
            self.0.cancel_harness_login(operation).await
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
                steve_store::approval::set(tx, steve_store::WS, owner_id, policy.revision, mode)
            })
            .unwrap();
    }

    #[tokio::test]
    async fn node_ops_reads_exec_policies_login_install_and_audit() {
        let fake = FakeNode::new("local");
        fake.set_roots(vec![RootInfo {
            id: RootId::new("work").unwrap(),
            display: "~/work".into(),
            access: RootAccess::ReadWrite,
        }]);
        fake.put_file("work", "repo/README.md", b"# Hello Node\n");
        let (_dir, store, ops, worker, owner_id, guest_id) = setup_service(&fake);

        // Non-owner is refused on local read/audit.
        let denied = ops.list_roots(&guest_id, "local").await.unwrap_err();
        assert!(matches!(denied, NodeOpError::Forbidden(_)));

        // Direct read_roots / list_dir / read_file work over Node channel and audit.
        let roots = ops.list_roots(&owner_id, "local").await.unwrap();
        assert_eq!(roots.len(), 1);
        let listed = ops
            .list_dir(&owner_id, "local", Some("work"), Some("repo"), None)
            .await
            .unwrap();
        let NodeDirResult::Listed { entries, .. } = listed;
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].path.as_str(), "repo/README.md");
        let file = ops
            .read_file(
                &owner_id,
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

        // With exec_allowed=false, codex login cleanly falls back to CLI command (never SSH).
        let cli_fb = ops
            .start_harness_login(&owner_id, steve_store::WS, "local", "codex")
            .await
            .unwrap();
        assert_eq!(cli_fb.mode, HarnessLoginMode::CliCommand);
        assert_eq!(cli_fb.status, HarnessLoginStatusKind::CliFallback);
        assert_eq!(
            cli_fb.cli_command.as_deref(),
            Some("codex login --device-auth")
        );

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

        // Enable both features -> readonly exec runs immediately with SANDBOX_FS_READONLY.
        fake.set_features(vec![
            FEATURE_EXEC_READONLY_SANDBOX.into(),
            FEATURE_HARNESS_LOGIN.into(),
        ]);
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

        // Mutating exec in Ask mode opens a decision card and waits until owner approves.
        let pending = ops
            .exec(
                &owner_id,
                steve_store::WS,
                "local",
                None,
                "echo TOKEN=secret_xyz && touch x",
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
        let caller = Caller {
            ws: steve_store::WS.into(),
            me: owner_id.clone(),
        };
        store
            .write::<_, steve_modules::ApiError>(|tx| {
                let cx = DecisionCx {
                    ws: &caller.ws,
                    actor: &caller.me,
                    choice: "approve",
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

        for _ in 0..40 {
            if fake.exec_requests().len() == 2 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert_eq!(fake.exec_requests().len(), 2);
        assert_eq!(
            fake.exec_requests()[1].policy.sandbox,
            SandboxRequirement::None
        );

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

        // Device Flow login + status + cancel over Node channel.
        let login_view = ops
            .start_harness_login(&owner_id, steve_store::WS, "local", "codex")
            .await
            .unwrap();
        assert_eq!(login_view.mode, HarnessLoginMode::DeviceFlow);
        assert_eq!(login_view.status, HarnessLoginStatusKind::WaitingUser);
        let login_op = login_view.operation.clone().unwrap();
        let polled = ops
            .harness_login_status(&owner_id, "local", "codex", &login_op)
            .await
            .unwrap();
        assert_eq!(polled.user_code.as_deref(), Some("ABCD-1234"));
        let cancelled = ops
            .cancel_harness_login(&owner_id, "local", "codex", &login_op)
            .await
            .unwrap();
        assert_eq!(cancelled.status, HarnessLoginStatusKind::Cancelled);

        // CLI-only harness cleanly falls back to OS CLI login command.
        let cli_only = ops
            .start_harness_login(&owner_id, steve_store::WS, "local", "claude-code")
            .await
            .unwrap();
        assert_eq!(cli_only.mode, HarnessLoginMode::CliCommand);
        assert_eq!(cli_only.cli_command.as_deref(), Some("claude auth login"));

        // Harness install/upgrade honor Ask (card + deny audit) and Auto (direct execution).
        set_ws_mode(&store, &owner_id, ApprovalMode::Ask);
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
                    choice: "deny",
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

        set_ws_mode(&store, &owner_id, ApprovalMode::Auto);
        let upgrade_ok = ops
            .upgrade_harness(&owner_id, steve_store::WS, "local", "codex", false)
            .await
            .unwrap();
        assert!(matches!(
            upgrade_ok,
            NodeMaintainOutcome::Completed {
                action,
                harness,
                ..
            } if action == "upgrade" && harness == "codex"
        ));

        // Sanitized maintenance log captures operations, denies, upgrades, and redacts TOKEN=.
        let maint = ops
            .maintenance_log(&owner_id, "local", None, Some(50))
            .await
            .unwrap();
        assert!(!maint.records.is_empty());
        assert!(maint.records.iter().any(|r| r.what == "node.action_denied"));
        assert!(
            maint
                .records
                .iter()
                .any(|r| r.what == "node.harness_upgrade")
        );
        assert!(maint.records.iter().all(|r| {
            !r.safe_detail
                .as_deref()
                .unwrap_or("")
                .contains("secret_xyz")
        }));
        let direct_rows = store
            .read(|r| node_directory::list_audit(r, Some("local"), None, 50))
            .unwrap();
        assert_eq!(direct_rows.len(), maint.records.len());

        worker.stop();
    }
}
