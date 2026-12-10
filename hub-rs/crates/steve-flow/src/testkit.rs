//! Test helpers: a [`FakeCore`] that writes real `items` rows and records every call,
//! [`FakeEventAdapter`], a scripted event source, and [`FlowEnv`], the module on a temp store
//! (steve-modules' `TestEnv`) with bots and a fake clock.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::Router;
use serde_json::{Value, json};
use steve_modules::testkit::TestEnv;
use steve_store::testkit::flow as flow_store;

use steve_modules::accounts::connections::{
    AccountInfo, AuthKind, ConnCx, ConnectionProvider, Connections, ConnectionsConfig,
    ProviderError,
};
use steve_modules::vault::Vault;
use steve_modules::vault::keystore::FileKeyStore;

use crate::adapter::{
    AdapterError, Batch, EventAdapter, EventTypeDef, IngestMode, PushRequest, RawEvent, ScopeDef,
};
use crate::nodes::{Grant, NodeOutcome, RunCx};
use crate::ports::{
    Core, DigestBatchCreated, DigestBatchRequest, EscalationDecisionRequest, ItemCandidateRequest,
    ItemRequest, ItemSummary,
};
use crate::{Action, FlowCx, FlowSetup, GraphEngine, NodeKind};

/// One call to [`FakeCore`].
#[derive(Debug, Clone, PartialEq)]
pub enum CoreCall {
    Create(ItemRequest),
    SubmitCandidate(ItemCandidateRequest),
    Pause(String),
    Resume(String),
    Supplement { item: String, text: String },
    Escalate(EscalationDecisionRequest),
}

/// steve-core stand-in: `create_item` inserts an `items` row `ST-<n>` (with `accept_mode`, `source`,
/// `bot_id`, `project_id`, tags); `submit_item_candidate` opens an `item_proposal` decision by
/// default or creates the item directly when `direct_intake` is enabled.
#[derive(Default)]
pub struct FakeCore {
    pub calls: Mutex<Vec<CoreCall>>,
    pub store: Mutex<Option<steve_store::Store>>,
    /// [`Core::can_run`] refuses every Bot with this reason (#222).
    pub blocked: Mutex<Option<String>>,
    /// When `true`, `submit_item_candidate` creates items immediately (`Direct` mode).
    pub direct_intake: Mutex<bool>,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl FakeCore {
    pub fn calls(&self) -> Vec<CoreCall> {
        lock(&self.calls).clone()
    }

    pub fn created(&self) -> Vec<ItemRequest> {
        self.calls()
            .into_iter()
            .filter_map(|c| match c {
                CoreCall::Create(r) => Some(r),
                _ => None,
            })
            .collect()
    }

    pub fn candidates(&self) -> Vec<ItemCandidateRequest> {
        self.calls()
            .into_iter()
            .filter_map(|c| match c {
                CoreCall::SubmitCandidate(r) => Some(r),
                _ => None,
            })
            .collect()
    }

    pub fn set_direct_intake(&self, direct: bool) {
        *lock(&self.direct_intake) = direct;
    }

    fn with_store<T>(
        &self,
        f: impl FnOnce(&steve_store::Store) -> Result<T, String>,
    ) -> Result<T, String> {
        let s = lock(&self.store).clone().ok_or("no store")?;
        f(&s)
    }
}

#[async_trait]
impl Core for FakeCore {
    fn can_run(
        &self,
        _: &steve_store::Store,
        _: &str,
        _: Option<&str>,
        _: &str,
    ) -> Result<(), String> {
        match lock(&self.blocked).clone() {
            Some(why) => Err(why),
            None => Ok(()),
        }
    }
    async fn create_item(&self, req: ItemRequest) -> Result<String, String> {
        lock(&self.calls).push(CoreCall::Create(req.clone()));
        self.with_store(|s| {
            let bot = match req.bot.as_deref() {
                Some(bot) => bot.to_owned(),
                None => {
                    s.bots()
                        .list(Some(&req.ws))
                        .map_err(|e| e.to_string())?
                        .into_iter()
                        .find(|bot| bot.enabled)
                        .ok_or("fixture has no enabled Bot")?
                        .id
                }
            };
            let item_id = flow_store::create_item(
                s,
                flow_store::FixtureItem {
                    ws: &req.ws,
                    title: &req.title,
                    bot: &bot,
                    project: req.project.as_deref(),
                    source: (&req.source.0, req.source.1),
                    requester: req.requester.as_deref(),
                    tag_ids: &req.tag_ids,
                    propose: req.propose,
                    accept_auto: req.accept_auto,
                },
            )
            .map_err(|e| e.to_string())?;
            if let Some(branch) = req.branch.as_ref().filter(|b| !b.is_empty()) {
                let p = steve_store::ItemPatch {
                    branch: Some(Some(branch.clone())),
                    ..Default::default()
                };
                s.items().patch(&item_id, &p).map_err(|e| e.to_string())?;
            }
            if req.propose
                && let Some(ref prompt) = req.proposal_prompt
            {
                let mut clean_prompt = prompt.clone();
                steve_modules::outbound::strip_decision_prompt_fences(&mut clean_prompt);
                let options = match &clean_prompt {
                    steve_types::DecisionPrompt::ItemProposal(p) => p.decision_options(),
                    _ => vec!["yes".into(), "no".into()],
                };
                s.write::<_, steve_store::StoreError>(|w| {
                    steve_store::DecisionRows(w).open(&steve_store::NewDecision {
                        workspace_id: req.ws.clone(),
                        kind: "propose".into(),
                        subject_type: "item".into(),
                        subject_id: item_id.clone(),
                        item_id: Some(item_id.clone()),
                        question: String::new(),
                        question_template: Some(clean_prompt),
                        draft: req.proposal_draft.clone(),
                        options: Some(options),
                        requested_by: "steve".into(),
                        ..Default::default()
                    })?;
                    Ok(())
                })
                .map_err(|e| e.to_string())?;
            }
            Ok(item_id)
        })
    }

    async fn create_digest_batch(
        &self,
        req: DigestBatchRequest,
    ) -> Result<DigestBatchCreated, String> {
        self.with_store(|s| {
            s.write::<_, steve_store::StoreError>(|w| {
                let (queued, leased, _) =
                    steve_store::digest::packets_on(w).backlog_counts(&req.ws)?;
                let backlog_now = queued + leased;

                for stale in steve_store::digest::batches_on(w).active_stale_parents(
                    &req.ws,
                    &req.flow_id,
                    &req.local_day,
                )? {
                    if !steve_store::digest::batches_on(w)
                        .has_open_batches(&req.ws, &stale.parent_item_id)?
                    {
                        steve_store::lifecycle_write_in(
                            w,
                            &stale.parent_item_id,
                            &steve_store::LifecycleWrite {
                                phase: steve_types::ItemPhase::Closed,
                                outcome: Some("completed".into()),
                                closed_at: Some(req.now),
                                closed_reason: Some("digest_day_drained".into()),
                                ..Default::default()
                            },
                        )?;
                    }
                }

                let parent_id = match steve_store::digest::batches_on(w).daily_parent(
                    &req.ws,
                    &req.flow_id,
                    &req.local_day,
                )? {
                    Some(existing) => {
                        if steve_store::item_repo::item_brief(w, &req.ws, &existing.parent_item_id)?
                            .is_some_and(|(_, ph)| ph == "closed")
                        {
                            let cycle = s
                                .items()
                                .get(&existing.parent_item_id)?
                                .map_or(1, |i| i.cycle);
                            steve_store::lifecycle_write_in(
                                w,
                                &existing.parent_item_id,
                                &steve_store::LifecycleWrite {
                                    cycle: cycle + 1,
                                    phase: steve_types::ItemPhase::Active,
                                    ..Default::default()
                                },
                            )?;
                        }
                        existing.parent_item_id
                    }
                    None => {
                        let created = s
                            .items()
                            .create(
                                &req.ws,
                                &steve_store::NewItem {
                                    title: format!("{} · {}", req.schedule_name, req.mm_dd),
                                    goal: format!(
                                        "{}（{} 每日汇总）",
                                        req.schedule_name, req.local_day
                                    ),
                                    bot_id: req.bot.clone(),
                                    project_id: req.project.clone(),
                                    kind: None,
                                    phase: Some(steve_types::ItemPhase::Active),
                                    source: Some((
                                        "定时整理".into(),
                                        steve_types::ItemSourceKind::DigestParent,
                                    )),
                                    parent: None,
                                    tags: req.tag_ids.clone(),
                                    requested_by: req.requester.clone(),
                                    title_fallback: false,
                                    origin: steve_types::ItemOrigin::Requested {
                                        by: steve_types::RequestedBy::Schedule {
                                            flow_id: req.flow_id.clone(),
                                        },
                                    },
                                },
                            )?
                            .ok_or_else(|| {
                                steve_store::StoreError::Hook(
                                    "failed to create digest parent".into(),
                                )
                            })?;
                        steve_store::digest::batches_on(w).insert_daily_parent(
                            &steve_store::digest::NewDailyParent {
                                ws: &req.ws,
                                flow_id: &req.flow_id,
                                local_day: &req.local_day,
                                parent_item_id: &created.id,
                                schedule_name: &req.schedule_name,
                                backlog_initial: backlog_now,
                                now: req.now,
                            },
                        )?
                    }
                };

                let batch_no =
                    steve_store::digest::batches_on(w).next_batch_no(&req.ws, &parent_id)?;
                let child = s
                    .items()
                    .create(
                        &req.ws,
                        &steve_store::NewItem {
                            title: format!(
                                "{} · {} · 第 {} 批",
                                req.schedule_name, req.mm_dd, batch_no
                            ),
                            goal: format!(
                                "{}\n\n（定时整理 · {} · 第 {} 批，{}{}）",
                                req.what, req.local_day, batch_no, req.planned, req.last
                            ),
                            bot_id: req.bot.clone(),
                            project_id: req.project.clone(),
                            kind: None,
                            phase: Some(if req.propose {
                                steve_types::ItemPhase::Ready
                            } else {
                                steve_types::ItemPhase::Active
                            }),
                            source: Some((
                                "整理批次".into(),
                                steve_types::ItemSourceKind::DigestBatch,
                            )),
                            parent: Some(steve_store::Parent {
                                item: Some(Some(parent_id.clone())),
                                ..Default::default()
                            }),
                            tags: req.tag_ids.clone(),
                            requested_by: req.requester.clone(),
                            title_fallback: false,
                            origin: steve_types::ItemOrigin::Derived {
                                parent: parent_id.clone(),
                            },
                        },
                    )?
                    .ok_or_else(|| {
                        steve_store::StoreError::Hook("failed to create digest child".into())
                    })?;
                if req.accept_auto {
                    s.items().patch(
                        &child.id,
                        &steve_store::ItemPatch {
                            accept_mode: Some(Some("auto".into())),
                            ..Default::default()
                        },
                    )?;
                }
                let prior =
                    steve_store::digest::batches_on(w).batches_for_parent(&req.ws, &parent_id)?;
                let done_so_far: i64 = prior.iter().map(|b| b.packets_done).sum();
                let failed_so_far: i64 = prior.iter().map(|b| b.packets_failed).sum();
                steve_store::digest::batches_on(w).insert_batch_run(
                    &steve_store::digest::NewBatchRun {
                        child_item_id: &child.id,
                        parent_item_id: &parent_id,
                        ws: &req.ws,
                        flow_id: &req.flow_id,
                        flow_run_id: &req.flow_run_id,
                        batch_no,
                        backlog_at_start: backlog_now,
                        now: req.now,
                    },
                )?;
                let total_segments = (done_so_far + backlog_now + failed_so_far).max(done_so_far);
                let line = format!("已整理 {done_so_far} / {total_segments} 段（{batch_no} 批）");
                if steve_store::item_repo::latest_progress(w, &parent_id)?.as_deref()
                    != Some(line.as_str())
                {
                    steve_store::item_repo::add_progress(w, &parent_id, "steve", &line, req.now)?;
                }
                steve_store::base::links::Links(w).add(
                    &req.ws,
                    &steve_store::base::links::NewLink::new(
                        steve_store::base::ObjRef::new("item", &child.id),
                        "from",
                        steve_store::base::ObjRef::new("flow_run", &req.flow_run_id),
                        "sched",
                    ),
                )?;
                Ok(DigestBatchCreated {
                    parent_item_id: parent_id,
                    child_item_id: child.id,
                    batch_no,
                })
            })
            .map_err(|e| e.to_string())
        })
    }

    async fn submit_item_candidate(
        &self,
        req: ItemCandidateRequest,
    ) -> Result<steve_types::IntakeOutcome, String> {
        lock(&self.calls).push(CoreCall::SubmitCandidate(req.clone()));
        let direct = *lock(&self.direct_intake);
        self.with_store(|s| {
            if direct {
                let bot = match req.bot.as_deref() {
                    Some(bot) => bot.to_owned(),
                    None => {
                        s.bots()
                            .list(Some(&req.ws))
                            .map_err(|e| e.to_string())?
                            .into_iter()
                            .find(|bot| bot.enabled)
                            .ok_or("fixture has no enabled Bot")?
                            .id
                    }
                };
                let item_id = flow_store::create_item(
                    s,
                    flow_store::FixtureItem {
                        ws: &req.ws,
                        title: &req.title,
                        bot: &bot,
                        project: req.project.as_deref(),
                        source: (&req.source.0, req.source.1),
                        requester: None,
                        tag_ids: &req.tag_ids,
                        propose: false,
                        accept_auto: req.accept_auto,
                    },
                )
                .map_err(|e| e.to_string())?;
                s.write::<_, steve_store::StoreError>(|w| {
                    for spec in &req.links {
                        steve_store::base::links::Links(w).add(
                            &req.ws,
                            &steve_store::base::links::NewLink {
                                subject: steve_store::base::ObjRef::new("item", &item_id),
                                predicate: spec.predicate.clone(),
                                object: steve_store::base::ObjRef::new(
                                    &spec.object_kind,
                                    &spec.object_id,
                                ),
                                props: spec.props.clone(),
                                source: spec.source.clone(),
                                confidence: spec.confidence,
                            },
                        )?;
                    }
                    Ok(())
                })
                .map_err(|e| e.to_string())?;
                return Ok(steve_types::IntakeOutcome::Created { item_id });
            }
            let now = steve_store::now();
            let fold_key = req
                .fold_key_override
                .clone()
                .unwrap_or_else(|| req.source_ref.fold_key());
            let scope_key = req.source_ref.scope_key();
            let incoming_prompt = steve_types::ItemProposalPrompt {
                path: req.path,
                source_ref: req.source_ref.clone(),
                source_label: req.source_label.clone(),
                sender_name: req.sender_name.clone(),
                space_id: req.space_id.clone(),
                title: req.title.clone(),
                summary: req.summary.clone(),
                link_host: req.link_host.clone(),
                recent: req.sample.clone().into_iter().collect(),
                total_count: 1,
                first_at: now,
                last_at: now,
                tier_decide: req.tier_decide.unwrap_or(false),
                extra_options: vec![],
                ci_failure: req.ci_failure.clone(),
            };
            let mut clean_prompt =
                steve_types::DecisionPrompt::ItemProposal(Box::new(incoming_prompt));
            steve_modules::outbound::strip_decision_prompt_fences(&mut clean_prompt);
            let prompt_struct = clean_prompt
                .item_proposal()
                .cloned()
                .expect("item proposal prompt");
            let draft = prompt_struct.render_draft();
            let options = prompt_struct.decision_options();
            let stored_candidate = steve_store::StoredProposalCandidate {
                title: req.title.clone(),
                goal: req.goal.clone(),
                bot_id: req.bot.clone(),
                project_id: req.project.clone(),
                explicit_no_project: false,
                node: None,
                node_tags: Vec::new(),
                placement_reason: None,
                placement_why: None,
                accept_auto: req.accept_auto,
                requester: None,
                deps: Vec::new(),
                opening: None,
                files: Vec::new(),
                chat_origin: None,
                kind: None,
                tags: req.tag_ids.clone(),
                source: req.source.clone(),
                title_fallback: req.title_fallback,
                links: req.links.clone(),
            };
            let outcome = s
                .write::<_, steve_store::StoreError>(|w| {
                    let proposal_id = steve_store::uid("prp");
                    let d = steve_store::DecisionRows(w).open(&steve_store::NewDecision {
                        workspace_id: req.ws.clone(),
                        kind: "propose".into(),
                        subject_type: steve_types::ITEM_PROPOSAL_SUBJECT_TYPE.into(),
                        subject_id: proposal_id.clone(),
                        item_id: None,
                        question: String::new(),
                        question_template: Some(clean_prompt),
                        draft: Some(draft),
                        options: Some(options),
                        requested_by: "steve".into(),
                        ..Default::default()
                    })?;
                    steve_store::item_proposal_repo::insert(
                        w,
                        &steve_store::NewItemProposal {
                            id: &proposal_id,
                            workspace_id: &req.ws,
                            fold_key: &fold_key,
                            scope_key: &scope_key,
                            source_ref: &req.source_ref,
                            path: req.path,
                            decision_id: &d.id,
                            candidate: &stored_candidate,
                            at: now,
                        },
                    )?;
                    Ok(steve_types::IntakeOutcome::Proposed { decision_id: d.id })
                })
                .map_err(|e| e.to_string())?;
            Ok(outcome)
        })
    }

    async fn pause_item(&self, _: &str, item_id: &str) -> Result<(), String> {
        lock(&self.calls).push(CoreCall::Pause(item_id.into()));
        self.with_store(|s| {
            flow_store::set_item_phase(s, item_id, steve_types::ItemPhase::Paused)
                .map_err(|e| e.to_string())
        })
    }

    async fn resume_item(&self, _: &str, item_id: &str) -> Result<(), String> {
        lock(&self.calls).push(CoreCall::Resume(item_id.into()));
        self.with_store(|s| {
            flow_store::set_item_phase(s, item_id, steve_types::ItemPhase::Active)
                .map_err(|e| e.to_string())
        })
    }

    async fn digest_text(&self, _: &str) -> Result<String, String> {
        Ok("现在：0 件等你，1 件在进行，今天完成 2 件。".into())
    }

    async fn start_scope_session(
        &self,
        _req: crate::ScopeSessionRequest,
    ) -> Result<String, crate::ScopeSessionError> {
        Err(crate::ScopeSessionError::Unwired)
    }

    async fn send_scope_session_message(
        &self,
        _ws: &str,
        _session_id: &str,
        _text: &str,
        _actor: &str,
    ) -> Result<(), crate::ScopeSessionError> {
        Err(crate::ScopeSessionError::Unwired)
    }

    async fn end_scope_session(
        &self,
        _ws: &str,
        _session_id: &str,
    ) -> Result<(), crate::ScopeSessionError> {
        Err(crate::ScopeSessionError::Unwired)
    }

    async fn spawn_scope_item_task(
        &self,
        _req: crate::SpawnScopeItemTask,
    ) -> Result<crate::ScopeTaskCreated, steve_types::ScopeTaskError> {
        Err(steve_types::ScopeTaskError::Unwired)
    }

    async fn drop_item(
        &self,
        _ws: &str,
        _item_id: &str,
        _actor: &str,
    ) -> Result<(), steve_types::ScopeTaskError> {
        Err(steve_types::ScopeTaskError::Unwired)
    }

    async fn route_scope_turn(
        &self,
        _req: crate::ScopeRouteRequest,
    ) -> Result<crate::ScopeRouteOutcome, crate::ScopeRouteError> {
        Err(crate::ScopeRouteError::Unwired)
    }

    async fn supplement(
        &self,
        ws: &str,
        item_id: &str,
        text: &str,
        _: &str,
    ) -> Result<(), crate::SupplementError> {
        let closed = self
            .with_store(|s| {
                Ok(s.items()
                    .get(item_id)
                    .map_err(|e| e.to_string())?
                    .is_some_and(|i| {
                        i.workspace_id == ws && i.phase == steve_types::ItemPhase::Closed
                    }))
            })
            .unwrap_or(false);
        if closed {
            return Err(crate::SupplementError::ItemClosed(
                "item is closed; start a new cycle first".into(),
            ));
        }
        lock(&self.calls).push(CoreCall::Supplement {
            item: item_id.into(),
            text: text.into(),
        });
        Ok(())
    }

    async fn item_info(&self, ws: &str, item_id: &str) -> Result<Option<ItemSummary>, String> {
        let ws = ws.to_string();
        let item_id = item_id.to_string();
        self.with_store(|s| {
            let Some(item) = s.items().get(&item_id).map_err(|e| e.to_string())? else {
                return Ok(None);
            };
            if item.workspace_id != ws {
                return Ok(None);
            }
            let payload = s
                .read(|r| steve_store::item_delivery::payload(r, &item_id))
                .map_err(|e| e.to_string())?;
            let decision_summary = if payload.is_none() {
                s.read(|r| steve_store::decision_repo::delivery_summary(r, &item_id))
                    .map_err(|e| e.to_string())?
            } else {
                None
            };
            let latest_session_harness = s
                .sessions()
                .of_item(&item_id)
                .ok()
                .and_then(|v| v.into_iter().last())
                .map(|sess| sess.harness);
            Ok(Some(ItemSummary {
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
    }

    async fn open_escalation_decision(
        &self,
        req: EscalationDecisionRequest,
    ) -> Result<String, String> {
        lock(&self.calls).push(CoreCall::Escalate(req.clone()));
        self.with_store(|s| {
            let id = s
                .write(|w| {
                    steve_store::DecisionRows(w).open(&steve_store::NewDecision {
                        workspace_id: req.ws,
                        kind: "ask".into(),
                        subject_type: req.subject_type,
                        subject_id: req.subject_id,
                        item_id: req.item_id,
                        session_id: None,
                        question: req.question,
                        draft: Some(req.draft),
                        options: Some(req.options),
                        requested_by: "steve".into(),
                        question_template: None,
                        source: Some(steve_store::DecisionSource::Record),
                        wait: None,
                        card: None,
                    })
                })
                .map_err(|e| e.to_string())?
                .id;
            Ok(id)
        })
    }
}

/// The flow module on a fresh store: bots `steve` (main), `ops`, `off` (disabled) in `default`,
/// `w2bot` only in `w2`; a project `prj_a` and a tag `tag_a` in `default`.
pub struct FlowEnv {
    pub env: TestEnv,
    pub core: Arc<FakeCore>,
    pub flow: Arc<FlowCx>,
}

impl FlowEnv {
    pub fn new() -> Self {
        Self::build(Vec::new())
    }

    /// With a [`crate::ScheduleGuard`] attached to the scheduler.
    pub fn with_schedule_guard(guard: Arc<dyn crate::ScheduleGuard>) -> Self {
        let core = Arc::new(FakeCore::default());
        let setup = FlowSetup::new(core.clone()).schedule_guard(guard);
        let env = TestEnv::new(|r| setup.register(r));
        *lock(&core.store) = Some(env.store().clone());
        flow_store::seed_workspace(env.store()).expect("seed bots");
        let flow = setup.build(env.modules.clone(), Arc::new(GraphEngine));
        Self { env, core, flow }
    }

    /// With event adapters registered and a real `Connections` service (vault keys in the temp dir)
    /// for their [`ConnCx`]. Make connections with [`FlowEnv::connection`].
    pub fn with_events(adapters: Vec<Arc<dyn EventAdapter>>) -> Self {
        Self::build(adapters)
    }

    fn build(adapters: Vec<Arc<dyn EventAdapter>>) -> Self {
        Self::with(adapters, Vec::new(), Vec::new())
    }

    /// With event adapters, extra node kinds (stand-ins for `bot`, `script`, `http`) and actions.
    pub fn with(
        adapters: Vec<Arc<dyn EventAdapter>>,
        nodes: Vec<Arc<dyn NodeKind>>,
        actions: Vec<Arc<dyn Action>>,
    ) -> Self {
        Self::with_late_nodes(adapters, actions, move |_| nodes)
    }

    /// Like [`FlowEnv::with`], with node kinds made once the seeded store exists (a vault-backed
    /// `http` node needs the store).
    pub fn with_late_nodes(
        adapters: Vec<Arc<dyn EventAdapter>>,
        actions: Vec<Arc<dyn Action>>,
        nodes: impl FnOnce(&TestEnv) -> Vec<Arc<dyn NodeKind>>,
    ) -> Self {
        let core = Arc::new(FakeCore::default());
        let mut setup = FlowSetup::new(core.clone());
        for a in actions {
            setup = setup.action(a);
        }
        let env = TestEnv::new(|r| setup.register(r));
        *lock(&core.store) = Some(env.store().clone());
        flow_store::seed_workspace(env.store()).expect("seed bots");
        if !adapters.is_empty() {
            let keys = FileKeyStore::open(env.dir.path().join("keys")).expect("keys");
            let vault = Vault::new(env.store().clone(), Arc::new(keys));
            let mut b = Connections::builder(
                env.modules.clone(),
                vault,
                ConnectionsConfig::new(Vec::new(), true, |_| None),
            );
            for a in &adapters {
                let p: Arc<dyn ConnectionProvider> = a.clone();
                b = b.provider(p);
            }
            setup = setup.connections(b.build());
            for a in adapters {
                setup = setup.event_adapter(a);
            }
        }
        for n in nodes(&env) {
            setup = setup.node(n);
        }
        let flow = setup.build(env.modules.clone(), Arc::new(GraphEngine));
        Self { env, core, flow }
    }

    /// A connection of `adapter` in `ws` with the `events` capability. `owner = Some(user)`: an
    /// account of that user's “我” (a personal connection, private events); `None`: of the own
    /// organization (shared). Created by `created_by`.
    pub fn connection(
        &self,
        ws: &str,
        adapter: &str,
        owner: Option<&str>,
        created_by: &str,
    ) -> String {
        flow_store::event_connection(self.env.store(), ws, adapter, owner, created_by)
            .expect("connection")
    }

    pub fn run_row(&self, id: &str) -> steve_store::RunRow {
        self.env
            .store()
            .read(|r| steve_store::RunRows(r).get(id))
            .unwrap()
            .unwrap()
    }

    pub fn flow_row(&self, id: &str) -> steve_store::FlowRow {
        self.env
            .store()
            .read(|r| steve_store::FlowRows(r).get(id))
            .unwrap()
            .unwrap()
    }

    pub fn event_runs(&self, id: &str) -> Vec<steve_store::RunRow> {
        self.env
            .store()
            .read(|r| steve_store::RunRows(r).by_event(steve_modules::testkit::WS, id))
            .unwrap()
    }

    pub fn signal_row(&self, id: &str) -> steve_store::SignalRow {
        use steve_modules::testkit::{ME, WS, caller};
        let viewer = self.env.modules.viewer(&caller(WS, ME)).unwrap();
        self.env
            .store()
            .read(|r| steve_store::SignalRows(r).get(&viewer, id))
            .unwrap()
            .unwrap()
    }

    pub fn router(&self) -> Router {
        crate::routes(self.flow.clone()).with_state(self.env.modules.clone())
    }

    pub fn now(&self) -> i64 {
        self.flow.now()
    }
}

impl Default for FlowEnv {
    fn default() -> Self {
        Self::new()
    }
}

/// The types of [`FakeEventAdapter`]: `mail.new`, `mail.reply`, and `mail.bulk` (off by default).
pub const FAKE_TYPES: &[EventTypeDef] = &[
    EventTypeDef::new("mail.new", "收到新邮件", "每封进入收件箱的邮件"),
    EventTypeDef::new("mail.reply", "收到回复", "对你发出的邮件的回复"),
    EventTypeDef::new("mail.bulk", "群发邮件", "通知、订阅").off(),
];

/// A scripted event source (`FakeEventAdapter` of the spec): adapter id `fake_mail`, source `mail`.
/// [`FakeEventAdapter::emit`] appends to its feed; `poll(cursor)` returns the feed after `cursor`
/// (an index) and the new end. Push bodies are a JSON array of `{type, id, summary, scope?}` and must
/// carry `x-fake-signature: ok`.
pub struct FakeEventAdapter {
    pub mode: IngestMode,
    pub feed: Mutex<Vec<RawEvent>>,
    pub scopes: Mutex<Vec<ScopeDef>>,
    /// The next poll fails with this.
    pub fail_next: Mutex<Option<ProviderError>>,
}

impl FakeEventAdapter {
    pub const ID: &'static str = "fake_mail";

    pub fn poll_every(every: std::time::Duration) -> Self {
        Self {
            mode: IngestMode::Poll { every },
            feed: Mutex::default(),
            scopes: Mutex::new(vec![
                ScopeDef::new("INBOX", "收件箱"),
                ScopeDef::new("IMPORTANT", "重要"),
            ]),
            fail_next: Mutex::default(),
        }
    }

    pub fn push() -> Self {
        Self {
            mode: IngestMode::Push,
            ..Self::poll_every(std::time::Duration::from_secs(120))
        }
    }

    /// A `mail` event of `type_key` in `scope` with a payload `{text}`.
    pub fn event(type_key: &str, external_id: &str, scope: &str, summary: &str) -> RawEvent {
        let mut e = RawEvent::new("mail", type_key, external_id, steve_store::now(), summary);
        e.scope_ext_id = Some(scope.into());
        e.payload = json!({ "text": format!("原文：{summary}") });
        e
    }

    pub fn emit(&self, e: RawEvent) {
        lock(&self.feed).push(e);
    }
}

#[async_trait]
impl ConnectionProvider for FakeEventAdapter {
    fn id(&self) -> &str {
        Self::ID
    }
    fn system(&self) -> &str {
        "gmail"
    }
    fn name(&self) -> &str {
        "邮件"
    }
    fn caps(&self) -> &[&'static str] {
        &["mail.read", "events"]
    }
    fn auth(&self) -> AuthKind {
        AuthKind::None
    }
    async fn verify(&self, _: &ConnCx) -> Result<AccountInfo, ProviderError> {
        Ok(AccountInfo::new("fake@example.com", "Fake"))
    }
}

#[async_trait]
impl EventAdapter for FakeEventAdapter {
    fn source(&self) -> &'static str {
        "mail"
    }
    fn event_types(&self) -> &'static [EventTypeDef] {
        FAKE_TYPES
    }
    async fn scopes(&self, _: &ConnCx) -> Result<Vec<ScopeDef>, AdapterError> {
        Ok(lock(&self.scopes).clone())
    }
    fn mode(&self) -> IngestMode {
        self.mode
    }
    async fn poll(&self, _: &ConnCx, cursor: Option<&str>) -> Result<Batch, AdapterError> {
        if let Some(e) = lock(&self.fail_next).take() {
            return Err(e.into());
        }
        let feed = lock(&self.feed);
        // no cursor yet: start at the end (no backlog)
        let from = match cursor {
            Some(c) => c.parse::<usize>().unwrap_or(0).min(feed.len()),
            None => feed.len(),
        };
        Ok(Batch {
            events: feed[from..].to_vec(),
            cursor: Some(feed.len().to_string()),
        })
    }
    async fn parse_push(
        &self,
        _: &ConnCx,
        req: &PushRequest,
    ) -> Result<Vec<RawEvent>, AdapterError> {
        if req
            .headers
            .get("x-fake-signature")
            .and_then(|v| v.to_str().ok())
            != Some("ok")
        {
            return Err(AdapterError::BadSignature);
        }
        let body: Vec<Value> = serde_json::from_slice(&req.body)
            .map_err(|e| AdapterError::Malformed(e.to_string()))?;
        Ok(body
            .iter()
            .map(|b| {
                Self::event(
                    b["type"].as_str().unwrap_or("mail.new"),
                    b["id"].as_str().unwrap_or(""),
                    b["scope"].as_str().unwrap_or("INBOX"),
                    b["summary"].as_str().unwrap_or(""),
                )
            })
            .collect())
    }
}

/// A stand-in node kind (for `bot`, `script`, `http` until S3/S4): outputs `output`, or the value at
/// `output_from` when set, on `branch`; `effectful` with an optional grant. Counts its runs.
pub struct StubNode {
    pub kind: &'static str,
    pub effectful: bool,
    pub grant: Option<Grant>,
    pub output: Value,
    pub output_from: Option<&'static str>,
    pub branch: Mutex<Option<String>>,
    pub runs: Mutex<usize>,
}

impl StubNode {
    pub fn new(kind: &'static str, output: Value) -> Self {
        Self {
            kind,
            effectful: false,
            grant: None,
            output,
            output_from: None,
            branch: Mutex::default(),
            runs: Mutex::default(),
        }
    }

    pub fn effect(mut self, grant: Option<Grant>) -> Self {
        self.effectful = true;
        self.grant = grant;
        self
    }

    pub fn from_path(mut self, path: &'static str) -> Self {
        self.output_from = Some(path);
        self
    }

    pub fn set_branch(&self, b: Option<&str>) {
        *lock(&self.branch) = b.map(String::from);
    }

    pub fn runs(&self) -> usize {
        *lock(&self.runs)
    }
}

#[async_trait]
impl NodeKind for StubNode {
    fn kind(&self) -> &'static str {
        self.kind
    }
    fn effectful(&self, _: &Value) -> bool {
        self.effectful
    }
    fn grant(&self, _: &Value) -> Option<Grant> {
        self.grant.clone()
    }
    fn validate(&self, _: &Value) -> Result<(), String> {
        Ok(())
    }
    async fn run(&self, cx: &mut RunCx<'_>, _: &Value, input: &Value) -> NodeOutcome {
        *lock(&self.runs) += 1;
        let output = match self.output_from {
            Some(p) => cx.scope(input).get(p),
            None => self.output.clone(),
        };
        NodeOutcome::Next {
            output,
            branch: lock(&self.branch).clone(),
        }
    }
}

/// A stand-in outward action (`reply_as`-like): effectful, counts what it would have sent.
pub struct FakeSend {
    pub name: &'static str,
    pub sent: Mutex<Vec<Value>>,
}

impl FakeSend {
    pub fn new(name: &'static str) -> Self {
        Self {
            name,
            sent: Mutex::default(),
        }
    }

    pub fn sent(&self) -> usize {
        lock(&self.sent).len()
    }
}

#[async_trait]
impl Action for FakeSend {
    fn name(&self) -> &'static str {
        self.name
    }
    fn effectful(&self, _: &Value) -> bool {
        true
    }
    fn validate(&self, _: &Value) -> Result<(), String> {
        Ok(())
    }
    async fn run(&self, cx: &mut RunCx<'_>, cfg: &Value, input: &Value) -> NodeOutcome {
        lock(&self.sent).push(cx.render_value(cfg, input));
        cx.effects.outcome = Some("need".into());
        cx.effects.label = Some("回复已发出".into());
        NodeOutcome::next(json!({ "sent": true }))
    }
}

/// Explicit deterministic claims for tests. Production startup only opens recovery gates; the
/// three independent sources own timing and reuse these same source-specific claim functions.
pub fn claim_due(cx: &FlowCx) -> crate::FlowResult<Vec<String>> {
    let now = cx.now();
    let mut ids = Vec::new();
    for claims in [
        crate::scheduler::claim_triggers(cx, now),
        crate::engine::claim_waits_at(cx, now),
        crate::scheduler::claim_retries(cx, now),
    ] {
        let claims = claims?;
        if let Some(error) = claims.error {
            return Err(error);
        }
        ids.extend(claims.ids);
    }
    Ok(ids)
}
