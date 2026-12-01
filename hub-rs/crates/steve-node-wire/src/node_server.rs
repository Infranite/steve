//! The Node's side of the Hub→Node methods: each request decoded into its port argument and handed
//! to the Node (a `LocalNode`, or a fake in tests). The generation check happened in [`Conn`]:
//! a request of a stale connection never gets here.
//!
//! [`Conn`]: crate::Conn

use std::sync::Arc;

use async_trait::async_trait;
use serde_json::Value;
use steve_node_api::*;

use crate::conn::{Handler, from_value as de, to_value as en, unsupported};
use crate::methods::*;

pub struct NodeServer<N: Node + ?Sized> {
    node: Arc<N>,
    /// True only for the colocated `--local-node` transport; remote Nodes refuse colocated-only
    /// host (`path_check`), disk-housekeeping, and stdio-MCP RPCs before decoding or dispatching.
    allow_host_ops: bool,
    /// Returns true when the Node allows owner-authorized project directory browsing, inspection, root
    /// registration/revocation, setup, and `RemoteGit` workspaces (`host.browse_dir`,
    /// `host.describe_dir`, `host.register_root`, `host.unregister_root`, `host.project_setup_*`),
    /// evaluated dynamically on every call for colocated `--local-node` and remote Nodes honoring
    /// live `policy.json` `exec` hot-reload.
    allow_project_ops: Arc<dyn Fn() -> bool + Send + Sync>,
}

impl<N: Node + ?Sized> NodeServer<N> {
    /// Server for a remote paired Node with `exec` disabled: refuses all host, project, disk, and MCP RPCs.
    pub fn new(node: Arc<N>) -> Arc<Self> {
        Arc::new(NodeServer {
            node,
            allow_host_ops: false,
            allow_project_ops: Arc::new(|| false),
        })
    }

    /// Server for a remote paired Node with `exec` enabled: allows owner project ops while still
    /// refusing colocated-only `path_check`, disk-housekeeping, and stdio-MCP RPCs.
    pub fn with_project_ops(node: Arc<N>) -> Arc<Self> {
        Arc::new(NodeServer {
            node,
            allow_host_ops: false,
            allow_project_ops: Arc::new(|| true),
        })
    }

    /// Server for a remote paired Node whose `project_ops` authorization follows a dynamic gate
    /// (for example `LocalNode::allows_project_ops()` across live `policy.json` hot-reloads).
    pub fn with_project_ops_gate<F>(node: Arc<N>, gate: F) -> Arc<Self>
    where
        F: Fn() -> bool + Send + Sync + 'static,
    {
        Arc::new(NodeServer {
            node,
            allow_host_ops: false,
            allow_project_ops: Arc::new(gate),
        })
    }

    /// Server for the Hub's colocated `--local-node`: allows host/disk/MCP and project RPCs to
    /// reach the Node (which still enforces its own opt-in, ceiling, and sandbox checks).
    pub fn colocated(node: Arc<N>) -> Arc<Self> {
        Arc::new(NodeServer {
            node,
            allow_host_ops: true,
            allow_project_ops: Arc::new(|| true),
        })
    }

    fn require_host_ops(&self, method: &str) -> ApiResult<()> {
        if self.allow_host_ops {
            return Ok(());
        }
        metrics::counter!(
            "steve_security_refusals_total",
            "boundary" => "node_server",
            "method" => method.to_owned()
        )
        .increment(1);
        Err(Error::new(
            Code::Forbidden,
            "host operations are disabled on remote nodes",
        ))
    }

    fn require_project_ops(&self, method: &str) -> ApiResult<()> {
        if self.allow_host_ops || (self.allow_project_ops)() {
            return Ok(());
        }
        metrics::counter!(
            "steve_security_refusals_total",
            "boundary" => "node_server",
            "method" => method.to_owned()
        )
        .increment(1);
        Err(Error::new(
            Code::Forbidden,
            "project operations require exec permission on this node",
        ))
    }
}

#[async_trait]
impl<N: Node + ?Sized + 'static> Handler for NodeServer<N> {
    async fn handle_upgrade(&self, method: &str, p: Value) -> upgrade_v1::Result<Value> {
        crate::upgrade::serve_node(&*self.node, method, p).await
    }

    async fn handle(&self, method: &str, p: Value) -> ApiResult<Value> {
        let n = &self.node;
        match method {
            SESSION_OPEN => en(&n.open_session(de(p)?).await?),
            SESSION_CONFIGURE => en(&n.configure_session(de(p)?).await?),
            TURN_START => en(&n.start_turn(de(p)?).await?),
            SESSION_INSPECT => en(&n.session(de(p)?).await?),
            SESSION_RELEASE => en(&n.release_session(de(p)?).await?),
            SESSION_CANCEL_SUBTASK => en(&n.cancel_subtask(de(p)?).await?),
            JOB_START => en(&n.start_job(de(p)?).await?),
            OP_INSPECT => en(&n.operation(de(p)?).await?),
            EXEC_CANCEL => en(&n.cancel(de(p)?).await?),
            EXEC_ABANDON => en(&n.abandon(de(p)?).await?),
            EXEC_RECOVER => en(&n.recover(de(p)?).await?),
            PERMISSION_RESOLVE => en(&n.resolve_permission(de(p)?).await?),
            NODE_SNAPSHOT => en(&n.snapshot(de(p)?).await?),
            NODE_STREAMS => en(&n.streams().await?),
            EVENTS_REPLAY => {
                let a: ReplayArgs = de(p)?;
                en(&n.replay(a.from, a.max_bytes).await?)
            }
            EVENTS_ACK => en(&n.acknowledge(de(p)?).await?),
            WORKSPACE_PREPARE => en(&n.prepare_workspace(de(p)?).await?),
            WORKSPACE_INSPECT => en(&n.workspace(de(p)?).await?),
            WORKSPACE_TIDY => en(&n.tidy_workspace(de(p)?).await?),
            GIT_INSPECT => en(&n.git_facts(de(p)?).await?),
            GIT_APPLY => en(&n.git_apply(de(p)?).await?),
            EXEC_START => en(&n.exec(de(p)?).await?),
            FS_LIST => {
                let a: ListDirArgs = de(p)?;
                en(&n.list_dir(a.path, a.page).await?)
            }
            FS_LIST_ROOT => {
                let a: ListRootArgs = de(p)?;
                en(&n.list_root(a.at, a.page).await?)
            }
            FS_READ => en(&n.read_file(de(p)?).await?),
            EXECUTION_DELIVERY_READ => en(&n.read_execution_delivery(de(p)?).await?),
            DELIVERY_READ => en(&n.read_delivery(de(p)?).await?),
            ARTIFACT_READ => en(&n.read_artifact(de(p)?).await?),
            TREE_SCAN => en(&n.scan(de(p)?).await?),
            SCAN_PAGE => {
                let a: PagesArgs = de(p)?;
                en(&n.scan_page(a.operation, a.page).await?)
            }
            HOST_BROWSE_DIR => {
                self.require_project_ops(method)?;
                en(&n.browse_dir(de(p)?).await?)
            }
            HOST_DESCRIBE_DIR => {
                self.require_project_ops(method)?;
                en(&n.describe_dir(de(p)?).await?)
            }
            HOST_REGISTER_ROOT => {
                self.require_project_ops(method)?;
                en(&n.register_root(de(p)?).await?)
            }
            HOST_UNREGISTER_ROOT => {
                self.require_project_ops(method)?;
                en(&n.unregister_root(de(p)?).await?)
            }
            HOST_PATH_CHECK => {
                self.require_host_ops(method)?;
                en(&n.path_check(de(p)?).await?)
            }
            HOST_PROJECT_SETUP_PREVIEW => {
                self.require_project_ops(method)?;
                en(&n.project_setup_preview(de(p)?).await?)
            }
            HOST_PROJECT_SETUP_START => {
                self.require_project_ops(method)?;
                en(&n.project_setup_start(de(p)?).await?)
            }
            HOST_PROJECT_SETUP_STATUS => {
                self.require_project_ops(method)?;
                en(&n.project_setup_status(de(p)?).await?)
            }
            WORKSPACE_DISK_INSPECT => {
                self.require_host_ops(method)?;
                en(&n.disk_inspect(de(p)?).await?)
            }
            WORKSPACE_DISK_RECLAIM => {
                self.require_host_ops(method)?;
                en(&n.disk_reclaim(de(p)?).await?)
            }
            MCP_STDIO_LIST => {
                self.require_host_ops(method)?;
                en(&n.mcp_stdio_list(de(p)?).await?)
            }
            MCP_STDIO_CALL => {
                self.require_host_ops(method)?;
                en(&n.mcp_stdio_call(de(p)?).await?)
            }
            MCP_STDIO_SWEEP => {
                self.require_host_ops(method)?;
                en(&n.mcp_stdio_sweep(de(p)?).await?)
            }
            HARNESS_PROBE => {
                let a: ProbeArgs = de(p)?;
                en(&n.probe(a.fresh).await?)
            }
            HARNESS_INSTALL => en(&n.install_harness(de(p)?).await?),
            HARNESS_UPDATES => {
                let a: ProbeArgs = de(p)?;
                en(&n.harness_updates(a.fresh).await?)
            }
            HARNESS_UPGRADE => en(&n.upgrade_harness(de(p)?).await?),
            HISTORY_LIST => en(&n.history(de(p)?).await?),
            HISTORY_IMPORT => en(&n.import_history(de(p)?).await?),
            IMPORT_PAGE => {
                let a: PagesArgs = de(p)?;
                en(&n.import_page(a.operation, a.page).await?)
            }
            HISTORY_LOCATE => en(&n.locate(de(p)?).await?),
            HISTORY_RESUME_PROBE => en(&n.resume_probe(de(p)?).await?),
            NODE_VITALS => en(&n.vitals().await?),
            NODE_HOST => en(&n.host().await?),
            NODE_SESSION_CAPACITY => en(&n.set_session_capacity(de(p)?).await?),
            // Security invariant: only proposal/cancel cross the wire; host approval/set stay local.
            NODE_POLICY_REQUEST => en(&n.request_policy_change(de(p)?).await?),
            NODE_POLICY_CANCEL => en(&n.cancel_policy_change(de(p)?).await?),
            NODE_REMOVE => en(&n.remove_begin(de(p)?).await?),
            NODE_REMOVE_COMMIT => en(&n.remove_commit(de(p)?).await?),
            NODE_REMOVE_STATUS => en(&n.remove_status(de(p)?).await?),
            other => Err(unsupported(other)),
        }
    }
}
