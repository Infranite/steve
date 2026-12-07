//! Authenticated local Node -> ToolService. Execution identity, not a bearer token, decides:
//! the session and workspace come from the Hub ledger, never from agent-supplied tool arguments.
//! A separate host journal fences ToolKey before calling the existing service. Service effects
//! cannot share this transaction: a crash leaves Unknown, never an automatic second execution.
use super::tool_service::ToolService;
use async_trait::async_trait;
use std::path::Path;
use std::sync::{Arc, OnceLock};
use steve_node_api::*;
use steve_store::{
    Session, Store, ThreadTask, tool_admission,
    tool_journal::{Intent, Journal},
};

use super::node_runtime::{DISPATCH_GRANT, RESEARCH_GRANT};

tokio::task_local! {
    // Only NodeTools installs this context, after checking the authenticated Node and ledger.
    static DELIVERY_EXECUTION: (NodeId, ExecutionRef);
}

pub(crate) fn delivery_execution() -> Option<(NodeId, ExecutionRef)> {
    DELIVERY_EXECUTION.try_with(Clone::clone).ok()
}

pub(crate) fn internal(e: impl std::fmt::Display) -> Error {
    tracing::error!("node host: {e}");
    Error::new(Code::Internal, "Node host storage unavailable")
}
fn denied() -> Error {
    Error::new(Code::Forbidden, "execution is not authorized on this Node")
}

/// Exact execution and authenticated Node binding. Historical lookup is only for a known call;
/// fresh side effects require the current, uncancelled attempt. Jobs are not yet hosted here.
pub(crate) fn authorize(
    store: &Store,
    node: &NodeId,
    exec: &ExecutionRef,
    active: bool,
) -> ApiResult<(Session, TurnSpec)> {
    authorize_session(store, node, exec, active, false).map(|(s, spec, _)| (s, spec))
}

fn authorize_session(
    store: &Store,
    node: &NodeId,
    exec: &ExecutionRef,
    active: bool,
    allow_dependency_management: bool,
) -> ApiResult<(Session, TurnSpec, bool)> {
    let ExecutionRef::Turn {
        session,
        turn,
        attempt,
    } = exec
    else {
        return Err(denied());
    };
    let row = store
        .read(|r| tool_admission::turn_execution(r, node, session, turn, attempt))
        .map_err(internal)?
        .ok_or_else(denied)?;
    let spec = row.spec;
    if row.execution != *exec
        || spec.session != *session
        || spec.turn != *turn
        || spec.run.attempt != *attempt
        || spec.run.policy.tools.as_str() != "hub"
    {
        return Err(denied());
    }
    if active
        && (row.cancelled
            || matches!(row.state.as_str(), "finished" | "unknown" | "rejected")
            || row.session_attempt.as_deref() != Some(attempt.as_str())
            || row.turn_attempt.as_deref() != Some(attempt.as_str()))
    {
        return Err(denied());
    }
    let (s, gated) = authorize_steve_session(store, session, active, allow_dependency_management)?;
    Ok((s, spec, gated))
}

/// The session side of every Steve tool authorization, for an attempt's calls and a session's
/// list alike: a live Steve session of this Hub, its item and Bot still in its workspace. `gate`:
/// fresh work, which the item gate stops; a gated session then gets dependency management
/// only, if `allow_dependency_management` and that is allowed. Returns whether it is gated.
fn authorize_steve_session(
    store: &Store,
    session: &SessionId,
    gate: bool,
    allow_dependency_management: bool,
) -> ApiResult<(Session, bool)> {
    let s = store
        .sessions()
        .get(session.as_str())
        .map_err(internal)?
        .ok_or_else(denied)?;
    // Same ended-session revocation as sessions.by_token(), plus no imported/read-only sessions.
    if s.status == "ended" || s.readonly != 0 || s.device_id != "hub" || s.source != "Steve" {
        return Err(denied());
    }
    // Steve tools enter through the Node without a harness permission card. Recheck the same
    // persisted gate used for turns before every fresh call, including the check after its fence.
    // A known ToolKey must still be readable when a wait or pause stops further work.
    let gated = gate
        && store
            .read(|c| steve_store::item_gate::session_blocker(c, &s.id))
            .map_err(internal)?
            .is_some();
    if gated
        && !(allow_dependency_management
            && super::item_mcp::dependency_management_allowed(store, &s).map_err(internal)?)
    {
        return Err(denied());
    }
    if let Some(item) = &s.item_id {
        let item = store
            .items()
            .get(item)
            .map_err(internal)?
            .ok_or_else(denied)?;
        if item.workspace_id != s.workspace_id {
            return Err(denied());
        }
    }
    if let Some(bot) = &s.bot_id {
        let bot = store
            .bots()
            .get(bot)
            .map_err(internal)?
            .ok_or_else(denied)?;
        if !bot.enabled
            || !store
                .bots()
                .in_workspace(&bot.id, &s.workspace_id)
                .map_err(internal)?
        {
            return Err(denied());
        }
    }
    Ok((s, gated))
}

/// Who lists a session's tools: a session of this Node (bound here under its own id) whose tool
/// grant in force is the Hub's, authorized as a fresh call would be, but with no attempt needed.
fn session_lister(store: &Store, node: &NodeId, session: &SessionId) -> ApiResult<Caller> {
    let config = store
        .read(|r| {
            if !steve_store::node_sessions::owns_session(r, node.as_str(), session)? {
                return Ok(None);
            }
            super::node_runtime::config_in(r, session.as_str()).map(Some)
        })
        .map_err(internal)?
        .ok_or_else(denied)?;
    if config.policy.tools.as_str() != "hub" {
        return Err(denied());
    }
    authorize_steve_session(store, session, true, true).map(session_caller)
}

/// A job of this Node: either a research job ([`RESEARCH_GRANT`]) bound to a live thread run,
/// or an async Bot-dispatch think job ([`DISPATCH_GRANT`]) that sees only `steve_bots_list` and
/// `steve_nodes_list` for its workspace.
fn authorize_job(
    store: &Store,
    node: &NodeId,
    exec: &ExecutionRef,
    active: bool,
) -> ApiResult<Caller> {
    let ExecutionRef::Job { job, attempt } = exec else {
        return Err(denied());
    };
    let row = store
        .read(|r| tool_admission::job_execution(r, node, job, attempt, false))
        .map_err(internal)?
        .ok_or_else(denied)?;
    let spec = row.spec;
    if row.execution != *exec || spec.job != *job || spec.run.attempt != *attempt {
        return Err(denied());
    }
    if active
        && (row.cancelled
            || row.job_state != "open"
            || matches!(row.state.as_str(), "finished" | "unknown"))
    {
        return Err(denied());
    }
    if row.kind == "think"
        && spec.run.policy.tools.as_str() == DISPATCH_GRANT
        && matches!(&spec.work, JobWork::Think(t) if t.steve_tools)
    {
        return Ok(Caller::Dispatch {
            workspace: row.workspace,
            job_id: job.as_str().to_owned(),
        });
    }
    let steve_tools = matches!(&spec.work, JobWork::Research(r) if r.steve_tools);
    if row.kind != "research" || !steve_tools || spec.run.policy.tools.as_str() != RESEARCH_GRANT {
        return Err(denied());
    }
    let task_id = row.run.as_deref().ok_or_else(denied)?;
    let run = store
        .read(|r| steve_store::thread::task_by_id(r, task_id))
        .map_err(internal)?
        .ok_or_else(denied)?;
    if run.workspace_id != row.workspace
        || (active && (run.status != "claimed" || run.cancel_requested_at.is_some()))
    {
        return Err(denied());
    }
    Ok(Caller::Research(run))
}

/// Who a Steve tool call is for: a session's turn, a research job's thread run, or an async
/// Bot-dispatch think job.
#[derive(Clone)]
pub enum Caller {
    Session(Session),
    DependencyManagement(Session),
    Research(ThreadTask),
    Dispatch { workspace: String, job_id: String },
}

impl Caller {
    fn ids(&self) -> (&str, &str) {
        match self {
            Caller::Session(s) | Caller::DependencyManagement(s) => (&s.id, &s.workspace_id),
            Caller::Research(r) => (&r.id, &r.workspace_id),
            Caller::Dispatch { workspace, job_id } => (job_id.as_str(), workspace.as_str()),
        }
    }
    fn permits(&self, name: &str) -> bool {
        !matches!(self, Self::DependencyManagement(_))
            || matches!(
                name,
                super::item_mcp::DEPENDENCIES | super::diagnostics::TOOL
            )
    }
}

/// Injectable only at the bridge boundary: production always uses the existing ToolService.
#[async_trait]
pub trait Service: Send + Sync {
    fn catalog(&self) -> Vec<ToolDescriptor>;
    /// The production registry authorizes tools even when their schemas are not currently listed.
    fn allows_unlisted(&self) -> bool {
        false
    }

    /// What a session's turn sees: [`Self::catalog`], and the tools only its Bot has (one per remote
    /// agent it uses).
    async fn session_catalog(&self, session: &Session) -> Vec<ToolDescriptor> {
        let _ = session;
        self.catalog()
    }
    async fn call(
        &self,
        session: Session,
        name: &str,
        args: serde_json::Value,
    ) -> Result<String, String>;
    /// The tools the research job of `run` sees: the read-only ones, and the first meeting's
    /// while that is on for it.
    async fn research_catalog(&self, run: &ThreadTask) -> Vec<ToolDescriptor> {
        let _ = run;
        vec![]
    }
    /// Runs research tool `name` for thread run `run`; anything else is refused.
    async fn research_call(
        &self,
        run: ThreadTask,
        name: &str,
        args: serde_json::Value,
    ) -> Result<String, String> {
        let _ = (run, name, args);
        Err(super::research_mcp::REFUSED.into())
    }
    /// Re-authorizes reading a cached ledger result for a research tool whose live grant can be
    /// revoked mid-run (`steve_calendar_*`, registry/connector tools, `steve_im_read`, or any tool
    /// when a space flips to `SpaceOnly`).
    async fn authorize_cached_research(
        &self,
        run: &ThreadTask,
        name: &str,
        args: Option<&serde_json::Value>,
    ) -> bool {
        let _ = (run, args);
        !(steve_calendar::tools::handles(name)
            || matches!(
                name,
                steve_modules::caps::tools::SEARCH
                    | steve_modules::caps::tools::CALL
                    | steve_channels::im_mcp::READ
            )
            || steve_channels::im_conv_mcp::handles(name))
    }
    /// The tools an async Bot-dispatch think job sees: only `steve_bots_list` and `steve_nodes_list`.
    async fn dispatch_catalog(&self) -> Vec<ToolDescriptor> {
        vec![]
    }
    /// Runs a read-only dispatch inspection tool for `workspace`; anything else is refused.
    async fn dispatch_call(
        &self,
        workspace: &str,
        name: &str,
        args: serde_json::Value,
    ) -> Result<String, String> {
        let _ = (workspace, name, args);
        Err(super::research_mcp::REFUSED.into())
    }
}
#[async_trait]
impl Service for ToolService {
    fn allows_unlisted(&self) -> bool {
        true
    }
    fn catalog(&self) -> Vec<ToolDescriptor> {
        self.catalog()
    }
    async fn session_catalog(&self, session: &Session) -> Vec<ToolDescriptor> {
        self.session_catalog(session).await
    }
    async fn call(
        &self,
        session: Session,
        name: &str,
        args: serde_json::Value,
    ) -> Result<String, String> {
        self.call(session, name, args).await
    }
    async fn research_catalog(&self, run: &ThreadTask) -> Vec<ToolDescriptor> {
        super::research_mcp::catalog(&self.extra, run).await
    }
    async fn research_call(
        &self,
        run: ThreadTask,
        name: &str,
        args: serde_json::Value,
    ) -> Result<String, String> {
        super::research_mcp::call_tool(&self.extra, run, name, args).await
    }
    async fn authorize_cached_research(
        &self,
        run: &ThreadTask,
        name: &str,
        args: Option<&serde_json::Value>,
    ) -> bool {
        super::research_mcp::authorize_cached_tool(&self.extra, run, name, args).await
    }
    async fn dispatch_catalog(&self) -> Vec<ToolDescriptor> {
        super::research_mcp::dispatch_descriptors()
    }
    async fn dispatch_call(
        &self,
        workspace: &str,
        name: &str,
        args: serde_json::Value,
    ) -> Result<String, String> {
        super::research_mcp::dispatch_call(&self.extra, workspace, name, &args).await
    }
}
pub struct NodeTools {
    store: Store,
    node: NodeId,
    ledger: Arc<Journal>,
    service: OnceLock<Arc<dyn Service>>,
    /// ToolService invocations in flight. A call past the bound is refused before its ledger
    /// row exists, so it is plainly not executed (never uncertain).
    permits: Arc<tokio::sync::Semaphore>,
}

/// How many Steve tool calls one Node may have running in the Hub at once.
pub(crate) const MAX_CALLS: usize = 16;

/// SQLite (the Hub store and the fsyncing ledger) off the async workers.
async fn blocking<T: Send + 'static>(
    f: impl FnOnce() -> ApiResult<T> + Send + 'static,
) -> ApiResult<T> {
    tokio::task::spawn_blocking(f).await.map_err(internal)?
}
impl NodeTools {
    pub fn open(store: Store, node: NodeId, home: &Path) -> ApiResult<Arc<Self>> {
        Ok(Arc::new(Self {
            store,
            node,
            ledger: Arc::new(Journal::open(home)?),
            service: OnceLock::new(),
            permits: Arc::new(tokio::sync::Semaphore::new(MAX_CALLS)),
        }))
    }
    /// Install after core/modules are built, before starting the coordinator. No tools are served
    /// while the Core -> Runtime -> Node -> ToolService initialization cycle is incomplete.
    pub fn install(&self, service: Arc<dyn Service>) -> ApiResult<()> {
        self.service
            .set(service)
            .map_err(|_| Error::new(Code::Conflict, "tool service already installed"))
    }
    fn service(&self) -> ApiResult<Arc<dyn Service>> {
        self.service
            .get()
            .cloned()
            .ok_or_else(|| Error::new(Code::Unavailable, "tool service not ready"))
    }
    async fn catalog_of(service: &dyn Service, caller: &Caller) -> ApiResult<Catalog> {
        let tools = match caller {
            Caller::Session(s) => service.session_catalog(s).await,
            Caller::DependencyManagement(_) => service
                .catalog()
                .into_iter()
                .filter(|t| caller.permits(&t.name))
                .collect(),
            Caller::Research(r) => service.research_catalog(r).await,
            Caller::Dispatch { .. } => service.dispatch_catalog().await,
        };
        let digest = digest_of(&tools)?;
        Ok(Catalog {
            revision: Revision::new(derived_id("catalog", digest.as_str())).map_err(internal)?,
            tools,
        })
    }
    fn key(key: &ToolKey) -> ApiResult<String> {
        serde_json::to_string(key).map_err(internal)
    }
    /// Authorizes `exec` (historically, or as the running attempt) on a blocking thread.
    async fn authorized(&self, exec: &ExecutionRef, active: bool) -> ApiResult<Caller> {
        let (store, node, exec) = (self.store.clone(), self.node.clone(), exec.clone());
        blocking(move || caller(&store, &node, &exec, active)).await
    }
    async fn authorize_cached_row(
        &self,
        current: &Caller,
        name: &str,
        args: Option<&serde_json::Value>,
    ) -> ApiResult<()> {
        if let Caller::Research(run) = current
            && !self
                .service()?
                .authorize_cached_research(run, name, args)
                .await
        {
            return Err(denied());
        }
        Ok(())
    }
    /// What the ledger holds for `key`, for an execution authorized historically.
    async fn saved(
        &self,
        key: &ToolKey,
        digest: Option<Digest>,
        args: Option<&serde_json::Value>,
    ) -> ApiResult<Option<ToolResult>> {
        let (store, node, ledger) = (self.store.clone(), self.node.clone(), self.ledger.clone());
        let (exec, encoded, diag_args) = (key.execution.clone(), Self::key(key)?, args.cloned());
        let found = blocking(move || {
            let current = caller(&store, &node, &exec, false)?;
            let Some(row) = ledger.read(&encoded, digest.as_ref())? else {
                return Ok(None);
            };
            if requires_diagnostics_recheck(&row.name, diag_args.as_ref(), &row.result) {
                super::diagnostics::authorize_cached(&store, &current, &row.result)
                    .map_err(|_| denied())?;
            }
            Ok(Some((current, row)))
        })
        .await?;
        let Some((current, row)) = found else {
            return Ok(None);
        };
        self.authorize_cached_row(&current, &row.name, args).await?;
        Ok(Some(row.result))
    }
}
fn is_wrapped_diagnostics_call(name: &str, args: Option<&serde_json::Value>) -> bool {
    name == steve_modules::caps::tools::CALL
        && args
            .and_then(|v| v.get("name"))
            .and_then(|v| v.as_str())
            .map(str::trim)
            == Some(super::diagnostics::TOOL)
}

fn requires_diagnostics_recheck(
    name: &str,
    args: Option<&serde_json::Value>,
    result: &ToolResult,
) -> bool {
    name == super::diagnostics::TOOL
        || is_wrapped_diagnostics_call(name, args)
        || (name == steve_modules::caps::tools::CALL
            && super::diagnostics::is_cached_receipt(result))
}

/// [`authorize`] for a turn, [`authorize_job`] for a research or dispatch job.
fn caller(store: &Store, node: &NodeId, exec: &ExecutionRef, active: bool) -> ApiResult<Caller> {
    match exec {
        ExecutionRef::Turn { .. } => authorize_session(store, node, exec, active, true)
            .map(|(s, _, gated)| session_caller((s, gated))),
        ExecutionRef::Job { .. } => authorize_job(store, node, exec, active),
    }
}
/// A session's caller: only dependency management while the item gate holds it.
fn session_caller((s, gated): (Session, bool)) -> Caller {
    if gated {
        Caller::DependencyManagement(s)
    } else {
        Caller::Session(s)
    }
}
#[async_trait]
impl HubTools for NodeTools {
    async fn catalog(&self, execution: ExecutionRef) -> ApiResult<Catalog> {
        let caller = self.authorized(&execution, true).await?;
        Self::catalog_of(&*self.service()?, &caller).await
    }
    async fn session_catalog(&self, session: SessionId) -> ApiResult<Catalog> {
        let (store, node) = (self.store.clone(), self.node.clone());
        let caller = blocking(move || session_lister(&store, &node, &session)).await?;
        Self::catalog_of(&*self.service()?, &caller).await
    }
    async fn call(&self, q: ToolCall) -> ApiResult<ToolResult> {
        let key = q.key();
        let digest = q.args_digest()?;
        if let Some(r) = self
            .saved(&key, Some(digest.clone()), Some(&q.args))
            .await?
        {
            return Ok(r);
        }
        let permit = self.permits.clone().try_acquire_owned().map_err(|_| {
            Error::new(
                Code::Exhausted,
                "too many Steve tool calls running for this Node",
            )
        })?;
        let session = self.authorized(&q.execution, true).await?;
        if !session.permits(&q.name) {
            return Err(denied());
        }
        let service = self.service()?;
        let catalog = Self::catalog_of(&*service, &session).await?;
        if catalog.revision != q.catalog {
            return Err(Error::new(Code::Stale, "tool catalog changed"));
        }
        if !catalog.tools.iter().any(|t| t.name == q.name)
            && !(matches!(session, Caller::Session(_)) && service.allows_unlisted())
        {
            return Err(Error::new(Code::Forbidden, "tool outside catalog"));
        }
        if !q.args.is_object() {
            return Err(Error::new(
                Code::Invalid,
                "tool arguments must be an object",
            ));
        }
        if q.deadline.0 <= steve_store::now() {
            return Err(Error::new(
                Code::Stale,
                "tool deadline elapsed before execution",
            ));
        }
        let encoded = Self::key(&key)?;
        let operation = OperationId::new(derived_id("tool", &encoded)).map_err(internal)?;
        let status_key = encoded.clone();
        let fenced_digest = digest.clone();
        let fenced = {
            let (ledger, encoded, operation) =
                (self.ledger.clone(), encoded.clone(), operation.clone());
            let (node, session, name, catalog, deadline) = (
                self.node.clone(),
                session.clone(),
                q.name.clone(),
                q.catalog.clone(),
                q.deadline.0,
            );
            blocking(move || {
                let (holder, workspace) = session.ids();
                ledger.reserve(Intent {
                    key: &encoded,
                    digest: &digest,
                    operation: &operation,
                    node: &node,
                    holder,
                    workspace,
                    name: &name,
                    catalog: &catalog,
                    deadline,
                    at: steve_store::now(),
                })
            })
            .await?
        };
        if let Some(r) = fenced {
            if requires_diagnostics_recheck(&q.name, Some(&q.args), &r)
                || matches!(session, Caller::Research(_))
            {
                return self
                    .saved(&key, Some(fenced_digest), Some(&q.args))
                    .await?
                    .ok_or_else(|| Error::new(Code::Invalid, "cached receipt disappeared"));
            }
            return Ok(r);
        }
        // The task owns execution even if the caller disconnects. Timeout/cancel does not abort
        // ToolService: it exposes no cancellation proof and may already have an outside effect.
        let ledger = self.ledger.clone();
        let store = self.store.clone();
        let store2 = self.store.clone();
        let node = self.node.clone();
        let wait_ms = (q.deadline.0 - steve_store::now()).clamp(0, 60_000) as u64;
        let op = operation.clone();
        let delivery_node = node.clone();
        let task = tokio::spawn(async move {
            let _permit = permit;
            // A cancel that landed between the fence and here wins: nothing has run yet, so the
            // outcome is a certain refusal rather than Unknown.
            let (check, key) = (ledger.clone(), encoded.clone());
            let cancelled = blocking(move || check.cancelled(&key)).await?;
            let exec = q.execution.clone();
            let name = q.name.clone();
            let authorized = if cancelled {
                Ok(())
            } else {
                blocking(move || {
                    let current = caller(&store, &node, &exec, true)?;
                    if !current.permits(&name) {
                        return Err(denied());
                    }
                    Ok(())
                })
                .await
            };
            let result = match authorized {
                _ if cancelled => ToolResult::Failed {
                    error: Error::new(Code::Forbidden, "tool call cancelled before invocation"),
                },
                Err(error) => ToolResult::Failed { error },
                Ok(_) if steve_store::now() >= q.deadline.0 => ToolResult::Failed {
                    error: Error::new(Code::Stale, "tool expired before invocation"),
                },
                Ok(_) => match super::diagnostics::in_execution(
                    &q.execution,
                    operation.as_str(),
                    q.id.as_str(),
                    async {
                        match session {
                            Caller::Session(s) | Caller::DependencyManagement(s) => {
                                DELIVERY_EXECUTION
                                    .scope(
                                        (delivery_node, q.execution.clone()),
                                        service.call(s, &q.name, q.args),
                                    )
                                    .await
                            }
                            Caller::Research(r) => service.research_call(r, &q.name, q.args).await,
                            Caller::Dispatch { workspace, .. } => {
                                service.dispatch_call(&workspace, &q.name, q.args).await
                            }
                        }
                    },
                )
                .await
                {
                    Ok(mut text) => {
                        let end_turn = text.ends_with(steve_mcp::tools::END);
                        /* what you said while it works reaches it here, unless it is ending the turn
                         * anyway (then the next turn takes it, as before) */
                        if !end_turn
                            && let ExecutionRef::Turn {
                                session,
                                turn,
                                attempt,
                            } = &q.execution
                        {
                            let (st, s, t, a) = (
                                store2.clone(),
                                session.as_str().to_string(),
                                turn.as_str().to_string(),
                                attempt.as_str().to_string(),
                            );
                            match blocking(move || {
                                super::node_runtime::deliver_mid_turn(
                                    &st,
                                    &s,
                                    &t,
                                    &a,
                                    steve_store::now(),
                                )
                                .map_err(internal)
                            })
                            .await
                            {
                                Ok(said) if !said.is_empty() => {
                                    text.push_str(&super::node_runtime::mid_turn_note(&said))
                                }
                                Ok(_) => {}
                                Err(e) => tracing::warn!("messages into the running turn: {e:?}"),
                            }
                        }
                        ToolResult::Completed {
                            end_turn,
                            parts: vec![Part::Text {
                                text: super::tool_service::bound_result(&q.name, text),
                            }],
                            structured: None,
                        }
                    }
                    Err(text) => ToolResult::Failed {
                        error: Error::new(
                            Code::Invalid,
                            super::tool_service::bound_result(&q.name, text),
                        ),
                    },
                },
            };
            let result = blocking(move || {
                ledger.complete(&encoded, &result, steve_store::now())?;
                Ok(result)
            })
            .await?;
            Ok::<_, Error>(result)
        });
        match tokio::time::timeout(std::time::Duration::from_millis(wait_ms), task).await {
            Ok(Ok(Ok(result))) => Ok(result),
            _ => {
                let ledger = self.ledger.clone();
                blocking(move || ledger.unknown(&status_key, steve_store::now())).await?;
                Ok(ToolResult::Unknown { operation: op })
            }
        }
    }
    async fn call_status(&self, key: ToolKey) -> ApiResult<ToolResult> {
        self.saved(&key, None, None)
            .await?
            .ok_or_else(|| Error::new(Code::Invalid, "unknown ToolKey"))
    }
    async fn cancel_call(&self, key: ToolKey) -> ApiResult<ToolResult> {
        let (store, node, ledger) = (self.store.clone(), self.node.clone(), self.ledger.clone());
        let encoded = Self::key(&key)?;
        let exec = key.execution.clone();
        let (store2, ledger2, encoded2) = (store.clone(), ledger.clone(), encoded.clone());
        let (current, row) = blocking(move || {
            let current = caller(&store2, &node, &exec, false)?;
            let row = ledger2
                .read(&encoded2, None)?
                .ok_or_else(|| Error::new(Code::Invalid, "unknown ToolKey"))?;
            if requires_diagnostics_recheck(&row.name, None, &row.result) {
                super::diagnostics::authorize_cached(&store2, &current, &row.result)
                    .map_err(|_| denied())?;
            }
            Ok((current, row))
        })
        .await?;
        self.authorize_cached_row(&current, &row.name, None).await?;
        blocking(move || {
            ledger.cancel(&encoded, steve_store::now())?;
            Ok(())
        })
        .await?;
        match row.result {
            ToolResult::Running { operation } => Ok(ToolResult::Unknown { operation }),
            r => Ok(r),
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::super::node_runtime::{Binding, NodeDomain, NodeRuntime, Sink};
    use super::*;
    use serde_json::json;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use steve_node_api::testkit::{FakeNode, build};
    pub(crate) struct Ends;
    impl NodeDomain for Ends {
        fn turn_ended(&self, _: &str, _: Option<&str>, _: &str, _: Option<String>) {}
    }
    pub(crate) struct Host {
        pub dir: tempfile::TempDir,
        pub store: Store,
        pub exec: ExecutionRef,
        pub _rt: Arc<NodeRuntime>,
        pub _node: Arc<FakeNode>,
    }
    pub(crate) async fn fixture(files: Vec<steve_store::FileRef>) -> Host {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(
            dir.path().join("steve.sqlite3"),
            steve_store::FnPublisher(|_| {}),
        )
        .unwrap();
        fixture_on(dir, store, files).await
    }
    /// An item `i1` with session `s1` bound to a fake Node, its turn running, on `store`.
    pub(crate) async fn fixture_on(
        dir: tempfile::TempDir,
        store: Store,
        files: Vec<steve_store::FileRef>,
    ) -> Host {
        store.ensure_workspace().unwrap();
        steve_store::testkit::hub::node_fixtures::seed_items_and_sessions_for_turn_ended(&store)
            .unwrap();
        let node = FakeNode::new("local");
        let rt = NodeRuntime::new(store.clone(), node.clone(), Arc::new(Ends));
        node.connect(Arc::new(Sink(Arc::downgrade(&rt))));
        rt.start();
        let mut policy = build::policy();
        policy.tools = GrantId::new("hub").unwrap();
        rt.bind(&Binding {
            session: "s1".into(),
            resource: "item:i1".into(),
            prepare: PrepareKind::Scratch,
            choice: build::choice(),
            policy,
        })
        .unwrap();
        for _ in 0..200 {
            let phase =
                steve_store::testkit::hub::node_checks::binding_phase_by_session(&store, "s1")
                    .unwrap();
            if phase == "ready" {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        rt.prompt("s1", "hello", "user", &files).unwrap();
        let exec = steve_store::testkit::hub::node_checks::attempt_execution(&store).unwrap();
        Host {
            dir,
            store,
            exec: serde_json::from_str(&exec).unwrap(),
            _rt: rt,
            _node: node,
        }
    }
    struct Mock {
        calls: AtomicUsize,
        gate: Option<Arc<tokio::sync::Notify>>,
    }
    #[async_trait]
    impl Service for Mock {
        fn catalog(&self) -> Vec<ToolDescriptor> {
            vec![ToolDescriptor {
                name: "test".into(),
                description: "test".into(),
                input_schema: json!({"type":"object"}),
                read_only: false,
                annotations: serde_json::Value::Null,
            }]
        }
        async fn call(&self, _: Session, _: &str, _: serde_json::Value) -> Result<String, String> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            if let Some(gate) = &self.gate {
                gate.notified().await;
            }
            Ok(format!("ok {}", steve_mcp::tools::END))
        }
    }
    async fn request(tools: &NodeTools, exec: ExecutionRef) -> ToolCall {
        ToolCall {
            id: CallId::new("call1").unwrap(),
            catalog: tools.catalog(exec.clone()).await.unwrap().revision,
            execution: exec,
            name: "test".into(),
            args: json!({"a":1,"b":2}),
            deadline: Timestamp(steve_store::now() + 60_000),
        }
    }
    #[tokio::test]
    async fn once_conflict_revocation_and_durable_result() {
        let h = fixture(vec![]).await;
        let tools =
            NodeTools::open(h.store.clone(), NodeId::new("local").unwrap(), h.dir.path()).unwrap();
        let service = Arc::new(Mock {
            calls: AtomicUsize::new(0),
            gate: None,
        });
        tools.install(service.clone()).unwrap();
        let q = request(&tools, h.exec.clone()).await;
        // either call may take the fence first (the ledger runs on blocking threads): one runs,
        // the other sees it running or done
        let (a, b) = tokio::join!(tools.call(q.clone()), tools.call(q.clone()));
        let (a, b) = (a.unwrap(), b.unwrap());
        let (won, other) = if matches!(a, ToolResult::Completed { .. }) {
            (a, b)
        } else {
            (b, a)
        };
        assert!(matches!(won, ToolResult::Completed { end_turn: true, .. }));
        assert!(matches!(
            other,
            ToolResult::Running { .. } | ToolResult::Completed { .. }
        ));
        assert_eq!(service.calls.load(Ordering::SeqCst), 1);
        let mut same = q.clone();
        same.args = serde_json::from_str("{\"b\":2,\"a\":1}").unwrap();
        assert!(matches!(
            tools.call(same).await.unwrap(),
            ToolResult::Completed { .. }
        ));
        let mut changed = q.clone();
        changed.args = json!({"a":3});
        assert_eq!(tools.call(changed).await.unwrap_err().code, Code::Conflict);
        drop(tools);
        let tools =
            NodeTools::open(h.store.clone(), NodeId::new("local").unwrap(), h.dir.path()).unwrap();
        assert!(matches!(
            tools.call(q.clone()).await.unwrap(),
            ToolResult::Completed { .. }
        ));
        assert!(matches!(
            tools.cancel_call(q.key()).await.unwrap(),
            ToolResult::Completed { .. }
        ));
        let other = NodeTools::open(
            h.store.clone(),
            NodeId::new("other").unwrap(),
            &h.dir.path().join("other"),
        )
        .unwrap();
        assert_eq!(
            other.call_status(q.key()).await.unwrap_err().code,
            Code::Forbidden
        );
        steve_store::testkit::hub::node_fixtures::end_tool_session(&h.store).unwrap();
        assert_eq!(
            tools.call_status(q.key()).await.unwrap_err().code,
            Code::Forbidden
        );
    }
    /// A harness lists Steve's tools when it connects, before any attempt runs: its session lists
    /// on its own Node with no attempt running, while calls still need the running attempt.
    #[tokio::test]
    async fn a_session_lists_without_an_attempt_on_its_own_node_only() {
        let h = fixture(vec![]).await;
        let mock = || {
            Arc::new(Mock {
                calls: AtomicUsize::new(0),
                gate: None,
            })
        };
        let tools =
            NodeTools::open(h.store.clone(), NodeId::new("local").unwrap(), h.dir.path()).unwrap();
        tools.install(mock()).unwrap();
        let q = request(&tools, h.exec.clone()).await;
        steve_store::testkit::hub::mutations::update_runtime_attempts_state_finished(&h.store)
            .unwrap();
        let s1 = SessionId::new("s1").unwrap();
        let listed = tools.session_catalog(s1.clone()).await.unwrap();
        assert_eq!(listed.tools[0].name, "test");
        assert_eq!(tools.call(q).await.unwrap_err().code, Code::Forbidden);
        let other = NodeTools::open(
            h.store.clone(),
            NodeId::new("other").unwrap(),
            &h.dir.path().join("other"),
        )
        .unwrap();
        other.install(mock()).unwrap();
        assert_eq!(
            other.session_catalog(s1.clone()).await.unwrap_err().code,
            Code::Forbidden
        );
        steve_store::testkit::hub::node_fixtures::end_tool_session(&h.store).unwrap();
        assert_eq!(
            tools.session_catalog(s1).await.unwrap_err().code,
            Code::Forbidden
        );
    }
    /// A Steve tool that does not end the turn (`steve_update`, say).
    struct Plain;
    #[async_trait]
    impl Service for Plain {
        fn catalog(&self) -> Vec<ToolDescriptor> {
            vec![ToolDescriptor {
                name: "test".into(),
                description: "test".into(),
                input_schema: json!({"type":"object"}),
                read_only: false,
                annotations: serde_json::Value::Null,
            }]
        }
        async fn call(&self, _: Session, _: &str, _: serde_json::Value) -> Result<String, String> {
            Ok("ok".into())
        }
    }
    /// A tool whose result is larger than one frame (a 400 KiB read).
    struct Huge;
    #[async_trait]
    impl Service for Huge {
        fn catalog(&self) -> Vec<ToolDescriptor> {
            Plain.catalog()
        }
        async fn call(&self, _: Session, _: &str, _: serde_json::Value) -> Result<String, String> {
            Ok("line \"x\"\n".repeat(40_000))
        }
    }
    /// 2026-11-13: a result over the frame limit reaches the agent cut, with a note, and its answer
    /// to the Node fits in one frame (it used to come back as " is N bytes, over the … limit").
    #[tokio::test]
    async fn an_oversized_result_is_cut_to_fit_a_frame() {
        let h = fixture(vec![]).await;
        let tools =
            NodeTools::open(h.store.clone(), NodeId::new("local").unwrap(), h.dir.path()).unwrap();
        tools.install(Arc::new(Huge)).unwrap();
        let q = request(&tools, h.exec.clone()).await;
        let result = tools.call(q.clone()).await.unwrap();
        let ToolResult::Completed { parts, .. } = &result else {
            panic!("completed: {result:?}")
        };
        let Part::Text { text } = &parts[0] else {
            panic!("text")
        };
        assert!(text.starts_with("line \"x\"\n"), "{}", &text[..40]);
        assert!(text.contains("[Steve cut this test result"), "cut note");
        let answer = steve_node_wire::envelope::Envelope {
            v: steve_node_api::PROTOCOL,
            t: steve_node_wire::envelope::Kind::Res,
            id: "h_1".into(),
            re: Some("n_1".into()),
            m: String::new(),
            generation: 1,
            trace: None,
            deadline_at: 0,
            p: serde_json::to_value(steve_node_wire::envelope::Outcome::Ok(
                serde_json::to_value(&result).unwrap(),
            ))
            .unwrap(),
        };
        answer.encode().expect("the answer fits in one frame");
    }
    /// 2026-11-09: what you say while the agent works reaches it in its next Steve tool's result,
    /// once, as the running turn's own message; it is not queued for a turn of its own.
    #[tokio::test]
    async fn a_message_said_mid_turn_reaches_the_agent_through_a_tool() {
        let h = fixture(vec![]).await;
        let tools =
            NodeTools::open(h.store.clone(), NodeId::new("local").unwrap(), h.dir.path()).unwrap();
        tools.install(Arc::new(Plain)).unwrap();
        h._rt
            .prompt("s1", "顺便把 README 也改了", "me", &[])
            .unwrap();
        assert_eq!(
            steve_store::testkit::hub::node_checks::queued_count_by_session(&h.store, "s1")
                .unwrap(),
            1
        );
        let q = request(&tools, h.exec.clone()).await;
        let ToolResult::Completed {
            parts, end_turn, ..
        } = tools.call(q.clone()).await.unwrap()
        else {
            panic!("completed")
        };
        assert!(!end_turn);
        let Part::Text { text } = &parts[0] else {
            panic!("text")
        };
        assert!(text.starts_with("ok"), "{text}");
        assert!(text.contains("1. 顺便把 README 也改了"), "{text}");
        assert_eq!(
            steve_store::testkit::hub::node_checks::queued_count_by_session(&h.store, "s1")
                .unwrap(),
            0
        );
        assert_eq!(
            steve_store::testkit::hub::node_fixtures::submitted_midturn_message_count(
                &h.store,
                "s1",
                "顺便把 README 也改了"
            )
            .unwrap(),
            1
        );
        assert_eq!(
            steve_store::testkit::hub::node_fixtures::midturn_event_count(&h.store, "s1").unwrap(),
            1
        );
        // the same call again gives the same result; another call has nothing new
        let ToolResult::Completed { parts: again, .. } = tools.call(q.clone()).await.unwrap()
        else {
            panic!("completed")
        };
        assert_eq!(again, parts);
        let mut next = q.clone();
        next.id = CallId::new("call2").unwrap();
        let ToolResult::Completed { parts, .. } = tools.call(next).await.unwrap() else {
            panic!("completed")
        };
        assert_eq!(parts, vec![Part::Text { text: "ok".into() }]);
    }
    #[tokio::test]
    async fn item_gate_stops_new_tools_but_keeps_known_results_readable() {
        let h = fixture(vec![]).await;
        let tools =
            NodeTools::open(h.store.clone(), NodeId::new("local").unwrap(), h.dir.path()).unwrap();
        let service = Arc::new(Mock {
            calls: AtomicUsize::new(0),
            gate: None,
        });
        tools.install(service.clone()).unwrap();
        let q = request(&tools, h.exec.clone()).await;
        assert!(matches!(
            tools.call(q.clone()).await.unwrap(),
            ToolResult::Completed { .. }
        ));
        // The running attempt has not ended or received cancellation yet. Both a prerequisite wait
        // and a paused item must nevertheless revoke fresh calls.
        for (index, paused) in [false, true].into_iter().enumerate() {
            steve_store::testkit::hub::node_fixtures::block_tools_for_prerequisite(
                &h.store, paused,
            )
            .unwrap();
            assert_eq!(
                tools.catalog(h.exec.clone()).await.unwrap_err().code,
                Code::Forbidden
            );
            let mut fresh = q.clone();
            fresh.id = CallId::new(format!("revoked{index}")).unwrap();
            assert_eq!(tools.call(fresh).await.unwrap_err().code, Code::Forbidden);
            assert!(matches!(
                tools.call(q.clone()).await.unwrap(),
                ToolResult::Completed { .. }
            ));
            assert!(matches!(
                tools.call_status(q.key()).await.unwrap(),
                ToolResult::Completed { .. }
            ));
        }
        assert_eq!(service.calls.load(Ordering::SeqCst), 1);
    }

    /// The service catalog is read between initial authorization and the durable call fence.
    /// Change persisted state there to deterministically exercise the second authorization.
    #[tokio::test]
    async fn prerequisite_management_is_rechecked_after_the_call_fence() {
        struct Changes {
            store: Store,
            armed: std::sync::atomic::AtomicBool,
            replace: bool,
            calls: AtomicUsize,
        }
        #[async_trait]
        impl Service for Changes {
            fn catalog(&self) -> Vec<ToolDescriptor> {
                if self.armed.swap(false, Ordering::SeqCst) {
                    steve_store::testkit::hub::node_fixtures::replace_prerequisite_manager(
                        &self.store,
                        self.replace,
                    )
                    .unwrap();
                }
                ["test", super::super::item_mcp::DEPENDENCIES]
                    .into_iter()
                    .map(|name| ToolDescriptor {
                        name: name.into(),
                        description: "test".into(),
                        input_schema: json!({"type":"object"}),
                        read_only: false,
                        annotations: serde_json::Value::Null,
                    })
                    .collect()
            }
            async fn call(
                &self,
                _: Session,
                _: &str,
                _: serde_json::Value,
            ) -> Result<String, String> {
                self.calls.fetch_add(1, Ordering::SeqCst);
                Ok("ok".into())
            }
        }
        for (name, replace, allowed) in [
            ("test", false, false),
            (super::super::item_mcp::DEPENDENCIES, false, true),
            (super::super::item_mcp::DEPENDENCIES, true, false),
        ] {
            let h = fixture(vec![]).await;
            h.store
                .bots()
                .seed(
                    "manager",
                    false,
                    &steve_store::NewBot {
                        name: "Manager".into(),
                        ..Default::default()
                    },
                    "default",
                )
                .unwrap();
            steve_store::testkit::hub::node_fixtures::seed_prerequisite_and_manager(&h.store)
                .unwrap();
            let tools =
                NodeTools::open(h.store.clone(), NodeId::new("local").unwrap(), h.dir.path())
                    .unwrap();
            let service = Arc::new(Changes {
                store: h.store.clone(),
                armed: false.into(),
                replace,
                calls: AtomicUsize::new(0),
            });
            tools.install(service.clone()).unwrap();
            let mut q = request(&tools, h.exec.clone()).await;
            q.name = name.into();
            q.args = json!({"action":"get"});
            service.armed.store(true, Ordering::SeqCst);
            let r = tools.call(q).await.unwrap();
            if allowed {
                assert!(matches!(r, ToolResult::Completed { .. }), "{r:?}");
            } else {
                assert!(matches!(r, ToolResult::Failed { error } if error.code == Code::Forbidden));
            }
            assert_eq!(service.calls.load(Ordering::SeqCst), usize::from(allowed));
        }
    }

    #[tokio::test]
    async fn bot_membership_authorizes_cross_home_tools_and_revokes_them() {
        let h = fixture(vec![]).await;
        steve_store::testkit::hub::node_fixtures::seed_bot_foreign_workspace(&h.store).unwrap();
        h.store
            .bots()
            .seed(
                "shared_bot",
                false,
                &steve_store::NewBot {
                    name: "Shared worker".into(),
                    ..Default::default()
                },
                "other",
            )
            .unwrap();
        h.store
            .bots()
            .set_workspaces("shared_bot", &["other".into(), "default".into()])
            .unwrap();
        steve_store::testkit::hub::node_fixtures::assign_shared_bot(&h.store).unwrap();
        let tools =
            NodeTools::open(h.store.clone(), NodeId::new("local").unwrap(), h.dir.path()).unwrap();
        let service = Arc::new(Mock {
            calls: AtomicUsize::new(0),
            gate: None,
        });
        tools.install(service.clone()).unwrap();
        let q = request(&tools, h.exec.clone()).await;
        assert!(matches!(
            tools.call(q.clone()).await.unwrap(),
            ToolResult::Completed { .. }
        ));
        h.store
            .bots()
            .set_workspaces("shared_bot", &["other".into()])
            .unwrap();
        assert_eq!(
            tools.catalog(h.exec.clone()).await.unwrap_err().code,
            Code::Forbidden
        );
        let mut revoked = q.clone();
        revoked.id = CallId::new("membership_revoked").unwrap();
        assert_eq!(tools.call(revoked).await.unwrap_err().code, Code::Forbidden);
        h.store
            .bots()
            .set_workspaces("shared_bot", &["other".into(), "default".into()])
            .unwrap();
        steve_store::testkit::hub::node_fixtures::set_bots_enabled(&h.store).unwrap();
        let mut disabled = q;
        disabled.id = CallId::new("bot_disabled").unwrap();
        assert_eq!(
            tools.call(disabled).await.unwrap_err().code,
            Code::Forbidden
        );
        assert_eq!(service.calls.load(Ordering::SeqCst), 1);
    }
    #[tokio::test]
    async fn timeout_and_cancel_are_uncertain_never_reinvoked() {
        struct GatedService {
            calls: AtomicUsize,
            entered: tokio::sync::Notify,
            release: tokio::sync::Notify,
        }
        #[async_trait]
        impl Service for GatedService {
            fn catalog(&self) -> Vec<ToolDescriptor> {
                Mock {
                    calls: AtomicUsize::new(0),
                    gate: None,
                }
                .catalog()
            }
            async fn call(
                &self,
                _: Session,
                _: &str,
                _: serde_json::Value,
            ) -> Result<String, String> {
                self.calls.fetch_add(1, Ordering::SeqCst);
                self.entered.notify_one();
                self.release.notified().await;
                Ok(format!("ok {}", steve_mcp::tools::END))
            }
        }
        let h = fixture(vec![]).await;
        let tools =
            NodeTools::open(h.store.clone(), NodeId::new("local").unwrap(), h.dir.path()).unwrap();
        let service = Arc::new(GatedService {
            calls: AtomicUsize::new(0),
            entered: tokio::sync::Notify::new(),
            release: tokio::sync::Notify::new(),
        });
        tools.install(service.clone()).unwrap();
        let q = request(&tools, h.exec.clone()).await;
        let call = tokio::spawn({
            let (tools, q) = (tools.clone(), q.clone());
            async move { tools.call(q).await }
        });
        // A wall-clock deadline of 50 ms can expire during authorization or the durable
        // fence. Cancellation there correctly records Failed before any invocation.
        // This case is specifically an already-running side effect: establish that
        // boundary before advancing Tokio time to expire the caller's wait. The fixture
        // has no remote heartbeat transport; its authorization/leases use wall time.
        tokio::time::timeout(
            std::time::Duration::from_secs(10),
            service.entered.notified(),
        )
        .await
        .expect("tool service must be entered before testing its timeout");
        assert_eq!(service.calls.load(Ordering::SeqCst), 1);
        tokio::time::pause();
        tokio::time::advance(std::time::Duration::from_secs(61)).await;
        tokio::time::resume();
        tools.authorized(&h.exec, true).await.unwrap();
        let timed_out = call.await.unwrap().unwrap();
        assert!(
            matches!(timed_out, ToolResult::Unknown { .. }),
            "{timed_out:?}"
        );
        assert!(matches!(
            tools.cancel_call(q.key()).await.unwrap(),
            ToolResult::Unknown { .. }
        ));
        assert!(matches!(
            tools.call(q.clone()).await.unwrap(),
            ToolResult::Unknown { .. }
        ));
        service.release.notify_one();
        // Wait for the detached task's durable result, rather than assuming that a
        // fixed number of scheduler yields is enough for SQLite to finish its write.
        let completed = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                let result = tools.call_status(q.key()).await.unwrap();
                if matches!(result, ToolResult::Completed { .. }) {
                    break result;
                }
                assert!(matches!(result, ToolResult::Unknown { .. }), "{result:?}");
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("released tool must persist its completed result");
        assert!(matches!(completed, ToolResult::Completed { .. }));
        assert_eq!(service.calls.load(Ordering::SeqCst), 1);
    }
    #[tokio::test]
    async fn interrupted_call_is_unknown_on_reopen() {
        let h = fixture(vec![]).await;
        let tools =
            NodeTools::open(h.store.clone(), NodeId::new("local").unwrap(), h.dir.path()).unwrap();
        tools
            .install(Arc::new(Mock {
                calls: AtomicUsize::new(0),
                gate: None,
            }))
            .unwrap();
        let q = request(&tools, h.exec.clone()).await;
        // Crash fixture: accepted intent was durable, its execution/final commit was interrupted.
        tools
            .ledger
            .reserve(Intent {
                key: &NodeTools::key(&q.key()).unwrap(),
                digest: &q.args_digest().unwrap(),
                operation: &OperationId::new("tool_op").unwrap(),
                node: &NodeId::new("local").unwrap(),
                holder: "s1",
                workspace: "default",
                name: "test",
                catalog: &q.catalog,
                deadline: 999,
                at: 1,
            })
            .unwrap();
        drop(tools);
        let tools =
            NodeTools::open(h.store.clone(), NodeId::new("local").unwrap(), h.dir.path()).unwrap();
        assert!(matches!(
            tools.call(q).await.unwrap(),
            ToolResult::Unknown { .. }
        ));
    }

    /// Past MAX_CALLS running calls, one more is refused before its ledger row exists (plainly
    /// not executed), and goes through once a slot is free.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn calls_past_the_bound_are_refused_before_the_ledger() {
        let h = fixture(vec![]).await;
        let tools =
            NodeTools::open(h.store.clone(), NodeId::new("local").unwrap(), h.dir.path()).unwrap();
        let gate = Arc::new(tokio::sync::Notify::new());
        let service = Arc::new(Mock {
            calls: AtomicUsize::new(0),
            gate: Some(gate.clone()),
        });
        tools.install(service.clone()).unwrap();
        let q = request(&tools, h.exec.clone()).await;
        let mut running = vec![];
        for i in 0..MAX_CALLS {
            let mut c = q.clone();
            c.id = CallId::new(format!("busy{i}")).unwrap();
            let t = tools.clone();
            running.push(tokio::spawn(async move { t.call(c).await }));
        }
        for _ in 0..500 {
            if service.calls.load(Ordering::SeqCst) == MAX_CALLS {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        assert_eq!(service.calls.load(Ordering::SeqCst), MAX_CALLS);
        let mut over = q.clone();
        over.id = CallId::new("over").unwrap();
        assert_eq!(
            tools.call(over.clone()).await.unwrap_err().code,
            Code::Exhausted
        );
        let row = tools
            .ledger
            .read(&NodeTools::key(&over.key()).unwrap(), None)
            .unwrap();
        assert!(row.is_none(), "a refused call leaves nothing uncertain");
        for _ in 0..500 {
            if running.iter().all(|t| t.is_finished()) {
                break;
            }
            gate.notify_waiters();
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        for t in running {
            assert!(matches!(
                t.await.unwrap().unwrap(),
                ToolResult::Completed { .. }
            ));
        }
        let open = tools.clone();
        let late = tokio::spawn(async move { open.call(over).await });
        for _ in 0..500 {
            if late.is_finished() {
                break;
            }
            gate.notify_waiters();
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        assert!(matches!(
            late.await.unwrap().unwrap(),
            ToolResult::Completed { .. }
        ));
    }

    /// The bridge on the Hub's real ToolService (not a stand-in): the catalog is the MCP one, a
    /// Steve tool runs for the bound session and changes its item, and an ended session is refused
    /// before anything runs.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_real_tool_service_runs_for_the_bound_session_only() {
        steve_modules::net::forbid_in_this_process();
        let dir = tempfile::tempdir().unwrap();
        let h = dir.path().to_path_buf();
        let vars: std::collections::HashMap<&str, String> = [
            ("HOME", h.display().to_string()),
            ("STEVE_HOME", h.join("steve").display().to_string()),
            ("STEVE_HOST", "127.0.0.1".into()),
            ("STEVE_PUBLIC_URL", "http://127.0.0.1:9".into()),
            ("STEVE_DEV_LOGIN", "1".into()),
            ("STEVE_REPO", "/nonexistent".into()),
            ("STEVE_VAULT_KEYSTORE", "file".into()),
            ("STEVE_FORBID_REAL_HOSTS", "1".into()),
            ("CLAUDE_CODE_EXECUTABLE", "/usr/bin/false".into()),
            ("STEVE_ADAPTER_CLAUDE", "/usr/bin/false".into()),
            ("STEVE_ADAPTER_CODEX", "/usr/bin/false".into()),
            ("STEVE_WEB_DIR", h.join("no-web").display().to_string()),
            // the test opens the Node's tools port itself, so the Hub builds no Node
            ("STEVE_NO_RESUME", "1".into()),
        ]
        .into_iter()
        .collect();
        let get = move |k: &str| vars.get(k).cloned();
        let cfg = Arc::new(crate::config::Config::from_vars(&get).unwrap());
        for d in [&cfg.data_dir, &cfg.worktrees, &cfg.scratch] {
            std::fs::create_dir_all(d).unwrap();
        }
        // The Hub now owns its default local job host. Exercise a separate test bridge with
        // the real ToolService without opening that host's exclusive ledger a second time.
        let w = super::super::wire_with(
            &cfg,
            &crate::bus::Bus::new(std::sync::Arc::new(steve_runtime::cache::Caches::new(
                Default::default(),
            ))),
            Arc::new(get),
        )
        .unwrap();
        let store = Store::open(cfg.db_path(), steve_store::FnPublisher(|_| {})).unwrap();
        let home = cfg.data_dir.join("test-tool-bridge");
        let host = fixture_on(dir, store.clone(), vec![]).await;
        store
            .bots()
            .seed(
                "management_bot",
                false,
                &steve_store::NewBot {
                    name: "Management worker".into(),
                    ..Default::default()
                },
                "default",
            )
            .unwrap();
        steve_store::testkit::hub::node_fixtures::assign_management_bot(&store).unwrap();
        let tools = NodeTools::open(store.clone(), NodeId::new("local").unwrap(), &home).unwrap();
        tools.install(w.tool_service.clone()).unwrap();

        let catalog = tools.catalog(host.exec.clone()).await.unwrap();
        let names: Vec<&str> = catalog.tools.iter().map(|t| t.name.as_str()).collect();
        let mcp: Vec<String> = w
            .tool_service
            .session_catalog(&store.sessions().get("s1").unwrap().unwrap())
            .await
            .into_iter()
            .map(|t| t.name)
            .collect();
        assert_eq!(names, mcp, "the same tools as the MCP endpoint");
        assert!(names.contains(&steve_mcp::tools::UPDATE));
        assert_eq!(names.len(), steve_modules::caps::tools::CORE.len());
        assert!(!names.contains(&super::super::mcp_extra::REPLY_SOURCE));
        let unique: std::collections::HashSet<_> = names.iter().copied().collect();
        assert_eq!(
            unique.len(),
            names.len(),
            "each real catalog tool occurs once"
        );
        for descriptor in &catalog.tools {
            assert!(descriptor.input_schema.is_object(), "{}", descriptor.name);
        }
        w.tool_service
            .mcp
            .store
            .diagnostics()
            .capture("default", "i1", "test-owner", Some(1))
            .unwrap();
        // Exercise the real Hub port: search returns an unpinned definition and generic call
        // invokes it without changing the Bot's pins or granting a research/management caller.
        let found = tools
            .call(ToolCall {
                id: CallId::new("discover_unpinned").unwrap(),
                execution: host.exec.clone(),
                catalog: catalog.revision.clone(),
                name: steve_modules::caps::tools::SEARCH.into(),
                args: json!({"query":"steve_item_read"}),
                deadline: Timestamp(steve_store::now() + 60_000),
            })
            .await
            .unwrap();
        let ToolResult::Completed { parts, .. } = found else {
            panic!("{found:?}")
        };
        let Part::Text { text } = &parts[0] else {
            panic!("missing text")
        };
        let discovered: serde_json::Value = serde_json::from_str(text).unwrap();
        assert_eq!(discovered["tools"][0]["name"], "steve_item_read");
        assert_eq!(
            discovered["tools"][0]["annotations"]["steve"]["source"],
            "steve"
        );
        let called = tools
            .call(ToolCall {
                id: CallId::new("invoke_unpinned").unwrap(),
                execution: host.exec.clone(),
                catalog: catalog.revision.clone(),
                name: steve_modules::caps::tools::CALL.into(),
                args: json!({"name":"steve_item_read", "arguments":{"id":"i1"}}),
                deadline: Timestamp(steve_store::now() + 60_000),
            })
            .await
            .unwrap();
        assert!(matches!(called, ToolResult::Completed { .. }), "{called:?}");
        assert!(
            store
                .read(|c| steve_store::caps::tools::ToolRows(c).pins("management_bot"))
                .unwrap()
                .is_empty()
        );
        let complete = w.tool_service.catalog();
        for name in ["steve_items_search", "steve_item_read", "steve_debug"] {
            assert!(
                complete.iter().find(|t| t.name == name).unwrap().read_only,
                "{name}"
            );
        }
        assert!(
            !complete
                .iter()
                .find(|t| t.name == "steve_item_dependencies")
                .unwrap()
                .read_only
        );
        for (name, args) in [
            ("steve_items_search", json!({"query": "test"})),
            ("steve_item_read", json!({"id": "i1"})),
            ("steve_item_dependencies", json!({"action": "get"})),
            ("steve_debug", json!({"action":"explain","item_id":"i1"})),
        ] {
            // Non-core built-ins named in the brief remain callable through the registry.
            let result = tools
                .call(ToolCall {
                    id: CallId::new(format!("management_{name}")).unwrap(),
                    catalog: catalog.revision.clone(),
                    execution: host.exec.clone(),
                    name: name.into(),
                    args,
                    deadline: Timestamp(steve_store::now() + 60_000),
                })
                .await
                .unwrap();
            assert!(
                matches!(result, ToolResult::Completed { .. }),
                "{name}: {result:?}"
            );
        }
        // Let the real async recorder drain, then verify nested wrappers did not duplicate
        // observations and diagnostic reads did not generate their own feedback loop.
        let mut drained = false;
        for _ in 0..100 {
            let view = w
                .tool_service
                .mcp
                .store
                .diagnostics()
                .explain("default", "i1")
                .unwrap();
            if view["coverage"]["instance_pending"] == 0 {
                drained = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(drained, "diagnostic recorder did not drain");
        let observed = store
            .diagnostics()
            .events(
                "default",
                "i1",
                steve_store::diagnostics::Filter {
                    kind: Some("tool.call".into()),
                    ..Default::default()
                },
            )
            .unwrap();
        let calls = observed["events"].as_array().unwrap();
        assert_eq!(
            calls.len(),
            5,
            "one observation per actual non-debug invocation: {observed}"
        );
        assert!(
            calls
                .iter()
                .all(|event| event["details"]["rpc_method"] != "steve_debug")
        );
        assert!(
            calls
                .iter()
                .all(|event| event["attempt_id"] == host.exec.attempt().as_str())
        );

        let call = |id: &str| ToolCall {
            id: CallId::new(id).unwrap(),
            catalog: catalog.revision.clone(),
            execution: host.exec.clone(),
            name: steve_mcp::tools::UPDATE.into(),
            args: json!({"now": "bridging tools", "plan": [{"step": "bridge", "done": false}]}),
            deadline: Timestamp(steve_store::now() + 60_000),
        };
        let r = tools.call(call("u1")).await.unwrap();
        assert!(matches!(r, ToolResult::Completed { .. }), "{r:?}");
        let now: String = steve_store::testkit::hub::node_fixtures::item_progress(&store).unwrap();
        assert_eq!(now, "bridging tools", "the tool ran for the bound item");

        // A prerequisite entered through the UI must not strand the current Node agent before it
        // can register a durable wait. Only dependency management survives, not tools or files.
        let origin = store
            .messages()
            .add(
                "default",
                "user",
                "manage this item",
                Some("i1"),
                &json!(null),
                steve_core::thread::MAIN,
            )
            .unwrap();
        store
            .write(|w| {
                steve_store::thread::record_dispatch(
                    w,
                    "default",
                    steve_core::thread::MAIN,
                    &origin,
                    "i1",
                    None,
                    false,
                    true,
                    steve_store::now(),
                )
            })
            .unwrap();
        steve_store::testkit::hub::node_fixtures::seed_items_and_item_deps(&store).unwrap();
        let restricted = tools.catalog(host.exec.clone()).await.unwrap();
        assert_eq!(
            restricted
                .tools
                .iter()
                .map(|t| t.name.as_str())
                .collect::<std::collections::BTreeSet<_>>(),
            std::collections::BTreeSet::from([
                super::super::item_mcp::DEPENDENCIES,
                super::super::diagnostics::TOOL
            ])
        );
        let debug_query = ToolCall {
            id: CallId::new("waiting_debug").unwrap(),
            catalog: restricted.revision.clone(),
            execution: host.exec.clone(),
            name: super::super::diagnostics::TOOL.into(),
            args: json!({"action":"explain","item_id":"i1"}),
            deadline: Timestamp(steve_store::now() + 60_000),
        };
        let queried = tools.call(debug_query.clone()).await.unwrap();
        let ToolResult::Completed { ref parts, .. } = queried else {
            panic!("{queried:?}")
        };
        let Part::Text { text } = &parts[0] else {
            panic!("missing diagnostic text")
        };
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(text).unwrap()["access"],
            "full"
        );
        assert_eq!(
            tools.call(call("no_update")).await.unwrap_err().code,
            Code::Forbidden
        );
        let mut deliver = call("no_deliver");
        deliver.name = steve_mcp::tools::DELIVER.into();
        assert_eq!(tools.call(deliver).await.unwrap_err().code, Code::Forbidden);
        assert_eq!(
            authorize(&store, &NodeId::new("local").unwrap(), &host.exec, true)
                .unwrap_err()
                .code,
            Code::Forbidden,
            "file/exec authorization remains gated",
        );
        for (id, args, ends) in [
            ("dep_get", json!({"action":"get"}), false),
            (
                "dep_wait",
                json!({"action":"wait","deps":["dep"],"reason":"wait for isolation","resume":"automatic"}),
                true,
            ),
            ("dep_readback", json!({"action":"get"}), false),
        ] {
            let r = tools
                .call(ToolCall {
                    id: CallId::new(id).unwrap(),
                    catalog: restricted.revision.clone(),
                    execution: host.exec.clone(),
                    name: super::super::item_mcp::DEPENDENCIES.into(),
                    args,
                    deadline: Timestamp(steve_store::now() + 60_000),
                })
                .await
                .unwrap();
            assert!(
                matches!(r, ToolResult::Completed { end_turn, .. } if end_turn == ends),
                "{id}: {r:?}"
            );
        }
        let wait = store.dependency_waits().get("i1").unwrap().unwrap();
        assert_eq!(wait.state, "waiting");
        assert_eq!(wait.resume, "automatic");
        let created: i64 =
            steve_store::testkit::hub::node_fixtures::item_deps_created_i1_dep(&store).unwrap();
        assert_eq!(
            created, 123,
            "registering the wait preserves the UI's original edge"
        );
        // A saved read remains a disclosure: changing the originating audience revokes full
        // diagnostic receipts, including replay/status/cancel paths that bypass ToolService.
        steve_store::testkit::hub::node_fixtures::set_messages_space_chan(&store, &origin).unwrap();
        assert_eq!(
            tools.call(debug_query.clone()).await.unwrap_err().code,
            Code::Forbidden
        );
        assert_eq!(
            tools.call_status(debug_query.key()).await.unwrap_err().code,
            Code::Forbidden
        );
        assert_eq!(
            tools.cancel_call(debug_query.key()).await.unwrap_err().code,
            Code::Forbidden
        );
        let mut safe_query = debug_query.clone();
        safe_query.id = CallId::new("shared_debug").unwrap();
        let ToolResult::Completed { parts, .. } = tools.call(safe_query).await.unwrap() else {
            panic!("safe summary unavailable")
        };
        let Part::Text { text } = &parts[0] else {
            panic!("missing safe projection")
        };
        let safe: serde_json::Value = serde_json::from_str(text).unwrap();
        assert_eq!(safe["access"], "summary");
        assert!(safe.get("state").is_none());
        let mut forbidden = debug_query.clone();
        forbidden.id = CallId::new("shared_events").unwrap();
        forbidden.args = json!({"action":"events","item_id":"i1"});
        assert!(matches!(
            tools.call(forbidden).await.unwrap(),
            ToolResult::Failed { .. }
        ));

        let before_end = steve_store::testkit::hub::node_fixtures::item_progress(&store).unwrap();
        steve_store::testkit::hub::node_fixtures::end_tool_session(&store).unwrap();
        let mut late = call("u2");
        late.args = json!({"now": "too late", "plan": []});
        let e = tools.call(late).await.unwrap_err();
        assert_eq!(e.code, Code::Forbidden, "{e:?}");
        let now: String = steve_store::testkit::hub::node_fixtures::item_progress(&store).unwrap();
        assert_eq!(now, before_end, "nothing ran for an ended session");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn research_calendar_cached_toolkey_rechecks_cal_read_on_replay_and_cancel() {
        use steve_channel_api::ExternalBoundary;
        use steve_store::channel_spaces::{account_settings, registration, v2 as space_v2};
        use steve_store::jobs::{JobKind, NewJob, NewJobAttempt, StartJob};

        steve_modules::net::forbid_in_this_process();
        let dir = tempfile::tempdir().unwrap();
        let h = dir.path().to_path_buf();
        let vars: std::collections::HashMap<&str, String> = [
            ("HOME", h.display().to_string()),
            ("STEVE_HOME", h.join("steve").display().to_string()),
            ("STEVE_HOST", "127.0.0.1".into()),
            ("STEVE_PUBLIC_URL", "http://127.0.0.1:9".into()),
            ("STEVE_DEV_LOGIN", "1".into()),
            ("STEVE_REPO", "/nonexistent".into()),
            ("STEVE_VAULT_KEYSTORE", "file".into()),
            ("STEVE_FORBID_REAL_HOSTS", "1".into()),
            ("CLAUDE_CODE_EXECUTABLE", "/usr/bin/false".into()),
            ("STEVE_ADAPTER_CLAUDE", "/usr/bin/false".into()),
            ("STEVE_ADAPTER_CODEX", "/usr/bin/false".into()),
            ("STEVE_WEB_DIR", h.join("no-web").display().to_string()),
            ("STEVE_NO_RESUME", "1".into()),
        ]
        .into_iter()
        .collect();
        let get = move |k: &str| vars.get(k).cloned();
        let cfg = Arc::new(crate::config::Config::from_vars(&get).unwrap());
        for d in [&cfg.data_dir, &cfg.worktrees, &cfg.scratch] {
            std::fs::create_dir_all(d).unwrap();
        }
        let w = super::super::wire_with(
            &cfg,
            &crate::bus::Bus::new(std::sync::Arc::new(steve_runtime::cache::Caches::new(
                Default::default(),
            ))),
            Arc::new(get),
        )
        .unwrap();
        let store = Store::open(cfg.db_path(), steve_store::FnPublisher(|_| {})).unwrap();
        let home = cfg.data_dir.join("test-cal-replay-bridge");
        let host = fixture_on(dir, store.clone(), vec![]).await;
        let tools = NodeTools::open(store.clone(), NodeId::new("local").unwrap(), &home).unwrap();
        tools.install(w.tool_service.clone()).unwrap();

        let now = steve_store::now();
        let me_id = store
            .users()
            .create("owner", "Owner", None, "owner")
            .unwrap();
        let (conn_id, me_party_id, dm_id) = store
            .write(|tx| -> steve_store::Result<(String, String, String)> {
                let me_party = tx
                    .contacts()
                    .me(steve_store::WS, &me_id)?
                    .expect("owner party from Users::create");
                let acc = steve_store::Accounts(tx).insert(
                    steve_store::WS,
                    &steve_store::account_rows::NewAccount {
                        system_id: "ext_ws".into(),
                        family: "ext_ws_user".into(),
                        party_id: me_party.id.clone(),
                        kind: "personal".into(),
                        handle: "realm-cal-replay:id:owner".into(),
                        handle_display: "realm-cal-replay:id:owner".into(),
                        display_name: "Owner".into(),
                        verified: true,
                        confidence: 1.0,
                        source: "connect".into(),
                        source_label: String::new(),
                    },
                )?;
                let conn_id = steve_store::uid("con");
                steve_store::Connections(tx).insert(&steve_store::ConnRow {
                    id: conn_id.clone(),
                    workspace_id: steve_store::WS.into(),
                    account_id: acc.id,
                    adapter: "ext_ws".into(),
                    auth: "credential".into(),
                    granted_scopes: Vec::new(),
                    caps: vec![
                        "msg.receive".into(),
                        "msg.send_as_user".into(),
                        "cal.read".into(),
                    ],
                    disabled_caps: Vec::new(),
                    credential_item: None,
                    status: "ok".into(),
                    health: steve_store::HealthState::default(),
                    config: json!({
                        "channel_messaging": true,
                        "connector": {
                            "version": 2,
                            "id": "cal_replay_ext",
                            "profiles": [
                                { "id": "calendar.v1", "caps": ["cal.read"] }
                            ]
                        }
                    }),
                    last_sync: None,
                    created_by: me_id.clone(),
                    revision: 1,
                    created: now,
                    updated: now,
                })?;
                account_settings::initialize(
                    tx,
                    steve_store::WS,
                    &conn_id,
                    "self",
                    &serde_json::json!([]),
                    now,
                )?;
                registration::create(
                    tx,
                    &registration::Space {
                        ws: steve_store::WS,
                        system: "ext_ws",
                        connection: &conn_id,
                        kind: "dm",
                        external: "oc_cal_replay_dm",
                        name: "",
                        member_count: 0,
                        bot_count: None,
                        membership_verified_conn: None,
                        has_external: false,
                        disclosure: "internal",
                        participation_mode: steve_types::ParticipationMode::Active,
                        platform: Some("feishu"),
                        now,
                    },
                )?;
                let dm_id = steve_store::channel_spaces::rows::by_chat(
                    tx,
                    steve_store::WS,
                    "oc_cal_replay_dm",
                )?
                .into_iter()
                .find(|s| s.connection_id == conn_id)
                .unwrap()
                .id;
                space_v2::update_meta(
                    tx,
                    steve_store::WS,
                    &dm_id,
                    &space_v2::SpaceV2MetaUpdate {
                        avatar_asset_id: None,
                        native_url: None,
                        external_boundary: ExternalBoundary::Unknown,
                        members_complete: false,
                        member_count: None,
                        human_member_count: None,
                        bot_member_count: None,
                        verified_conn: None,
                    },
                    steve_types::SpaceEventKind::Data,
                    now,
                )?;
                Ok((conn_id, me_party.id, dm_id))
            })
            .unwrap();

        let conv = format!("chan:{dm_id}");
        let meta = json!({
            "chan": {
                "message": "cm_cal_replay",
                "space": dm_id,
                "connection": conn_id,
                "mode": "self",
                "party": me_party_id,
                "command": true,
                "owner_only": false,
                "start": true,
            }
        });
        let origin_id = store
            .messages()
            .add(
                steve_store::WS,
                "me",
                "/a 看下我今天的日程",
                None,
                &meta,
                &conv,
            )
            .unwrap();
        let exec_research = store
            .write(|tx| -> steve_store::Result<ExecutionRef> {
                let _ = steve_store::thread::enqueue_revision(
                    tx,
                    &steve_store::NewRevisionTask {
                        ws: steve_store::WS,
                        space: &conv,
                        origin_message_id: &origin_id,
                        user_id: Some(&me_id),
                        project_id: None,
                        conv_json: None,
                        to_item: None,
                        to_reply_to: None,
                        files_json: None,
                        mentions_json: None,
                        reply_to_message_id: None,
                        forced_kind: Some("research"),
                        route_json: None,
                        offer_json: None,
                        prev_receipt_id: None,
                        read_task_intent_key: None,
                    },
                )?;
                let claimed = steve_store::thread::claim_head(
                    tx,
                    steve_store::WS,
                    &conv,
                    "lease_cal_replay",
                    now,
                )?
                .expect("claimed research task");
                let job_id = JobId::new("job_cal_replay").unwrap();
                let attempt_id = AttemptId::new("att_cal_replay").unwrap();
                let exec = ExecutionRef::Job {
                    job: job_id.clone(),
                    attempt: attempt_id.clone(),
                };
                let spec = JobSpec {
                    job: job_id.clone(),
                    run: RunSpec {
                        attempt: attempt_id.clone(),
                        choice: HarnessChoice {
                            harness: "claude-code".into(),
                            model: None,
                            effort: None,
                        },
                        directory: RunDirectory::Scratch,
                        prompt: vec![steve_node_api::Part::Text {
                            text: "看下今天日程".into(),
                        }],
                        policy: ExecutionPolicy {
                            revision: Revision::new("research").unwrap(),
                            permissions: PermissionMode::Plan,
                            sandbox: SandboxRequirement::None,
                            readable: vec![],
                            network: NetworkScope::Unrestricted,
                            tools: GrantId::new(RESEARCH_GRANT).unwrap(),
                        },
                        limits: Limits {
                            deadline: Timestamp(now + 60_000),
                            offline_until: Timestamp(now + 60_000),
                            max_output_bytes: 1 << 20,
                            max_tokens: None,
                            max_cost: None,
                        },
                        continuation: None,
                    },
                    work: JobWork::Research(ResearchJob {
                        cwd: None,
                        readable: vec![],
                        budget: ResearchBudget {
                            max_turns: None,
                            max_tools: None,
                            idle_ms: 30_000,
                        },
                        steve_tools: true,
                        earlier: vec![],
                    }),
                };
                steve_store::node_jobs::create_job_in(
                    tx,
                    &NewJob {
                        id: job_id.as_str(),
                        kind: JobKind::Research,
                        purpose: "research",
                        workspace: steve_store::WS,
                        node: "local",
                        thread_run: Some(&claimed.id),
                    },
                    &NewJobAttempt {
                        id: attempt_id.as_str(),
                        ordinal: 0,
                        model: "m1",
                        operation: "op_cal_replay",
                        execution: &serde_json::to_value(&exec).unwrap(),
                        spec: &serde_json::to_value(&spec).unwrap(),
                        digest: "dig_cal_replay",
                    },
                    &StartJob {
                        request: &json!({}),
                        digest: "dig_cal_replay",
                    },
                    now,
                )?;
                Ok(exec)
            })
            .unwrap();

        let research_catalog = tools.catalog(exec_research.clone()).await.unwrap();
        assert!(
            research_catalog
                .tools
                .iter()
                .any(|t| t.name == steve_calendar::tools::AGENDA)
        );
        let research_cal_call = ToolCall {
            id: CallId::new("cal_replay_research").unwrap(),
            catalog: research_catalog.revision.clone(),
            execution: exec_research.clone(),
            name: steve_calendar::tools::AGENDA.into(),
            args: json!({}),
            deadline: Timestamp(now + 60_000),
        };
        assert!(matches!(
            tools.call(research_cal_call.clone()).await.unwrap(),
            ToolResult::Completed { .. }
        ));

        let session_catalog = tools.catalog(host.exec.clone()).await.unwrap();
        let session_cal_call = ToolCall {
            id: CallId::new("cal_replay_session").unwrap(),
            catalog: session_catalog.revision.clone(),
            execution: host.exec.clone(),
            name: steve_calendar::tools::AGENDA.into(),
            args: json!({}),
            deadline: Timestamp(now + 60_000),
        };
        assert!(matches!(
            tools.call(session_cal_call.clone()).await.unwrap(),
            ToolResult::Completed { .. }
        ));

        // Revoke `cal.read`: cached ToolKey replay/status/cancel for Caller::Research must fail
        // closed with Code::Forbidden while Caller::Session cached read stays unaffected.
        w.tools
            .channels
            .connections()
            .patch(
                &steve_modules::Caller {
                    ws: steve_store::WS.into(),
                    me: me_id,
                },
                &conn_id,
                None,
                Some(vec!["msg.receive".into()]),
            )
            .unwrap();
        let after_catalog = tools.catalog(exec_research).await.unwrap();
        assert!(
            !after_catalog
                .tools
                .iter()
                .any(|t| steve_calendar::tools::handles(&t.name))
        );
        assert_eq!(
            tools
                .call(research_cal_call.clone())
                .await
                .unwrap_err()
                .code,
            Code::Forbidden
        );
        assert_eq!(
            tools
                .call_status(research_cal_call.key())
                .await
                .unwrap_err()
                .code,
            Code::Forbidden
        );
        assert_eq!(
            tools
                .cancel_call(research_cal_call.key())
                .await
                .unwrap_err()
                .code,
            Code::Forbidden
        );

        assert!(matches!(
            tools.call(session_cal_call.clone()).await.unwrap(),
            ToolResult::Completed { .. }
        ));
        assert!(matches!(
            tools.call_status(session_cal_call.key()).await.unwrap(),
            ToolResult::Completed { .. }
        ));
        w.domain.shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn research_command_cached_toolkey_rechecks_tier_c_switch_on_replay_and_cancel() {
        use steve_channel_api::ExternalBoundary;
        use steve_store::channel_spaces::{registration, v2 as space_v2};
        use steve_store::jobs::{JobKind, NewJob, NewJobAttempt, StartJob};

        steve_modules::net::forbid_in_this_process();
        let dir = tempfile::tempdir().unwrap();
        let h = dir.path().to_path_buf();
        let vars: std::collections::HashMap<&str, String> = [
            ("HOME", h.display().to_string()),
            ("STEVE_HOME", h.join("steve").display().to_string()),
            ("STEVE_HOST", "127.0.0.1".into()),
            ("STEVE_PUBLIC_URL", "http://127.0.0.1:9".into()),
            ("STEVE_DEV_LOGIN", "1".into()),
            ("STEVE_REPO", "/nonexistent".into()),
            ("STEVE_VAULT_KEYSTORE", "file".into()),
            ("STEVE_FORBID_REAL_HOSTS", "1".into()),
            ("CLAUDE_CODE_EXECUTABLE", "/usr/bin/false".into()),
            ("STEVE_ADAPTER_CLAUDE", "/usr/bin/false".into()),
            ("STEVE_ADAPTER_CODEX", "/usr/bin/false".into()),
            ("STEVE_WEB_DIR", h.join("no-web").display().to_string()),
            ("STEVE_NO_RESUME", "1".into()),
        ]
        .into_iter()
        .collect();
        let get = move |k: &str| vars.get(k).cloned();
        let cfg = Arc::new(crate::config::Config::from_vars(&get).unwrap());
        for d in [&cfg.data_dir, &cfg.worktrees, &cfg.scratch] {
            std::fs::create_dir_all(d).unwrap();
        }
        let w = super::super::wire_with(
            &cfg,
            &crate::bus::Bus::new(std::sync::Arc::new(steve_runtime::cache::Caches::new(
                Default::default(),
            ))),
            Arc::new(get),
        )
        .unwrap();
        let store = Store::open(cfg.db_path(), steve_store::FnPublisher(|_| {})).unwrap();
        let home = cfg.data_dir.join("test-tierc-replay-bridge");
        let _host = fixture_on(dir, store.clone(), vec![]).await;
        let tools = NodeTools::open(store.clone(), NodeId::new("local").unwrap(), &home).unwrap();
        tools.install(w.tool_service.clone()).unwrap();

        let now = steve_store::now();
        let me_id = store
            .users()
            .create("owner", "Owner", None, "owner")
            .unwrap();
        let (conn_id, me_party_id, sp) = store
            .write(|tx| -> steve_store::Result<(String, String, String)> {
                let me_party = tx
                    .contacts()
                    .me(steve_store::WS, &me_id)?
                    .expect("owner party");
                let acc = steve_store::Accounts(tx).insert(
                    steve_store::WS,
                    &steve_store::account_rows::NewAccount {
                        system_id: "ext_ws".into(),
                        family: "ext_ws_user".into(),
                        party_id: me_party.id.clone(),
                        kind: "personal".into(),
                        handle: "realm-tierc-replay:id:owner".into(),
                        handle_display: "realm-tierc-replay:id:owner".into(),
                        display_name: "Owner".into(),
                        verified: true,
                        confidence: 1.0,
                        source: "connect".into(),
                        source_label: String::new(),
                    },
                )?;
                let conn_id = steve_store::uid("con");
                steve_store::Connections(tx).insert(&steve_store::ConnRow {
                    id: conn_id.clone(),
                    workspace_id: steve_store::WS.into(),
                    account_id: acc.id,
                    adapter: "ext_ws".into(),
                    auth: "credential".into(),
                    granted_scopes: Vec::new(),
                    caps: vec!["msg.receive".into(), "msg.send_as_user".into()],
                    disabled_caps: Vec::new(),
                    credential_item: None,
                    status: "ok".into(),
                    health: steve_store::HealthState::default(),
                    config: json!({"channel_messaging": true}),
                    last_sync: None,
                    created_by: me_id.clone(),
                    revision: 1,
                    created: now,
                    updated: now,
                })?;
                registration::create(
                    tx,
                    &registration::Space {
                        ws: steve_store::WS,
                        system: "ext_ws",
                        connection: &conn_id,
                        kind: "group",
                        external: "oc_tierc_ext",
                        name: "Ext Group",
                        member_count: 3,
                        bot_count: Some(0),
                        membership_verified_conn: Some(&conn_id),
                        has_external: true,
                        disclosure: "public",
                        participation_mode: steve_types::ParticipationMode::Active,
                        platform: Some("feishu"),
                        now,
                    },
                )?;
                let sp = steve_store::channel_spaces::rows::by_chat(
                    tx,
                    steve_store::WS,
                    "oc_tierc_ext",
                )?
                .into_iter()
                .find(|s| s.connection_id == conn_id)
                .unwrap()
                .id;
                space_v2::update_meta(
                    tx,
                    steve_store::WS,
                    &sp,
                    &space_v2::SpaceV2MetaUpdate {
                        avatar_asset_id: None,
                        native_url: None,
                        external_boundary: ExternalBoundary::HasExternal,
                        members_complete: true,
                        member_count: Some(3),
                        human_member_count: Some(3),
                        bot_member_count: Some(0),
                        verified_conn: None,
                    },
                    steve_types::SpaceEventKind::Data,
                    now,
                )?;
                Ok((conn_id, me_party.id, sp))
            })
            .unwrap();

        let conv = format!("chan:{sp}");
        let origin = store
            .messages()
            .add(
                steve_store::WS,
                "me",
                "/a 查最近消息",
                None,
                &json!({
                    "chan": {
                        "message": "cm_tierc_replay",
                        "space": sp,
                        "connection": conn_id,
                        "mode": "self",
                        "party": me_party_id,
                        "act": "reply",
                        "command": true,
                        "owner_only": false,
                        "start": true
                    }
                }),
                &conv,
            )
            .unwrap();
        let exec_research = store
            .write(|tx| -> steve_store::Result<ExecutionRef> {
                let _ = steve_store::thread::enqueue_revision(
                    tx,
                    &steve_store::NewRevisionTask {
                        ws: steve_store::WS,
                        space: &conv,
                        origin_message_id: &origin,
                        user_id: Some(&me_id),
                        project_id: None,
                        conv_json: None,
                        to_item: None,
                        to_reply_to: None,
                        files_json: None,
                        mentions_json: None,
                        reply_to_message_id: None,
                        forced_kind: Some("research"),
                        route_json: None,
                        offer_json: None,
                        prev_receipt_id: None,
                        read_task_intent_key: None,
                    },
                )?;
                let claimed = steve_store::thread::claim_head(
                    tx,
                    steve_store::WS,
                    &conv,
                    "lease_tierc_replay",
                    now,
                )?
                .expect("claimed research");
                let job_id = JobId::new("job_tierc_replay").unwrap();
                let attempt_id = AttemptId::new("att_tierc_replay").unwrap();
                let exec = ExecutionRef::Job {
                    job: job_id.clone(),
                    attempt: attempt_id.clone(),
                };
                let spec = JobSpec {
                    job: job_id.clone(),
                    run: RunSpec {
                        attempt: attempt_id.clone(),
                        choice: HarnessChoice {
                            harness: "claude-code".into(),
                            model: None,
                            effort: None,
                        },
                        directory: RunDirectory::Scratch,
                        prompt: vec![steve_node_api::Part::Text {
                            text: "查最近消息".into(),
                        }],
                        policy: ExecutionPolicy {
                            revision: Revision::new("research").unwrap(),
                            permissions: PermissionMode::Plan,
                            sandbox: SandboxRequirement::None,
                            readable: vec![],
                            network: NetworkScope::Unrestricted,
                            tools: GrantId::new(RESEARCH_GRANT).unwrap(),
                        },
                        limits: Limits {
                            deadline: Timestamp(now + 60_000),
                            offline_until: Timestamp(now + 60_000),
                            max_output_bytes: 1 << 20,
                            max_tokens: None,
                            max_cost: None,
                        },
                        continuation: None,
                    },
                    work: JobWork::Research(ResearchJob {
                        cwd: None,
                        readable: vec![],
                        budget: ResearchBudget {
                            max_turns: None,
                            max_tools: None,
                            idle_ms: 30_000,
                        },
                        steve_tools: true,
                        earlier: vec![],
                    }),
                };
                steve_store::node_jobs::create_job_in(
                    tx,
                    &NewJob {
                        id: job_id.as_str(),
                        kind: JobKind::Research,
                        purpose: "research",
                        workspace: steve_store::WS,
                        node: "local",
                        thread_run: Some(&claimed.id),
                    },
                    &NewJobAttempt {
                        id: attempt_id.as_str(),
                        ordinal: 0,
                        model: "m1",
                        operation: "op_tierc_replay",
                        execution: &serde_json::to_value(&exec).unwrap(),
                        spec: &serde_json::to_value(&spec).unwrap(),
                        digest: "dig_tierc_replay",
                    },
                    &StartJob {
                        request: &json!({}),
                        digest: "dig_tierc_replay",
                    },
                    now,
                )?;
                Ok(exec)
            })
            .unwrap();

        let cat_on = tools.catalog(exec_research.clone()).await.unwrap();
        assert!(cat_on.tools.iter().any(|t| t.name == "steve_im_read"));
        assert!(cat_on.tools.iter().any(|t| t.name == "steve_im_history"));
        let cross_call = ToolCall {
            id: CallId::new("tierc_im_read").unwrap(),
            catalog: cat_on.revision.clone(),
            execution: exec_research.clone(),
            name: "steve_im_read".into(),
            args: json!({"space": &sp, "limit": 5}),
            deadline: Timestamp(now + 60_000),
        };
        let first_res = tools.call(cross_call.clone()).await.unwrap();
        assert!(
            matches!(first_res, ToolResult::Completed { .. }),
            "expected Completed, got {first_res:?}"
        );

        // Flip Tier C switch OFF mid-run: cached cross-source `steve_im_read` replay/status/cancel
        // must immediately fail with `Code::Forbidden`, while Tier A `steve_im_history` stays allowed.
        w.tools
            .channels
            .set_allow_external_command_cross_source_tools(false);
        let cat_off = tools.catalog(exec_research.clone()).await.unwrap();
        assert!(!cat_off.tools.iter().any(|t| t.name == "steve_im_read"));
        assert!(cat_off.tools.iter().any(|t| t.name == "steve_im_history"));
        assert_eq!(
            tools.call(cross_call.clone()).await.unwrap_err().code,
            Code::Forbidden
        );
        assert_eq!(
            tools.call_status(cross_call.key()).await.unwrap_err().code,
            Code::Forbidden
        );
        assert_eq!(
            tools.cancel_call(cross_call.key()).await.unwrap_err().code,
            Code::Forbidden
        );
        w.domain.shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn research_dm_cached_toolkey_rechecks_owner_only_on_member_join() {
        use steve_channel_api::ExternalBoundary;
        use steve_store::channel_spaces::{members, registration, v2 as space_v2};
        use steve_store::jobs::{JobKind, NewJob, NewJobAttempt, StartJob};

        steve_modules::net::forbid_in_this_process();
        let dir = tempfile::tempdir().unwrap();
        let h = dir.path().to_path_buf();
        let vars: std::collections::HashMap<&str, String> = [
            ("HOME", h.display().to_string()),
            ("STEVE_HOME", h.join("steve").display().to_string()),
            ("STEVE_HOST", "127.0.0.1".into()),
            ("STEVE_PUBLIC_URL", "http://127.0.0.1:9".into()),
            ("STEVE_DEV_LOGIN", "1".into()),
            ("STEVE_REPO", "/nonexistent".into()),
            ("STEVE_VAULT_KEYSTORE", "file".into()),
            ("STEVE_FORBID_REAL_HOSTS", "1".into()),
            ("CLAUDE_CODE_EXECUTABLE", "/usr/bin/false".into()),
            ("STEVE_ADAPTER_CLAUDE", "/usr/bin/false".into()),
            ("STEVE_ADAPTER_CODEX", "/usr/bin/false".into()),
            ("STEVE_WEB_DIR", h.join("no-web").display().to_string()),
            ("STEVE_NO_RESUME", "1".into()),
        ]
        .into_iter()
        .collect();
        let get = move |k: &str| vars.get(k).cloned();
        let cfg = Arc::new(crate::config::Config::from_vars(&get).unwrap());
        for d in [&cfg.data_dir, &cfg.worktrees, &cfg.scratch] {
            std::fs::create_dir_all(d).unwrap();
        }
        let w = super::super::wire_with(
            &cfg,
            &crate::bus::Bus::new(std::sync::Arc::new(steve_runtime::cache::Caches::new(
                Default::default(),
            ))),
            Arc::new(get),
        )
        .unwrap();
        let store = Store::open(cfg.db_path(), steve_store::FnPublisher(|_| {})).unwrap();
        let home = cfg.data_dir.join("test-sf1-dm-downgrade");
        let _host = fixture_on(dir, store.clone(), vec![]).await;
        let tools = NodeTools::open(store.clone(), NodeId::new("local").unwrap(), &home).unwrap();
        tools.install(w.tool_service.clone()).unwrap();

        let now = steve_store::now();
        let me_id = store
            .users()
            .create("owner", "Owner", None, "owner")
            .unwrap();
        let (conn_id, me_party_id, sp) = store
            .write(|tx| -> steve_store::Result<(String, String, String)> {
                let me_party = tx
                    .contacts()
                    .me(steve_store::WS, &me_id)?
                    .expect("owner party");
                let acc = steve_store::Accounts(tx).insert(
                    steve_store::WS,
                    &steve_store::account_rows::NewAccount {
                        system_id: "ext_ws".into(),
                        family: "ext_ws_user".into(),
                        party_id: me_party.id.clone(),
                        kind: "personal".into(),
                        handle: "realm-sf1:id:owner".into(),
                        handle_display: "realm-sf1:id:owner".into(),
                        display_name: "Owner".into(),
                        verified: true,
                        confidence: 1.0,
                        source: "connect".into(),
                        source_label: String::new(),
                    },
                )?;
                let conn_id = steve_store::uid("con");
                steve_store::Connections(tx).insert(&steve_store::ConnRow {
                    id: conn_id.clone(),
                    workspace_id: steve_store::WS.into(),
                    account_id: acc.id.clone(),
                    adapter: "ext_ws".into(),
                    auth: "credential".into(),
                    granted_scopes: Vec::new(),
                    caps: vec!["msg.receive".into(), "msg.send_as_user".into()],
                    disabled_caps: Vec::new(),
                    credential_item: None,
                    status: "ok".into(),
                    health: steve_store::HealthState::default(),
                    config: json!({"channel_messaging": true}),
                    last_sync: None,
                    created_by: me_id.clone(),
                    revision: 1,
                    created: now,
                    updated: now,
                })?;
                registration::create(
                    tx,
                    &registration::Space {
                        ws: steve_store::WS,
                        system: "ext_ws",
                        connection: &conn_id,
                        kind: "dm",
                        external: "oc_sf1_priv_dm",
                        name: "Owner DM",
                        member_count: 1,
                        bot_count: Some(0),
                        membership_verified_conn: Some(&conn_id),
                        has_external: false,
                        disclosure: "internal",
                        participation_mode: steve_types::ParticipationMode::Active,
                        platform: Some("feishu"),
                        now,
                    },
                )?;
                let sp = steve_store::channel_spaces::rows::by_chat(
                    tx,
                    steve_store::WS,
                    "oc_sf1_priv_dm",
                )?
                .into_iter()
                .find(|s| s.connection_id == conn_id)
                .unwrap()
                .id;
                members::add(tx, steve_store::WS, &sp, &acc.id, "member", now)?;
                space_v2::update_meta(
                    tx,
                    steve_store::WS,
                    &sp,
                    &space_v2::SpaceV2MetaUpdate {
                        avatar_asset_id: None,
                        native_url: None,
                        external_boundary: ExternalBoundary::InternalOnly,
                        members_complete: true,
                        member_count: Some(1),
                        human_member_count: Some(1),
                        bot_member_count: Some(0),
                        verified_conn: Some(&conn_id),
                    },
                    steve_types::SpaceEventKind::Data,
                    now,
                )?;
                Ok((conn_id, me_party.id, sp))
            })
            .unwrap();

        let conv = format!("chan:{sp}");
        let origin = store
            .messages()
            .add(
                steve_store::WS,
                "me",
                "/a 查我的秘钥和机器人",
                None,
                &json!({
                    "chan": {
                        "message": "cm_sf1_dm",
                        "space": sp,
                        "connection": conn_id,
                        "mode": "self",
                        "party": me_party_id,
                        "act": "reply",
                        "command": true,
                        "owner_only": true,
                        "start": true
                    }
                }),
                &conv,
            )
            .unwrap();
        let exec_research = store
            .write(|tx| -> steve_store::Result<ExecutionRef> {
                let _ = steve_store::thread::enqueue_revision(
                    tx,
                    &steve_store::NewRevisionTask {
                        ws: steve_store::WS,
                        space: &conv,
                        origin_message_id: &origin,
                        user_id: Some(&me_id),
                        project_id: None,
                        conv_json: None,
                        to_item: None,
                        to_reply_to: None,
                        files_json: None,
                        mentions_json: None,
                        reply_to_message_id: None,
                        forced_kind: Some("research"),
                        route_json: None,
                        offer_json: None,
                        prev_receipt_id: None,
                        read_task_intent_key: None,
                    },
                )?;
                let claimed = steve_store::thread::claim_head(
                    tx,
                    steve_store::WS,
                    &conv,
                    "lease_sf1_dm",
                    now,
                )?
                .expect("claimed research");
                let job_id = JobId::new("job_sf1_dm").unwrap();
                let attempt_id = AttemptId::new("att_sf1_dm").unwrap();
                let exec = ExecutionRef::Job {
                    job: job_id.clone(),
                    attempt: attempt_id.clone(),
                };
                let spec = JobSpec {
                    job: job_id.clone(),
                    run: RunSpec {
                        attempt: attempt_id.clone(),
                        choice: HarnessChoice {
                            harness: "claude-code".into(),
                            model: None,
                            effort: None,
                        },
                        directory: RunDirectory::Scratch,
                        prompt: vec![steve_node_api::Part::Text {
                            text: "查秘钥和机器人".into(),
                        }],
                        policy: ExecutionPolicy {
                            revision: Revision::new("research").unwrap(),
                            permissions: PermissionMode::Plan,
                            sandbox: SandboxRequirement::None,
                            readable: vec![],
                            network: NetworkScope::Unrestricted,
                            tools: GrantId::new(RESEARCH_GRANT).unwrap(),
                        },
                        limits: Limits {
                            deadline: Timestamp(now + 60_000),
                            offline_until: Timestamp(now + 60_000),
                            max_output_bytes: 1 << 20,
                            max_tokens: None,
                            max_cost: None,
                        },
                        continuation: None,
                    },
                    work: JobWork::Research(ResearchJob {
                        cwd: None,
                        readable: vec![],
                        budget: ResearchBudget {
                            max_turns: None,
                            max_tools: None,
                            idle_ms: 30_000,
                        },
                        steve_tools: true,
                        earlier: vec![],
                    }),
                };
                steve_store::node_jobs::create_job_in(
                    tx,
                    &NewJob {
                        id: job_id.as_str(),
                        kind: JobKind::Research,
                        purpose: "research",
                        workspace: steve_store::WS,
                        node: "local",
                        thread_run: Some(&claimed.id),
                    },
                    &NewJobAttempt {
                        id: attempt_id.as_str(),
                        ordinal: 0,
                        model: "m1",
                        operation: "op_sf1_dm",
                        execution: &serde_json::to_value(&exec).unwrap(),
                        spec: &serde_json::to_value(&spec).unwrap(),
                        digest: "dig_sf1_dm",
                    },
                    &StartJob {
                        request: &json!({}),
                        digest: "dig_sf1_dm",
                    },
                    now,
                )?;
                Ok(exec)
            })
            .unwrap();

        let cat_on = tools.catalog(exec_research.clone()).await.unwrap();
        let secret_call = ToolCall {
            id: CallId::new("sf1_secret").unwrap(),
            catalog: cat_on.revision.clone(),
            execution: exec_research.clone(),
            name: "steve_tool_call".into(),
            args: json!({"name": "steve_secret_list", "arguments": {}}),
            deadline: Timestamp(now + 60_000),
        };
        let bots_call = ToolCall {
            id: CallId::new("sf1_bots").unwrap(),
            catalog: cat_on.revision.clone(),
            execution: exec_research.clone(),
            name: "steve_bots_list".into(),
            args: json!({}),
            deadline: Timestamp(now + 60_000),
        };
        let kb_call = ToolCall {
            id: CallId::new("sf1_kb").unwrap(),
            catalog: cat_on.revision.clone(),
            execution: exec_research.clone(),
            name: "steve_knowledge_search".into(),
            args: json!({"query": "test"}),
            deadline: Timestamp(now + 60_000),
        };
        for c in [&secret_call, &bots_call, &kb_call] {
            let res = tools.call(c.clone()).await.unwrap();
            assert!(
                matches!(res, ToolResult::Completed { .. }),
                "expected Completed for {} before downgrade, got {res:?}",
                c.name
            );
        }

        // Mid-run, a third external member joins: Tier C remains ON (`FullReadOnly`), so `space_only`
        // stays false, but `owner_only` flips `true -> false`. Cached owner-only ToolKeys MUST fail
        // with `Code::Forbidden` on replay, status, and cancel.
        store
            .write(|tx| {
                registration::describe(tx, &sp, "", 3, Some(0), true, None, now)?;
                space_v2::update_meta(
                    tx,
                    steve_store::WS,
                    &sp,
                    &space_v2::SpaceV2MetaUpdate {
                        avatar_asset_id: None,
                        native_url: None,
                        external_boundary: ExternalBoundary::HasExternal,
                        members_complete: true,
                        member_count: Some(3),
                        human_member_count: Some(3),
                        bot_member_count: Some(0),
                        verified_conn: None,
                    },
                    steve_types::SpaceEventKind::Data,
                    now,
                )?;
                Ok::<_, steve_store::StoreError>(())
            })
            .unwrap();

        for c in [&secret_call, &bots_call, &kb_call] {
            assert_eq!(
                tools.call(c.clone()).await.unwrap_err().code,
                Code::Forbidden,
                "SF-1 replay must forbid {} after owner_only drops",
                c.name
            );
            assert_eq!(
                tools.call_status(c.key()).await.unwrap_err().code,
                Code::Forbidden,
                "SF-1 status must forbid {} after owner_only drops",
                c.name
            );
            assert_eq!(
                tools.cancel_call(c.key()).await.unwrap_err().code,
                Code::Forbidden,
                "SF-1 cancel must forbid {} after owner_only drops",
                c.name
            );
        }
        w.domain.shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn research_tools_call_steve_debug_refused_and_cached_receipt_rechecked() {
        use steve_channel_api::ExternalBoundary;
        use steve_store::channel_spaces::{members, registration, v2 as space_v2};
        use steve_store::jobs::{JobKind, NewJob, NewJobAttempt, StartJob};

        steve_modules::net::forbid_in_this_process();
        let dir = tempfile::tempdir().unwrap();
        let h = dir.path().to_path_buf();
        let vars: std::collections::HashMap<&str, String> = [
            ("HOME", h.display().to_string()),
            ("STEVE_HOME", h.join("steve").display().to_string()),
            ("STEVE_HOST", "127.0.0.1".into()),
            ("STEVE_PUBLIC_URL", "http://127.0.0.1:9".into()),
            ("STEVE_DEV_LOGIN", "1".into()),
            ("STEVE_REPO", "/nonexistent".into()),
            ("STEVE_VAULT_KEYSTORE", "file".into()),
            ("STEVE_FORBID_REAL_HOSTS", "1".into()),
            ("CLAUDE_CODE_EXECUTABLE", "/usr/bin/false".into()),
            ("STEVE_ADAPTER_CLAUDE", "/usr/bin/false".into()),
            ("STEVE_ADAPTER_CODEX", "/usr/bin/false".into()),
            ("STEVE_WEB_DIR", h.join("no-web").display().to_string()),
            ("STEVE_NO_RESUME", "1".into()),
        ]
        .into_iter()
        .collect();
        let get = move |k: &str| vars.get(k).cloned();
        let cfg = Arc::new(crate::config::Config::from_vars(&get).unwrap());
        for d in [&cfg.data_dir, &cfg.worktrees, &cfg.scratch] {
            std::fs::create_dir_all(d).unwrap();
        }
        let w = super::super::wire_with(
            &cfg,
            &crate::bus::Bus::new(std::sync::Arc::new(steve_runtime::cache::Caches::new(
                Default::default(),
            ))),
            Arc::new(get),
        )
        .unwrap();
        let store = Store::open(cfg.db_path(), steve_store::FnPublisher(|_| {})).unwrap();
        let home = cfg.data_dir.join("test-fix1-debug");
        let _host = fixture_on(dir, store.clone(), vec![]).await;
        let tools = NodeTools::open(store.clone(), NodeId::new("local").unwrap(), &home).unwrap();
        tools.install(w.tool_service.clone()).unwrap();

        let now = steve_store::now();
        let me_id = store
            .users()
            .create("owner", "Owner", None, "owner")
            .unwrap();
        let (conn_id, me_party_id, sp) = store
            .write(|tx| -> steve_store::Result<(String, String, String)> {
                let me_party = tx
                    .contacts()
                    .me(steve_store::WS, &me_id)?
                    .expect("owner party");
                let acc = steve_store::Accounts(tx).insert(
                    steve_store::WS,
                    &steve_store::account_rows::NewAccount {
                        system_id: "ext_ws".into(),
                        family: "ext_ws_user".into(),
                        party_id: me_party.id.clone(),
                        kind: "personal".into(),
                        handle: "realm-fix1:id:owner".into(),
                        handle_display: "realm-fix1:id:owner".into(),
                        display_name: "Owner".into(),
                        verified: true,
                        confidence: 1.0,
                        source: "connect".into(),
                        source_label: String::new(),
                    },
                )?;
                let conn_id = steve_store::uid("con");
                steve_store::Connections(tx).insert(&steve_store::ConnRow {
                    id: conn_id.clone(),
                    workspace_id: steve_store::WS.into(),
                    account_id: acc.id.clone(),
                    adapter: "ext_ws".into(),
                    auth: "credential".into(),
                    granted_scopes: Vec::new(),
                    caps: vec!["msg.receive".into(), "msg.send_as_user".into()],
                    disabled_caps: Vec::new(),
                    credential_item: None,
                    status: "ok".into(),
                    health: steve_store::HealthState::default(),
                    config: json!({"channel_messaging": true}),
                    last_sync: None,
                    created_by: me_id.clone(),
                    revision: 1,
                    created: now,
                    updated: now,
                })?;
                registration::create(
                    tx,
                    &registration::Space {
                        ws: steve_store::WS,
                        system: "ext_ws",
                        connection: &conn_id,
                        kind: "dm",
                        external: "oc_fix1_priv_dm",
                        name: "Owner DM",
                        member_count: 1,
                        bot_count: Some(0),
                        membership_verified_conn: Some(&conn_id),
                        has_external: false,
                        disclosure: "internal",
                        participation_mode: steve_types::ParticipationMode::Active,
                        platform: Some("feishu"),
                        now,
                    },
                )?;
                let sp = steve_store::channel_spaces::rows::by_chat(
                    tx,
                    steve_store::WS,
                    "oc_fix1_priv_dm",
                )?
                .into_iter()
                .find(|s| s.connection_id == conn_id)
                .unwrap()
                .id;
                members::add(tx, steve_store::WS, &sp, &acc.id, "member", now)?;
                space_v2::update_meta(
                    tx,
                    steve_store::WS,
                    &sp,
                    &space_v2::SpaceV2MetaUpdate {
                        avatar_asset_id: None,
                        native_url: None,
                        external_boundary: ExternalBoundary::InternalOnly,
                        members_complete: true,
                        member_count: Some(1),
                        human_member_count: Some(1),
                        bot_member_count: Some(0),
                        verified_conn: Some(&conn_id),
                    },
                    steve_types::SpaceEventKind::Data,
                    now,
                )?;
                Ok((conn_id, me_party.id, sp))
            })
            .unwrap();

        let conv = format!("chan:{sp}");
        let origin = store
            .messages()
            .add(
                steve_store::WS,
                "me",
                "/a 检查诊断接口权限",
                None,
                &json!({
                    "chan": {
                        "message": "cm_fix1_dm",
                        "space": sp,
                        "connection": conn_id,
                        "mode": "self",
                        "party": me_party_id,
                        "act": "reply",
                        "command": true,
                        "owner_only": true,
                        "start": true
                    }
                }),
                &conv,
            )
            .unwrap();
        let (exec_research, run_id) = store
            .write(|tx| -> steve_store::Result<(ExecutionRef, String)> {
                let _ = steve_store::thread::enqueue_revision(
                    tx,
                    &steve_store::NewRevisionTask {
                        ws: steve_store::WS,
                        space: &conv,
                        origin_message_id: &origin,
                        user_id: Some(&me_id),
                        project_id: None,
                        conv_json: None,
                        to_item: None,
                        to_reply_to: None,
                        files_json: None,
                        mentions_json: None,
                        reply_to_message_id: None,
                        forced_kind: Some("research"),
                        route_json: None,
                        offer_json: None,
                        prev_receipt_id: None,
                        read_task_intent_key: None,
                    },
                )?;
                let claimed = steve_store::thread::claim_head(
                    tx,
                    steve_store::WS,
                    &conv,
                    "lease_fix1_dm",
                    now,
                )?
                .expect("claimed research");
                let job_id = JobId::new("job_fix1_dm").unwrap();
                let attempt_id = AttemptId::new("att_fix1_dm").unwrap();
                let exec = ExecutionRef::Job {
                    job: job_id.clone(),
                    attempt: attempt_id.clone(),
                };
                let spec = JobSpec {
                    job: job_id.clone(),
                    run: RunSpec {
                        attempt: attempt_id.clone(),
                        choice: HarnessChoice {
                            harness: "claude-code".into(),
                            model: None,
                            effort: None,
                        },
                        directory: RunDirectory::Scratch,
                        prompt: vec![steve_node_api::Part::Text {
                            text: "查诊断信息".into(),
                        }],
                        policy: ExecutionPolicy {
                            revision: Revision::new("research").unwrap(),
                            permissions: PermissionMode::Plan,
                            sandbox: SandboxRequirement::None,
                            readable: vec![],
                            network: NetworkScope::Unrestricted,
                            tools: GrantId::new(RESEARCH_GRANT).unwrap(),
                        },
                        limits: Limits {
                            deadline: Timestamp(now + 60_000),
                            offline_until: Timestamp(now + 60_000),
                            max_output_bytes: 1 << 20,
                            max_tokens: None,
                            max_cost: None,
                        },
                        continuation: None,
                    },
                    work: JobWork::Research(ResearchJob {
                        cwd: None,
                        readable: vec![],
                        budget: ResearchBudget {
                            max_turns: None,
                            max_tools: None,
                            idle_ms: 30_000,
                        },
                        steve_tools: true,
                        earlier: vec![],
                    }),
                };
                steve_store::node_jobs::create_job_in(
                    tx,
                    &NewJob {
                        id: job_id.as_str(),
                        kind: JobKind::Research,
                        purpose: "research",
                        workspace: steve_store::WS,
                        node: "local",
                        thread_run: Some(&claimed.id),
                    },
                    &NewJobAttempt {
                        id: attempt_id.as_str(),
                        ordinal: 0,
                        model: "m1",
                        operation: "op_fix1_dm",
                        execution: &serde_json::to_value(&exec).unwrap(),
                        spec: &serde_json::to_value(&spec).unwrap(),
                        digest: "dig_fix1_dm",
                    },
                    &StartJob {
                        request: &json!({}),
                        digest: "dig_fix1_dm",
                    },
                    now,
                )?;
                Ok((exec, claimed.id))
            })
            .unwrap();

        let cat_on = tools.catalog(exec_research.clone()).await.unwrap();

        // 1) `steve_tools_search` must NOT surface `steve_debug`, live indirect `steve_tool_call`
        //    on `steve_debug` must be refused, while direct `steve_debug` still succeeds.
        let search_res = tools
            .call(ToolCall {
                id: CallId::new("fix1_search_debug").unwrap(),
                catalog: cat_on.revision.clone(),
                execution: exec_research.clone(),
                name: steve_modules::caps::tools::SEARCH.into(),
                args: json!({"query": "steve_debug"}),
                deadline: Timestamp(now + 60_000),
            })
            .await
            .unwrap();
        let ToolResult::Completed { ref parts, .. } = search_res else {
            panic!("expected Completed from steve_tools_search, got {search_res:?}");
        };
        let Part::Text { text: search_text } = &parts[0] else {
            panic!("expected text search answer");
        };
        assert!(
            !search_text.contains("\"steve_debug\""),
            "research registry must not advertise steve_debug for steve_tool_call: {search_text}"
        );

        let direct_debug_call = ToolCall {
            id: CallId::new("fix1_direct_debug").unwrap(),
            catalog: cat_on.revision.clone(),
            execution: exec_research.clone(),
            name: super::super::diagnostics::TOOL.into(),
            args: json!({"action": "explain", "item_id": "i1"}),
            deadline: Timestamp(now + 60_000),
        };
        let direct_res = tools.call(direct_debug_call.clone()).await.unwrap();
        let ToolResult::Completed { ref parts, .. } = direct_res else {
            panic!("expected Completed for direct steve_debug, got {direct_res:?}");
        };
        let Part::Text { text: direct_text } = &parts[0] else {
            panic!("expected diagnostic text");
        };
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(direct_text).unwrap()["access"],
            "full"
        );

        let indirect_live = tools
            .call(ToolCall {
                id: CallId::new("fix1_live_indirect_debug").unwrap(),
                catalog: cat_on.revision.clone(),
                execution: exec_research.clone(),
                name: steve_modules::caps::tools::CALL.into(),
                args: json!({
                    "name": "steve_debug",
                    "arguments": {"action": "explain", "item_id": "i1"}
                }),
                deadline: Timestamp(now + 60_000),
            })
            .await
            .unwrap();
        assert!(
            matches!(
                &indirect_live,
                ToolResult::Failed { error } if error.safe_detail.contains("directly")
            ),
            "indirect steve_tool_call(steve_debug) must be refused, got {indirect_live:?}"
        );

        // Seed a historical cached indirect `steve_tool_call("steve_debug")` ledger receipt (channel
        // audit only saw `outcome = "refused"` from `indirect_live` above) to simulate a cached
        // ToolKey captured prior to FIX-1.
        let cached_debug_call = ToolCall {
            id: CallId::new("fix1_cached_indirect_debug").unwrap(),
            catalog: cat_on.revision.clone(),
            execution: exec_research.clone(),
            name: steve_modules::caps::tools::CALL.into(),
            args: json!({
                "name": "steve_debug",
                "arguments": {"action": "explain", "item_id": "i1"}
            }),
            deadline: Timestamp(now + 60_000),
        };
        let encoded_cached = NodeTools::key(&cached_debug_call.key()).unwrap();
        let digest_cached = cached_debug_call.args_digest().unwrap();
        let op_cached = OperationId::new(derived_id("tool", &encoded_cached)).unwrap();
        let receipt_payload = ToolResult::Completed {
            end_turn: false,
            parts: vec![Part::Text {
                text: json!({
                    "observed_at": now,
                    "item": {"id": "i1", "phase": "active"},
                    "can_capture": true,
                    "access": "full"
                })
                .to_string(),
            }],
            structured: None,
        };
        tools
            .ledger
            .reserve(Intent {
                key: &encoded_cached,
                digest: &digest_cached,
                operation: &op_cached,
                node: &tools.node,
                holder: &run_id,
                workspace: steve_store::WS,
                name: &cached_debug_call.name,
                catalog: &cached_debug_call.catalog,
                deadline: cached_debug_call.deadline.0,
                at: now,
            })
            .unwrap();
        tools
            .ledger
            .complete(&encoded_cached, &receipt_payload, now)
            .unwrap();

        // 2) Add an internal workspace member so Tier B `FullReadOnly` stays ON
        //    (`space_only == false`, `has_external == false`), while `owner_only` drops
        //    `true -> false` (`cancel_requested_at` still NULL): indirect cached receipt MUST fail.
        let peer_id = store
            .users()
            .create("peer", "Peer", None, "member")
            .unwrap();
        let other_acc_id = store
            .write(|tx| {
                let other_party = tx
                    .contacts()
                    .me(steve_store::WS, &peer_id)?
                    .expect("peer party");
                let other_acc = steve_store::Accounts(tx).insert(
                    steve_store::WS,
                    &steve_store::account_rows::NewAccount {
                        system_id: "ext_ws".into(),
                        family: "ext_ws_user".into(),
                        party_id: other_party.id,
                        kind: "personal".into(),
                        handle: "realm-fix1:id:peer".into(),
                        handle_display: "realm-fix1:id:peer".into(),
                        display_name: "Peer".into(),
                        verified: true,
                        confidence: 1.0,
                        source: "sync".into(),
                        source_label: String::new(),
                    },
                )?;
                members::add(tx, steve_store::WS, &sp, &other_acc.id, "member", now)?;
                registration::describe(tx, &sp, "", 2, Some(0), false, None, now)?;
                space_v2::update_meta(
                    tx,
                    steve_store::WS,
                    &sp,
                    &space_v2::SpaceV2MetaUpdate {
                        avatar_asset_id: None,
                        native_url: None,
                        external_boundary: ExternalBoundary::InternalOnly,
                        members_complete: true,
                        member_count: Some(2),
                        human_member_count: Some(2),
                        bot_member_count: Some(0),
                        verified_conn: Some(&conn_id),
                    },
                    steve_types::SpaceEventKind::Data,
                    now,
                )?;
                Ok::<_, steve_store::StoreError>(other_acc.id)
            })
            .unwrap();

        for c in [&direct_debug_call, &cached_debug_call] {
            assert_eq!(
                tools.call(c.clone()).await.unwrap_err().code,
                Code::Forbidden,
                "FIX-1 call replay must fail after internal member joins: {}",
                c.name
            );
            assert_eq!(
                tools.call_status(c.key()).await.unwrap_err().code,
                Code::Forbidden,
                "FIX-1 call_status must fail after internal member joins: {}",
                c.name
            );
            assert_eq!(
                tools.cancel_call(c.key()).await.unwrap_err().code,
                Code::Forbidden,
                "FIX-1 cancel_call must fail after internal member joins: {}",
                c.name
            );
        }

        // 3) Restore owner-only DM (remove internal peer), verify both receipts are accessible again,
        //    then request stop while `owner_only == true` (empty audit): both direct and indirect
        //    cached receipts MUST fail diagnostics::authorize_cached.
        store
            .write(|tx| {
                assert!(members::remove(tx, &sp, &other_acc_id)?);
                registration::describe(tx, &sp, "", 1, Some(0), false, None, now)?;
                space_v2::update_meta(
                    tx,
                    steve_store::WS,
                    &sp,
                    &space_v2::SpaceV2MetaUpdate {
                        avatar_asset_id: None,
                        native_url: None,
                        external_boundary: ExternalBoundary::InternalOnly,
                        members_complete: true,
                        member_count: Some(1),
                        human_member_count: Some(1),
                        bot_member_count: Some(0),
                        verified_conn: Some(&conn_id),
                    },
                    steve_types::SpaceEventKind::Data,
                    now,
                )?;
                Ok::<_, steve_store::StoreError>(())
            })
            .unwrap();
        assert!(tools.call_status(direct_debug_call.key()).await.is_ok());
        assert!(tools.call_status(cached_debug_call.key()).await.is_ok());

        store
            .write(|tx| {
                steve_store::thread::request_stop_task(
                    tx,
                    steve_store::WS,
                    &run_id,
                    "test cancel",
                    "stopped",
                    now,
                )?;
                Ok::<_, steve_store::StoreError>(())
            })
            .unwrap();
        for c in [&direct_debug_call, &cached_debug_call] {
            assert_eq!(
                tools.call(c.clone()).await.unwrap_err().code,
                Code::Forbidden,
                "FIX-1 call replay must fail once research run has cancel_requested_at: {}",
                c.name
            );
            assert_eq!(
                tools.call_status(c.key()).await.unwrap_err().code,
                Code::Forbidden,
                "FIX-1 call_status must fail once research run has cancel_requested_at: {}",
                c.name
            );
            assert_eq!(
                tools.cancel_call(c.key()).await.unwrap_err().code,
                Code::Forbidden,
                "FIX-1 cancel_call must fail once research run has cancel_requested_at: {}",
                c.name
            );
        }

        w.domain.shutdown().await;
    }
}
