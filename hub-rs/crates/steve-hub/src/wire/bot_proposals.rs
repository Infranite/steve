//! A blocked automatic request can propose a Bot on a verified route. Confirmation is a
//! workspace-owner command that creates the Bot and its reviewed grants in one transaction.
use steve_core::CreateItem;
use steve_node_api::{HarnessChoice, PermissionMode};
use steve_store::{Members, NewBot, Read, StoreError, bot_admin, bot_dispatch};
use steve_types::{
    BotProposal, ConfigEvent, ConfirmBotProposal, PlacementBlocked, PlacementRejection as Reason,
    ProposalTeam,
};

use super::core::RoutedRuntime;
use crate::error::ApiError;

fn owns(r: &mut impl Read, ws: &str, actor: &str) -> steve_store::Result<bool> {
    Members::new(r).is_owner(ws, actor)
}

fn storage(error: StoreError) -> ApiError {
    tracing::error!("Bot proposal: {error}");
    ApiError::internal(steve_i18n::t!("hub.error.generic"))
}

impl RoutedRuntime {
    pub(super) fn propose_bot(
        &self,
        n: &CreateItem,
        blocked: &PlacementBlocked,
    ) -> steve_store::Result<Option<BotProposal>> {
        if n.bot.as_deref().is_some_and(|id| !id.is_empty())
            || !matches!(
                blocked.reason,
                Reason::NoCandidates | Reason::Specialty | Reason::NoBindings | Reason::OutsideTeam
            )
        {
            return Ok(None);
        }
        let Some(harnesses) = &self.dispatch_harnesses else {
            return Ok(None);
        };
        self.store.write(|w| {
            let actor = match n.actor.as_deref().or(n.requester.as_deref()) {
                Some(a) => {
                    if !owns(w, &n.ws, a)? {
                        return Ok(None);
                    }
                    a.to_owned()
                }
                None if !n.propose => match Members::new(w).owner(&n.ws)? {
                    Some(owner) => owner,
                    None => return Ok(None),
                },
                None => return Ok(None),
            };
            let node = n.node.as_deref().unwrap_or("local");
            let project_id = n.project.as_ref().and_then(|p| p.as_deref());
            let project = project_id
                .map(|p| self.store.projects().get(p))
                .transpose()?
                .flatten();
            if project_id.is_some() && project.is_none() {
                return Ok(None);
            }
            // A proposal defaults to Ask mode; only a current positive report may support it.
            let mut options = harnesses.for_node(node);
            options.sort_unstable_by(|a, b| a.id.cmp(&b.id));
            let Some(choice) = options
                .into_iter()
                .map(|h| HarnessChoice {
                    harness: h.id,
                    model: h
                        .default_model
                        .filter(|id| h.models.iter().any(|m| &m.id == id)),
                    effort: None,
                })
                .find(|choice| {
                    self.verified_proposal_route(
                        &n.ws,
                        project.as_ref(),
                        node,
                        choice,
                        PermissionMode::Ask,
                    )
                })
            else {
                return Ok(None);
            };
            let supports_plan = self.verified_proposal_route(
                &n.ws,
                project.as_ref(),
                node,
                &choice,
                PermissionMode::Plan,
            );
            let mut supported_perm_modes = vec![PermissionMode::Ask.as_str().to_string()];
            if supports_plan {
                supported_perm_modes.push(PermissionMode::Plan.as_str().to_string());
            }
            let node_name = (node != "local")
                .then(|| steve_store::node_directory::name(w, node))
                .transpose()?
                .flatten();
            let team = bot_dispatch::selected(w, &n.ws, n.team.as_deref())?.map(|t| ProposalTeam {
                id: t.id,
                name: t.name,
            });
            let default_name = n
                .required_specialties
                .first()
                .cloned()
                .or_else(|| node_name.as_ref().map(|nn| format!("{nn} Bot")))
                .unwrap_or_else(|| n.title.clone());
            let draft = BotProposal {
                id: steve_store::uid("bp"),
                revision: 1,
                name: default_name.chars().take(40).collect(),
                role: n.title.chars().take(200).collect(),
                specialties: bot_dispatch::specialties(n.required_specialties.clone()),
                harness: choice.harness,
                model: choice.model,
                node: node.into(),
                node_name,
                perm_mode: Some(PermissionMode::Ask.as_str().into()),
                supported_perm_modes,
                team,
            };
            bot_dispatch::save_proposal(w, &n.ws, &actor, project_id, &draft)?;
            Ok(Some(draft))
        })
    }

    fn verified_proposal_route(
        &self,
        ws: &str,
        project: Option<&steve_store::Project>,
        node: &str,
        choice: &HarnessChoice,
        mode: PermissionMode,
    ) -> bool {
        let mode = mode.as_str();
        matches!(self.assess_node(ws, project, node, choice, mode), Ok(None))
            && self.report(node, choice, Some(mode)).0.is_none()
    }

    pub(super) fn confirm_bot_proposal(
        &self,
        ws: &str,
        actor: &str,
        id: &str,
        edit: ConfirmBotProposal,
    ) -> Result<String, ApiError> {
        self.store
            .write(|w| {
                if !owns(w, ws, actor)? {
                    return Err(ConfirmError::Api(ApiError::Json(
                        403,
                        steve_i18n::t!("hub.dispatch.owner_only"),
                    )));
                }
                let Some(proposal) = bot_dispatch::proposal(w, ws, actor, id)? else {
                    return Err(ConfirmError::Api(ApiError::not_found(steve_i18n::t!(
                        "hub.dispatch.proposal_missing"
                    ))));
                };
                let draft = proposal.draft;
                if edit.expected_revision != draft.revision {
                    return Err(ConfirmError::Api(ApiError::Json(
                        409,
                        steve_i18n::t!("hub.dispatch.proposal_stale"),
                    )));
                }
                if let Some(bot) = proposal.confirmed_bot {
                    return Ok(bot);
                }
                let mut team = draft
                    .team
                    .map(|t| bot_dispatch::selected(w, ws, Some(&t.id)))
                    .transpose()
                    .map_err(|error| match error {
                        StoreError::NotFound(_) => ConfirmError::Api(ApiError::Json(
                            409,
                            steve_i18n::t!("hub.dispatch.proposal_stale"),
                        )),
                        other => ConfirmError::Store(other),
                    })?
                    .flatten();
                let project = proposal
                    .project
                    .as_deref()
                    .map(|p| self.store.projects().get(p))
                    .transpose()?
                    .flatten();
                let choice = HarnessChoice {
                    harness: edit.harness,
                    model: edit.model,
                    effort: None,
                };
                let raw_mode = edit
                    .perm_mode
                    .as_deref()
                    .or(draft.perm_mode.as_deref())
                    .unwrap_or(PermissionMode::Ask.as_str());
                let mode = match raw_mode {
                    "ask" => PermissionMode::Ask,
                    "plan" => PermissionMode::Plan,
                    _ => {
                        return Err(ConfirmError::Api(ApiError::Json(
                            409,
                            steve_i18n::t!("hub.dispatch.not_candidate"),
                        )));
                    }
                };
                let node = draft.node.as_str();
                if (proposal.project.is_some() && project.is_none())
                    || !self.verified_proposal_route(ws, project.as_ref(), node, &choice, mode)
                {
                    return Err(ConfirmError::Api(ApiError::Json(
                        409,
                        steve_i18n::t!("hub.dispatch.not_candidate"),
                    )));
                }
                let bot = steve_modules::contacts::stewards::create_bot(
                    w,
                    ws,
                    &NewBot {
                        name: edit.name.trim().to_owned(),
                        role: Some(edit.role),
                        specialties: Some(bot_dispatch::specialties(edit.specialties)),
                        harness: choice.harness,
                        model: choice.model,
                        perm_mode: Some(mode.as_str().into()),
                        ..Default::default()
                    },
                    actor,
                )
                .map_err(|e| ConfirmError::Api(ApiError::internal(e.to_string())))?;
                bot_admin::set_bindings(w, ws, &bot.id, &[node.into()])?;
                if let Some(team) = &mut team {
                    team.members.push(bot_dispatch::Member {
                        bot: bot.id.clone(),
                        nodes: None,
                    });
                    bot_admin::save(w, ws, Some(&team.id), &team.name, &team.members)?;
                    w.emit(ConfigEvent::Settings {
                        ws: ws.into(),
                        id: ws.into(),
                    });
                }
                bot_dispatch::confirm(w, id, &bot.id)?;
                Ok(bot.id)
            })
            .map_err(|e| match e {
                ConfirmError::Api(e) => e,
                ConfirmError::Store(e) => storage(e),
            })
    }
}

enum ConfirmError {
    Api(ApiError),
    Store(StoreError),
}

impl From<StoreError> for ConfirmError {
    fn from(error: StoreError) -> Self {
        Self::Store(error)
    }
}

#[cfg(test)]
mod tests {
    use std::{path::Path, sync::Arc, time::Duration};

    use super::{CreateItem, PlacementBlocked, Reason};
    use steve_core::{Core, CoreConfig};
    use steve_node_api::{
        NodeId,
        testkit::{FakeNode, build},
    };
    use steve_store::{
        NewBot, NoPublisher, Store, WS, bot_admin,
        bot_dispatch::{self, Member},
    };
    use steve_types::ConfirmBotProposal;

    use crate::wire::{
        core::{HubHost, RoutedRuntime},
        host_node::{HostNode, ServiceNode},
        node_runtime::{NodeRuntime, Sink},
        workspaces::{LocalFace, Workspaces},
    };

    struct NoModels;
    #[async_trait::async_trait]
    impl steve_core::ModelGateway for NoModels {
        async fn call(
            &self,
            _: &str,
            _: steve_core::Tier,
            _: Duration,
            _: &steve_core::gateway::ThinkTools,
        ) -> steve_core::Result<steve_core::gateway::Printed> {
            panic!("this proposal fixture must not call a model")
        }
    }

    struct Fixture {
        core: Core,
        routed: Arc<RoutedRuntime>,
        store: Store,
    }

    impl Fixture {
        fn new(dir: &Path) -> Self {
            let store = Store::open(dir.join("steve.sqlite3"), NoPublisher).unwrap();
            store.ensure_workspace().unwrap();
            for id in ["steve", "writer", "reviewer"] {
                store
                    .bots()
                    .seed(
                        id,
                        id == "steve",
                        &NewBot {
                            name: id.into(),
                            harness: build::choice().harness,
                            ..Default::default()
                        },
                        WS,
                    )
                    .unwrap();
            }
            steve_store::testkit::hub::mutations::seed_users_for_new(&store).unwrap();
            let node = FakeNode::new("local");
            let host = Arc::new(HubHost {
                store: store.clone(),
                data_dir: dir.join("data"),
                core: Default::default(),
                flow: Default::default(),
                approval: Default::default(),
                local_node: Default::default(),
            });
            let local: Arc<dyn HostNode> =
                ServiceNode::new(NodeId::new("local").unwrap(), node.clone(), dir);
            assert!(host.local_node.set(local.clone()).is_ok());
            let runtime = NodeRuntime::new(store.clone(), node.clone(), host.clone());
            node.connect(Arc::new(Sink(Arc::downgrade(&runtime))));
            let cfg = CoreConfig::for_home(dir);
            let workspaces = Workspaces::new(
                store.clone(),
                Some(LocalFace {
                    node: local,
                    runtime: runtime.clone(),
                }),
                None,
                vec![cfg.scratch.clone(), cfg.worktrees.clone()],
            );
            let routed = Arc::new(RoutedRuntime {
                node: Some(runtime.clone()),
                fleet: None,
                store: store.clone(),
                host: host.clone(),
                workspaces,
                worktrees: Some(cfg.worktrees.clone()),
                dispatch_harnesses: Some(
                    std::thread::spawn(|| {
                        let choice = build::choice();
                        tokio::runtime::Runtime::new().unwrap().block_on(
                            crate::harnesses::ready_locally(
                                &[&choice.harness],
                                &[
                                    choice.model.as_deref().unwrap_or("default"),
                                    "claude-opus-5-5",
                                ],
                            ),
                        )
                    })
                    .join()
                    .unwrap(),
                ),
            });
            let core = Core::new(
                steve_core::repo::Db::new(store.clone()),
                routed.clone(),
                Arc::new(NoModels),
                cfg,
            );
            assert!(host.core.set(core.clone()).is_ok());
            runtime.start();
            Self {
                core,
                routed,
                store,
            }
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn confirming_a_bot_proposal_twice_creates_one_bot_and_one_reviewed_grant() {
        let dir = tempfile::tempdir().unwrap();
        let f = Fixture::new(dir.path());
        steve_store::testkit::hub::mutations::seed_users(&f.store).unwrap();
        let team = f
            .store
            .write(|w| {
                let members = [Member {
                    bot: "reviewer".into(),
                    nodes: None,
                }];
                let team = bot_admin::save(w, WS, None, "Review Team", &members)?;
                bot_admin::set_default(w, WS, Some(&team))?;
                Ok::<_, steve_store::StoreError>(team)
            })
            .unwrap();
        let request = steve_core::CreateItem {
            ws: WS.into(),
            goal: "Collect and verify release evidence".into(),
            title: "Release evidence".into(),
            bot: None,
            team: None,
            node: None,
            node_tags: vec![],
            required_specialties: vec!["release evidence".into()],
            excluded_bots: vec![],
            project: Some(None),
            branch: None,
            source: None,
            parent: None,
            tag_ids: vec![],
            deps: vec![],
            propose: false,
            proposal_prompt: None,
            proposal_draft: None,
            accept_auto: false,
            opening: None,
            files: vec![],
            actor: Some("u".into()),
            requester: None,
            placement_reason: None,
            placement_why: None,
            title_fallback: false,
            origin: steve_core::CoreItemOrigin::Requested(steve_types::RequestedBy::Member {
                id: "u".into(),
            }),
        };
        let count = f.store.bots().list(Some(WS)).unwrap().len();
        let unassigned = f.core.create_item(request.clone()).unwrap();
        assert_eq!(unassigned.bot_id, None);
        let card = f
            .store
            .decisions()
            .open(WS)
            .unwrap()
            .into_iter()
            .find(|d| {
                d.subject_type == steve_types::NO_EXECUTOR
                    && d.status == steve_types::DecisionStatus::Open
            })
            .expect("no_executor card opened with Bot proposal");
        let Some(steve_types::DecisionPrompt::NoExecutor {
            proposal: Some(draft),
            ..
        }) = card.question_template.clone()
        else {
            panic!("expected proposal on no_executor card: {card:?}");
        };
        assert_eq!(
            draft.team.as_ref().map(|t| t.id.as_str()),
            Some(team.as_str())
        );
        assert_eq!(f.store.bots().list(Some(WS)).unwrap().len(), count);
        let edit = || ConfirmBotProposal {
            expected_revision: draft.revision,
            name: "Release evidence".into(),
            role: draft.role.clone(),
            specialties: draft.specialties.clone(),
            harness: draft.harness.clone(),
            model: draft.model.clone(),
            perm_mode: None,
        };
        assert!(
            f.routed
                .confirm_bot_proposal(WS, "other", &draft.id, edit())
                .is_err()
        );
        let mut invalid = edit();
        invalid.model = Some("missing".into());
        assert!(
            f.routed
                .confirm_bot_proposal(WS, "u", &draft.id, invalid)
                .is_err()
        );
        assert_eq!(f.store.bots().list(Some(WS)).unwrap().len(), count);
        let confirm = |edit| {
            let rt = f.routed.clone();
            let id = draft.id.clone();
            tokio::task::spawn_blocking(move || {
                rt.confirm_bot_proposal(WS, "u", &id, edit).unwrap()
            })
        };
        let a = confirm(edit());
        let b = confirm(edit());
        let opened = a.await.unwrap();
        assert_eq!(opened, b.await.unwrap());
        assert_eq!(f.store.bots().list(Some(WS)).unwrap().len(), count + 1);
        let active = f
            .store
            .read(|r| bot_dispatch::selected(r, WS, None))
            .unwrap()
            .unwrap();
        assert_eq!(active.id, team);
        assert_eq!(active.members.iter().filter(|m| m.bot == opened).count(), 1);
        // Settling the open no_executor card via confirm_proposal reuses the confirmed Bot and starts the waiting item.
        let resolved = f
            .core
            .decision_command(
                &steve_modules::Caller {
                    ws: WS.into(),
                    me: "u".into(),
                },
                &card.id,
                Some(card.revision),
                steve_core::DecisionCommand::Resolve {
                    choice: "confirm_proposal".into(),
                    text: String::new(),
                },
            )
            .unwrap();
        assert_eq!(resolved.status, steve_types::DecisionStatus::Resolved);
        assert_eq!(
            f.store
                .items()
                .get(&unassigned.id)
                .unwrap()
                .unwrap()
                .bot_id
                .as_deref(),
            Some(opened.as_str())
        );
        assert_eq!(
            f.core.create_item(request).unwrap().bot_id.as_deref(),
            Some(opened.as_str())
        );
        f.routed.node.as_ref().unwrap().stop("test complete");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn proposal_defaults_to_ask_supports_plan_and_blocks_auto_escalation() {
        let dir = tempfile::tempdir().unwrap();
        let f = Fixture::new(dir.path());
        steve_store::testkit::hub::mutations::seed_users(&f.store).unwrap();
        let blocked = PlacementBlocked {
            reason: Reason::NoCandidates,
            rejected: vec![],
        };
        let req = CreateItem {
            ws: WS.into(),
            goal: "Read repository branches and recent session history".into(),
            title: "Inspect session history".into(),
            bot: None,
            team: None,
            node: None,
            node_tags: vec![],
            required_specialties: vec!["readonly-inspect".into()],
            excluded_bots: vec![],
            project: Some(None),
            branch: None,
            source: None,
            parent: None,
            tag_ids: vec![],
            deps: vec![],
            propose: false,
            proposal_prompt: None,
            proposal_draft: None,
            accept_auto: false,
            opening: None,
            files: vec![],
            actor: None,
            requester: None,
            placement_reason: None,
            placement_why: None,
            title_fallback: false,
            origin: steve_core::CoreItemOrigin::Requested(steve_types::RequestedBy::Member {
                id: "u".into(),
            }),
        };
        let draft = f
            .routed
            .propose_bot(&req, &blocked)
            .unwrap()
            .expect("proposal created");
        assert_eq!(draft.perm_mode.as_deref(), Some("ask"));
        assert_eq!(draft.supported_perm_modes, vec!["ask", "plan"]);

        // Escalating beyond Ask/Plan (e.g. "auto") must be rejected at confirm time.
        let mut escalated = ConfirmBotProposal {
            expected_revision: draft.revision,
            name: "Inspector".into(),
            role: draft.role.clone(),
            specialties: draft.specialties.clone(),
            harness: draft.harness.clone(),
            model: draft.model.clone(),
            perm_mode: Some("auto".into()),
        };
        assert!(
            f.routed
                .confirm_bot_proposal(WS, "u", &draft.id, escalated.clone())
                .is_err()
        );

        // Selecting supported "plan" creates the Bot in plan mode.
        escalated.perm_mode = Some("plan".into());
        let bot_id = f
            .routed
            .confirm_bot_proposal(WS, "u", &draft.id, escalated)
            .unwrap();
        let bot = f.store.bots().get(&bot_id).unwrap().expect("created bot");
        assert_eq!(bot.perm_mode, "plan");

        f.routed.node.as_ref().unwrap().stop("test complete");
    }
}
