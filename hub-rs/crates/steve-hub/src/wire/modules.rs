//! The new modules (steve-modules B0/B1, contacts, accounts, vault, steve-flow) on top of steve-core:
//! the registry, the module gateway, `steve_flow::Core` over the core, and the routes to merge under `/api`.

use std::future::Future;
use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;
use axum::Router;
use steve_core::{Core, ItemAction};
use steve_modules::Modules;
use steve_store::Store;

use crate::error::BackendError;

/// A named background task prepared during assembly, started after boot.
pub struct Job {
    pub name: &'static str,
    start: Box<dyn FnOnce() -> steve_runtime::Task + Send>,
}
impl Job {
    pub fn new(name: &'static str, future: impl Future<Output = ()> + Send + 'static) -> Self {
        Self::task(name, move || steve_runtime::spawn(name, future))
    }
    /// Starts a long-running background job under bounded exponential-backoff panic supervision.
    pub fn supervised<F, Fut>(name: &'static str, make: F) -> Self
    where
        F: FnMut() -> Fut + Send + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        Self::task(name, move || {
            steve_runtime::supervise(name, Arc::new(steve_runtime::SystemClock), make)
        })
    }
    pub fn task(
        name: &'static str,
        start: impl FnOnce() -> steve_runtime::Task + Send + 'static,
    ) -> Self {
        Self {
            name,
            start: Box::new(start),
        }
    }
    /// Starts a standalone job. The caller owns cancellation through the returned task.
    pub fn spawn(self) -> steve_runtime::Task {
        (self.start)()
    }
    /// Starts once, registering the owned handle before returning.
    pub fn start(self, owner: &crate::jobs::Tasks) {
        owner.start(self.name, self.start);
    }
}

/// What schedules need from steve-core.
pub struct FlowCore {
    pub core: Core,
    /// [`steve_flow::Core::can_run`]: `None` lets everything run.
    pub preflight: Option<Arc<super::preflight::Preflight>>,
}

async fn blocking<T: Send + 'static>(
    f: impl FnOnce() -> Result<T, String> + Send + 'static,
) -> Result<T, String> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|e| e.to_string())?
}

#[async_trait]
impl steve_flow::Core for FlowCore {
    fn can_run(
        &self,
        store: &steve_store::Store,
        ws: &str,
        requester: Option<&str>,
        bot: &str,
    ) -> Result<(), String> {
        let Some(preflight) = &self.preflight else {
            return Ok(());
        };
        store
            .read(|c| {
                Ok::<_, steve_store::StoreError>(preflight.can_run_schedule(c, ws, requester, bot))
            })
            .map_err(|error| error.to_string())?
            .map_err(|blocked| blocked.reason)
    }
    async fn create_item(&self, req: steve_flow::ItemRequest) -> Result<String, String> {
        let c = self.core.clone();
        blocking(move || {
            let item = c
                .create_item(steve_core::CreateItem {
                    ws: req.ws,
                    goal: req.goal,
                    title: req.title,
                    bot: req.bot,
                    team: None,
                    node: None,
                    node_tags: req.node_tag.into_iter().collect(),
                    required_specialties: vec![],
                    excluded_bots: vec![],
                    project: req.project.map(Some),
                    branch: req.branch,
                    source: Some(req.source),
                    parent: None,
                    tag_ids: req.tag_ids,
                    deps: vec![],
                    propose: req.propose,
                    proposal_prompt: req.proposal_prompt,
                    proposal_draft: req.proposal_draft,
                    accept_auto: req.accept_auto,
                    opening: None,
                    files: vec![],
                    actor: Some("steve".into()),
                    requester: req.requester,
                    placement_reason: None,
                    placement_why: None,
                    title_fallback: false,
                    origin: steve_core::CoreItemOrigin::Requested(req.requested_by),
                })
                .map_err(|e| e.to_string())?;
            Ok(item.id)
        })
        .await
    }
    async fn submit_item_candidate(
        &self,
        req: steve_flow::ports::ItemCandidateRequest,
    ) -> Result<steve_types::IntakeOutcome, String> {
        let c = self.core.clone();
        blocking(move || {
            c.submit_item_candidate(steve_core::ItemCandidate {
                ws: req.ws,
                title: req.title,
                goal: req.goal,
                bot: req.bot,
                node: None,
                node_tags: req.node_tag.into_iter().collect(),
                required_specialties: vec![],
                excluded_bots: vec![],
                project: req.project.map(Some),
                tag_ids: req.tag_ids,
                deps: vec![],
                source: req.source,
                accept_auto: req.accept_auto,
                opening: None,
                files: vec![],
                requester: None,
                placement_reason: None,
                placement_why: None,
                title_fallback: req.title_fallback,
                path: req.path,
                source_ref: req.source_ref,
                source_label: req.source_label,
                sender_name: req.sender_name,
                space_id: req.space_id,
                summary: req.summary,
                link_host: req.link_host,
                sample: req.sample,
                fold_key_override: req.fold_key_override,
                ci_failure: req.ci_failure,
                links: req.links,
                tier_decide: req.tier_decide,
                chat_origin: None,
            })
            .map_err(|e| e.to_string())
        })
        .await
    }
    async fn pause_item(&self, _ws: &str, item_id: &str) -> Result<(), String> {
        let (c, id) = (self.core.clone(), item_id.to_string());
        blocking(move || {
            c.item_action(&id, ItemAction::Pause, "steve")
                .map(|_| ())
                .map_err(|e| e.to_string())
        })
        .await
    }
    async fn resume_item(&self, _ws: &str, item_id: &str) -> Result<(), String> {
        let (c, id) = (self.core.clone(), item_id.to_string());
        blocking(move || {
            c.item_action(&id, ItemAction::Resume, "steve")
                .map(|_| ())
                .map_err(|e| e.to_string())
        })
        .await
    }
    async fn digest_text(&self, ws: &str) -> Result<String, String> {
        let (c, ws) = (self.core.clone(), ws.to_string());
        blocking(move || c.digest_text(&ws).map_err(|e| e.to_string())).await
    }
    async fn create_digest_batch(
        &self,
        req: steve_flow::DigestBatchRequest,
    ) -> Result<steve_flow::DigestBatchCreated, String> {
        let c = self.core.clone();
        blocking(move || {
            let created = c
                .create_digest_batch(steve_core::DigestBatchCreateRequest {
                    ws: req.ws,
                    flow_id: req.flow_id,
                    flow_run_id: req.flow_run_id,
                    schedule_name: req.schedule_name,
                    local_day: req.local_day,
                    mm_dd: req.mm_dd,
                    what: req.what,
                    planned: req.planned,
                    last: req.last,
                    bot: req.bot,
                    project: req.project,
                    tag_ids: req.tag_ids,
                    requester: req.requester,
                    propose: req.propose,
                    accept_auto: req.accept_auto,
                    now: req.now,
                })
                .map_err(|e| e.to_string())?;
            Ok(steve_flow::DigestBatchCreated {
                parent_item_id: created.parent_item_id,
                child_item_id: created.child_item_id,
                batch_no: created.batch_no,
            })
        })
        .await
    }
    /// `item.link` (S2): the text goes to the item like a user supplement (`auto`: steer a running
    /// turn, else a new one).
    async fn supplement(
        &self,
        ws: &str,
        item_id: &str,
        text: &str,
        mode: &str,
    ) -> Result<(), steve_flow::SupplementError> {
        let mode = match mode {
            "steer" => steve_core::SupplementMode::Steer,
            "new" => steve_core::SupplementMode::New,
            _ => steve_core::SupplementMode::Auto,
        };
        let (c, ws, id, text) = (
            self.core.clone(),
            ws.to_string(),
            item_id.to_string(),
            text.to_string(),
        );
        tokio::task::spawn_blocking(move || {
            let is_ending_or_closed = |i: &steve_store::Item| {
                i.phase == steve_types::ItemPhase::Closed
                    || (i.phase == steve_types::ItemPhase::Closing
                        && i.closing
                            .as_ref()
                            .is_none_or(|c| c.kind != steve_types::CloseKind::Complete))
            };
            match c
                .store()
                .store()
                .items()
                .get(&id)
                .map_err(|e| steve_flow::SupplementError::Other(e.to_string()))?
            {
                Some(i) if i.workspace_id == ws => {
                    if is_ending_or_closed(&i) {
                        return Err(steve_flow::SupplementError::ItemClosed(
                            steve_core::cycle::closed_msg(),
                        ));
                    }
                }
                _ => {
                    return Err(steve_flow::SupplementError::Other(
                        crate::api::Noun::Item.missing(),
                    ));
                }
            }
            c.supplement(&id, &text, mode, &[], "steve").map_err(|e| {
                // Re-check the committed phase on 409 conflict to catch concurrent close or
                // non-completing closing states without matching localized error text.
                if matches!(e, steve_core::CoreError::Status(409, _))
                    && c.store()
                        .store()
                        .items()
                        .get(&id)
                        .ok()
                        .flatten()
                        .is_some_and(|i| is_ending_or_closed(&i))
                {
                    steve_flow::SupplementError::ItemClosed(e.to_string())
                } else {
                    steve_flow::SupplementError::Other(e.to_string())
                }
            })
        })
        .await
        .map_err(|e| steve_flow::SupplementError::Other(e.to_string()))?
    }
    async fn item_info(
        &self,
        ws: &str,
        item_id: &str,
    ) -> Result<Option<steve_flow::ItemSummary>, String> {
        let (store, ws, id) = (
            self.core.store().store().clone(),
            ws.to_string(),
            item_id.to_string(),
        );
        blocking(move || {
            let Some(item) = store.items().get(&id).map_err(|e| e.to_string())? else {
                return Ok(None);
            };
            if item.workspace_id != ws {
                return Ok(None);
            }
            let payload = store
                .read(|r| steve_store::item_delivery::payload(r, &id))
                .map_err(|e| e.to_string())?;
            let decision_summary = if payload.is_none() {
                store
                    .read(|r| steve_store::decision_repo::delivery_summary(r, &id))
                    .map_err(|e| e.to_string())?
            } else {
                None
            };
            let latest_session_harness = store
                .sessions()
                .of_item(&id)
                .ok()
                .and_then(|v| v.into_iter().last())
                .map(|s| s.harness);
            Ok(Some(steve_flow::ItemSummary {
                id: item.id,
                workspace_id: item.workspace_id,
                title: item.title,
                phase: item.phase.as_str().into(),
                outcome: item.outcome,
                bot_id: item.bot_id,
                project_id: item.project_id,
                branch: item.branch,
                source_kind: item.source.1,
                latest_session_harness,
                delivery_summary: payload
                    .as_ref()
                    .map(|p| p.summary.clone())
                    .or(decision_summary),
                delivery_result: payload.and_then(|p| p.result),
            }))
        })
        .await
    }
    async fn open_escalation_decision(
        &self,
        req: steve_flow::EscalationDecisionRequest,
    ) -> Result<String, String> {
        let c = self.core.clone();
        blocking(move || {
            c.open_flow_escalation_decision(
                &req.ws,
                &req.subject_type,
                &req.subject_id,
                req.item_id.as_deref(),
                &req.question,
                &req.draft,
                req.options,
            )
            .map_err(|e| e.to_string())
        })
        .await
    }
    async fn start_scope_session(
        &self,
        req: steve_flow::ScopeSessionRequest,
    ) -> Result<String, steve_flow::ScopeSessionError> {
        let c = self.core.clone();
        tokio::task::spawn_blocking(move || {
            c.start_scope_session(steve_core::ScopeSessionStart {
                ws: req.ws,
                scope_hash: req.scope_hash,
                generation: req.generation,
                title: req.title,
                opening: req.opening,
                cwd: req.cwd,
                bot: req.bot,
                system_context: req.system_context,
                tool_scope: req.tool_scope,
                actor: req.actor,
            })
            .map(|s| s.id)
            .map_err(map_scope_session_error)
        })
        .await
        .map_err(|e| steve_flow::ScopeSessionError::Other(e.to_string()))?
    }
    async fn send_scope_session_message(
        &self,
        ws: &str,
        session_id: &str,
        text: &str,
        actor: &str,
    ) -> Result<(), steve_flow::ScopeSessionError> {
        let (c, ws, sid, text, actor) = (
            self.core.clone(),
            ws.to_string(),
            session_id.to_string(),
            text.to_string(),
            actor.to_string(),
        );
        tokio::task::spawn_blocking(move || {
            c.send_scope_session_message(&ws, &sid, &text, &actor)
                .map(|_| ())
                .map_err(map_scope_session_error)
        })
        .await
        .map_err(|e| steve_flow::ScopeSessionError::Other(e.to_string()))?
    }
    async fn end_scope_session(
        &self,
        ws: &str,
        session_id: &str,
    ) -> Result<(), steve_flow::ScopeSessionError> {
        let (c, ws, sid) = (self.core.clone(), ws.to_string(), session_id.to_string());
        tokio::task::spawn_blocking(move || {
            c.end_scope_session(&ws, &sid)
                .map_err(map_scope_session_error)
        })
        .await
        .map_err(|e| steve_flow::ScopeSessionError::Other(e.to_string()))?
    }
    async fn spawn_scope_item_task(
        &self,
        req: steve_flow::SpawnScopeItemTask,
    ) -> Result<steve_flow::ScopeTaskCreated, steve_types::ScopeTaskError> {
        let c = self.core.clone();
        tokio::task::spawn_blocking(move || {
            c.spawn_scope_item_task(steve_core::ScopeItemTaskSpawn {
                ws: req.ws,
                scope_hash: req.scope_hash,
                generation: req.generation,
                ref_code: req.ref_code,
                origin: req.origin,
                title: req.title,
                prompt: req.prompt,
                bot: req.bot,
                project: req.project,
                trigger_message_id: req.trigger_message_id,
                trigger_external_id: req.trigger_external_id,
                source_label: req.source_label,
                actor: req.actor,
                requester: req.requester,
                requested_by: req.requested_by,
                propose: req.propose,
                max_running: req.max_running,
                refs: req.refs,
                now_ms: req.now_ms,
            })
            .map(|out| match out {
                steve_core::ScopeItemTaskOutcome::Started {
                    task,
                    item_id,
                    title,
                } => steve_flow::ScopeTaskCreated::Started {
                    task,
                    item_id,
                    title,
                },
                steve_core::ScopeItemTaskOutcome::Proposed { item_id, title } => {
                    steve_flow::ScopeTaskCreated::Proposed { item_id, title }
                }
            })
        })
        .await
        .map_err(|e| steve_types::ScopeTaskError::Internal(e.to_string()))?
    }
    async fn drop_item(
        &self,
        ws: &str,
        item_id: &str,
        actor: &str,
    ) -> Result<(), steve_types::ScopeTaskError> {
        let (c, ws, id, actor) = (
            self.core.clone(),
            ws.to_string(),
            item_id.to_string(),
            actor.to_string(),
        );
        tokio::task::spawn_blocking(move || c.drop_scope_item(&ws, &id, &actor))
            .await
            .map_err(|e| steve_types::ScopeTaskError::Internal(e.to_string()))?
    }
    async fn route_scope_turn(
        &self,
        req: steve_flow::ScopeRouteRequest,
    ) -> Result<steve_flow::ScopeRouteOutcome, steve_flow::ScopeRouteError> {
        let core_req = steve_core::ScopeRouteRequest {
            ws: req.ws,
            text: req.text,
            history: req
                .history
                .into_iter()
                .map(|entry| steve_core::ScopeRouteSaid {
                    author: entry.author,
                    text: entry.text,
                })
                .collect(),
            active_tasks: req
                .active_tasks
                .into_iter()
                .map(|task| match task {
                    steve_flow::ScopeRouteTask::Item {
                        item_id,
                        ref_code,
                        title,
                        status,
                        origin,
                    } => steve_core::ScopeRouteTask::Item {
                        item_id,
                        ref_code,
                        title,
                        status,
                        origin,
                    },
                    steve_flow::ScopeRouteTask::ResearchTask {
                        ref_code,
                        title,
                        origin,
                    } => steve_core::ScopeRouteTask::ResearchTask {
                        ref_code,
                        title,
                        origin,
                    },
                })
                .collect(),
            refs: req.refs,
            isolate_workspace_catalog: req.isolate_workspace_catalog,
        };
        let out = self
            .core
            .route_scope_turn(core_req)
            .await
            .map_err(|err| match err {
                steve_core::ScopeRouteError::LocalNodeUpdating(msg) => {
                    steve_flow::ScopeRouteError::LocalNodeUpdating(msg)
                }
                steve_core::ScopeRouteError::Failed(msg) => {
                    steve_flow::ScopeRouteError::Failed(msg)
                }
            })?;
        Ok(steve_flow::ScopeRouteOutcome {
            kind: match out.kind {
                steve_core::ScopeRouteKind::Answer => steve_flow::ScopeRouteKind::Answer,
                steve_core::ScopeRouteKind::Research => steve_flow::ScopeRouteKind::Research,
                steve_core::ScopeRouteKind::Item => steve_flow::ScopeRouteKind::Item,
                steve_core::ScopeRouteKind::Supplement => steve_flow::ScopeRouteKind::Supplement,
                steve_core::ScopeRouteKind::Ask => steve_flow::ScopeRouteKind::Ask,
                steve_core::ScopeRouteKind::Status => steve_flow::ScopeRouteKind::Status,
            },
            target: out.target.map(|t| match t {
                steve_core::ScopeRouteTarget::Item { item_id } => {
                    steve_flow::ScopeRouteTarget::Item { item_id }
                }
                steve_core::ScopeRouteTarget::ResearchTask { ref_code } => {
                    steve_flow::ScopeRouteTarget::ResearchTask { ref_code }
                }
            }),
            title: out.title,
            goal: out.goal,
            reply: out.reply,
            project: out.project,
            needs_task_clarify: out.needs_task_clarify,
            used_model: out.used_model,
        })
    }
}

fn map_scope_session_error(err: steve_core::CoreError) -> steve_flow::ScopeSessionError {
    match err {
        steve_core::CoreError::Status(400, m) => steve_flow::ScopeSessionError::InvalidRequest(m),
        steve_core::CoreError::Status(404, m) => steve_flow::ScopeSessionError::NotFound(m),
        steve_core::CoreError::Status(409, m) => steve_flow::ScopeSessionError::Conflict(m),
        steve_core::CoreError::Placement(b) => {
            steve_flow::ScopeSessionError::PlacementBlocked(b.to_string())
        }
        steve_core::CoreError::NoNodeAvailable(m) => {
            steve_flow::ScopeSessionError::PlacementBlocked(m)
        }
        steve_core::CoreError::Msg(m) => steve_flow::ScopeSessionError::Refused(m),
        steve_core::CoreError::Store(steve_store::StoreError::NotFound(m)) => {
            steve_flow::ScopeSessionError::NotFound(m.to_string())
        }
        steve_core::CoreError::Store(steve_store::StoreError::Conflict(m)) => {
            steve_flow::ScopeSessionError::Conflict(m)
        }
        steve_core::CoreError::Store(steve_store::StoreError::Rejected(m)) => {
            steve_flow::ScopeSessionError::InvalidRequest(m)
        }
        other => steve_flow::ScopeSessionError::Other(other.to_string()),
    }
}

/// The modules, their `/api` routes (still needing the `Caller` layer) and their background jobs.
pub struct Built {
    pub plugins: crate::plugins::Plugins,
    pub modules: Modules,
    pub flow: Arc<steve_flow::FlowCx>,
    /// The knowledge module's state, for its MCP tools.
    pub kb: steve_knowledge::Knowledge,
    pub routes: Router,
    /// Routes at the root that read the session but don't require it (the OAuth connect callback).
    pub root_routes: Router,
    /// The wired event entry points, for tests that drive a producer end to end.
    pub seams: Seams,
    /// What the modules' MCP tools run on.
    pub tools: Tools,
    pub jobs: Vec<Job>,
    /// What runs for each connection of an adapter with a hook (started by one of `jobs`).
    pub lifecycle: Option<steve_channels::lifecycle::ConnectionRuntime>,
    /// 能力, the capabilities library: the remote agents' tools ([`super::mcp_extra`]).
    pub caps: steve_modules::caps::Capabilities,
    /// The Hub's connections to the library's MCP servers ([`super::tool_registry`]).
    pub library: Arc<super::library_mcp::LibraryMcp>,
    /// Shared contacts `Ports` assembled once so MCP, routes, decisions, connections, and
    /// channels invoke the identical party-hook list.
    pub ports: steve_modules::contacts::Ports,
}

/// The objects the event producers call, exactly as wired: G2's sink, E1's events, C1's inbound.
#[derive(Clone)]
pub struct Seams {
    pub flow: Arc<steve_flow::FlowCx>,
    pub github: Arc<dyn steve_github::events::EventSink>,
    pub mail: Arc<dyn steve_mail::MailEvents>,
    pub channels: steve_channels::Channels,
}

/// The module services behind the agents' MCP tools (vault, GitHub, mail, flow) and the core for
/// their approval effects.
#[derive(Clone)]
pub struct Tools {
    pub uses: steve_modules::vault::SecretUses,
    pub gh: steve_github::GitHub,
    pub mail: steve_mail::Mail,
    pub calendar: steve_calendar::Calendar,
    pub flow: Arc<steve_flow::FlowCx>,
    pub core: Core,
    pub channels: steve_channels::Channels,
    pub outbox: Arc<steve_channels::Outbox>,
}

/// The knowledge state: `{type:"kb"}` events on the bus, and loaders for uploads and mail threads
/// (notes and folders are built in).
pub(crate) fn knowledge(
    steve_home: &Path,
    data_dir: &Path,
    bus: &crate::bus::Bus,
) -> steve_knowledge::Knowledge {
    let kb_bus = bus.clone();
    let kb = steve_knowledge::Knowledge::with_loaders(
        move |e: steve_knowledge::KbEvent| {
            kb_bus.publish(steve_types::DomainEvent::from(
                steve_types::KnowledgeEvent::Kb {
                    id: e.id,
                    ws: e.ws.into(),
                },
            ));
        },
        vec![
            // E6: mail threads added to the knowledge base are `files` documents too, so this
            // loader is asked first (it accepts only thread documents)
            Arc::new(steve_mail::knowledge::ThreadLoader),
            Arc::new(steve_knowledge::FilesLoader::new(data_dir)),
        ],
    );
    kb.set_folder_policy(steve_knowledge::FolderPolicy::new(
        crate::config::home_dir(),
        steve_home,
    ));
    kb
}

/// What `build` needs from the rest of the Hub.
#[derive(Clone)]
pub struct Env<'a> {
    pub store: &'a Store,
    pub core: &'a Core,
    pub backend: crate::wire::store::StoreBackend,
    pub steve_home: &'a Path,
    pub data_dir: &'a Path,
    pub public_urls: &'a [String],
    pub bus: &'a crate::bus::Bus,
    pub vars: &'a super::Vars,
    /// The OpenViking server knowledge is stored in (`None`: the Hub's own index only).
    pub openviking: Option<steve_knowledge::openviking::OpenVikingConfig>,
    /// Tier C switch: allow cross-source read-only tools for owner `/a` turns in external/unknown spaces.
    pub allow_external_command_cross_source_tools: bool,
    /// The extensions whose adapters, routes and jobs are registered.
    pub assembly: &'a crate::extension::Assembly,
    /// The router, when the local Node is on: knowledge folders and stdio MCP servers run on it.
    pub workspaces: Option<Arc<super::workspaces::Workspaces>>,
    /// One-shot secret grants for colocated Node stdio MCP server launches.
    pub secrets: Option<Arc<super::node_secrets::NodeSecrets>>,
    /// Where `cmd` flow steps run when the project is on a Node (`None`: on the Hub, as before).
    pub cmd_node: Option<Arc<dyn steve_flow::nodes::cmd::CmdNode>>,
    /// Where a session's secret uses run when it works on a Node (`None`: on the Hub, as before).
    pub use_nodes: Option<Arc<dyn steve_modules::vault::UseNodes>>,
    /// Where GitHub reads and pushes an item's branch when it is on a Node (`None`: the Hub's own
    /// git, as before).
    pub git_nodes: Option<Arc<dyn steve_github::push::GitNodes>>,
    /// Whether a schedule's principal and Bot can run ([`super::preflight::Preflight`]);
    /// `None`: not asked.
    pub preflight: Option<Arc<super::preflight::Preflight>>,
    /// Owner-approved Node action executor + decision handler (`subject_type = "node_action"`).
    pub node_action_handler: Option<Arc<crate::nodes::ops::NodeOpsService>>,
}

/// Registers every module, builds [`Modules`] and the flow context, and collects the routes.
pub fn build(env: Env<'_>) -> Result<Built, BackendError> {
    let mut registry = crate::wire::install::domain::ModuleRegistry::new();
    registry.install(&env)?;
    Ok(registry.finish())
}

#[cfg(test)]
mod tests {
    use super::*;
    use steve_flow::Core as _;

    #[tokio::test]
    async fn flow_core_supplement_returns_typed_item_closed_for_ended_item() {
        let dir = tempfile::tempdir().expect("tempdir");
        let home = dir.path().to_string_lossy().into_owned();
        let cfg = crate::config::Config::from_vars(|k| match k {
            "STEVE_HOME" => Some(home.clone()),
            _ => None,
        })
        .expect("config");
        let bus = crate::bus::Bus::new(Arc::new(steve_runtime::cache::Caches::new(
            Default::default(),
        )));
        let store =
            Store::open(dir.path().join("steve.sqlite3"), steve_store::NoPublisher).expect("store");
        let domain = crate::wire::core::CoreDomain::for_test(&cfg, store.clone(), &bus, None);
        domain.seed().await.expect("seed");
        let item = store
            .items()
            .create(
                "default",
                &steve_store::NewItem {
                    title: "Ended PR item".into(),
                    goal: "Already finished".into(),
                    bot_id: "steve".into(),
                    project_id: None,
                    kind: None,
                    phase: None,
                    source: None,
                    parent: None,
                    tags: vec![],
                    requested_by: None,
                    title_fallback: false,
                    origin: steve_types::ItemOrigin::Requested {
                        by: steve_types::RequestedBy::Member { id: "me".into() },
                    },
                },
            )
            .expect("create item")
            .expect("item row");
        let now = steve_store::now();
        store
            .write::<_, steve_store::StoreError>(|tx| {
                steve_store::lifecycle_write_in(
                    tx,
                    &item.id,
                    &steve_store::LifecycleWrite {
                        phase: steve_types::ItemPhase::Closed,
                        cycle: item.cycle,
                        delivery_revision: item.delivery_revision,
                        outcome: Some("completed".into()),
                        closed_at: Some(now),
                        closed_reason: Some("accepted".into()),
                        ..Default::default()
                    },
                )
            })
            .expect("close item");

        let flow_core = FlowCore {
            core: domain.core.clone(),
            preflight: None,
        };
        let err = flow_core
            .supplement("default", &item.id, "PR #99 checks failed", "auto")
            .await
            .expect_err("closed item supplement must be refused");
        assert!(
            matches!(err, steve_flow::SupplementError::ItemClosed(_)),
            "expected SupplementError::ItemClosed, got {err:?}"
        );

        // Ending (`ItemPhase::Closing` with Cancel) must also map to SupplementError::ItemClosed.
        let closing_item = store
            .items()
            .create(
                "default",
                &steve_store::NewItem {
                    title: "Cancelling PR item".into(),
                    goal: "Stopping".into(),
                    bot_id: "steve".into(),
                    project_id: None,
                    kind: None,
                    phase: None,
                    source: None,
                    parent: None,
                    tags: vec![],
                    requested_by: None,
                    title_fallback: false,
                    origin: steve_types::ItemOrigin::Requested {
                        by: steve_types::RequestedBy::Member { id: "me".into() },
                    },
                },
            )
            .expect("create closing item")
            .expect("closing item row");
        store
            .write::<_, steve_store::StoreError>(|tx| {
                steve_store::lifecycle_write_in(
                    tx,
                    &closing_item.id,
                    &steve_store::LifecycleWrite {
                        phase: steve_types::ItemPhase::Closing,
                        cycle: closing_item.cycle,
                        delivery_revision: closing_item.delivery_revision,
                        closing: Some(steve_types::CloseRequest {
                            kind: steve_types::CloseKind::Cancel,
                            reason: "cancelled".into(),
                            by: "owner".into(),
                            at: now,
                            ..Default::default()
                        }),
                        ..Default::default()
                    },
                )
            })
            .expect("set closing");
        let closing_err = flow_core
            .supplement("default", &closing_item.id, "PR #100 checks failed", "auto")
            .await
            .expect_err("closing/cancelling item supplement must be refused");
        assert!(
            matches!(closing_err, steve_flow::SupplementError::ItemClosed(_)),
            "expected SupplementError::ItemClosed for Closing/Cancel, got {closing_err:?}"
        );
    }
}
