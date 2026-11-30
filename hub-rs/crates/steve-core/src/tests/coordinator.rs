//! Steve as workspace coordinator: main bot is never an automatic executor candidate; when no
//! eligible executor exists, Steve opens one deduplicated AskOwner decision card via W3.3
//! settlement, and "later" runs waiting items on Steve while switching the workspace policy.
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use steve_modules::Caller;
use steve_store::{
    BotPatch, NewBot, WS, bot_admin,
    bot_dispatch::{self, Member},
};
use steve_types::{
    BotProposal, CoordinatorDeferSource, DecisionPrompt, DecisionStatus, NO_EXECUTOR,
    NoExecutorPolicy, PlacementReason, PlacementRejection, ProposalTeam,
};

use crate::{CreateItem, DecisionCommand, ItemAction, testkit::Kit};

fn seed_owner(k: &Kit) -> (Caller, Caller) {
    steve_store::testkit::hub::mutations::seed_users(k.db().store()).unwrap();
    let owner = Caller {
        ws: WS.into(),
        me: "u".into(),
    };
    let member = Caller {
        ws: WS.into(),
        me: "other".into(),
    };
    (owner, member)
}

fn open_no_executor_cards(k: &Kit) -> Vec<crate::repo::Decision> {
    k.db()
        .store()
        .decisions()
        .open(WS)
        .unwrap()
        .into_iter()
        .filter(|d| d.subject_type == NO_EXECUTOR && d.status == DecisionStatus::Open)
        .collect()
}

fn set_enabled(k: &Kit, bot: &str, enabled: bool) {
    k.db()
        .store()
        .bots()
        .patch(
            bot,
            &BotPatch {
                enabled: Some(enabled),
                ..Default::default()
            },
            "u",
        )
        .unwrap();
}

#[test]
fn four_dispatch_topologies_never_auto_pick_main_bot() {
    let k = Kit::new();
    // 1. No Team + ordinary Bot present -> picks ordinary Bot ("dev"), never Steve.
    let no_team_worker = k
        .core
        .create_item(CreateItem {
            ws: WS.into(),
            title: "No team with dev".into(),
            goal: "Build feature".into(),
            project: Some(None),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(no_team_worker.bot_id.as_deref(), Some("dev"));
    assert!(open_no_executor_cards(&k).is_empty());

    // 2. No Team + only Steve (dev disabled) -> item created unassigned, 1 no_executor card opened.
    set_enabled(&k, "dev", false);
    let only_steve = k
        .core
        .create_item(CreateItem {
            ws: WS.into(),
            title: "Only Steve available".into(),
            goal: "Write release notes".into(),
            project: Some(None),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(only_steve.bot_id, None);
    assert!(k.db().sessions_of_item(&only_steve.id).unwrap().is_empty());
    let cards = open_no_executor_cards(&k);
    assert_eq!(cards.len(), 1);
    let Some(DecisionPrompt::NoExecutor {
        items, rejected, ..
    }) = &cards[0].question_template
    else {
        panic!("expected NoExecutor prompt: {:?}", cards[0]);
    };
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].id.as_str(), only_steve.id);
    assert!(
        rejected
            .iter()
            .any(|b| b.bot.as_ref().map(|id| id.as_str()) == Some("dev")
                && b.reason == PlacementRejection::Bot)
    );

    // 3. Team with eligible member -> picks Team member even while another unassigned item waits.
    k.db()
        .store()
        .bots()
        .seed(
            "worker",
            false,
            &NewBot {
                name: "Worker".into(),
                harness: "fixture".into(),
                ..Default::default()
            },
            WS,
        )
        .unwrap();
    let team_id = k
        .db()
        .store()
        .write(|w| {
            let id = bot_admin::save(
                w,
                WS,
                None,
                "Delivery Team",
                &[Member {
                    bot: "worker".into(),
                    nodes: None,
                }],
            )?;
            bot_admin::set_default(w, WS, Some(&id))?;
            Ok::<_, steve_store::StoreError>(id)
        })
        .unwrap();
    let with_team = k
        .core
        .create_item(CreateItem {
            ws: WS.into(),
            title: "Team with eligible member".into(),
            goal: "Ship update".into(),
            project: Some(None),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(with_team.bot_id.as_deref(), Some("worker"));

    // 4. Team with no eligible member -> item unassigned, merges into open workspace card.
    set_enabled(&k, "worker", false);
    let empty_team_item = k
        .core
        .create_item(CreateItem {
            ws: WS.into(),
            title: "Team member disabled".into(),
            goal: "Audit pipeline".into(),
            project: Some(None),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(empty_team_item.bot_id, None);
    let cards = open_no_executor_cards(&k);
    assert_eq!(cards.len(), 1);
    let Some(DecisionPrompt::NoExecutor { items, team, .. }) = &cards[0].question_template else {
        panic!("expected NoExecutor prompt");
    };
    assert_eq!(items.len(), 2);
    assert_eq!(team.as_ref().map(|t| t.id.as_str()), Some(team_id.as_str()));

    // Explicit selection of Steve remains allowed even under a default Team.
    let explicit_steve = k
        .core
        .create_item(CreateItem {
            ws: WS.into(),
            title: "Explicit Steve".into(),
            goal: "Coordinate".into(),
            bot: Some("steve".into()),
            project: Some(None),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(explicit_steve.bot_id.as_deref(), Some("steve"));
}

#[test]
fn five_unassigned_items_dedup_to_one_card_and_settle_together() {
    let k = Kit::new();
    let (owner, _) = seed_owner(&k);
    set_enabled(&k, "dev", false);

    let mut ids = Vec::new();
    for idx in 1..=5 {
        let item = k
            .core
            .create_item(CreateItem {
                ws: WS.into(),
                title: format!("Waiting item {idx}"),
                goal: format!("Do task {idx}"),
                project: Some(None),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(item.bot_id, None);
        assert!(k.db().sessions_of_item(&item.id).unwrap().is_empty());
        ids.push(item.id);
    }

    let cards = open_no_executor_cards(&k);
    assert_eq!(cards.len(), 1, "5 no-executor items must share 1 card");
    let card = &cards[0];
    let Some(DecisionPrompt::NoExecutor { items, .. }) = &card.question_template else {
        panic!("expected NoExecutor template");
    };
    assert_eq!(items.len(), 5);

    // Enable dev and settle once via assign_bot -> all 5 items start on dev.
    set_enabled(&k, "dev", true);
    let resolved = k
        .core
        .decision_command(
            &owner,
            &card.id,
            Some(card.revision),
            DecisionCommand::Resolve {
                choice: "assign_bot".into(),
                text: "dev".into(),
            },
        )
        .unwrap();
    assert_eq!(resolved.status, DecisionStatus::Resolved);
    assert!(open_no_executor_cards(&k).is_empty());

    for id in &ids {
        let item = k.db().item(id).unwrap().unwrap();
        assert_eq!(item.bot_id.as_deref(), Some("dev"));
        assert_eq!(k.db().sessions_of_item(id).unwrap().len(), 1);
        let initial = k
            .db()
            .store()
            .read(|r| bot_dispatch::initial(r, id))
            .unwrap()
            .unwrap();
        assert_eq!(initial.explanation.reason, PlacementReason::Explicit);
    }
}

#[test]
fn later_switches_policy_to_steve_until_reverted_and_qualified_bot_still_wins() {
    let k = Kit::new();
    let (owner, member) = seed_owner(&k);
    set_enabled(&k, "dev", false);

    let first = k
        .core
        .create_item(CreateItem {
            ws: WS.into(),
            title: "First wait".into(),
            goal: "Task 1".into(),
            project: Some(None),
            ..Default::default()
        })
        .unwrap();
    let second = k
        .core
        .create_item(CreateItem {
            ws: WS.into(),
            title: "Second wait".into(),
            goal: "Task 2".into(),
            project: Some(None),
            ..Default::default()
        })
        .unwrap();
    let card = open_no_executor_cards(&k).pop().unwrap();

    // Non-owner cannot settle the AskOwner card.
    let err = k
        .core
        .decision_command(
            &member,
            &card.id,
            Some(card.revision),
            DecisionCommand::Resolve {
                choice: "later".into(),
                text: String::new(),
            },
        )
        .unwrap_err();
    assert!(matches!(err, crate::CoreError::Status(403, _)), "{err}");

    // Owner chooses "later": both waiting items run on Steve and policy flips to Steve.
    let resolved = k
        .core
        .decision_command(
            &owner,
            &card.id,
            Some(card.revision),
            DecisionCommand::Resolve {
                choice: "later".into(),
                text: String::new(),
            },
        )
        .unwrap();
    assert_eq!(resolved.status, DecisionStatus::Resolved);
    assert_eq!(
        k.db()
            .store()
            .read(|r| bot_dispatch::no_executor_policy(r, WS))
            .unwrap(),
        NoExecutorPolicy::Steve
    );
    for id in [&first.id, &second.id] {
        let item = k.db().item(id).unwrap().unwrap();
        assert_eq!(item.bot_id.as_deref(), Some("steve"));
        assert_eq!(k.db().sessions_of_item(id).unwrap().len(), 1);
        let fact = k
            .db()
            .store()
            .read(|r| bot_dispatch::initial(r, id))
            .unwrap()
            .unwrap();
        assert_eq!(
            fact.explanation.reason,
            PlacementReason::CoordinatorDeferred
        );
        assert_eq!(
            fact.explanation.deferred_by,
            Some(CoordinatorDeferSource::Card)
        );
        assert_eq!(fact.explanation.fallback, Some(PlacementRejection::Bot));
    }

    // Subsequent no-executor item executes directly on Steve without opening a card.
    let direct = k
        .core
        .create_item(CreateItem {
            ws: WS.into(),
            title: "Direct Steve".into(),
            goal: "Task 3".into(),
            project: Some(None),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(direct.bot_id.as_deref(), Some("steve"));
    assert!(open_no_executor_cards(&k).is_empty());
    let fact = k
        .db()
        .store()
        .read(|r| bot_dispatch::initial(r, &direct.id))
        .unwrap()
        .unwrap();
    assert_eq!(
        fact.explanation.reason,
        PlacementReason::CoordinatorDeferred
    );
    assert_eq!(
        fact.explanation.deferred_by,
        Some(CoordinatorDeferSource::Setting)
    );

    // Once a qualified ordinary Bot is available, normal ranking wins even with policy=steve.
    set_enabled(&k, "dev", true);
    let qualified = k
        .core
        .create_item(CreateItem {
            ws: WS.into(),
            title: "Qualified wins".into(),
            goal: "Task 4".into(),
            project: Some(None),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(qualified.bot_id.as_deref(), Some("dev"));

    // Revert setting back to "ask" and disable dev -> fresh card opens again.
    k.db()
        .store()
        .write(|w| bot_dispatch::set_no_executor_policy(w, WS, NoExecutorPolicy::Ask, "u"))
        .unwrap();
    set_enabled(&k, "dev", false);
    let ask_again = k
        .core
        .create_item(CreateItem {
            ws: WS.into(),
            title: "Ask restored".into(),
            goal: "Task 5".into(),
            project: Some(None),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(ask_again.bot_id, None);
    let reopened = open_no_executor_cards(&k);
    assert_eq!(reopened.len(), 1);
    assert_ne!(reopened[0].id, card.id);
}

#[test]
fn confirm_proposal_creates_bot_adds_to_team_and_starts_waiting_items() {
    let k = Kit::new();
    let (owner, _) = seed_owner(&k);
    set_enabled(&k, "dev", false);
    let team_id = k
        .db()
        .store()
        .write(|w| {
            let id = bot_admin::save(
                w,
                WS,
                None,
                "Audit Team",
                &[Member {
                    bot: "dev".into(),
                    nodes: None,
                }],
            )?;
            bot_admin::set_default(w, WS, Some(&id))?;
            Ok::<_, steve_store::StoreError>(id)
        })
        .unwrap();
    k.rt.st().bot_proposal = Some(BotProposal {
        id: "bp_sec".into(),
        revision: 1,
        name: "Security".into(),
        role: "Security review".into(),
        specialties: vec!["security".into()],
        harness: "fixture".into(),
        model: None,
        node: "local".into(),
        node_name: None,
        perm_mode: Some("ask".into()),
        recommended_perm_mode: None,
        supported_perm_modes: vec![],
        team: Some(ProposalTeam {
            id: team_id.clone(),
            name: "Audit Team".into(),
        }),
    });

    let item = k
        .core
        .create_item(CreateItem {
            ws: WS.into(),
            actor: Some("u".into()),
            title: "Security audit".into(),
            goal: "Audit auth".into(),
            project: Some(None),
            required_specialties: vec!["security".into()],
            ..Default::default()
        })
        .unwrap();
    assert_eq!(item.bot_id, None);

    let card = open_no_executor_cards(&k).pop().unwrap();
    assert!(card.options.contains(&"confirm_proposal".to_string()));
    let resolved = k
        .core
        .decision_command(
            &owner,
            &card.id,
            Some(card.revision),
            DecisionCommand::Resolve {
                choice: "confirm_proposal".into(),
                text: String::new(),
            },
        )
        .unwrap();
    assert_eq!(resolved.status, DecisionStatus::Resolved);
    let created_bot = resolved.result["bot"].as_str().unwrap().to_string();
    let updated = k.db().item(&item.id).unwrap().unwrap();
    assert_eq!(updated.bot_id.as_deref(), Some(created_bot.as_str()));
    assert_eq!(k.db().sessions_of_item(&item.id).unwrap().len(), 1);
    let active_team = k
        .db()
        .store()
        .read(|r| bot_dispatch::selected(r, WS, Some(&team_id)))
        .unwrap()
        .unwrap();
    assert!(active_team.member(&created_bot).is_some());
}

#[test]
fn manual_reassign_and_archive_reconcile_open_no_executor_card_and_emit_metrics() {
    #[derive(Default)]
    struct CounterMap(Arc<Mutex<BTreeMap<String, u64>>>);

    struct Inc(Arc<Mutex<BTreeMap<String, u64>>>, String);
    impl metrics::CounterFn for Inc {
        fn increment(&self, value: u64) {
            *self.0.lock().unwrap().entry(self.1.clone()).or_default() += value;
        }
        fn absolute(&self, value: u64) {
            self.0.lock().unwrap().insert(self.1.clone(), value);
        }
    }
    impl metrics::Recorder for CounterMap {
        fn describe_counter(
            &self,
            _: metrics::KeyName,
            _: Option<metrics::Unit>,
            _: metrics::SharedString,
        ) {
        }
        fn describe_gauge(
            &self,
            _: metrics::KeyName,
            _: Option<metrics::Unit>,
            _: metrics::SharedString,
        ) {
        }
        fn describe_histogram(
            &self,
            _: metrics::KeyName,
            _: Option<metrics::Unit>,
            _: metrics::SharedString,
        ) {
        }
        fn register_counter(
            &self,
            key: &metrics::Key,
            _: &metrics::Metadata<'_>,
        ) -> metrics::Counter {
            let mut labels: Vec<String> = key
                .labels()
                .map(|l| format!("{}={}", l.key(), l.value()))
                .collect();
            labels.sort();
            let id = if labels.is_empty() {
                key.name().to_string()
            } else {
                format!("{}[{}]", key.name(), labels.join(","))
            };
            metrics::Counter::from_arc(Arc::new(Inc(self.0.clone(), id)))
        }
        fn register_gauge(&self, _: &metrics::Key, _: &metrics::Metadata<'_>) -> metrics::Gauge {
            metrics::Gauge::noop()
        }
        fn register_histogram(
            &self,
            _: &metrics::Key,
            _: &metrics::Metadata<'_>,
        ) -> metrics::Histogram {
            metrics::Histogram::noop()
        }
    }

    let recorder = CounterMap::default();
    let counts = recorder.0.clone();
    metrics::with_local_recorder(&recorder, || {
        let k = Kit::new();
        let (owner, _) = seed_owner(&k);
        set_enabled(&k, "dev", false);

        let a = k
            .core
            .create_item(CreateItem {
                ws: WS.into(),
                title: "Wait A".into(),
                goal: "A".into(),
                project: Some(None),
                ..Default::default()
            })
            .unwrap();
        let b = k
            .core
            .create_item(CreateItem {
                ws: WS.into(),
                title: "Wait B".into(),
                goal: "B".into(),
                project: Some(None),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(open_no_executor_cards(&k).len(), 1);

        // Manually picking Steve reconciles the card down to 1 item (B).
        k.core.reassign(&a.id, "steve", "u").unwrap();
        let cards = open_no_executor_cards(&k);
        assert_eq!(cards.len(), 1);
        let Some(DecisionPrompt::NoExecutor { items, .. }) = &cards[0].question_template else {
            panic!("expected NoExecutor");
        };
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].id.as_str(), b.id);

        // Archiving the last waiting item supersedes the open card automatically.
        k.core.item_action(&b.id, ItemAction::Archive, "u").unwrap();
        assert!(open_no_executor_cards(&k).is_empty());

        // Trigger another no-executor item and settle with "later" -> then a setting-driven run.
        let c = k
            .core
            .create_item(CreateItem {
                ws: WS.into(),
                title: "Wait C".into(),
                goal: "C".into(),
                project: Some(None),
                ..Default::default()
            })
            .unwrap();
        let card = open_no_executor_cards(&k).pop().unwrap();
        k.core
            .decision_command(
                &owner,
                &card.id,
                Some(card.revision),
                DecisionCommand::Resolve {
                    choice: "later".into(),
                    text: String::new(),
                },
            )
            .unwrap();
        assert_eq!(
            k.db().item(&c.id).unwrap().unwrap().bot_id.as_deref(),
            Some("steve")
        );
        let _d = k
            .core
            .create_item(CreateItem {
                ws: WS.into(),
                title: "Direct D".into(),
                goal: "D".into(),
                project: Some(None),
                ..Default::default()
            })
            .unwrap();
    });

    let snap = counts.lock().unwrap().clone();
    assert_eq!(
        snap.get("steve_dispatch_no_executor_total[policy=ask,reason=bot]")
            .copied(),
        Some(3),
        "{snap:?}"
    );
    assert_eq!(
        snap.get("steve_dispatch_no_executor_total[policy=steve,reason=bot]")
            .copied(),
        Some(1),
        "{snap:?}"
    );
    assert_eq!(
        snap.get("steve_no_executor_decisions_opened_total")
            .copied(),
        Some(2),
        "{snap:?}"
    );
    assert_eq!(
        snap.get("steve_no_executor_decisions_settled_total[choice=supersede]")
            .copied(),
        Some(1),
        "{snap:?}"
    );
    assert_eq!(
        snap.get("steve_no_executor_decisions_settled_total[choice=later]")
            .copied(),
        Some(1),
        "{snap:?}"
    );
    assert_eq!(
        snap.get("steve_coordinator_self_executions_total[source=card]")
            .copied(),
        Some(1),
        "{snap:?}"
    );
    assert_eq!(
        snap.get("steve_coordinator_self_executions_total[source=setting]")
            .copied(),
        Some(1),
        "{snap:?}"
    );
}

#[test]
fn assign_bot_and_unassigned_reassign_preserve_item_wait_required_node() {
    let k = Kit::new();
    let (owner, _) = seed_owner(&k);
    k.db()
        .store()
        .write::<_, steve_store::StoreError>(|tx| {
            for id in ["mini", "mbp"] {
                let code = format!("code-{id}");
                steve_store::nodes::create_pairing_as(tx, &code, "u", 1, 9999, true)?;
                steve_store::nodes::claim_pairing(
                    tx,
                    &code,
                    &steve_store::nodes::NewNode {
                        node_id: id,
                        name: id,
                        pubkey: &[0u8; 32],
                        fingerprint: id,
                    },
                    2,
                )?;
            }
            bot_admin::set_bindings(tx, WS, "dev", &["mini".into(), "mbp".into()])?;
            Ok(())
        })
        .unwrap();

    // Disable `dev` so pinned items enter NoExecutor wait while storing `constraints.required_node`.
    set_enabled(&k, "dev", false);
    let a = k
        .core
        .create_item(CreateItem {
            ws: WS.into(),
            title: "Assign preserves pin".into(),
            goal: "Assign via decision card".into(),
            node: Some("mbp".into()),
            project: Some(None),
            ..Default::default()
        })
        .unwrap();
    let card = open_no_executor_cards(&k).pop().expect("no executor card");

    set_enabled(&k, "dev", true);
    k.core
        .decision_command(
            &owner,
            &card.id,
            Some(card.revision),
            DecisionCommand::Resolve {
                choice: "assign_bot".into(),
                text: "dev".into(),
            },
        )
        .unwrap();
    let init_a = k
        .db()
        .store()
        .read(|r| bot_dispatch::initial(r, &a.id))
        .unwrap()
        .expect("initial placement a");
    assert_eq!(init_a.node.as_str(), "mbp");
    assert_eq!(
        init_a.required_node.as_ref().map(|n| n.as_str()),
        Some("mbp")
    );

    // Repeat with direct owner reassign from unassigned wait.
    set_enabled(&k, "dev", false);
    let b = k
        .core
        .create_item(CreateItem {
            ws: WS.into(),
            title: "Reassign preserves pin".into(),
            goal: "Reassign unassigned item".into(),
            node: Some("mbp".into()),
            project: Some(None),
            ..Default::default()
        })
        .unwrap();
    set_enabled(&k, "dev", true);
    k.core.reassign(&b.id, "dev", "u").unwrap();
    let init_b = k
        .db()
        .store()
        .read(|r| bot_dispatch::initial(r, &b.id))
        .unwrap()
        .expect("initial placement b");
    assert_eq!(init_b.node.as_str(), "mbp");
    assert_eq!(
        init_b.required_node.as_ref().map(|n| n.as_str()),
        Some("mbp")
    );
}

fn open_no_executor_cards_in(k: &Kit, ws: &str) -> Vec<crate::repo::Decision> {
    k.db()
        .store()
        .decisions()
        .open(ws)
        .unwrap()
        .into_iter()
        .filter(|d| d.subject_type == NO_EXECUTOR && d.status == DecisionStatus::Open)
        .collect()
}

fn pair_remote_node(k: &Kit, node_id: &str, name: &str, owner: &str) {
    let code = format!("code-{node_id}-{owner}");
    k.db()
        .store()
        .write::<_, steve_store::StoreError>(|tx| {
            steve_store::nodes::create_pairing_as(tx, &code, owner, 1, 9999, true)?;
            steve_store::nodes::claim_pairing(
                tx,
                &code,
                &steve_store::nodes::NewNode {
                    node_id,
                    name,
                    pubkey: &[3u8; 32],
                    fingerprint: node_id,
                },
                2,
            )?;
            Ok(())
        })
        .unwrap();
}

fn create_empty_workspace(k: &Kit, name: &str, prefix: &str, owner: &str) -> String {
    let store = k.db().store();
    let ws = store
        .workspaces()
        .create(
            &steve_store::NewWorkspace {
                name: name.into(),
                description: None,
                item_prefix: Some(prefix.into()),
            },
            owner,
        )
        .unwrap();
    // Mirror a freshly created workspace: only the coordinator (`steve`) is attached, 0 executor Bots.
    store
        .write(|w| bot_dispatch::join_bot_to_workspace(w, &ws.id, "steve", &["local".into()]))
        .unwrap();
    ws.id
}

async fn settle_ws(k: &Kit, ws: &str, count: usize) -> Vec<crate::repo::Message> {
    for _ in 0..500 {
        let ms = k.db().messages(ws).unwrap();
        if ms.len() >= count {
            return ms;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    panic!(
        "waited for {count} messages in {ws}: {:#?}",
        k.db().messages(ws).unwrap()
    );
}

#[tokio::test]
async fn remote_node_new_workspace_without_bot_opens_single_card_join_and_create_without_ssh() {
    let k = Kit::new();
    seed_owner(&k);
    let store = k.db().store();
    pair_remote_node(&k, "n_remote_1", "dev-box", "u");

    // Owner has an existing Bot in WS (bound to n_remote_1); another user has an unrelated Bot.
    let ops_ws = create_empty_workspace(&k, "Ops WS", "OP", "u");
    store
        .bots()
        .seed(
            "ops-dev",
            false,
            &NewBot {
                name: "研发助手".into(),
                harness: "codex".into(),
                perm_mode: Some("ask".into()),
                ..Default::default()
            },
            &ops_ws,
        )
        .unwrap();
    store
        .write(|w| bot_admin::set_bindings(w, &ops_ws, "ops-dev", &["n_remote_1".into()]))
        .unwrap();

    let foreign_owner = store
        .users()
        .create("sub_foreign", "Foreign", None, "member")
        .unwrap();
    let foreign_ws = create_empty_workspace(&k, "Foreign WS", "FG", &foreign_owner);
    store
        .bots()
        .seed(
            "stranger-bot",
            false,
            &NewBot {
                name: "Stranger".into(),
                harness: "codex".into(),
                perm_mode: Some("ask".into()),
                ..Default::default()
            },
            &foreign_ws,
        )
        .unwrap();
    store
        .write(|w| bot_admin::set_bindings(w, &foreign_ws, "stranger-bot", &["n_remote_1".into()]))
        .unwrap();

    k.rt.st().remote_nodes = vec![crate::runtime::RemoteNodeSnapshot {
        id: "n_remote_1".into(),
        name: "dev-box".into(),
        online: true,
        paused: false,
        upgrade_only: false,
        offline_reason: None,
        transport: Some("tailcat".into()),
        rtt_ms: Some(355),
        exec_allowed: Some(true),
        confinement: Some(steve_node_api::ConfinementStatus::Confined {
            backend: "bubblewrap".into(),
        }),
        ready_harnesses: vec!["claude-code".into(), "codex".into()],
        unavailable_harnesses: vec![],
    }];

    // Sub-case A: Brand-new workspace with 0 executor Bots + online remote Node + read-only prompt -> Join Bot.
    let empty_ws_a = create_empty_workspace(&k, "Empty A", "EA", "u");
    let _mid = k
        .core
        .say_as(&empty_ws_a, Some("u"), "读那台机器上的项目", &[], &[])
        .unwrap();
    let msgs_a = settle_ws(&k, &empty_ws_a, 2).await;
    let reply_a = &msgs_a[1];
    assert!(reply_a.text.contains("Node 通道"), "{}", reply_a.text);
    assert!(!reply_a.text.contains("SSH 入口"), "{}", reply_a.text);
    assert_eq!(reply_a.meta["remote_node"], "n_remote_1");

    let item_a_id = reply_a.item_id.clone().expect("created remote item");
    let card_a = open_no_executor_cards_in(&k, &empty_ws_a)
        .pop()
        .expect("single no_executor card opened");
    assert!(card_a.options.contains(&"join_bot".to_string()));
    assert!(card_a.options.contains(&"confirm_proposal".to_string()));

    let Some(DecisionPrompt::NoExecutor {
        items,
        target_node,
        target_node_name,
        joinable_bots,
        proposal: Some(draft_a),
        ..
    }) = card_a.question_template.clone()
    else {
        panic!("expected enriched NoExecutor prompt: {card_a:?}");
    };
    assert_eq!(items.len(), 1);
    assert_eq!(target_node.as_ref().map(|n| n.as_str()), Some("n_remote_1"));
    assert_eq!(target_node_name.as_deref(), Some("dev-box"));
    assert_eq!(
        joinable_bots
            .iter()
            .map(|b| b.id.as_str())
            .collect::<Vec<_>>(),
        vec!["ops-dev", "dev"]
    );
    assert!(
        joinable_bots
            .iter()
            .all(|b| b.id.as_str() != "stranger-bot"),
        "foreign Bot must not appear in joinable_bots"
    );
    assert_eq!(draft_a.node.as_str(), "n_remote_1");
    assert_eq!(draft_a.perm_mode.as_deref(), Some("ask"));
    assert_eq!(draft_a.recommended_perm_mode.as_deref(), Some("plan"));
    assert_eq!(draft_a.supported_perm_modes, vec!["ask", "plan"]);

    // Foreign/non-owner caller cannot join someone else's Bot or join without workspace ownership.
    let err_other = k
        .core
        .decision_command(
            &Caller {
                ws: empty_ws_a.clone(),
                me: "other".into(),
            },
            &card_a.id,
            Some(card_a.revision),
            DecisionCommand::Resolve {
                choice: "join_bot".into(),
                text: "ops-dev".into(),
            },
        )
        .unwrap_err();
    assert!(matches!(err_other, crate::CoreError::Status(403, _)));

    // Owner joins ops-dev into empty_ws_a -> preserves ops_ws membership and immediately starts EA-1 on ops-dev.
    let resolved_a = k
        .core
        .decision_command(
            &Caller {
                ws: empty_ws_a.clone(),
                me: "u".into(),
            },
            &card_a.id,
            Some(card_a.revision),
            DecisionCommand::Resolve {
                choice: "join_bot".into(),
                text: "ops-dev".into(),
            },
        )
        .unwrap();
    assert_eq!(resolved_a.status, DecisionStatus::Resolved);
    assert!(k.db().bot_in_workspace("ops-dev", &ops_ws).unwrap());
    assert!(k.db().bot_in_workspace("ops-dev", &empty_ws_a).unwrap());
    let started_a = k.db().item(&item_a_id).unwrap().unwrap();
    assert_eq!(started_a.bot_id.as_deref(), Some("ops-dev"));
    let init_a = store
        .read(|r| bot_dispatch::initial(r, &item_a_id))
        .unwrap()
        .expect("initial placement recorded");
    assert_eq!(init_a.node.as_str(), "n_remote_1");
    assert!(
        !k.rt.st().prompts.is_empty(),
        "joining bot must immediately dispatch and start the waiting session"
    );

    // Sub-case B: Fresh workspace + read-only prompt -> switch proposal permission from default ask -> plan.
    let empty_ws_b = create_empty_workspace(&k, "Empty B", "EB", "u");
    let _mid_b = k
        .core
        .say_as(&empty_ws_b, Some("u"), "读那台机器上的项目", &[], &[])
        .unwrap();
    let msgs_b = settle_ws(&k, &empty_ws_b, 2).await;
    let item_b_id = msgs_b[1].item_id.clone().expect("item b created");
    let card_b = open_no_executor_cards_in(&k, &empty_ws_b)
        .pop()
        .expect("card b opened");
    let Some(DecisionPrompt::NoExecutor {
        proposal: Some(draft_b),
        ..
    }) = card_b.question_template.clone()
    else {
        panic!("expected proposal on card_b");
    };
    let confirm_json = serde_json::json!({
        "expected_revision": draft_b.revision,
        "name": draft_b.name,
        "role": draft_b.role,
        "specialties": draft_b.specialties,
        "harness": draft_b.harness,
        "model": draft_b.model,
        "perm_mode": "plan",
    })
    .to_string();
    k.core
        .decision_command(
            &Caller {
                ws: empty_ws_b.clone(),
                me: "u".into(),
            },
            &card_b.id,
            Some(card_b.revision),
            DecisionCommand::Resolve {
                choice: "confirm_proposal".into(),
                text: confirm_json,
            },
        )
        .unwrap();
    let started_b = k.db().item(&item_b_id).unwrap().unwrap();
    let created_b_bot = started_b.bot_id.expect("created Bot assigned to item b");
    assert_ne!(created_b_bot, "steve");
    assert_eq!(
        k.db().bot(&created_b_bot).unwrap().unwrap().perm_mode,
        "plan"
    );

    // Sub-case C: Mutating prompt defaults to ask without plan recommendation.
    let empty_ws_c = create_empty_workspace(&k, "Empty C", "EC", "u");
    let _mid_c = k
        .core
        .say_as(
            &empty_ws_c,
            Some("u"),
            "修一下那台机器上的构建脚本",
            &[],
            &[],
        )
        .unwrap();
    let msgs_c = settle_ws(&k, &empty_ws_c, 2).await;
    let item_c_id = msgs_c[1].item_id.clone().expect("item c created");
    let card_c = open_no_executor_cards_in(&k, &empty_ws_c)
        .pop()
        .expect("card c opened");
    let Some(DecisionPrompt::NoExecutor {
        proposal: Some(draft_c),
        ..
    }) = card_c.question_template.clone()
    else {
        panic!("expected proposal on card_c");
    };
    assert_eq!(draft_c.perm_mode.as_deref(), Some("ask"));
    assert_eq!(draft_c.recommended_perm_mode, None);
    k.core
        .decision_command(
            &Caller {
                ws: empty_ws_c,
                me: "u".into(),
            },
            &card_c.id,
            Some(card_c.revision),
            DecisionCommand::Resolve {
                choice: "confirm_proposal".into(),
                text: String::new(),
            },
        )
        .unwrap();
    let started_c = k.db().item(&item_c_id).unwrap().unwrap();
    let created_c_bot = started_c.bot_id.expect("created Bot assigned to item c");
    assert_eq!(
        k.db().bot(&created_c_bot).unwrap().unwrap().perm_mode,
        "ask"
    );
}

#[tokio::test]
async fn remote_node_offline_and_exec_disabled_diagnostics_are_distinct_and_never_fallback_to_ssh()
{
    let k = Kit::new();
    seed_owner(&k);
    pair_remote_node(&k, "n_remote_1", "dev-box", "u");

    let base_node = crate::runtime::RemoteNodeSnapshot {
        id: "n_remote_1".into(),
        name: "dev-box".into(),
        online: true,
        paused: false,
        upgrade_only: false,
        offline_reason: None,
        transport: Some("tailcat".into()),
        rtt_ms: Some(355),
        exec_allowed: Some(true),
        confinement: Some(steve_node_api::ConfinementStatus::Confined {
            backend: "bubblewrap".into(),
        }),
        ready_harnesses: vec!["codex".into()],
        unavailable_harnesses: vec![],
    };

    let mut offline = base_node.clone();
    offline.online = false;
    offline.offline_reason = Some(steve_types::devices::NodeOfflineReason::Unreachable);

    let mut exec_disabled = base_node.clone();
    exec_disabled.exec_allowed = Some(false);

    let mut paused = base_node.clone();
    paused.paused = true;

    let mut upgrade_only = base_node.clone();
    upgrade_only.online = false;
    upgrade_only.upgrade_only = true;

    let mut no_harness = base_node;
    no_harness.ready_harnesses.clear();
    no_harness.unavailable_harnesses = vec!["codex (not_installed)".into()];

    let cases = [
        ("offline", offline, "未连通"),
        ("exec_disabled", exec_disabled, "exec_allowed=false"),
        ("paused", paused, "paused"),
        ("upgrade_only", upgrade_only, "upgrade_only"),
        ("no_harness", no_harness, "codex (not_installed)"),
    ];
    let mut replies = std::collections::HashSet::new();
    for (idx, (expected_verdict, snap, marker)) in cases.into_iter().enumerate() {
        let ws = create_empty_workspace(&k, &format!("Diag {idx}"), &format!("D{idx}"), "u");
        k.rt.st().remote_nodes = vec![snap];
        k.core
            .say_as(&ws, Some("u"), "读那台机器上的项目", &[], &[])
            .unwrap();
        let msgs = settle_ws(&k, &ws, 2).await;
        let reply = &msgs[1];
        assert_eq!(
            reply.item_id, None,
            "diagnostic case must not create an item"
        );
        assert!(
            open_no_executor_cards_in(&k, &ws).is_empty(),
            "blocked remote Node must explain why before opening NoExecutor card"
        );
        assert_eq!(reply.meta["verdict"], expected_verdict);
        assert!(reply.text.contains("Node 通道"), "{}", reply.text);
        assert!(
            reply.text.contains(marker),
            "expected {marker} in {}",
            reply.text
        );
        replies.insert(reply.text.clone());
    }
    assert_eq!(
        replies.len(),
        5,
        "every blocked remote Node state needs distinct copy"
    );
}
