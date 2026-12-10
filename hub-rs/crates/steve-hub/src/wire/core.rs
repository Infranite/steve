//! steve-core and the Nodes wired together:
//! - [`HubHost`]: what the Nodes' coordinators report to ([`NodeDomain`](super::node_runtime::NodeDomain)):
//!   turn ends, workspace facts and permission requests go to the core.
//! - [`RoutedRuntime`]: steve-core's [`AgentRuntime`](steve_core::AgentRuntime) over the Nodes. There is no
//!   in-process runner any more (B7): a session no Node takes is refused, never run on the Hub.
//! - [`CoreDomain`]: the HTTP layer's [`Domain`] over [`Core`]. The core's mutating calls are synchronous (and
//!   may run git under its lock), so they run on the blocking pool.
//! - [`CoreMcp`]: steve-mcp's backend, the Steve tools → `core.tool_*`.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use async_trait::async_trait;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use steve_core::{Core, CoreError, ItemAction, SendNow, SupplementMode};
use steve_store::Store;

use crate::error::{BResult, BackendError};
use crate::wire::store::Obj;

/// Input for creating an item from the HTTP or A2A boundary.
#[derive(Debug, Clone, PartialEq)]
pub struct CreateItem {
    pub ws: String,
    pub goal: String,
    pub title: String,
    pub bot: Option<String>,
    pub team: Option<String>,
    pub node: Option<String>,
    pub node_tags: Vec<String>,
    pub required_specialties: Vec<String>,
    pub deps: Vec<String>,
    /// `None` → the bot's default project; `Some(None)` → explicitly no project.
    pub project: Option<Option<String>>,
    pub tag_ids: Vec<String>,
    pub source: (String, steve_types::ItemSourceKind),
    /// `start` or `propose`.
    pub mode: String,
    pub actor: String,
    pub opening: Option<String>,
    /// True when `title` fell back deterministically rather than coming from clean title generation.
    pub title_fallback: bool,
}

/// A tag the router proposes creating.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewTag {
    pub name: String,
    pub cat: String,
    pub description: String,
}

/// Router result validated against the workspace.
#[derive(Debug, Clone, PartialEq)]
pub struct Route {
    pub kind: String,
    pub title: String,
    pub title_fallback: bool,
    pub project: Option<String>,
    pub explicit_no_project: bool,
    pub tag_ids: Vec<String>,
    pub new_tags: Vec<NewTag>,
    pub relations: Vec<steve_core::gateway::RouteRelation>,
    pub reply: String,
}

/// Model tier of one-off gateway calls.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tier {
    Fast,
    Smart,
}

#[derive(serde::Serialize)]
pub struct BotNodeCandidates {
    pub bindings: Vec<String>,
    pub unavailable_bindings: usize,
    pub candidates: Vec<BotNodeCandidate>,
}

#[derive(serde::Serialize)]
pub struct DispatchNodesResponse {
    pub nodes: Vec<steve_types::DispatchNodeSummary>,
    pub tags: Vec<String>,
}

#[derive(serde::Serialize)]
pub struct BotNodeCandidate {
    pub id: String,
    pub name: Option<String>,
    pub state: BotNodeState,
    pub reason: Option<steve_types::PlacementRejection>,
    pub checked_at: Option<i64>,
    pub stale: bool,
    pub provider_verified: bool,
}

#[derive(PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum BotNodeState {
    Candidate,
    Pending,
    Unavailable,
}

fn handoff_error_text(error: steve_core::HandoffError) -> String {
    match error {
        steve_core::HandoffError::NoEligibleSession => {
            steve_i18n::t!("hub.handoff.no_eligible_session")
        }
        steve_core::HandoffError::ReadonlySession => {
            steve_i18n::t!("hub.handoff.readonly_session")
        }
        steve_core::HandoffError::SessionNotBoundToItem => {
            steve_i18n::t!("hub.handoff.session_not_bound_to_item")
        }
        steve_core::HandoffError::AutoBotSwitchForbidden => {
            steve_i18n::t!("hub.handoff.auto_bot_switch_forbidden")
        }
        steve_core::HandoffError::MainBotDefaultOwnerOnly => {
            steve_i18n::t!("hub.bot.main_model_owner_only")
        }
    }
}

fn cerr(e: CoreError) -> BackendError {
    match e {
        // a module's refusal keeps its status (`409 邮件已经发出，不能撤回`); its internal errors stay generic
        CoreError::Module(e) => BackendError {
            status: e.status(),
            message: match e {
                steve_modules::ApiError::Internal(m) => {
                    tracing::error!("module: {m}");
                    steve_i18n::t!("hub.error.generic")
                }
                e => e.to_string(),
            },
        },
        CoreError::Status(status, message) => BackendError { status, message },
        CoreError::MaintainerWorkflowRequired => BackendError {
            status: 403,
            message: steve_i18n::t!("hub.release.maintainer_workflow_required"),
        },
        CoreError::DelegatedRedLineBlocked { rule_code, reason } => BackendError {
            status: 400,
            message: format!("delegated approval red-line blocked ({rule_code}): {reason}"),
        },
        CoreError::Handoff(error) => BackendError {
            status: error.http_status(),
            message: handoff_error_text(error),
        },
        CoreError::Contract(e) => BackendError {
            status: e.code.http_status(),
            message: e.to_string(),
        },
        CoreError::Placement(blocked) => BackendError {
            status: 409,
            message: super::bot_dispatch::text(blocked.reason),
        },
        CoreError::OfferPlacement {
            offer_title,
            blocked,
            ..
        } => BackendError {
            status: 409,
            message: steve_i18n::t!(
                "hub.dispatch.offer_blocked",
                title = offer_title,
                reason = super::bot_dispatch::text(blocked.reason)
            ),
        },
        // the store refused a write that contradicts the lifecycle: the user's conflict, not a crash
        CoreError::Store(steve_store::StoreError::Conflict(message)) => BackendError {
            status: 409,
            message,
        },
        CoreError::Store(steve_store::StoreError::TypedConflict(c)) => BackendError {
            status: 409,
            message: super::store::conflict_shown(&c),
        },
        CoreError::Store(steve_store::StoreError::InvalidItemSource(error)) => BackendError {
            status: 400,
            message: error.to_string(),
        },
        CoreError::DepCycle | CoreError::Store(steve_store::StoreError::DepCycle) => BackendError {
            status: 400,
            message: CoreError::DepCycle.to_string(),
        },
        CoreError::NoNodeAvailable(message) => BackendError {
            status: 503,
            message,
        },
        CoreError::Gateway(steve_core::gateway::GatewayError::LocalNodeUpdating)
        | CoreError::Route(steve_core::gateway::RouteError::ModelCall(
            steve_core::gateway::GatewayError::LocalNodeUpdating,
        )) => BackendError {
            status: 503,
            message: steve_i18n::t!("hub.node.local_updating"),
        },
        CoreError::Gateway(steve_core::gateway::GatewayError::HarnessUnavailable(u)) => {
            tracing::error!("gateway harness unavailable: {u:?}");
            let (_, message) = steve_core::gateway::describe_harness_unavailable(&u);
            BackendError {
                status: 503,
                message,
            }
        }
        CoreError::Route(e) => {
            tracing::error!("route failed: {e}");
            let message = match &e {
                steve_core::gateway::RouteError::ModelCall(
                    steve_core::gateway::GatewayError::HarnessUnavailable(_)
                    | steve_core::gateway::GatewayError::Timeout(_)
                    | steve_core::gateway::GatewayError::Startup(_),
                ) => steve_core::gateway::describe_route_error(&e, false).1,
                _ => steve_i18n::t!("hub.route.failed"),
            };
            BackendError {
                status: 503,
                message,
            }
        }
        e => BackendError::msg(e.to_string()),
    }
}

fn handoff_outcome_json(out: steve_core::HandoffOutcome) -> Value {
    let mut body = json!({ "session": out.session.id });
    if let Some(updated) = out.bot_default_updated {
        body["bot_default_updated"] = serde_json::to_value(updated).unwrap_or(Value::Null);
    }
    if let Some(skipped) = out.bot_default_skipped {
        body["bot_default_skipped"] = serde_json::to_value(skipped).unwrap_or(Value::Null);
    }
    body
}

fn map_handoff_core_error(error: CoreError) -> crate::error::ApiError {
    match error {
        CoreError::Placement(blocked) => crate::error::ApiError::Placement {
            blocked,
            proposal: None,
            offer_id: None,
            offer_title: None,
        },
        CoreError::OfferPlacement {
            offer_id,
            offer_title,
            blocked,
        } => crate::error::ApiError::Placement {
            blocked,
            proposal: None,
            offer_id: Some(offer_id),
            offer_title: Some(offer_title),
        },
        other => cerr(other).into(),
    }
}

/// A thread action's result and whether it had been handled before.
fn handled(h: steve_core::thread::Handled) -> BResult<(Obj, bool)> {
    let already = h.already;
    Ok((to_obj(h)?, already))
}

fn to_obj<T: Serialize>(x: T) -> BResult<Obj> {
    match serde_json::to_value(x).map_err(|e| BackendError::msg(e.to_string()))? {
        Value::Object(o) => Ok(o),
        other => Err(BackendError::msg(format!(
            "expected an object, got {other}"
        ))),
    }
}

fn from_json<T: DeserializeOwned>(v: Value) -> BResult<T> {
    serde_json::from_value(v).map_err(|e| BackendError::msg(e.to_string()))
}

/// Runs a synchronous core call on the blocking pool, in the request's language and context.
async fn blocking<T: Send + 'static>(
    f: impl FnOnce() -> Result<T, CoreError> + Send + 'static,
) -> BResult<T> {
    tokio::task::spawn_blocking(crate::metrics::carry(steve_i18n::carry(f)))
        .await
        .map_err(|e| BackendError::msg(format!("task failed: {e}")))?
        .map_err(cerr)
}

/// A synchronous call that may block (git, SQLite) from inside an async task, without stalling the runtime.
fn block_here<T>(f: impl FnOnce() -> T) -> T {
    match tokio::runtime::Handle::try_current() {
        Ok(h) if h.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => {
            tokio::task::block_in_place(f)
        }
        _ => f(),
    }
}

// ── the Hub side of the Nodes ──

/// What the Nodes' coordinators need from the Hub: the store, and the core for turn ends and
/// workspace facts (set once the core exists, since the core needs the runtime first).
pub struct HubHost {
    pub store: Store,
    pub data_dir: PathBuf,
    pub core: OnceLock<Core>,
    pub approval: super::approval::ApprovalModes,
    /// Schedules count session costs against their budget (`on_session_cost` after every cost update).
    pub flow: OnceLock<std::sync::Arc<steve_flow::FlowCx>>,
    /// This Hub's own Node, if enabled.
    pub local_node: OnceLock<std::sync::Arc<dyn super::host_node::HostNode>>,
}

impl HubHost {
    /// The harness mode this session is meant to start with.
    pub fn perm_mode(&self, session_id: &str) -> Option<String> {
        self.approval
            .desired(&self.store, session_id)
            .inspect_err(|error| tracing::error!(session_id, %error, "read approval policy"))
            .ok()
            .flatten()
            .map(|d| super::node_runtime::mode_str(d.mode).to_owned())
    }
}

/// Turn ends of Node sessions reach the core the same way the ACP runner's do.
impl super::node_runtime::NodeDomain for HubHost {
    fn approval(&self, session: &str) -> steve_store::Result<Option<super::approval::Desired>> {
        self.approval.desired(&self.store, session)
    }

    fn workspace_changed(&self, fact: super::node_runtime::WorkspaceFact) {
        use super::node_runtime::WorkspaceFact;
        let Some(core) = self.core.get().cloned() else {
            return;
        };
        if let WorkspaceFact::Tidied {
            item,
            removed,
            note,
        } = fact
        {
            match tokio::runtime::Handle::try_current() {
                Ok(h) => {
                    h.spawn(async move {
                        if let Err(e) = core
                            .workspace_tidied_async(&item, removed, note.as_deref())
                            .await
                        {
                            tracing::error!("workspace fact: {e}");
                        }
                    });
                }
                Err(_) => {
                    std::thread::spawn(move || {
                        if let Err(e) = core.workspace_tidied(&item, removed, note.as_deref()) {
                            tracing::error!("workspace fact: {e}");
                        }
                    });
                }
            }
            return;
        }
        // where a worktree the local Node made is on this machine (a remote Node's never is)
        let dir = match &fact {
            WorkspaceFact::Prepared { view, .. } if view.branch.is_some() => {
                match self.local_node.get().and_then(|n| n.local_dir(view)) {
                    Some(d) => Some(d.path),
                    None => return,
                }
            }
            WorkspaceFact::Prepared { .. } => return,
            _ => None,
        };
        let run = move || {
            let r = match fact {
                WorkspaceFact::Prepared { session, view } => {
                    let path = dir.unwrap_or_default();
                    core.workspace_ready(&session, &path.to_string_lossy(), view.branch.as_deref())
                }
                WorkspaceFact::PrepareFailed { session, error } => {
                    let detail = error
                        .as_ref()
                        .map(super::node_runtime::said)
                        .unwrap_or_default();
                    if error
                        .as_ref()
                        .is_some_and(super::node_runtime::workspace_binding_conflict)
                    {
                        core.workspace_binding_failed(&session, &detail)
                    } else {
                        let failure = match error.as_ref() {
                            Some(e) if e.code == steve_node_api::Code::Exhausted => {
                                steve_core::WorkspaceFailure::DiskLow
                            }
                            Some(e)
                                if e.reason.as_ref().is_some_and(|r| {
                                    r.is(steve_node_api::NodeReason::DirectoryMissing)
                                }) =>
                            {
                                steve_core::WorkspaceFailure::DirMissing(&e.safe_detail)
                            }
                            _ => steve_core::WorkspaceFailure::Other(&detail),
                        };
                        core.workspace_failed(&session, failure)
                    }
                }
                WorkspaceFact::Tidied { .. } => unreachable!("handled above"),
            };
            if let Err(e) = r {
                tracing::error!("workspace fact: {e}");
            }
        };
        match tokio::runtime::Handle::try_current() {
            Ok(h) => {
                h.spawn_blocking(run);
            }
            Err(_) => {
                std::thread::spawn(run);
            }
        }
    }
    fn attempt_started(
        &self,
        session: &str,
        _attempt: &str,
        _ordinal: i64,
        _user_seq: Option<i64>,
        _at: i64,
    ) {
        // the coordinator set the session running: a “它停下了” card of its item no longer
        // applies
        if let Some(core) = self.core.get().cloned()
            && let Ok(h) = tokio::runtime::Handle::try_current()
        {
            let sid = session.to_string();
            h.spawn_blocking(move || {
                if let Err(e) = core.expire_stall(&sid) {
                    tracing::error!("expire stall {sid}: {e}");
                }
            });
        }
    }
    fn cost_changed(&self, session: &str) {
        if let Some(flow) = self.flow.get().cloned()
            && let Ok(h) = tokio::runtime::Handle::try_current()
        {
            let sid = session.to_string();
            h.spawn(async move { steve_flow::on_session_cost(&flow, &sid).await });
        }
    }
    fn turn_ended(
        &self,
        session: &str,
        attempt: Option<&str>,
        stop_reason: &str,
        error: Option<String>,
    ) {
        let Some(core) = self.core.get() else { return };
        let t = steve_core::TurnEnd {
            session_id: session.into(),
            attempt: attempt.map(String::from),
            stop_reason: stop_reason.into(),
            error,
        };
        if let Err(e) = block_here(|| core.on_turn_end(t)) {
            tracing::error!("turn end: {e}");
        }
    }
}

/// Each session runs on one backend, fixed when it is bound: the ones bound to a Node go to that
/// Node's coordinator (`runtime_sessions.node_id`: the local Node, or a paired remote Node through
/// the fleet). A session bound to no Node runs nowhere (the Hub never runs a harness itself): a
/// new one no Node takes is refused ([`steve_core::AgentRuntime::refusal`]). Holds and counts
/// cover every Node.
pub struct RoutedRuntime {
    /// The colocated local Node's coordinator.
    pub node: Option<Arc<super::node_runtime::NodeRuntime>>,
    /// The remote Nodes' coordinators (enabled by default).
    pub fleet: Option<Arc<crate::nodes::NodeFleet>>,
    /// Where bindings are read.
    pub store: steve_store::Store,
    /// A binding starts in the mode the session is meant to have ([`HubHost::perm_mode`]), and in
    /// a directory the local Node takes.
    pub host: Arc<HubHost>,
    /// The local Node's roots, built again before a session is bound to it.
    pub workspaces: Arc<super::workspaces::Workspaces>,
    /// Steve's worktrees directory, where the local Node makes the items' worktrees (set with the
    /// local Node; unset, the core makes them).
    pub worktrees: Option<std::path::PathBuf>,
    pub dispatch_harnesses: Option<Arc<crate::harnesses::HubHarnesses>>,
}

/// Whether boot recovery leaves `session` to the Node it is bound to (enabled here or not: a
/// Node's reconcile settles its attempts, a parked session waits for its Node): only when its
/// binding was read; on a read error the core's recovery says the cut turn is not continued.
fn bound_for_recovery(store: &steve_store::Store, session: &str) -> bool {
    super::node_runtime::bound_strict(store, session).unwrap_or_else(|e| {
        tracing::warn!(
            session,
            "binding unreadable at recovery: {e}; its cut turn is not continued"
        );
        false
    })
}

/// Which backend a session goes to.
enum Backend {
    Node(Arc<super::node_runtime::NodeRuntime>),
    /// Bound to a Node that is unavailable here: its
    /// messages wait in the queue and nothing else happens.
    Parked,
    /// Bound to no Node: nothing runs it ([`RoutedRuntime::refused`]).
    Unbound,
}

/// The Node `session` is bound to. A read error counts as bound to an unknown Node: never hand
/// it to another backend.
fn node_of(store: &steve_store::Store, session: &str) -> Option<String> {
    node_of_strict(store, session).unwrap_or_else(|e| {
        tracing::error!("binding of {session}: {e}");
        Some(String::new())
    })
}

/// [`node_of`], with a read error as an error.
fn node_of_strict(
    store: &steve_store::Store,
    session: &str,
) -> Result<Option<String>, steve_store::StoreError> {
    store.read(|r| Ok(steve_store::node_sessions::principal_state(r, session)?.map(|row| row.node)))
}

impl RoutedRuntime {
    fn route(&self, session_id: &str) -> Backend {
        // A proven unbound session holds no process; cancellation can retire it. An unreadable
        // binding still parks through node_of.
        self.route_to(node_of(&self.store, session_id))
    }

    /// [`Self::route`], with an unreadable binding as an error.
    fn route_strict(&self, session_id: &str) -> Result<Backend, steve_store::StoreError> {
        Ok(self.route_to(node_of_strict(&self.store, session_id)?))
    }

    fn check_session_gate(&self, session_id: &str) -> steve_core::Result<()> {
        if let Some(blocker) = self
            .store
            .read(|c| steve_store::item_gate::session_blocker(c, session_id))?
        {
            return Err(CoreError::Msg(super::item_gate_reason(blocker)));
        }
        Ok(())
    }

    fn stop_with_mode(
        &self,
        turn: &steve_core::Running,
        mode: steve_node_api::CancelMode,
    ) -> steve_core::Result<steve_core::Stop> {
        match self.route(&turn.session) {
            Backend::Node(n) => Ok(
                if n.cancel_attempt_with_mode(&turn.session, &turn.attempt, mode)? {
                    steve_core::Stop::Requested
                } else {
                    steve_core::Stop::NotRunning
                },
            ),
            Backend::Parked | Backend::Unbound => Ok(steve_core::Stop::NotRunning),
        }
    }

    fn route_to(&self, node: Option<String>) -> Backend {
        let Some(node) = node else {
            return Backend::Unbound;
        };
        if let Some(n) = &self.node
            && n.node_id().as_str() == node
        {
            return Backend::Node(n.clone());
        }
        if node == "local" {
            return Backend::Parked;
        }
        match (&self.fleet, steve_node_api::NodeId::new(node)) {
            (Some(f), Ok(id)) => f.start(&id).map_or(Backend::Parked, Backend::Node),
            _ => Backend::Parked,
        }
    }

    pub(crate) fn sync_approval(&self, session: &str) -> steve_store::Result<()> {
        if let Some(node) = self.node_for(session) {
            node.sync_approval(session)?;
        }
        Ok(())
    }

    fn node_for(&self, session_id: &str) -> Option<Arc<super::node_runtime::NodeRuntime>> {
        match self.route(session_id) {
            Backend::Node(n) => Some(n),
            _ => None,
        }
    }

    /// The harness mode `session_id` is meant to start in.
    pub(super) fn perm_mode(&self, session_id: &str) -> Option<String> {
        self.host.perm_mode(session_id)
    }
}

/// Why the local Node cannot take a session, as text in the current language.
/// `None`: maybe only for now (a row unreadable, gone or ended).
pub(super) fn unbound_why(u: super::node_binding::Unbound) -> Option<String> {
    use super::node_binding::Unbound;
    Some(match u {
        Unbound::Unreadable | Unbound::Missing | Unbound::Ended => return None,
        Unbound::ReadOnly => steve_i18n::t!("hub.node.unbound.read_only"),
        Unbound::NotHere => steve_i18n::t!("hub.node.unbound.not_here"),
        Unbound::NoItem => steve_i18n::t!("hub.node.unbound.no_item"),
        Unbound::Archived => steve_i18n::t!("hub.node.unbound.archived"),
        Unbound::Bot => steve_i18n::t!("hub.node.unbound.bot"),
        Unbound::Mode(m) => steve_i18n::t!("hub.node.unbound.mode", mode = m),
        Unbound::OutsideRoots => steve_i18n::t!("hub.node.unbound.outside_roots"),
    })
}

impl RoutedRuntime {
    /// The binding `session_id` gets on the local Node, planned only (nothing bound or written).
    fn local_binding(&self, session_id: &str) -> Option<super::node_runtime::Binding> {
        self.local_plan(session_id).ok()
    }

    /// [`Self::local_binding`], saying why there is none.
    pub(super) fn local_plan(
        &self,
        session_id: &str,
    ) -> Result<super::node_runtime::Binding, super::node_binding::Unbound> {
        // a project added a moment ago is a root before its first session is prepared
        if let Err(e) = self.workspaces.refresh_roots() {
            tracing::error!("local Node roots before binding {session_id}: {e}");
        }
        let perm = self.perm_mode(session_id);
        let local = self.host.local_node.get();
        let allows = |at: &steve_node_api::RootPath| local.is_some_and(|l| l.allows(at));
        super::node_binding::plan(
            &self.store,
            session_id,
            perm.as_deref(),
            &allows,
            self.worktrees.as_deref(),
        )
    }

    /// Why nothing runs `session_id` (bound to no Node), in the current language.
    fn refused(&self, session_id: &str) -> String {
        if let Some(why) = self.dispatch_refusal(session_id) {
            return why;
        }
        let why = match &self.node {
            None => steve_i18n::t!("hub.node.unbound.diagnostic"),
            Some(n) if n.is_stopped() => steve_i18n::t!("hub.node.unbound.stopped"),
            Some(_) => match self.check_session_gate(session_id) {
                Err(e) => e.to_string(),
                Ok(()) => match self.local_plan(session_id) {
                    Err(u) => unbound_why(u)
                        .unwrap_or_else(|| steve_i18n::t!("hub.node.unbound.unreadable")),
                    Ok(_) => steve_i18n::t!("hub.node.unbound.bind_failed"),
                },
            },
        };
        steve_i18n::t!("hub.node.refused", why = why)
    }
    /// Asynchronously probes a single session's colocated working directory outside Core's lock
    /// so [`steve_core::AgentRuntime::cwd_usable`] reads a fresh cached value without blocking.
    pub async fn prefetch_cwd_usable(&self, session_id: &str) {
        let cwd = match self.store.sessions().get(session_id) {
            Ok(Some(s)) if !s.cwd.is_empty() => s.cwd,
            _ => return,
        };
        if let Some(node) = node_of(&self.store, session_id).filter(|n| !n.is_empty())
            && node != super::local_service::NODE_ID
        {
            return;
        }
        if self
            .node_for(session_id)
            .is_some_and(|n| n.pending_workspace_prepare(session_id).unwrap_or(false))
        {
            return;
        }
        let _ = self.workspaces.probe_cwd_usable(&cwd).await;
    }

    /// Asynchronously probes working directories of all sessions that currently have queued
    /// messages, outside Core's lock, before `flush_queued` runs inside a Core transaction.
    pub async fn prefetch_queued_cwds(&self) {
        let sids = match self
            .store
            .read(|r| steve_store::session_repo::with_queued_input(r))
        {
            Ok(s) => s,
            Err(_) => return,
        };
        let mut seen = std::collections::HashSet::new();
        for sid in sids {
            let cwd = match self.store.sessions().get(&sid) {
                Ok(Some(s)) if s.status != "ended" && !s.cwd.is_empty() => s.cwd,
                _ => continue,
            };
            if let Some(node) = node_of(&self.store, &sid).filter(|n| !n.is_empty())
                && node != super::local_service::NODE_ID
            {
                continue;
            }
            if self
                .node_for(&sid)
                .is_some_and(|n| n.pending_workspace_prepare(&sid).unwrap_or(false))
            {
                continue;
            }
            if seen.insert(cwd.clone()) {
                let _ = self.workspaces.probe_cwd_usable(&cwd).await;
            }
        }
    }
}

impl steve_core::AgentRuntime for RoutedRuntime {
    fn inspect_remote_nodes(
        &self,
        workspace: &str,
    ) -> steve_core::Result<Vec<steve_core::runtime::RemoteNodeSnapshot>> {
        Ok(super::research_mcp::inspect_remote_nodes(
            &self.store,
            self.fleet.as_deref(),
            self.dispatch_harnesses.as_deref(),
            workspace,
        )?)
    }

    fn retry_session(
        &self,
        session: &str,
        choice: &steve_node_api::HarnessChoice,
    ) -> steve_core::Result<()> {
        match self.route_strict(session)? {
            Backend::Node(n) => n.retry_open(session, choice).map_err(Into::into),
            _ => Err(CoreError::Msg(
                "目标 Node 当前不可用，请连接后重试。".into(),
            )),
        }
    }
    fn assess_placement_node(
        &self,
        workspace: &str,
        project: Option<&steve_store::Project>,
        node: &str,
        choice: &steve_node_api::HarnessChoice,
        mode: &str,
    ) -> steve_core::Result<Option<steve_types::PlacementRejection>> {
        self.assess_node(workspace, project, node, choice, mode)
    }
    fn can_execute_project_on_node(
        &self,
        workspace: &str,
        project: &steve_store::Project,
        node: &str,
    ) -> steve_core::Result<bool> {
        let caps = self.node_capabilities(node);
        Ok(self.store.read(|r| {
            super::bot_dispatch::can_execute_project_binding(
                r,
                workspace,
                &project.id,
                project.archived,
                &project.workspace_id,
                project.remote_url.as_deref(),
                node,
                caps.as_ref(),
                true,
            )
        })?)
    }
    fn node_load(&self, node: &str) -> steve_core::Result<steve_core::runtime::NodeLoadSnapshot> {
        self.node_load_snapshot(node)
    }
    fn can_run(&self, item_id: &str, bot_id: &str, _harness: &str) -> steve_core::Result<()> {
        self.check_dispatch(item_id, bot_id)
    }
    fn can_run_choice(
        &self,
        item_id: &str,
        bot_id: &str,
        choice: &steve_node_api::HarnessChoice,
    ) -> steve_core::Result<()> {
        self.check_dispatch_choice(item_id, bot_id, Some(choice))
    }
    fn can_run_scope_choice(
        &self,
        ws: &str,
        bot_id: &str,
        choice: &steve_node_api::HarnessChoice,
    ) -> steve_core::Result<()> {
        self.check_scope_dispatch_choice(ws, bot_id, Some(choice))
    }
    fn propose_bot(
        &self,
        req: &steve_core::CreateItem,
        blocked: &steve_types::PlacementBlocked,
    ) -> steve_core::Result<Option<steve_types::BotProposal>> {
        Ok(RoutedRuntime::propose_bot(self, req, blocked)?)
    }
    fn confirm_bot_proposal(
        &self,
        ws: &str,
        actor: &str,
        id: &str,
        edit: steve_types::ConfirmBotProposal,
    ) -> steve_core::Result<String> {
        RoutedRuntime::confirm_bot_proposal(self, ws, actor, id, edit).map_err(|err| match err {
            crate::error::ApiError::Json(code, msg) | crate::error::ApiError::Text(code, msg) => {
                CoreError::Status(code, msg)
            }
            other => CoreError::Msg(other.to_string()),
        })
    }
    fn makes_worktrees(&self) -> bool {
        (self.node.is_some() && self.worktrees.is_some()) || self.fleet.is_some()
    }
    fn would_make_workspace(&self, session_id: &str) -> bool {
        self.makes_worktrees()
            && self.local_binding(session_id).is_some_and(|b| {
                matches!(
                    b.prepare,
                    steve_node_api::PrepareKind::Worktree { .. }
                        | steve_node_api::PrepareKind::RemoteGit { .. }
                )
            })
    }
    fn makes_workspace(&self, session_id: &str) -> bool {
        let Some(n) = self.node_for(session_id) else {
            return false;
        };
        n.makes_workspace(session_id).unwrap_or_else(|e| {
            tracing::error!("workspace of {session_id}: {e}");
            false
        })
    }
    fn tidy(&self, session_id: &str, keep_branch: bool) -> steve_core::Result<bool> {
        let Some(n) = self.node_for(session_id) else {
            return Ok(false);
        };
        Ok(n.tidy_session_workspace(session_id, keep_branch)?)
    }
    /// A new session of an item is placed on its Bot's execution Nodes ([`Self::bind_dispatch`]);
    /// a session of no item (forked or imported) on the local Node when its binding can be
    /// planned. Otherwise it is bound nowhere, and [`Self::refusal`] says why. `after` (a
    /// predecessor's release on its way): it opens only once that is done.
    fn created(&self, session_id: &str, after: Option<&str>) {
        self.created_with_placement(session_id, after, None, None);
    }
    fn created_with_placement(
        &self,
        session_id: &str,
        after: Option<&str>,
        explanation: Option<&steve_types::PlacementExplanation>,
        system_context: Option<&str>,
    ) {
        if let Err(e) = self.check_session_gate(session_id) {
            tracing::warn!(session_id, "session gate held before binding: {e}");
            return;
        }
        match self.bind_dispatch(session_id, after, explanation, system_context) {
            Ok(true) => return,
            // a session of no item
            Ok(false) => {}
            Err(e) => {
                tracing::warn!(
                    session_id,
                    "dispatch policy unreadable or binding failed: {e}"
                );
                return;
            }
        }
        let Some(n) = &self.node else { return };
        match self.local_binding(session_id) {
            Some(b) => {
                if let Err(e) = n.bind_after_with_context(&b, after, system_context) {
                    n.fell_back();
                    tracing::error!("bind {session_id} to the Node: {e}; refused");
                }
            }
            None => {
                n.fell_back();
                tracing::info!("{session_id}: no Node binding can be planned; refused")
            }
        }
    }
    fn refusal(&self, session_id: &str) -> Option<String> {
        match node_of_strict(&self.store, session_id) {
            Ok(Some(_)) => None,
            Ok(None) => Some(self.refused(session_id)),
            // not known: its messages park rather than run anywhere ([`node_of`])
            Err(e) => {
                tracing::error!("binding of {session_id}: {e}");
                None
            }
        }
    }
    /// A session bound to no Node (nothing took it) is refused, said in it: the Hub never runs
    /// a harness itself.
    fn prompt(
        &self,
        session_id: &str,
        text: &str,
        via: &str,
        files: &[steve_core::repo::FileRef],
    ) -> steve_core::Result<steve_core::Prompted> {
        self.check_session_gate(session_id)?;
        let n = match self.route(session_id) {
            Backend::Node(n) => Some(n),
            Backend::Parked => None,
            Backend::Unbound => {
                let why = self.refused(session_id);
                if let Err(e) = self.store.events().add(
                    session_id,
                    "system",
                    json!({ "text": why, "refused": true }),
                ) {
                    tracing::error!("refusal of {session_id}: {e}");
                }
                return Err(CoreError::Msg(why));
            }
        };
        let files: Vec<steve_store::FileRef> = files
            .iter()
            .map(|f| steve_store::FileRef {
                id: f.id.clone(),
                name: f.name.clone(),
                mime: f.mime.clone(),
                size: f.size,
            })
            .collect();
        let Some(n) = n else {
            return super::node_runtime::park(
                &self.store,
                session_id,
                text,
                via,
                &files,
                steve_store::now(),
            )
            .map(|()| steve_core::Prompted::Queued)
            .map_err(|e| CoreError::Msg(e.to_string()));
        };
        match n.prompt(session_id, text, via, &files) {
            Ok(super::node_runtime::Planned::Created) => Ok(steve_core::Prompted::Sent),
            Ok(_) => Ok(steve_core::Prompted::Queued),
            Err(e) => Err(CoreError::Msg(e.to_string())),
        }
    }
    fn stage_decision_prompt(
        &self,
        w: &mut steve_store::W<'_>,
        session_id: &str,
        text: &str,
    ) -> steve_core::Result<()> {
        if let Some(blocker) = steve_store::item_gate::session_blocker(w, session_id)? {
            return Err(CoreError::Msg(super::item_gate_reason(blocker)));
        }
        if steve_store::node_sessions::principal_state(w, session_id)?.is_none() {
            return Err(CoreError::Msg(self.refused(session_id)));
        }
        super::node_runtime::queue_in(w, session_id, text, "steve", &[], steve_store::now())?;
        Ok(())
    }
    fn running(&self, session_id: &str) -> Option<steve_core::Running> {
        match self.route(session_id) {
            Backend::Node(n) => match n.active_attempt(session_id) {
                Ok(a) => a.map(|attempt| steve_core::Running {
                    session: session_id.to_string(),
                    attempt,
                }),
                Err(e) => {
                    tracing::error!("running turn of {session_id}: {e}");
                    None
                }
            },
            Backend::Parked | Backend::Unbound => None,
        }
    }
    /// A Node session's stop goes to its coordinator, only for the attempt it names.
    fn stop(&self, turn: &steve_core::Running) -> steve_core::Result<steve_core::Stop> {
        self.stop_with_mode(turn, steve_node_api::CancelMode::Immediate)
    }
    fn stop_after_prompt(
        &self,
        turn: &steve_core::Running,
    ) -> steve_core::Result<steve_core::Stop> {
        self.stop_with_mode(turn, steve_node_api::CancelMode::AfterPrompt)
    }
    /// The user's Stop: a Node may also retire a control of the session whose outcome is unknown.
    fn user_stop(&self, session_id: &str) -> steve_core::Result<steve_core::Stop> {
        match self.route(session_id) {
            Backend::Node(n) => Ok(if n.user_stop(session_id)? {
                steve_core::Stop::Requested
            } else {
                steve_core::Stop::NotRunning
            }),
            Backend::Parked | Backend::Unbound => Ok(steve_core::Stop::NotRunning),
        }
    }
    fn is_busy(&self, session_id: &str) -> bool {
        match self.route(session_id) {
            Backend::Node(n) => n.is_busy(session_id),
            Backend::Parked => true,
            Backend::Unbound => false,
        }
    }
    /// A Node session's release is a queued command ([`steve_core::Released::Pending`]); one the
    /// business side ended during a turn is queued for when the turn is over. A parked one keeps
    /// whatever its Node holds ([`steve_core::Released::Busy`], as it counts as busy); nothing
    /// holds one bound to no Node.
    fn release(&self, session_id: &str) -> steve_core::Result<steve_core::Released> {
        use super::node_runtime::Release;
        use steve_core::Released;
        match self.route(session_id) {
            Backend::Node(n) => Ok(match n.release(session_id)? {
                Release::Gone => Released::Gone,
                Release::Pending(op) => Released::Pending(op),
                Release::Busy => Released::Busy,
            }),
            Backend::Parked => Ok(Released::Busy),
            Backend::Unbound => Ok(Released::Gone),
        }
    }
    fn answer_permission(
        &self,
        answer: steve_core::PermissionAnswer<'_>,
    ) -> steve_core::Result<steve_core::Answered> {
        use steve_core::Answered;
        let Some(sid) = super::node_runtime::decision_session(&self.store, answer.decision_id)?
        else {
            return Ok(Answered::Gone);
        };
        match self.route_strict(&sid)? {
            Backend::Node(n) => Ok(if n.answer_permission(answer)? {
                Answered::Committed
            } else {
                Answered::Gone
            }),
            Backend::Parked | Backend::Unbound => Ok(Answered::Gone),
        }
    }
    fn hold(&self, on: bool) {
        if let Some(n) = &self.node {
            n.hold(on);
        }
        if let Some(f) = &self.fleet {
            f.hold(on);
        }
    }
    fn is_holding(&self) -> bool {
        self.node.as_ref().is_some_and(|n| n.is_holding())
            || self.fleet.as_ref().is_some_and(|f| f.is_holding())
    }
    fn node_offline(&self, session_id: &str) -> Option<String> {
        let node = node_of(&self.store, session_id).filter(|n| !n.is_empty())?;
        // the Node in the Hub's own process is always there
        if self
            .node
            .as_ref()
            .is_some_and(|n| n.node_id().as_str() == node)
        {
            return None;
        }
        let id = steve_node_api::NodeId::new(node).ok()?;
        self.fleet.as_ref()?.offline(&id)
    }
    fn uncertain(&self, session_id: &str) -> bool {
        self.node_for(session_id)
            .is_some_and(|n| n.is_uncertain(session_id))
    }
    fn cwd_usable(&self, session_id: &str, cwd: &str) -> bool {
        // Only check colocated local Node paths; remote Nodes verify workspace usability on
        // open/turn without stalling the Core lock on WAN RTT (and remote-only / RemoteGit
        // sessions intentionally leave Hub-local `cwd` empty).
        if let Some(node) = node_of(&self.store, session_id).filter(|n| !n.is_empty())
            && node != super::local_service::NODE_ID
        {
            return true;
        }
        if self.node_for(session_id).is_some_and(|n| {
            n.pending_workspace_prepare(session_id).unwrap_or(false)
                || n.makes_workspace(session_id).unwrap_or(false)
        }) {
            return true;
        }
        if cwd.is_empty() {
            return false;
        }
        // Never block Core's lock/transaction on a Node RPC: read the bounded TTL cache populated
        // asynchronously by `prefetch_cwd_usable` / `prefetch_queued_cwds`, and on a cold miss
        // trigger an async background refresh while defaulting to `true`.
        if let Some(usable) = self.workspaces.cached_cwd_usable(cwd) {
            return usable;
        }
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let ws = self.workspaces.clone();
            let path = cwd.to_string();
            handle.spawn(async move {
                let _ = ws.probe_cwd_usable(&path).await;
            });
        }
        true
    }
    /// Not `route()`: its park-on-doubt suits messages (undone by a later call), but here a yes
    /// drops the session's resume intent for good, so an unreadable binding counts as unbound.
    fn recovers_itself(&self, session_id: &str) -> bool {
        bound_for_recovery(&self.store, session_id)
    }
    fn running_turns(&self) -> usize {
        self.node.as_ref().map_or(0, |n| n.running_turns())
            + self.fleet.as_ref().map_or(0, |f| f.running_turns())
    }
    /// The local Node runs in its own `steve-node --local-node` process and outlives Hub restarts
    /// and upgrades, so its running turns and open permission cards never block Hub upgrade drain.
    fn node_working(&self) -> usize {
        0
    }
    fn flush(&self, session_id: &str, lead: Option<(&str, &str)>) -> steve_core::Flushed {
        use super::node_runtime::Planned;
        if let Err(e) = self.check_session_gate(session_id) {
            tracing::warn!(session_id, "session gate held queued flush: {e}");
            return steve_core::Flushed::Held;
        }
        match self.route(session_id) {
            Backend::Node(n) => match n.flush_turn(session_id, lead) {
                Ok((Planned::Created, Some(attempt))) => {
                    steve_core::Flushed::Started(steve_core::Running {
                        session: session_id.to_string(),
                        attempt,
                    })
                }
                Ok((Planned::Created, None)) | Ok((Planned::Busy, _)) => steve_core::Flushed::Busy,
                Ok((Planned::Held, _)) => steve_core::Flushed::Held,
                Ok((Planned::Empty, _)) => steve_core::Flushed::Empty,
                Err(e) => {
                    tracing::error!("flush {session_id}: {e}");
                    steve_core::Flushed::Held
                }
            },
            // a parked session's queue waits for its Node; nothing takes an unbound one's
            Backend::Parked | Backend::Unbound => steve_core::Flushed::Held,
        }
    }
    /// Node attempts of one turn (a gateway retry) are the same turn; a store that cannot tell
    /// says they are not.
    fn same_turn(&self, a: &steve_core::Running, b: &steve_core::Running) -> bool {
        if a == b {
            return true;
        }
        match self.route(&a.session) {
            Backend::Node(n) if a.session == b.session => n
                .same_turn(&a.attempt, &b.attempt)
                .inspect_err(|e| tracing::error!("same turn {}: {e}", a.session))
                .unwrap_or(false),
            _ => false,
        }
    }
    fn mode_state(&self, session_id: &str) -> Option<steve_core::ModeState> {
        match self.route(session_id) {
            Backend::Node(n) => n
                .mode_state(session_id)
                .inspect_err(|e| tracing::error!("mode state {session_id}: {e}"))
                .ok()
                .flatten(),
            Backend::Parked | Backend::Unbound => None,
        }
    }
}

// ── the HTTP layer's Domain ──

pub struct CoreDomain {
    pub plugins: crate::plugins::Plugins,
    pub jobs: Arc<crate::jobs::Tasks>,
    pub core: Core,
    /// The harness adapters the Hub knows, kept fresh from the local Node.
    pub harnesses: Arc<crate::harnesses::HubHarnesses>,
    /// The runtime the core runs sessions on.
    pub routed: Arc<RoutedRuntime>,
    /// Remote Nodes (and the colocated service Node) linked to this Hub.
    pub nodes: Option<Arc<crate::nodes::NodeService>>,
    /// The connections' runs (long connections, pollers): stopped with the Hub.
    pub lifecycle: Option<steve_channels::lifecycle::ConnectionRuntime>,
    /// Channel service handle used on graceful shutdown to terminalize active `channel.v2` Bot
    /// live turns before closing connection lifecycles, background jobs, or plugin processes.
    pub channels: Option<steve_channels::Channels>,
    /// Set when `thread_recover` failed at boot so `ready` retries and reports failure on `/healthz`
    /// instead of aborting startup before the Hub serves or the Node reconciles.
    pub thread_recover_failed: Arc<std::sync::atomic::AtomicBool>,
}

fn refs(files: Vec<Value>) -> BResult<Vec<steve_core::repo::FileRef>> {
    files.into_iter().map(from_json).collect()
}

impl CoreDomain {
    /// Builds a lightweight domain for HTTP/SSE tests without live Nodes or plugins.
    pub fn for_test(
        cfg: &crate::config::Config,
        store: Store,
        bus: &crate::bus::Bus,
        gateway: Option<Arc<dyn steve_core::ModelGateway>>,
    ) -> Arc<Self> {
        let harnesses = crate::harnesses::HubHarnesses::of(cfg, bus.reports());
        struct NoSessions;
        impl steve_core::AgentRuntime for NoSessions {
            fn prompt(
                &self,
                _: &str,
                _: &str,
                _: &str,
                _: &[steve_core::repo::FileRef],
            ) -> steve_core::Result<steve_core::Prompted> {
                Ok(steve_core::Prompted::Sent)
            }
            fn running(&self, _: &str) -> Option<steve_core::Running> {
                None
            }
            fn stop(&self, _: &steve_core::Running) -> steve_core::Result<steve_core::Stop> {
                Ok(steve_core::Stop::NotRunning)
            }
            fn stop_after_prompt(
                &self,
                _: &steve_core::Running,
            ) -> steve_core::Result<steve_core::Stop> {
                // NoSessions never executes live turns.
                Ok(steve_core::Stop::NotRunning)
            }
            fn is_busy(&self, _: &str) -> bool {
                false
            }
            fn flush(&self, _: &str, _: Option<(&str, &str)>) -> steve_core::Flushed {
                steve_core::Flushed::Empty
            }
            fn release(&self, _: &str) -> steve_core::Result<steve_core::Released> {
                Ok(steve_core::Released::Gone)
            }
            fn answer_permission(
                &self,
                _: steve_core::PermissionAnswer<'_>,
            ) -> steve_core::Result<steve_core::Answered> {
                Ok(steve_core::Answered::Gone)
            }
            fn hold(&self, _: bool) {}
            fn is_holding(&self) -> bool {
                false
            }
            fn running_turns(&self) -> usize {
                0
            }
        }
        struct NoGateway;
        #[async_trait]
        impl steve_core::ModelGateway for NoGateway {
            async fn call(
                &self,
                _: &str,
                _: steve_core::Tier,
                _: Duration,
                _: &steve_core::gateway::ThinkTools,
            ) -> steve_core::Result<steve_core::gateway::Printed> {
                Err(CoreError::Msg("no model gateway in test".into()))
            }
        }
        let host = Arc::new(HubHost {
            store: store.clone(),
            data_dir: cfg.data_dir.clone(),
            core: OnceLock::new(),
            flow: OnceLock::new(),
            approval: Default::default(),
            local_node: OnceLock::new(),
        });
        let routed = Arc::new(RoutedRuntime {
            host,
            node: None,
            fleet: None,
            workspaces: super::workspaces::Workspaces::new(store.clone(), None, None, vec![]),
            store: store.clone(),
            worktrees: None,
            dispatch_harnesses: Some(harnesses.clone()),
        });
        let mut core_cfg = steve_core::CoreConfig::for_home(&cfg.home);
        core_cfg.data_dir = cfg.data_dir.clone();
        core_cfg.worktrees = cfg.worktrees.clone();
        let plugin_store = store.clone();
        #[cfg(unix)]
        let test_keystore: Arc<dyn steve_modules::vault::keystore::KeyStore> = Arc::new(
            steve_modules::vault::keystore::FileKeyStore::open(cfg.home.join("vault-keys"))
                .expect("test vault keystore"),
        );
        #[cfg(not(unix))]
        let test_keystore: Arc<dyn steve_modules::vault::keystore::KeyStore> = {
            struct NoKeyStore;
            impl steve_modules::vault::keystore::KeyStore for NoKeyStore {
                fn kind(&self) -> &'static str {
                    "file"
                }
                fn get(
                    &self,
                    _: &str,
                ) -> Result<
                    Option<steve_modules::vault::secret::Kek>,
                    steve_modules::vault::keystore::KeyStoreError,
                > {
                    Ok(None)
                }
                fn set(
                    &self,
                    _: &str,
                    _: &steve_modules::vault::secret::Kek,
                ) -> Result<(), steve_modules::vault::keystore::KeyStoreError> {
                    Err(steve_modules::vault::keystore::KeyStoreError::Refused(
                        "unsupported platform".into(),
                    ))
                }
                fn delete(
                    &self,
                    _: &str,
                ) -> Result<(), steve_modules::vault::keystore::KeyStoreError> {
                    Ok(())
                }
            }
            Arc::new(NoKeyStore)
        };
        let plugin_vault = steve_modules::vault::Vault::new(store.clone(), test_keystore);
        let core = Core::new(
            steve_core::repo::Db::new(store),
            Arc::new(NoSessions),
            gateway.unwrap_or_else(|| Arc::new(NoGateway)),
            core_cfg,
        );
        Arc::new(Self {
            plugins: crate::plugins::Plugins::new(
                &cfg.home,
                Some("off".into()),
                plugin_store,
                plugin_vault,
            )
            .expect("test plugins"),
            jobs: Arc::new(crate::jobs::Tasks::default()),
            core,
            harnesses,
            routed,
            nodes: None,
            lifecycle: None,
            channels: None,
            thread_recover_failed: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        })
    }

    pub async fn seed(&self) -> BResult<()> {
        let c = self.core.clone();
        blocking(move || c.seed()).await
    }
    pub async fn recover(&self) -> BResult<()> {
        let c = self.core.clone();
        let recover_failed = self.thread_recover_failed.clone();
        blocking(move || {
            // before anything resumes: turns left open were cut by the restart
            super::acp_stats::interrupt_open(c.store().store(), steve_store::now());
            c.recover()?;
            // Main-conversation recovery trouble is reported on `/healthz` (`recovery`), never a
            // reason to abort Hub startup or hold back Node reconciliation.
            if let Err(e) = c.thread_recover() {
                tracing::error!("thread recovery at boot: {e}");
                recover_failed.store(true, std::sync::atomic::Ordering::SeqCst);
                crate::recovery::failed(&e.to_string());
            }
            Ok(())
        })
        .await
    }
    pub async fn upgrade_drain(&self, action: &str) -> BResult<Obj> {
        static CONTROL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
        let _lock = CONTROL.lock().await;
        let store = self.core.store().store();
        if action == "start" {
            store
                .maintenance_set(true)
                .map_err(|e| BackendError::msg(e.to_string()))?;
            self.core
                .maintenance_hold(true)
                .map_err(|e| BackendError::msg(e.to_string()))?;
        } else if action == "cancel" {
            self.routed.prefetch_queued_cwds().await;
            store
                .maintenance_set(false)
                .map_err(|e| BackendError::msg(e.to_string()))?;
            self.core
                .maintenance_hold(false)
                .map_err(|e| BackendError::msg(e.to_string()))?;
            self.ready().await?;
        }
        // Cap per-activity request details serialized into `/internal/upgrade/drain` and the
        // upgrade journal while preserving the exact total `count`.
        const MAX_DRAIN_REQUEST_DETAILS: usize = 32;
        let active = store.maintenance();
        let (running, activity_details) = store.activities_snapshot();
        // a Node turn has no cut-and-resume: it holds the drain, also while it waits for your
        // permission answer (until it is answered or expires), and while its outcome is unknown
        let node = self.core.node_working();
        let source_release_busy = self.core.source_release_busy();
        let quiet =
            active && running.values().sum::<usize>() == 0 && node == 0 && !source_release_busy;
        let unknown = store
            .read(|r| steve_store::mail::unknown_draft_count(r))
            .map_err(|e| BackendError::msg(e.to_string()))?;
        let sealed = quiet && self.core.node_working() == 0 && store.maintenance_seal();
        let mut blockers = if node > 0 {
            self.routed
                .node
                .as_ref()
                .map_or_else(Vec::new, |n| n.working_details())
        } else {
            Vec::new()
        };
        for (kind, count) in &running {
            if *count > 0 {
                let mut entry = json!({
                    "kind": "activity",
                    "state": kind,
                    "count": count,
                    "reason": "waiting_for_activity",
                });
                let matching: Vec<_> = activity_details
                    .iter()
                    .filter(|d| d.kind == *kind && d.method.is_some() && d.route.is_some())
                    .collect();
                if !matching.is_empty() {
                    let requests: Vec<Value> = matching
                        .iter()
                        .take(MAX_DRAIN_REQUEST_DETAILS)
                        .map(|d| {
                            json!({
                                "method": d.method.as_deref(),
                                "route": d.route.as_deref(),
                                "started_at": d.started_at,
                                "age_ms": d.age_ms,
                            })
                        })
                        .collect();
                    let omitted = matching.len().saturating_sub(requests.len());
                    if let Some(obj) = entry.as_object_mut() {
                        obj.insert("requests".into(), Value::Array(requests));
                        if omitted > 0 {
                            obj.insert("omitted_requests".into(), json!(omitted));
                        }
                    }
                }
                blockers.push(entry);
            }
        }
        if source_release_busy {
            blockers.push(json!({"kind":"source_release","state":"running","reason":"waiting_for_source_release"}));
        }
        // `acp` and `adapters_stopped` stay for older upgraders: the Hub runs no adapter itself
        Ok(json!({"maintenance":active,"ready":sealed,"running":running,"acp":0,"node":node,"adapters_stopped":true,"unknown_mail":unknown,"source_release_busy":source_release_busy,"blockers":blockers}).as_object().unwrap().clone())
    }
    /// Never fails the Hub: what could not be resumed is logged and reported on `/healthz`
    /// (`recovery`), and its durable intent stays for the next boot.
    pub async fn ready(&self) -> BResult<()> {
        self.routed.prefetch_queued_cwds().await;
        let c = self.core.clone();
        let recover_failed = self.thread_recover_failed.clone();
        let r = blocking(move || {
            c.ready();
            if recover_failed.load(std::sync::atomic::Ordering::SeqCst) {
                c.thread_recover()?;
                recover_failed.store(false, std::sync::atomic::Ordering::SeqCst);
            }
            c.thread_ready()
        })
        .await;
        crate::recovery::record(&r);
        Ok(())
    }
    pub async fn shutdown(&self) {
        // Terminalize active channel.v2 Bot live turns BEFORE closing connection lifecycles,
        // background jobs, or plugin processes so live IM cards receive `turns.close(Cancelled)`
        // cleanly while drivers are still connected.
        if let Some(ch) = &self.channels {
            let closed = ch
                .live_turns()
                .shutdown_terminalize_all(ch.drivers(), Some(ch.store()), ch.now())
                .await;
            if closed > 0 {
                tracing::info!(
                    closed,
                    "terminalized active channel.v2 live turns before Hub shutdown"
                );
            }
        }
        let lifecycle = async {
            if let Some(rt) = &self.lifecycle {
                rt.shutdown().await;
            }
        };
        let (research_stopped, ()) = tokio::join!(
            self.core.shutdown_research(Duration::from_secs(5)),
            lifecycle,
        );
        if !research_stopped {
            tracing::error!("research process groups did not confirm shutdown before deadline");
        }
        // Consumers stay live while the Node and connection runtimes flush their final events.
        self.jobs.stop().await;
        self.plugins.stop_all().await;
    }
    pub fn background_tasks(&self) -> Option<Arc<crate::jobs::Tasks>> {
        Some(self.jobs.clone())
    }
    pub fn spawn_background(&self) {
        self.jobs.start("core.releases", || {
            self.core
                .clone()
                .watch_releases(Arc::new(steve_runtime::SystemClock))
        });
        self.jobs.start("core.housekeeping", || {
            self.core
                .clone()
                .run_housekeeping(Arc::new(steve_runtime::SystemClock))
        });
        self.jobs
            .start("core.workspaces", || self.core.clone().watch_workspaces());
        self.jobs
            .start("core.stalls", || self.core.clone().watch_stalls());
        self.jobs
            .start("core.dispatch", || self.core.clone().watch_dispatch());
    }

    pub async fn create_item(&self, p: CreateItem) -> Result<Obj, crate::error::ApiError> {
        let c = self.core.clone();
        let (a, b) = p.source;
        let n = steve_core::CreateItem {
            ws: p.ws,
            goal: p.goal,
            title: p.title,
            title_fallback: p.title_fallback,
            bot: p.bot,
            team: p.team,
            node: p.node,
            node_tags: p.node_tags,
            required_specialties: p.required_specialties,
            excluded_bots: vec![],
            deps: p.deps,
            project: p.project,
            branch: None,
            source: Some((a, b)),
            parent: None,
            tag_ids: p.tag_ids,
            propose: p.mode == "propose",
            proposal_prompt: None,
            proposal_draft: None,
            accept_auto: false,
            opening: p.opening,
            files: vec![],
            actor: Some(p.actor.clone()),
            requester: None,
            placement_reason: None,
            placement_why: None,
            origin: steve_core::CoreItemOrigin::Requested(steve_types::RequestedBy::Member {
                id: p.actor,
            }),
        };
        let rt = self.routed.clone();
        let result =
            tokio::task::spawn_blocking(crate::metrics::carry(steve_i18n::carry(move || {
                c.create_item(n.clone()).map_err(|error| match error {
                    CoreError::Placement(blocked) => {
                        let proposal = rt.propose_bot(&n, &blocked).unwrap_or_else(|e| {
                            tracing::warn!("Bot proposal unavailable: {e}");
                            None
                        });
                        crate::error::ApiError::Placement {
                            blocked,
                            proposal,
                            offer_id: None,
                            offer_title: None,
                        }
                    }
                    other => cerr(other).into(),
                })
            })))
            .await
            .map_err(|e| BackendError::msg(format!("task failed: {e}")))?;
        Ok(to_obj(result?)?)
    }

    pub async fn confirm_bot_proposal(
        &self,
        ws: String,
        actor: String,
        id: String,
        edit: steve_types::ConfirmBotProposal,
    ) -> Result<String, crate::error::ApiError> {
        let rt = self.routed.clone();
        tokio::task::spawn_blocking(crate::metrics::carry(steve_i18n::carry(move || {
            rt.confirm_bot_proposal(&ws, &actor, &id, edit)
        })))
        .await
        .map_err(|e| BackendError::msg(format!("task failed: {e}")))?
    }

    pub async fn disk_report(&self) -> BResult<Value> {
        let r = self.core.disk_report_async().await.map_err(cerr)?;
        serde_json::to_value(r).map_err(|e| BackendError::msg(e.to_string()))
    }
    pub async fn closed_unsubmitted_report(&self) -> BResult<Value> {
        let r = self
            .core
            .closed_unsubmitted_report_async()
            .await
            .map_err(cerr)?;
        serde_json::to_value(r).map_err(|e| BackendError::msg(e.to_string()))
    }
    pub async fn reclaim_workspaces(&self) -> BResult<Value> {
        self.reclaim_workspaces_as(steve_core::ReclaimTrigger::Manual, "system")
            .await
    }
    pub async fn reclaim_workspaces_as(
        &self,
        trigger: steve_core::ReclaimTrigger,
        actor: &str,
    ) -> BResult<Value> {
        // Keep manual/HTTP reclaim to a single bounded `disk_reclaim` RPC (the Settings page
        // immediately follows up with `GET /api/system/workspaces`, and `watch_workspaces`
        // reconciles `disk_low` alerts periodically).
        let r = self
            .core
            .reclaim_workspaces_as_async(trigger, actor, None, None, false)
            .await
            .map_err(cerr)?;
        serde_json::to_value(r).map_err(|e| BackendError::msg(e.to_string()))
    }
    pub async fn reclaim_item_artifacts(&self, id: &str, actor: &str) -> BResult<Value> {
        let r = self
            .core
            .reclaim_item_artifacts_async(id, actor)
            .await
            .map_err(cerr)?;
        serde_json::to_value(r).map_err(|e| BackendError::msg(e.to_string()))
    }
    pub async fn sync_disk_alert_decision(&self) -> BResult<()> {
        self.core
            .sync_disk_alert_decision_async()
            .await
            .map_err(cerr)
    }
    pub fn item_disk_usage(&self, id: &str) -> Option<steve_core::ItemDiskUsage> {
        self.core.item_disk_usage(id)
    }
    pub async fn route(&self, ws: &str, text: &str) -> BResult<Option<Route>> {
        self.route_for_team(ws, text, None).await
    }
    pub async fn route_for_team(
        &self,
        ws: &str,
        text: &str,
        team: Option<&str>,
    ) -> BResult<Option<Route>> {
        let r = match self
            .core
            .route_for_team(ws, text, &[], false, false, team)
            .await
        {
            Ok(r) => r,
            Err(CoreError::Route(e)) => {
                tracing::warn!(
                    ws,
                    "item naming route failed; continuing without router metadata: {e}"
                );
                return Ok(None);
            }
            Err(e) => return Err(cerr(e)),
        };
        Ok(Some(Route {
            kind: r.kind,
            title: r.title,
            title_fallback: r.title_fallback,
            project: r.project,
            explicit_no_project: r.explicit_no_project,
            tag_ids: r.tag_ids,
            new_tags: r
                .new_tags
                .into_iter()
                .map(|t| NewTag {
                    name: t.name,
                    cat: t.cat,
                    description: t.description,
                })
                .collect(),
            relations: r.relations,
            reply: r.reply,
        }))
    }
    pub async fn item_action(&self, id: &str, action: &str, actor: &str) -> BResult<Obj> {
        let a = ItemAction::parse(action)
            .ok_or_else(|| BackendError::msg(format!("unknown action {action}")))?;
        let (c, id, actor) = (self.core.clone(), id.to_string(), actor.to_string());
        to_obj(blocking(move || c.item_action(&id, a, &actor)).await?)
    }
    #[allow(clippy::too_many_arguments)]
    pub async fn lifecycle_command(
        &self,
        id: &str,
        command: &str,
        expected_cycle: i64,
        expected_revision: i64,
        reason: Option<String>,
        goal: Option<String>,
        result: Option<Value>,
        actor: &str,
    ) -> BResult<Obj> {
        if command == "finish" {
            self.core.git_before_async(id).await;
        }
        let (c, id, command, actor) = (
            self.core.clone(),
            id.to_string(),
            command.to_string(),
            actor.to_string(),
        );
        to_obj(
            blocking(move || {
                c.lifecycle_command_after_git(
                    &id,
                    &command,
                    expected_cycle,
                    expected_revision,
                    reason.as_deref(),
                    goal.as_deref(),
                    result.as_ref(),
                    &actor,
                )
            })
            .await?,
        )
    }
    pub async fn lifecycle_view(&self, id: &str) -> BResult<Option<Value>> {
        let (c, id) = (self.core.clone(), id.to_string());
        blocking(move || c.lifecycle_view(&id).map(Some)).await
    }
    pub async fn item_workflow_snapshot(
        &self,
        id: &str,
    ) -> BResult<Option<steve_core::WfRunSnapshot>> {
        let (c, id) = (self.core.clone(), id.to_string());
        blocking(move || c.item_workflow_snapshot(&id)).await
    }
    pub async fn diagnostic_snapshot(&self, id: &str) -> BResult<Value> {
        let (c, id) = (self.core.clone(), id.to_string());
        blocking(move || c.diagnostic_snapshot(&id)).await
    }
    pub async fn dependency_get(&self, id: &str) -> BResult<Value> {
        let (c, id) = (self.core.clone(), id.to_string());
        blocking(move || c.dependency_get(&id)).await
    }
    pub async fn dependency_wait(
        &self,
        id: &str,
        expected_cycle: i64,
        resume: &str,
        reason: &str,
    ) -> BResult<Value> {
        let (c, id, resume, reason) = (
            self.core.clone(),
            id.to_string(),
            resume.to_string(),
            reason.to_string(),
        );
        blocking(move || c.dependency_wait(&id, expected_cycle, &resume, &reason)).await
    }
    pub async fn backfill_closed_worktrees(&self) -> BResult<steve_core::WorktreeBackfillReport> {
        self.core
            .backfill_closed_worktrees_async()
            .await
            .map_err(cerr)
    }
    pub async fn backfill_closed_artifacts(&self) -> BResult<steve_core::ArtifactBackfillReport> {
        self.core
            .backfill_closed_artifacts_async()
            .await
            .map_err(cerr)
    }
    pub async fn lifecycle_tick(&self) -> BResult<usize> {
        let c = self.core.clone();
        blocking(move || c.lifecycle_tick()).await
    }
    pub async fn revise_goal(
        &self,
        id: &str,
        text: &str,
        actor: &str,
        preserve_untrusted: bool,
    ) -> BResult<()> {
        let (c, id, text, actor) = (
            self.core.clone(),
            id.to_string(),
            text.to_string(),
            actor.to_string(),
        );
        blocking(move || c.revise_goal_with_trust(&id, &text, &actor, preserve_untrusted)).await
    }
    pub async fn supplement(
        &self,
        id: &str,
        text: &str,
        mode: &str,
        files: Vec<Value>,
        actor: &str,
    ) -> BResult<()> {
        let m = match mode {
            "steer" => SupplementMode::Steer,
            "new" => SupplementMode::New,
            _ => SupplementMode::Auto,
        };
        let files = refs(files)?;
        let (c, id, text, actor) = (
            self.core.clone(),
            id.to_string(),
            text.to_string(),
            actor.to_string(),
        );
        blocking(move || c.supplement(&id, &text, m, &files, &actor)).await
    }
    pub async fn deliver_queued(&self, id: &str) -> BResult<()> {
        let (c, id) = (self.core.clone(), id.to_string());
        blocking(move || c.deliver_queued(&id)).await
    }
    pub async fn reassign(&self, id: &str, bot: &str, actor: &str) -> BResult<Obj> {
        let (c, id, bot, actor) = (
            self.core.clone(),
            id.to_string(),
            bot.to_string(),
            actor.to_string(),
        );
        to_obj(blocking(move || c.reassign(&id, &bot, &actor)).await?)
    }
    pub async fn handoff_item(
        &self,
        id: &str,
        target: steve_core::HandoffTarget,
        actor: &str,
    ) -> Result<Value, crate::error::ApiError> {
        let (c, id, actor) = (self.core.clone(), id.to_string(), actor.to_string());
        let result =
            tokio::task::spawn_blocking(crate::metrics::carry(steve_i18n::carry(move || {
                c.handoff_item(&id, target, &actor)
                    .map(handoff_outcome_json)
                    .map_err(map_handoff_core_error)
            })))
            .await
            .map_err(|e| BackendError::msg(format!("task failed: {e}")))?;
        result
    }
    pub async fn handoff_session(
        &self,
        session: &str,
        target: steve_core::HandoffTarget,
        actor: &str,
    ) -> Result<Value, crate::error::ApiError> {
        let (c, sid, actor) = (self.core.clone(), session.to_string(), actor.to_string());
        let result =
            tokio::task::spawn_blocking(crate::metrics::carry(steve_i18n::carry(move || {
                c.handoff_session(&sid, target, &actor)
                    .map(handoff_outcome_json)
                    .map_err(map_handoff_core_error)
            })))
            .await
            .map_err(|e| BackendError::msg(format!("task failed: {e}")))?;
        result
    }
    pub async fn add_dep(&self, id: &str, dep: &str, actor: &str) -> BResult<()> {
        let (c, id, dep, actor) = (
            self.core.clone(),
            id.to_string(),
            dep.to_string(),
            actor.to_string(),
        );
        blocking(move || c.add_dep(&id, &dep, &actor)).await
    }
    pub async fn rm_dep(&self, id: &str, dep: &str, actor: &str) -> BResult<()> {
        let (c, id, dep, actor) = (
            self.core.clone(),
            id.to_string(),
            dep.to_string(),
            actor.to_string(),
        );
        blocking(move || c.rm_dep(&id, &dep, &actor)).await
    }
    pub async fn item_relations(
        &self,
        ws: &str,
        id: &str,
    ) -> BResult<Vec<steve_types::ItemRelation>> {
        let (c, ws, id) = (self.core.clone(), ws.to_string(), id.to_string());
        blocking(move || c.item_relations(&ws, &id)).await
    }
    #[allow(clippy::too_many_arguments)]
    pub async fn add_item_relation(
        &self,
        ws: &str,
        id: &str,
        target: &str,
        kind: steve_types::ItemRelationKind,
        reason: &str,
        source: &str,
        actor: &str,
    ) -> BResult<()> {
        let (c, ws, id, target, reason, source, actor) = (
            self.core.clone(),
            ws.to_string(),
            id.to_string(),
            target.to_string(),
            reason.to_string(),
            source.to_string(),
            actor.to_string(),
        );
        blocking(move || {
            c.add_item_relation(&ws, &id, &target, kind, &reason, &source, &actor, None)
        })
        .await
    }
    pub async fn apply_item_relations(
        &self,
        ws: &str,
        id: &str,
        relations: Vec<(String, steve_types::ItemRelationKind, String, String)>,
        actor: &str,
    ) -> BResult<()> {
        let (c, ws, id, actor) = (
            self.core.clone(),
            ws.to_string(),
            id.to_string(),
            actor.to_string(),
        );
        blocking(move || {
            c.apply_item_relations(&ws, &id, &relations, &actor);
            Ok(())
        })
        .await
    }
    pub async fn remove_item_relation(
        &self,
        ws: &str,
        id: &str,
        target: &str,
        kind: steve_types::ItemRelationKind,
        direction: steve_types::ItemRelationDirection,
        actor: &str,
    ) -> BResult<()> {
        let (c, ws, id, target, actor) = (
            self.core.clone(),
            ws.to_string(),
            id.to_string(),
            target.to_string(),
            actor.to_string(),
        );
        blocking(move || c.remove_item_relation(&ws, &id, &target, kind, direction, &actor)).await
    }
    #[allow(clippy::too_many_arguments)]
    pub async fn retype_item_relation(
        &self,
        ws: &str,
        id: &str,
        target: &str,
        from_kind: steve_types::ItemRelationKind,
        to_kind: steve_types::ItemRelationKind,
        direction: steve_types::ItemRelationDirection,
        reason: Option<String>,
        actor: &str,
    ) -> BResult<()> {
        let (c, ws, id, target, actor) = (
            self.core.clone(),
            ws.to_string(),
            id.to_string(),
            target.to_string(),
            actor.to_string(),
        );
        blocking(move || {
            c.retype_item_relation(
                &ws,
                &id,
                &target,
                from_kind,
                to_kind,
                direction,
                reason.as_deref(),
                &actor,
            )
        })
        .await
    }

    pub async fn session_message(
        &self,
        session: &str,
        text: &str,
        mode: &str,
        files: Vec<Value>,
        actor: &str,
    ) -> BResult<String> {
        let files = refs(files)?;
        let interrupt = mode == "steer";
        let (c, sid, text, actor) = (
            self.core.clone(),
            session.to_string(),
            text.to_string(),
            actor.to_string(),
        );
        Ok(
            blocking(move || c.session_message(&sid, &text, interrupt, &files, &actor))
                .await?
                .as_str()
                .to_string(),
        )
    }
    pub async fn cancel(&self, session: &str) -> BResult<bool> {
        // routed: a Node session's stop goes to its coordinator
        let (c, sid) = (self.core.clone(), session.to_string());
        tokio::task::spawn_blocking(move || c.cancel_turn(&sid))
            .await
            .map_err(|e| BackendError::msg(format!("task failed: {e}")))?
            .map_err(|e| BackendError::msg(e.to_string()))
    }
    pub async fn hold_status(&self) -> BResult<Value> {
        let c = self.core.clone();
        let h = tokio::task::spawn_blocking(move || c.hold_status())
            .await
            .map_err(|e| BackendError::msg(format!("task failed: {e}")))?;
        serde_json::to_value(h).map_err(|e| BackendError::msg(e.to_string()))
    }
    pub async fn queued_edit(
        &self,
        session: &str,
        id: &str,
        text: &str,
        actor: &str,
    ) -> BResult<Obj> {
        let (c, sid, id, text, actor) = (
            self.core.clone(),
            session.to_string(),
            id.to_string(),
            text.to_string(),
            actor.to_string(),
        );
        to_obj(blocking(move || c.queued_edit(&sid, &id, &text, &actor)).await?)
    }
    pub async fn queued_remove(&self, session: &str, id: &str, actor: &str) -> BResult<Obj> {
        let (c, sid, id, actor) = (
            self.core.clone(),
            session.to_string(),
            id.to_string(),
            actor.to_string(),
        );
        to_obj(blocking(move || c.queued_remove(&sid, &id, &actor)).await?)
    }
    pub async fn queued_send_now(&self, session: &str, id: &str) -> BResult<Obj> {
        self.routed.prefetch_cwd_usable(session).await;
        let (c, sid, id) = (self.core.clone(), session.to_string(), id.to_string());
        to_obj(
            match blocking(move || c.queued_send_now(&sid, &id)).await? {
                SendNow::Interrupted => json!({ "result": "interrupted" }),
                SendNow::Sent => json!({ "result": "sent" }),
                SendNow::Waiting(reason) => json!({ "result": "waiting", "reason": reason }),
            },
        )
    }
    pub fn is_busy(&self, session: &str) -> bool {
        self.core.is_busy(session)
    }
    pub async fn end_session(&self, session: &str) -> BResult<()> {
        let (c, sid) = (self.core.clone(), session.to_string());
        blocking(move || c.end_session(&sid)).await
    }
    pub async fn continue_in_new_session(&self, session: &str, actor: &str) -> BResult<String> {
        let (c, sid, actor) = (self.core.clone(), session.to_string(), actor.to_string());
        blocking(move || c.continue_in_new_session(&sid, &actor)).await
    }
    pub async fn fork(
        &self,
        ws: &str,
        session: &str,
        seq: f64,
        goal: &str,
        as_session: bool,
        actor: &str,
    ) -> BResult<Obj> {
        // `seq <= x` on integer seqs
        let seq = if seq.is_finite() {
            seq.floor() as i64
        } else if seq > 0.0 {
            i64::MAX
        } else {
            i64::MIN
        };
        let (c, ws, sid, goal, actor) = (
            self.core.clone(),
            ws.to_string(),
            session.to_string(),
            goal.to_string(),
            actor.to_string(),
        );
        to_obj(blocking(move || c.fork(&ws, &sid, seq, &goal, as_session, &actor)).await?)
    }

    pub async fn settle_decision(
        &self,
        caller: steve_modules::Caller,
        id: String,
        revision: Option<i64>,
        command: steve_core::DecisionCommand,
    ) -> BResult<Obj> {
        if let steve_core::DecisionCommand::Resolve { ref choice, .. } = command {
            self.core
                .git_before_decision_async(
                    steve_core::DecisionGitCaller::User(&caller),
                    &id,
                    revision,
                    choice,
                )
                .await
                .map_err(cerr)?;
        }
        let core = self.core.clone();
        to_obj(
            blocking(move || core.decision_command_after_git(&caller, &id, revision, command))
                .await?,
        )
    }
    pub async fn drain(&self, token: &str, start: bool) -> BResult<Option<Obj>> {
        let (c, token) = (self.core.clone(), token.to_string());
        match blocking(move || c.drain(&token, start)).await? {
            Some(d) => Ok(Some(to_obj(
                json!({ "idle": d.idle, "running": d.running }),
            )?)),
            None => Ok(None),
        }
    }

    pub fn bot_prompt(&self, bot: &Obj, ws: &str) -> BResult<String> {
        let id = bot.get("id").and_then(Value::as_str).unwrap_or_default();
        let mut b = self
            .core
            .store()
            .store()
            .bots()
            .get(id)
            .map_err(|e| BackendError::msg(e.to_string()))?
            .ok_or_else(|| BackendError::not_found(crate::api::Noun::Bot.missing()))?;
        b.prompt = bot
            .get("prompt")
            .and_then(Value::as_str)
            .map(str::to_string);
        self.core.bot_prompt(&b, ws).map_err(cerr)
    }
    pub async fn delete_bot(
        &self,
        id: &str,
        to: &str,
        actor: &str,
        allowed_workspaces: Vec<String>,
    ) -> BResult<Obj> {
        let (c, id, to, actor) = (
            self.core.clone(),
            id.to_string(),
            to.to_string(),
            actor.to_string(),
        );
        let moved = blocking(move || c.delete_bot(&id, &to, &actor, &allowed_workspaces)).await?;
        to_obj(json!({ "moved": moved }))
    }
    pub async fn remove_bot_from_workspace(
        &self,
        ws: &str,
        id: &str,
        to: &str,
        actor: &str,
        memory: steve_core::WorkspaceBotMemoryMode,
    ) -> Result<Obj, crate::error::ApiError> {
        let (c, ws, id, to, actor) = (
            self.core.clone(),
            ws.to_string(),
            id.to_string(),
            to.to_string(),
            actor.to_string(),
        );
        tokio::task::spawn_blocking(crate::metrics::carry(steve_i18n::carry(move || {
            let out = c
                .remove_bot_from_workspace(&ws, &id, &to, &actor, memory)
                .map_err(|error| match error {
                    CoreError::Contract(e) => crate::error::ApiError::Contract(e),
                    other => cerr(other).into(),
                })?;
            let exported: Vec<Value> = out
                .exported_memories
                .iter()
                .map(|m| json!({ "text": m.text, "source": m.source, "created": m.created }))
                .collect();
            to_obj(json!({ "moved": out.moved, "memories": exported }))
                .map_err(crate::error::ApiError::from)
        })))
        .await
        .map_err(|e| BackendError::msg(format!("task failed: {e}")).into())
        .and_then(|r| r)
    }

    pub async fn say(
        &self,
        ws: &str,
        user: &str,
        text: &str,
        files: Vec<Value>,
        mentions: Vec<steve_modules::contacts::item_people::Mention>,
    ) -> BResult<()> {
        let files = refs(files)?;
        let (c, ws, user, text) = (
            self.core.clone(),
            ws.to_string(),
            user.to_string(),
            text.to_string(),
        );
        blocking(move || {
            c.say_as(&ws, Some(&user), &text, &files, &mentions)
                .map(|_| ())
        })
        .await
    }
    #[allow(clippy::too_many_arguments)]
    pub async fn say_to(
        &self,
        ws: &str,
        user: &str,
        text: &str,
        files: Vec<Value>,
        mentions: Vec<steve_modules::contacts::item_people::Mention>,
        item: Option<String>,
        reply_to: Option<String>,
        item_refs: Vec<steve_types::ThreadRef>,
        client_id: Option<String>,
    ) -> BResult<steve_core::thread::SayReceipt> {
        let files = refs(files)?;
        let (c, ws, user, text) = (
            self.core.clone(),
            ws.to_string(),
            user.to_string(),
            text.to_string(),
        );
        let to = steve_core::thread::SayTo {
            item: item.map(|i| i.trim().trim_start_matches('#').to_uppercase()),
            reply_to,
            refs: item_refs,
        };
        blocking(move || {
            c.say_to_with_key_receipt(
                &ws,
                Some(&user),
                &text,
                &files,
                &mentions,
                to,
                client_id.as_deref(),
            )
        })
        .await
    }
    pub async fn stop(&self, ws: &str) -> BResult<bool> {
        let (c, ws) = (self.core.clone(), ws.to_string());
        blocking(move || c.stop(&ws)).await
    }
    pub fn thread_active(&self, ws: &str) -> bool {
        self.core.thread_active(ws)
    }
    pub fn thread_live(&self, ws: &str) -> Option<steve_types::ThreadLiveSnapshot> {
        self.core.thread_live(ws)
    }
    pub async fn thread_queued_edit(&self, ws: &str, message: &str, text: &str) -> BResult<bool> {
        let (c, ws, m, t) = (
            self.core.clone(),
            ws.to_string(),
            message.to_string(),
            text.to_string(),
        );
        blocking(move || c.thread_queued_edit(&ws, &m, &t)).await
    }
    pub async fn thread_queued_withdraw(&self, ws: &str, message: &str) -> BResult<Option<Obj>> {
        let (c, ws, m) = (self.core.clone(), ws.to_string(), message.to_string());
        match blocking(move || c.thread_queued_withdraw(&ws, &m)).await? {
            Some((text, files)) => Ok(Some(to_obj(json!({"text": text, "files": files}))?)),
            None => Ok(None),
        }
    }
    pub async fn promote(&self, ws: &str, message: &str, by: &str) -> BResult<Obj> {
        to_obj(
            self.core
                .promote(ws, message, Some(by))
                .await
                .map_err(cerr)?,
        )
    }
    pub async fn reroute(
        &self,
        ws: &str,
        message: &str,
        to: &str,
        by: &str,
    ) -> BResult<(Obj, bool)> {
        let to = steve_core::thread::RerouteTo::parse(to).ok_or_else(|| BackendError {
            status: 400,
            message: steve_i18n::t!("hub.error.invalid", fields = "to"),
        })?;
        handled(
            self.core
                .reroute(ws, message, to, Some(by))
                .await
                .map_err(cerr)?,
        )
    }
    pub async fn thread_route_action(
        &self,
        ws: &str,
        msg_id: &str,
        item_id: &str,
        action: steve_types::ThreadRouteAction,
        by: &str,
    ) -> BResult<steve_types::ThreadRouteActionResponse> {
        let (c, ws, msg_id, item_id, by) = (
            self.core.clone(),
            ws.to_string(),
            msg_id.to_string(),
            item_id.to_string(),
            by.to_string(),
        );
        blocking(move || c.thread_route_action(&ws, &msg_id, &item_id, action, Some(&by))).await
    }
    pub async fn offer(
        &self,
        ws: &str,
        message: &str,
        action: steve_core::thread::OfferAction,
        by: &str,
    ) -> Result<(Obj, bool), crate::error::ApiError> {
        let (c, ws, m, by) = (
            self.core.clone(),
            ws.to_string(),
            message.to_string(),
            by.to_string(),
        );
        let result =
            tokio::task::spawn_blocking(crate::metrics::carry(steve_i18n::carry(move || {
                c.offer_action(&ws, &m, action, Some(&by))
                    .map_err(|error| match error {
                        CoreError::Placement(blocked) => crate::error::ApiError::Placement {
                            blocked,
                            proposal: None,
                            offer_id: None,
                            offer_title: None,
                        },
                        CoreError::OfferPlacement {
                            offer_id,
                            offer_title,
                            blocked,
                        } => crate::error::ApiError::Placement {
                            blocked,
                            proposal: None,
                            offer_id: Some(offer_id),
                            offer_title: Some(offer_title),
                        },
                        other => cerr(other).into(),
                    })
            })))
            .await
            .map_err(|e| BackendError::msg(format!("task failed: {e}")))?;
        Ok(handled(result?)?)
    }
    pub async fn a2ui_action(
        &self,
        ws: &str,
        user: &str,
        message: &str,
        action: steve_core::thread::A2uiAction,
    ) -> BResult<Obj> {
        let (c, ws, user, m) = (
            self.core.clone(),
            ws.to_string(),
            user.to_string(),
            message.to_string(),
        );
        let r = blocking(move || c.a2ui_action(&ws, Some(&user), &m, action)).await?;
        to_obj(json!(r))
    }
    pub async fn stop_run(&self, ws: &str, run: &str) -> BResult<bool> {
        let (c, ws, r) = (self.core.clone(), ws.to_string(), run.to_string());
        blocking(move || c.stop_run(&ws, &r)).await
    }
    pub async fn thread_follow(&self, ws: &str, item: &str, follow: bool) -> BResult<bool> {
        let (c, ws, i) = (self.core.clone(), ws.to_string(), item.to_string());
        blocking(move || {
            if c.store().item(&i)?.is_none_or(|x| x.workspace_id != ws) {
                return Ok(false);
            }
            Ok(c.store()
                .store()
                .write(|w| steve_store::thread::set_dispatch_follow(w, &i, follow))?)
        })
        .await
    }

    pub async fn claude_print(
        &self,
        purpose: &'static str,
        ws: &str,
        prompt: &str,
        tier: Tier,
        timeout_ms: u64,
    ) -> Result<String, crate::error::ApiError> {
        let t = match tier {
            Tier::Fast => steve_core::Tier::Fast,
            Tier::Smart => steve_core::Tier::Smart,
        };
        let p = steve_core::stats::tagged(
            purpose,
            ws,
            self.core.gateway().call(
                prompt,
                t,
                Duration::from_millis(timeout_ms),
                &steve_core::gateway::ThinkTools::None,
            ),
        )
        .await
        .map_err(|error| match error {
            CoreError::Contract(error) => crate::error::ApiError::Contract(error),
            other => crate::error::ApiError::from(cerr(other)),
        })?;
        Ok(p.text)
    }

    pub async fn harnesses(&self, fresh: bool) -> BResult<Vec<steve_core::harnesses::Harness>> {
        if fresh {
            let local = self.routed.workspaces.local_node();
            self.harnesses
                .refresh_all(local.as_deref(), self.nodes.as_deref(), true)
                .await;
        }
        Ok(self.core.models().harnesses())
    }

    pub async fn bot_nodes(&self, ws: &str, bot: &str) -> BResult<BotNodeCandidates> {
        let (rt, ws, bot) = (self.routed.clone(), ws.to_string(), bot.to_string());
        blocking(move || rt.bot_candidates(&ws, &bot)).await
    }

    pub async fn dispatch_nodes(&self, ws: &str) -> BResult<DispatchNodesResponse> {
        let (rt, ws) = (self.routed.clone(), ws.to_string());
        blocking(move || rt.dispatch_nodes(&ws)).await
    }

    pub async fn node_dispatch(
        &self,
        ws: &str,
        me: &str,
        node_id: &str,
    ) -> BResult<steve_types::devices::NodeDispatchEligibilityView> {
        let (rt, ws, me, node_id) = (
            self.routed.clone(),
            ws.to_string(),
            me.to_string(),
            node_id.to_string(),
        );
        blocking(move || rt.node_dispatch(&ws, &me, &node_id)).await
    }

    pub async fn bot_harnesses(
        &self,
        bot: Option<&str>,
    ) -> BResult<Vec<steve_core::harnesses::Harness>> {
        Ok(self.core.models().bot_harnesses(bot))
    }

    pub fn referenced_harnesses(&self, ws: &str) -> std::collections::BTreeSet<String> {
        self.core.models().referenced_harnesses(ws)
    }

    pub async fn models_view(&self, ws: &str) -> BResult<Value> {
        let (c, ws) = (self.core.clone(), ws.to_string());
        blocking(move || Ok(c.models().view(&ws))).await
    }
    pub async fn models_used(&self, ws: &str, harness: &str) -> BResult<Value> {
        let (c, ws, h) = (self.core.clone(), ws.to_string(), harness.to_string());
        blocking(move || {
            let since = steve_store::now() - 7 * 86_400_000;
            Ok(json!(c.models().used(&ws, &h, since)))
        })
        .await
    }
    pub async fn models_write_if_owner(
        &self,
        ws: &str,
        values: &Obj,
        actor: &str,
    ) -> BResult<bool> {
        let (c, ws, values, actor) = (
            self.core.clone(),
            ws.to_string(),
            values.clone(),
            actor.to_string(),
        );
        blocking(move || {
            Ok(c.models()
                .write_if_workspace_owner(&ws, &values, &actor, "settings.models")?)
        })
        .await
    }
    pub async fn models_select(
        &self,
        ws: &str,
        choice: &steve_core::models::SteveSelection,
        actor: &str,
    ) -> BResult<Value> {
        let (c, ws, choice, actor) = (
            self.core.clone(),
            ws.to_string(),
            choice.clone(),
            actor.to_string(),
        );
        blocking(move || c.models().select_steve(&ws, &choice, &actor)).await
    }
    pub async fn onboard_start(&self, ws: &str, actor: &str) -> BResult<String> {
        let (c, ws, actor) = (self.core.clone(), ws.to_string(), actor.to_string());
        blocking(move || c.onboard_start(&ws, &actor)).await
    }
    pub async fn onboard_end(&self, ws: &str, actor: &str) -> BResult<()> {
        let (c, ws, actor) = (self.core.clone(), ws.to_string(), actor.to_string());
        blocking(move || c.onboard_end(&ws, &actor, steve_core::thread::onboard::SKIPPED)).await
    }
    pub async fn config_draft(
        &self,
        ws: &str,
        actor: &str,
        target: &Obj,
        text: &str,
    ) -> BResult<Obj> {
        let t = steve_core::changes::Target {
            kind: target
                .get("kind")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            id: target.get("id").and_then(Value::as_str).map(str::to_string),
        };
        if let (Some(field), "bot", Some(id)) = (
            target.get("field").and_then(Value::as_str),
            t.kind.as_str(),
            t.id.as_deref(),
        ) {
            let base = target.get("base").and_then(Value::as_str);
            return to_obj(
                self.core
                    .draft_bot_text(ws, actor, id, field, base, text)
                    .await
                    .map_err(cerr)?,
            );
        }
        to_obj(
            self.core
                .draft(ws, t, text, Some(actor))
                .await
                .map_err(cerr)?,
        )
    }
    pub async fn config_mark(&self, ws: &str, id: &str, state: Option<&str>) -> BResult<()> {
        let (c, id, ws, state) = (
            self.core.clone(),
            id.to_string(),
            ws.to_string(),
            state.map(str::to_string),
        );
        blocking(move || {
            c.mark_proposal(&ws, &id, state.as_deref());
            Ok(())
        })
        .await
    }
}

// ── steve-mcp backend ──

/// Bounded per-`(session_id, producer)` rewrite-retry tracker that evicts the oldest entry
/// instead of clearing all active sessions once [`CARD_RETRY_TRACKER_MAX_ENTRIES`] is reached.
#[derive(Default)]
pub struct CardRetryTracker {
    next_seq: u64,
    entries: HashMap<(String, &'static str), (u64, usize)>,
}

impl CardRetryTracker {
    fn clear_key(&mut self, session_id: &str, producer: &'static str) -> usize {
        self.entries
            .remove(&(session_id.to_owned(), producer))
            .map_or(0, |(_, count)| count)
    }

    fn record_failure(&mut self, session_id: &str, producer: &'static str) -> Option<usize> {
        let key = (session_id.to_owned(), producer);
        if !self.entries.contains_key(&key)
            && self.entries.len() >= CARD_RETRY_TRACKER_MAX_ENTRIES
            && let Some(oldest) = self
                .entries
                .iter()
                .min_by_key(|(_, (seq, _))| *seq)
                .map(|(k, _)| k.clone())
        {
            self.entries.remove(&oldest);
        }
        self.next_seq = self.next_seq.wrapping_add(1);
        let seq = self.next_seq;
        let entry = self.entries.entry(key).or_insert((seq, 0));
        entry.0 = seq;
        entry.1 += 1;
        let count = entry.1;
        if count > steve_types::CARD_REWRITE_MAX_ATTEMPTS {
            self.entries.remove(&(session_id.to_owned(), producer));
            None
        } else {
            Some(count)
        }
    }
}

pub struct CoreMcp {
    pub store: Store,
    pub core: Core,
    pub home: PathBuf,
    pub public_url: String,
    pub workspaces: Arc<super::workspaces::Workspaces>,
    pub card_retries: Arc<Mutex<CardRetryTracker>>,
}

/// Upper bound on tracked `(session_id, producer)` rewrite-retry counters so abandoned sessions
/// that never send a valid retry cannot grow memory without bound.
const CARD_RETRY_TRACKER_MAX_ENTRIES: usize = 2048;

type ToolResult = Result<(), steve_mcp::ToolError>;

fn session_card_sources(s: &steve_store::Session) -> Vec<steve_types::CardSource> {
    let mut sources = Vec::new();
    if let Some(item_id) = s.item_id.as_deref().filter(|id| !id.trim().is_empty()) {
        sources.push(steve_types::CardSource {
            kind: steve_types::CardSourceKind::Item,
            label: format!("事项 {item_id}"),
            href: Some(format!("#/items/{item_id}")),
        });
    }
    sources.push(steve_types::CardSource {
        kind: steve_types::CardSourceKind::Session,
        label: "执行会话".into(),
        href: Some(format!("#/sessions/{}", s.id)),
    });
    sources
}

fn validate_card_with_retries(
    card_retries: &Mutex<CardRetryTracker>,
    session_id: &str,
    producer: &'static str,
    tool_name: &'static str,
    candidate: steve_types::DecisionCard,
) -> Result<steve_types::DecisionCard, steve_mcp::ToolError> {
    match steve_types::validate_card(&candidate, steve_types::ValidationProfile::ModelGenerated) {
        Ok(()) => {
            let prev = card_retries
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clear_key(session_id, producer);
            let outcome = if prev > 0 { "rewritten" } else { "valid" };
            metrics::counter!(
                "steve_decision_card_authoring_total",
                "producer" => producer,
                "outcome" => outcome
            )
            .increment(1);
            Ok(candidate)
        }
        Err(violations) => {
            for v in &violations {
                metrics::counter!(
                    "steve_decision_card_validation_failures_total",
                    "producer" => producer,
                    "reason" => v.code()
                )
                .increment(1);
            }
            let attempt = card_retries
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .record_failure(session_id, producer);
            if let Some(attempt) = attempt {
                let attempt_label: &'static str = match attempt {
                    1 => "1",
                    2 => "2",
                    _ => "other",
                };
                metrics::counter!(
                    "steve_decision_card_rewrites_total",
                    "producer" => producer,
                    "attempt" => attempt_label
                )
                .increment(1);
                return Err(steve_mcp::ToolError::from(format!(
                    "{tool_name} card validation failed (attempt {attempt}/{}). Rewrite and retry with compliant fields:\n{}",
                    steve_types::CARD_REWRITE_MAX_ATTEMPTS,
                    steve_types::format_violations_for_rewrite(&violations),
                )));
            }
            metrics::counter!(
                "steve_decision_card_authoring_total",
                "producer" => producer,
                "outcome" => "template_fallback"
            )
            .increment(1);
            Ok(steve_types::build_template_card(
                &steve_types::TemplateCardInput {
                    title: candidate.title,
                    impact: candidate.impact,
                    body: candidate.body,
                    sources: candidate.sources,
                    options: candidate.options,
                    terms: candidate.terms,
                    allow_free_text: candidate.allow_free_text,
                    fallback_used: true,
                },
            ))
        }
    }
}

impl CoreMcp {
    fn build_ask_card(
        s: &steve_store::Session,
        input: &steve_mcp::AskInput,
    ) -> steve_types::DecisionCard {
        let options = input
            .options
            .iter()
            .enumerate()
            .map(|(idx, opt)| {
                let id = opt
                    .id
                    .as_deref()
                    .map(str::trim)
                    .filter(|v| !v.is_empty())
                    .map(str::to_owned)
                    .unwrap_or_else(|| {
                        let label = opt.label.trim();
                        if label.is_empty() {
                            format!("opt_{idx}")
                        } else {
                            label.to_owned()
                        }
                    });
                steve_types::CardOption {
                    id,
                    label: opt.label.trim().to_owned(),
                    effect: opt.effect.trim().to_owned(),
                    recommended: opt.recommended,
                }
            })
            .collect();
        let terms = input
            .terms
            .iter()
            .map(|t| steve_types::CardTerm {
                term: t.term.trim().to_owned(),
                plain: t.plain.trim().to_owned(),
            })
            .collect();
        steve_types::DecisionCard {
            title: input.question.trim().to_owned(),
            impact: input.impact.trim().to_owned(),
            body: input.body.as_deref().unwrap_or_default().trim().to_owned(),
            sources: session_card_sources(s),
            options,
            terms,
            allow_free_text: true,
            fallback_used: false,
        }
    }

    fn build_approval_card(
        s: &steve_store::Session,
        input: &steve_mcp::ApprovalInput,
    ) -> steve_types::DecisionCard {
        let approve_label = input
            .approve_label
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("批准执行")
            .to_owned();
        let reject_label = input
            .reject_label
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("暂不执行")
            .to_owned();
        let reject_effect = input
            .reject_effect
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("拒绝这次操作，让助手改用其他安全方案")
            .to_owned();
        let terms = input
            .terms
            .iter()
            .map(|t| steve_types::CardTerm {
                term: t.term.trim().to_owned(),
                plain: t.plain.trim().to_owned(),
            })
            .collect();
        steve_types::DecisionCard {
            title: input.action.trim().to_owned(),
            impact: input.impact.trim().to_owned(),
            body: input.detail.trim().to_owned(),
            sources: session_card_sources(s),
            options: vec![
                steve_types::CardOption {
                    id: "yes".into(),
                    label: approve_label,
                    effect: input.impact.trim().to_owned(),
                    recommended: false,
                },
                steve_types::CardOption {
                    id: "no".into(),
                    label: reject_label,
                    effect: reject_effect,
                    recommended: false,
                },
            ],
            terms,
            allow_free_text: true,
            fallback_used: false,
        }
    }

    fn validate_or_fallback(
        &self,
        session_id: &str,
        producer: &'static str,
        tool_name: &'static str,
        candidate: steve_types::DecisionCard,
    ) -> Result<steve_types::DecisionCard, steve_mcp::ToolError> {
        validate_card_with_retries(
            &self.card_retries,
            session_id,
            producer,
            tool_name,
            candidate,
        )
    }
}

async fn tool(f: impl FnOnce() -> Result<(), CoreError> + Send + 'static) -> ToolResult {
    match tokio::task::spawn_blocking(f).await {
        Ok(r) => r.map_err(|e| e.to_string().into()),
        Err(e) => Err(e.to_string().into()),
    }
}

impl steve_mcp::Backend for CoreMcp {
    type Session = steve_store::Session;

    async fn deliver_file(
        &self,
        s: &steve_store::Session,
        args: steve_mcp::FileDeliveryArgs,
    ) -> Result<Value, steve_mcp::ToolError> {
        let observation =
            super::diagnostics::ToolObservation::new(&self.store, s, "steve_deliver_file");
        observation
            .run(async {
                let svc = crate::deliveries::Service::new(
                    self.store.clone(),
                    self.home.clone(),
                    self.public_url.clone(),
                );
                let d = svc
                    .receive_as(
                        s,
                        &args.path,
                        args.title.as_deref(),
                        args.entrypoint.as_deref(),
                        args.interactive.unwrap_or(false),
                        &self.workspaces,
                    )
                    .await
                    .map_err(steve_mcp::ToolError::from)?;
                let mut metadata = svc.metadata(&d, None);
                metadata
                    .as_object_mut()
                    .expect("metadata object")
                    .remove("preview");
                Ok(metadata)
            })
            .await
    }

    async fn session_by_token(&self, token: &str) -> Option<steve_store::Session> {
        let (store, token) = (self.store.clone(), token.to_string());
        tokio::task::spawn_blocking(move || store.sessions().by_token(&token).ok().flatten())
            .await
            .ok()
            .flatten()
    }
    async fn update(
        &self,
        s: &steve_store::Session,
        now: String,
        plan: Vec<steve_mcp::PlanStep>,
    ) -> ToolResult {
        let observation = super::diagnostics::ToolObservation::new(&self.store, s, "steve_update");
        let (c, s) = (self.core.clone(), s.clone());
        let plan: Vec<steve_core::runtime::PlanStep> = plan
            .into_iter()
            .map(|p| steve_core::runtime::PlanStep {
                step: p.step,
                done: p.done,
                left: false,
            })
            .collect();
        observation
            .run(tool(move || c.tool_update(&s, &now, &plan)))
            .await
    }
    async fn ask(&self, s: &steve_store::Session, input: steve_mcp::AskInput) -> ToolResult {
        let observation = super::diagnostics::ToolObservation::new(&self.store, s, "steve_ask");
        let card = match self.validate_or_fallback(
            &s.id,
            "mcp_ask",
            "steve_ask",
            Self::build_ask_card(s, &input),
        ) {
            Ok(c) => c,
            Err(err) => {
                return observation.run(async { Err(err) }).await;
            }
        };
        let health_fault_key = input.health_fault_key.clone();
        let (c, s) = (self.core.clone(), s.clone());
        observation
            .run(tool(move || {
                c.tool_ask_card(&s, card, health_fault_key.as_deref())
            }))
            .await
    }
    async fn request_approval(
        &self,
        s: &steve_store::Session,
        input: steve_mcp::ApprovalInput,
    ) -> ToolResult {
        let observation =
            super::diagnostics::ToolObservation::new(&self.store, s, "steve_request_approval");
        let card = match self.validate_or_fallback(
            &s.id,
            "mcp_approval",
            "steve_request_approval",
            Self::build_approval_card(s, &input),
        ) {
            Ok(c) => c,
            Err(err) => {
                return observation.run(async { Err(err) }).await;
            }
        };
        let health_fault_key = input.health_fault_key.clone();
        let (c, s) = (self.core.clone(), s.clone());
        observation
            .run(tool(move || {
                c.tool_request_approval_card(&s, card, health_fault_key.as_deref())
            }))
            .await
    }
    async fn deliver(
        &self,
        s: &steve_store::Session,
        summary: String,
        outputs: Vec<steve_mcp::Output>,
        checks: Vec<steve_mcp::Check>,
        unfinished: Option<Vec<String>>,
        result: Option<Value>,
    ) -> ToolResult {
        let observation = super::diagnostics::ToolObservation::new(&self.store, s, "steve_deliver");
        let svc = crate::deliveries::Service::new(
            self.store.clone(),
            self.home.clone(),
            self.public_url.clone(),
        );
        let (c, s, store, workspaces) = (
            self.core.clone(),
            s.clone(),
            self.store.clone(),
            self.workspaces.clone(),
        );
        let mut outputs: Vec<steve_core::Output> = outputs
            .into_iter()
            .map(|o| steve_core::Output {
                kind: o.kind,
                title: o.title,
                location: o.location,
                role: o.role,
            })
            .collect();
        let checks: Vec<steve_core::Check> = checks
            .into_iter()
            .map(|x| steve_core::Check {
                name: x.name,
                passed: x.passed,
                operated: x.operated,
                scope: x.scope,
            })
            .collect();
        let unfinished = unfinished.unwrap_or_default();
        observation
            .run(async move {
                // Pre-file-receive schema validation for script-workflow child items (§2.4 #2):
                // rejects missing/oversized/non-canonical/schema-violating `result` BEFORE any
                // file is received into Hub storage (zero orphan files, zero DB side effects).
                let validated_wf_child = if let Some(item_id) = s.item_id.as_deref() {
                    let store_check = store.clone();
                    let item_check = item_id.to_owned();
                    let res_check = result.clone();
                    tokio::task::spawn_blocking(move || {
                        steve_core::validate_child_result(
                            &store_check,
                            &item_check,
                            res_check.as_ref(),
                        )
                    })
                    .await
                    .map_err(|e| steve_mcp::ToolError::from(e.to_string()))?
                    .map_err(|e| steve_mcp::ToolError::from(e.to_string()))?
                    .is_some()
                } else {
                    false
                };
                if s.item_id.is_some() {
                    for output in &mut outputs {
                        if let Some(location) = output.location.as_deref()
                            && !super::output_files::summary_reference(Some(location))
                        {
                            if let Some(d) = svc
                                .reference(&s, location)
                                .map_err(steve_mcp::ToolError::from)?
                            {
                                output.location = Some(d.registered_url);
                            } else if crate::deliveries::file_location(&output.kind, location) {
                                let d = svc
                                    .receive(&s, location, Some(&output.title), None, &workspaces)
                                    .await
                                    .map_err(steve_mcp::ToolError::from)?;
                                output.location = Some(d.registered_url);
                            }
                        }
                    }
                }
                if let Some(item) = s.item_id.as_deref() {
                    c.git_before_async(item).await;
                }
                tool(move || {
                    if !validated_wf_child && let Some(item) = s.item_id.as_deref() {
                        let goal = store.items().goal(item)?;
                        for o in &mut outputs {
                            if let Some(canon) = steve_store::canonical_output_kind_alias(&o.kind) {
                                o.kind = canon.into();
                            }
                        }
                        /* the design gate confirms a file Steve holds: while a design is pending,
                         * the delivery body is always saved as one, whatever else the Bot listed (an
                         * external link, a format that does not open) */
                        let gated = match store.items().get(item)? {
                            Some(i) => steve_core::design_pending(&store, &i)?,
                            None => false,
                        };
                        let referenced = outputs
                            .iter()
                            .any(|o| super::output_files::summary_reference(o.location.as_deref()));
                        let is_text_kind = |kind: &str| {
                            matches!(
                                steve_store::canonical_output_kind(kind).as_ref(),
                                "design" | "plan" | "report" | "spec" | "analysis" | "review"
                            )
                        };
                        let text_result = outputs
                            .iter()
                            .any(|o| o.role.as_deref() != Some("record") && is_text_kind(&o.kind));
                        let report_goal = super::output_files::report_goal(&goal);
                        if gated || referenced || text_result || report_goal || summary.len() > 2000
                        {
                            let report = svc
                                .accept(&s, "交付正文", "report.md", summary.as_bytes(), None)
                                .map_err(|e| {
                                    CoreError::from(steve_store::StoreError::Conflict(e))
                                })?;
                            let location = report.registered_url;
                            for o in &mut outputs {
                                if super::output_files::summary_reference(o.location.as_deref())
                                    || (o.location.as_deref().is_none_or(|p| p.trim().is_empty())
                                        && o.role.as_deref() != Some("record")
                                        && is_text_kind(&o.kind))
                                {
                                    o.location = Some(location.clone());
                                }
                            }
                            outputs.push(steve_core::Output {
                                kind: "report".into(),
                                title: "交付正文".into(),
                                location: Some(location),
                                role: Some("result".into()),
                            });
                        }
                    }
                    c.tool_deliver_with_result_after_git(
                        &s,
                        &summary,
                        &outputs,
                        &checks,
                        &unfinished,
                        result.as_ref(),
                        validated_wf_child,
                    )
                })
                .await
            })
            .await
    }
    async fn publish(
        &self,
        s: &steve_store::Session,
        branch: String,
        summary: String,
    ) -> ToolResult {
        let observation = super::diagnostics::ToolObservation::new(&self.store, s, "steve_publish");
        let (c, s) = (self.core.clone(), s.clone());
        observation
            .run(async move {
                if let Some(item) = s.item_id.as_deref() {
                    c.git_before_async(item).await;
                }
                tool(move || c.tool_publish_after_git(&s, &branch, &summary)).await
            })
            .await
    }
}

#[cfg(test)]
mod recovery_tests {
    use steve_store::{NoPublisher, Store};

    /// A binding that cannot be read parks messages (undoable) but never makes boot recovery
    /// leave a cut turn to a backend unsaid.
    #[test]
    fn an_unreadable_binding_is_not_bound_for_recovery() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("steve.sqlite3"), NoPublisher).unwrap();
        assert!(!super::bound_for_recovery(&store, "s1"));
        steve_store::testkit::hub::mutations::remove_runtime_sessions(&store).unwrap();
        assert!(super::super::node_runtime::bound_strict(&store, "s1").is_err());
        assert!(
            super::super::node_runtime::bound(&store, "s1"),
            "messages still park on doubt"
        );
        assert!(!super::bound_for_recovery(&store, "s1"));
    }
}

#[cfg(test)]
mod routed_tests {
    use std::sync::{Arc, OnceLock};
    use steve_core::{AgentRuntime, Answered};
    use steve_store::{NoPublisher, Store};

    fn routed(dir: &std::path::Path) -> super::RoutedRuntime {
        let store = Store::open(dir.join("steve.sqlite3"), NoPublisher).unwrap();
        let host = Arc::new(super::HubHost {
            store: store.clone(),
            data_dir: dir.into(),
            core: OnceLock::new(),
            flow: OnceLock::new(),
            approval: Default::default(),
            local_node: OnceLock::new(),
        });
        super::RoutedRuntime {
            host,
            node: None,
            fleet: None,
            workspaces: super::super::workspaces::Workspaces::new(
                store.clone(),
                None,
                None,
                vec![],
            ),
            store,
            worktrees: None,
            dispatch_harnesses: None,
        }
    }

    /// The lookups that pick the backend for an answer are strict: an unreadable card or binding
    /// is an error (the card stays open), never "gone" (expired).
    #[test]
    fn an_unreadable_card_or_binding_is_not_an_expired_answer() {
        let dir = tempfile::tempdir().unwrap();
        let rt = routed(dir.path());
        steve_store::testkit::hub::session_cases::seed_open_permission(&rt.store).unwrap();
        // readable, bound to no Node: the harness that asked is gone
        assert_eq!(
            rt.answer_permission(steve_core::PermissionAnswer::resolve(
                "d1", 1, "owner", "allow", ""
            ))
            .unwrap(),
            Answered::Gone
        );
        steve_store::testkit::hub::mutations::remove_runtime_sessions(&rt.store).unwrap();
        assert!(
            rt.answer_permission(steve_core::PermissionAnswer::resolve(
                "d1", 1, "owner", "allow", ""
            ))
            .is_err(),
            "binding unreadable"
        );
        steve_store::testkit::hub::mutations::remove_decisions(&rt.store).unwrap();
        assert!(
            rt.answer_permission(steve_core::PermissionAnswer::resolve(
                "d1", 1, "owner", "allow", ""
            ))
            .is_err(),
            "card unreadable"
        );
    }

    /// The Hub's own Node in a process of its own could not link: a session bound to it is waiting
    /// for it, with the reason that Node noted in its home; once it links, it is not.
    #[tokio::test]
    async fn a_session_on_an_unlinked_node_says_why() {
        let dir = tempfile::tempdir().unwrap();
        let mut rt = routed(dir.path());
        let fleet = crate::nodes::NodeFleet::new(
            rt.store.clone(),
            dir.path().to_path_buf(),
            Some(Arc::new(super::super::node_tools::tests::Ends)),
            None,
        );
        rt.fleet = Some(fleet.clone());
        steve_store::testkit::hub::session_cases::seed_local_binding(&rt.store).unwrap();
        assert_eq!(rt.node_offline("s1").as_deref(), Some("未连接"));
        assert_eq!(rt.node_offline("unbound"), None);
        let home = dir.path().join("node");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::write(
            home.join(steve_node_wire::LINK_STATUS),
            r#"{"at":5,"error":"internal: control message hello is 69214 bytes, over the 65536 limit"}"#,
        )
        .unwrap();
        assert_eq!(
            rt.node_offline("s1").as_deref(),
            Some("internal: control message hello is 69214 bytes, over the 65536 limit")
        );
        assert_eq!(
            fleet.link_snapshot("local").link_failure.map(|f| f.at),
            Some(5)
        );
        assert_eq!(
            fleet.link_snapshot("n2").link_failure,
            None,
            "nothing reported yet"
        );
        // a remote Node's reason arrives in its handshake report, and goes once it links
        let n2 = steve_node_api::NodeId::new("n2").unwrap();
        let attempt = fleet.begin_link_attempt();
        assert!(
            fleet
                .link_failed(
                    &n2,
                    7,
                    "invalid: a welcome whose signature does not hold",
                    attempt
                )
                .is_ok()
        );
        assert_eq!(
            fleet.link_snapshot("n2").link_failure,
            Some(crate::nodes::LinkFailure {
                at: 7,
                reason: "invalid: a welcome whose signature does not hold".into(),
            })
        );
        assert_eq!(
            fleet.offline(&n2).as_deref(),
            Some("invalid: a welcome whose signature does not hold")
        );
        let (h_end, n_end) = steve_node_wire::testkit::pair();
        let fake_n2 = steve_node_api::testkit::FakeNode::new("n2");
        let node_conn = steve_node_wire::Conn::spawn(
            n_end.sink,
            n_end.stream,
            1,
            steve_node_wire::NodeServer::new(fake_n2),
            Default::default(),
        );
        let hub_conn = steve_node_wire::Conn::spawn(
            h_end.sink,
            h_end.stream,
            1,
            steve_node_wire::NodeServer::new(steve_node_api::testkit::FakeNode::new("hub")),
            Default::default(),
        );
        assert!(fleet.attach_link(&n2, hub_conn.clone(), false, steve_node_api::PROTOCOL));
        let n2_snap = fleet.link_snapshot("n2");
        assert_eq!(n2_snap.link_failure, None);
        assert_eq!(fleet.offline(&n2), None);
        assert_eq!(n2_snap.protocol, Some(steve_node_api::PROTOCOL));
        hub_conn.close(None, steve_node_wire::close::GOODBYE, "done");
        node_conn.close(None, steve_node_wire::close::GOODBYE, "done");
    }

    /// A RoutedRuntime with the local Node on (a fake one), item `i1` with an idle session `s1`
    /// bound to no Node, working in a scratch workspace (no directory of its own, so no root is
    /// needed).
    fn with_node(dir: &std::path::Path) -> super::RoutedRuntime {
        let mut rt = routed(dir);
        rt.store.ensure_workspace().unwrap();
        let node = steve_node_api::testkit::FakeNode::new("local");
        let n = super::super::node_runtime::NodeRuntime::new(
            rt.store.clone(),
            node.clone(),
            Arc::new(super::super::node_tools::tests::Ends),
        );
        node.connect(Arc::new(super::super::node_runtime::Sink(Arc::downgrade(
            &n,
        ))));
        n.start();
        rt.node = Some(n);
        steve_store::testkit::hub::mutations::seed_items(&rt.store).unwrap();
        rt
    }

    fn bound(rt: &super::RoutedRuntime) -> bool {
        steve_store::testkit::hub::node_checks::binding_count_by_session(&rt.store, "s1").unwrap()
            == 1
    }

    /// With the Node off, or stopped, a message to a session no Node took is refused, said in
    /// the session: it never runs on the Hub.
    #[tokio::test]
    async fn without_a_running_node_a_message_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let mut rt = with_node(dir.path());
        rt.node.as_ref().unwrap().stop("tools did not connect");
        let e = rt
            .prompt("s1", "还在吗", "me", &[])
            .unwrap_err()
            .to_string();
        assert!(e.contains("本机 Node 没有在运行"), "{e}");
        rt.node = None;
        let e = rt
            .prompt("s1", "还在吗", "me", &[])
            .unwrap_err()
            .to_string();
        assert!(e.contains("诊断模式"), "{e}");
        assert!(!bound(&rt));
        assert_eq!(
            steve_store::testkit::hub::node_checks::refused_node_notice_count(&rt.store, "s1")
                .unwrap(),
            2,
            "said each time"
        );
        assert_eq!(
            steve_store::testkit::hub::node_checks::queued_count_by_session(&rt.store, "s1")
                .unwrap(),
            0,
            "nothing waits for a runner that is not there"
        );
        assert!(!rt.is_busy("s1"));
        assert_eq!(rt.flush("s1", None), steve_core::Flushed::Held);
        assert_eq!(rt.release("s1").unwrap(), steve_core::Released::Gone);
    }

    /// A session the Node cannot take says why when it is messaged: a mode the Node cannot
    /// express, a bot gone, an archived project, an item moved away, an import.
    #[tokio::test]
    async fn a_session_no_node_can_take_says_why() {
        for (case, why) in [
            (
                steve_store::testkit::hub::session_cases::RefusalCase::UnsupportedMode,
                "dontAsk",
            ),
            (
                steve_store::testkit::hub::session_cases::RefusalCase::MissingBot,
                "Bot",
            ),
            (
                steve_store::testkit::hub::session_cases::RefusalCase::ArchivedProject,
                "归档",
            ),
            (
                steve_store::testkit::hub::session_cases::RefusalCase::DetachedItem,
                "事项",
            ),
            (
                steve_store::testkit::hub::session_cases::RefusalCase::ReadOnly,
                "只读",
            ),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let rt = with_node(dir.path());
            steve_store::testkit::hub::session_cases::seed_session_refusal(&rt.store, case)
                .unwrap();
            let r = rt.refusal("s1");
            assert!(
                r.as_deref().is_some_and(|r| r.contains(why)),
                "{case:?}: {r:?}"
            );
            if let Err(e) = rt.prompt("s1", "还在吗", "me", &[]) {
                assert!(e.to_string().contains(why), "{case:?}: {e}");
            } else {
                panic!("{case:?}: a message to it ran");
            }
            assert!(!bound(&rt), "{case:?}");
        }
    }

    #[tokio::test]
    async fn handoff_errors_localize_in_zh_and_en() {
        let cases = [
            (
                steve_core::HandoffError::NoEligibleSession,
                409,
                "当前事项还没有可交接的会话",
                "This item has no session eligible for handoff yet",
            ),
            (
                steve_core::HandoffError::ReadonlySession,
                409,
                "只读或外部导入的会话不能交接",
                "Read-only or externally imported sessions cannot be handed off",
            ),
            (
                steve_core::HandoffError::SessionNotBoundToItem,
                409,
                "只有关联事项的会话才能交接",
                "Only sessions linked to an item can be handed off",
            ),
            (
                steve_core::HandoffError::AutoBotSwitchForbidden,
                400,
                "自动交接不更换 Bot，只切换当前 Bot 的执行面",
                "Automatic handoff does not switch Bots; it only switches the current Bot's execution surface",
            ),
            (
                steve_core::HandoffError::MainBotDefaultOwnerOnly,
                403,
                "仅实例管理员可以修改主 Bot 的模型设置",
                "Only the instance admin can change the main Bot's model settings",
            ),
        ];
        for (err, status, zh, en) in cases {
            let got_zh = super::cerr(steve_core::CoreError::Handoff(err));
            assert_eq!(got_zh.status, status);
            assert_eq!(got_zh.message, zh);
            let got_en = steve_i18n::scope(steve_i18n::EN, async {
                super::cerr(steve_core::CoreError::Handoff(err))
            })
            .await;
            assert_eq!(got_en.status, status);
            assert_eq!(got_en.message, en);
        }
    }

    #[tokio::test]
    async fn local_node_updating_gateway_and_route_errors_map_to_503_in_zh_and_en() {
        let cases = [
            steve_core::CoreError::Gateway(steve_core::gateway::GatewayError::LocalNodeUpdating),
            steve_core::CoreError::Route(steve_core::gateway::RouteError::ModelCall(
                steve_core::gateway::GatewayError::LocalNodeUpdating,
            )),
        ];
        for err in cases {
            let zh = super::cerr(err);
            assert_eq!(zh.status, 503);
            assert!(zh.message.contains("本机 Node 正在更新"), "{zh:?}");
        }
        let en = steve_i18n::scope(steve_i18n::EN, async {
            super::cerr(steve_core::CoreError::Route(
                steve_core::gateway::RouteError::ModelCall(
                    steve_core::gateway::GatewayError::LocalNodeUpdating,
                ),
            ))
        })
        .await;
        assert_eq!(en.status, 503);
        assert!(en.message.contains("local Node is updating"), "{en:?}");
    }

    #[tokio::test]
    async fn route_errors_map_to_503_without_leaking_model_output() {
        let cases = [
            steve_core::CoreError::Route(steve_core::gateway::RouteError::ModelCall(
                steve_core::gateway::GatewayError::Other("gateway timeout".into()),
            )),
            steve_core::CoreError::Route(steve_core::gateway::RouteError::UnusableOutput(
                "RAW_MODEL_OUTPUT_LEAK_MARKER".into(),
            )),
        ];
        for err in cases {
            let zh = super::cerr(err);
            assert_eq!(zh.status, 503);
            assert_eq!(zh.message, steve_i18n::t!("hub.route.failed"));
            assert!(!zh.message.contains("RAW_MODEL_OUTPUT_LEAK_MARKER"));
        }
        let en = steve_i18n::scope(steve_i18n::EN, async {
            super::cerr(steve_core::CoreError::Route(
                steve_core::gateway::RouteError::UnusableOutput(
                    "RAW_MODEL_OUTPUT_LEAK_MARKER".into(),
                ),
            ))
        })
        .await;
        assert_eq!(en.status, 503);
        assert!(!en.message.contains("RAW_MODEL_OUTPUT_LEAK_MARKER"));
        assert!(
            en.message
                .contains("Message routing is temporarily unavailable"),
            "{en:?}"
        );
    }

    #[tokio::test]
    async fn route_harness_unavailable_maps_to_actionable_503() {
        let make_err = || {
            steve_core::CoreError::Route(steve_core::gateway::RouteError::ModelCall(
                steve_core::gateway::GatewayError::HarnessUnavailable(Box::new(
                    steve_core::gateway::HarnessUnavailable {
                        harness: "claude-code".into(),
                        node: "local".into(),
                        reason: steve_core::gateway::HarnessUnavailableReason::CliTooOld,
                        detected_version: Some("2.1.326".into()),
                        minimum_version: Some("2.1.328".into()),
                    },
                )),
            ))
        };
        let zh = steve_i18n::scope(steve_i18n::ZH_CN, async { super::cerr(make_err()) }).await;
        assert_eq!(zh.status, 503);
        assert!(
            zh.message.contains("claude-code")
                && zh.message.contains("2.1.326")
                && zh.message.contains("2.1.328")
                && zh.message.contains("设备"),
            "{zh:?}"
        );
        let en = steve_i18n::scope(steve_i18n::EN, async { super::cerr(make_err()) }).await;
        assert_eq!(en.status, 503);
        assert!(
            en.message.contains("claude-code")
                && en.message.contains("2.1.326")
                && en.message.contains("2.1.328")
                && en.message.contains("Devices"),
            "{en:?}"
        );
    }

    /// N3: `RoutedRuntime::cwd_usable` never blocks on a Node RPC inside Core's lock; it reads
    /// the bounded TTL cache populated asynchronously by `Workspaces::probe_cwd_usable` /
    /// `RoutedRuntime::prefetch_cwd_usable`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cwd_usable_reads_prefetched_cache_without_blocking() {
        let dir = tempfile::tempdir().unwrap();
        let store =
            steve_store::Store::open(dir.path().join("steve.sqlite3"), steve_store::NoPublisher)
                .unwrap();
        let node = Arc::new(
            steve_node::LocalNode::open(steve_node::NodeConfig {
                ceiling: steve_node::PolicyCeiling::unlimited(),
                node: steve_node_api::NodeId::new("local").unwrap(),
                home: dir.path().join("node"),
                acp: steve_acp::AcpConfig {
                    declared: Default::default(),
                    adapters: Default::default(),
                    node: "node".into(),
                    claude_executable: "/usr/bin/false".into(),
                    claude_config_dir: None,
                    steve_home: dir.path().join("steve"),
                    codex_home: dir.path().join("codex"),
                    user_home: dir.path().to_path_buf(),
                    version: "test".into(),
                },
                roots: vec![],
                capacity: steve_node_api::Capacity {
                    sessions: 0,
                    jobs: 0,
                    execs: 0,
                },
                storage: Default::default(),
            })
            .unwrap(),
        );
        node.enable_host_ops();
        let nr = super::super::node_runtime::NodeRuntime::new(
            store.clone(),
            node.clone(),
            Arc::new(super::super::node_tools::tests::Ends),
        );
        let ws = super::super::workspaces::Workspaces::new(
            store.clone(),
            Some(super::super::workspaces::LocalFace {
                node,
                runtime: nr.clone(),
            }),
            None,
            vec![],
        );
        let host = Arc::new(super::HubHost {
            store: store.clone(),
            data_dir: dir.path().into(),
            core: OnceLock::new(),
            flow: OnceLock::new(),
            approval: Default::default(),
            local_node: OnceLock::new(),
        });
        let rt = super::RoutedRuntime {
            node: Some(nr),
            fleet: None,
            store,
            host,
            workspaces: ws.clone(),
            worktrees: None,
            dispatch_harnesses: None,
        };
        let target = dir.path().join("missing-cwd");
        let target_str = target.to_string_lossy().to_string();
        // Before prefetch (cold cache): non-blocking default returns true rather than blocking.
        assert_eq!(ws.cached_cwd_usable(&target_str), None);
        // Async prefetch outside Core's lock detects missing directory and caches `false`.
        assert!(!ws.probe_cwd_usable(&target_str).await);
        assert!(!rt.cwd_usable("s1", &target_str));
        // Creating the directory and re-probing asynchronously updates cache to `true`.
        std::fs::create_dir_all(&target).unwrap();
        assert!(ws.probe_cwd_usable(&target_str).await);
        assert!(rt.cwd_usable("s1", &target_str));
        // Empty cwd is immediately rejected without RPC.
        assert!(!rt.cwd_usable("s1", ""));
    }

    #[test]
    fn mcp_card_validation_rejects_up_to_limit_then_falls_back_to_template() {
        let retries: super::Mutex<super::CardRetryTracker> = Default::default();
        let bad_ask = || steve_types::DecisionCard {
            title: "这是一条明显超过了二十二个字符显示宽度的提问标题导致手机一屏幕根本放不下？"
                .into(),
            impact: "".into(),
            body: "一大段未经整理的纯文字说明。".repeat(20) + " 里面还出现了 SKILL.md。",
            sources: vec![],
            options: vec![steve_types::CardOption {
                id: "yes".into(),
                label: "yes".into(),
                effect: "".into(),
                recommended: false,
            }],
            terms: vec![],
            allow_free_text: true,
            fallback_used: false,
        };
        for expected in 1..=steve_types::CARD_REWRITE_MAX_ATTEMPTS {
            let err = super::validate_card_with_retries(
                &retries,
                "ses_retry_test",
                "mcp_ask",
                "steve_ask",
                bad_ask(),
            )
            .unwrap_err()
            .to_string();
            assert!(
                err.contains(&format!("attempt {expected}/")),
                "expected attempt {expected}: {err}"
            );
            assert!(err.contains("title_too_long"), "{err}");
            assert!(err.contains("empty_impact"), "{err}");
            assert!(err.contains("bare_option_label"), "{err}");
        }
        // Attempt MAX + 1 synthesizes a valid fallback card instead of sending raw invalid prose.
        let fallback = super::validate_card_with_retries(
            &retries,
            "ses_retry_test",
            "mcp_ask",
            "steve_ask",
            bad_ask(),
        )
        .expect("fallback card after retry exhaustion");
        assert!(fallback.fallback_used);
        assert!(steve_types::display_chars(&fallback.title) <= steve_types::CARD_TITLE_MAX_CHARS);
        assert!(!fallback.impact.trim().is_empty());
        assert!(fallback.terms.iter().any(|t| t.term == "SKILL.md"));
        assert_eq!(
            steve_types::validate_card(&fallback, steve_types::ValidationProfile::SystemBuilt),
            Ok(())
        );
    }

    #[test]
    fn mcp_card_validation_evicts_oldest_retry_entry_at_capacity() {
        let mut tracker = super::CardRetryTracker::default();
        for idx in 0..super::CARD_RETRY_TRACKER_MAX_ENTRIES {
            assert_eq!(
                tracker.record_failure(&format!("ses_{idx}"), "mcp_ask"),
                Some(1)
            );
        }
        assert_eq!(tracker.entries.len(), super::CARD_RETRY_TRACKER_MAX_ENTRIES);
        // Inserting one more session evicts only the oldest entry (`ses_0`), keeping active sessions.
        assert_eq!(tracker.record_failure("ses_overflow", "mcp_ask"), Some(1));
        assert_eq!(tracker.entries.len(), super::CARD_RETRY_TRACKER_MAX_ENTRIES);
        assert!(!tracker.entries.contains_key(&("ses_0".into(), "mcp_ask")));
        assert!(tracker.entries.contains_key(&("ses_1".into(), "mcp_ask")));
        assert!(
            tracker
                .entries
                .contains_key(&("ses_overflow".into(), "mcp_ask"))
        );
        assert_eq!(tracker.record_failure("ses_1", "mcp_ask"), Some(2));
    }
}
