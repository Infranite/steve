#[path = "support/digest_env.rs"]
mod digest_env;
use digest_env::TestEnv;

use std::sync::{Arc, Mutex};

use serde_json::{Value, json};
use steve_digest::goals::{
    GoalAlarmConsumer, GoalProposalDecisions, GoalStepAlarms, GoalTickAlarms, GoalTickSink,
    GoalWatchConsumer, StepLinks, StepSnapshot, compute_goal_summary, flush_due_ticks, goal_log,
    member_stale_after_ms, step_state,
};
use steve_digest::todo_alarms::TodoAlarms;
use steve_digest::{todo, todo_tools};
use steve_flow::alarms::{self, AlarmSource, AlarmSources, PAST_GRACE_MS};
use steve_modules::Caller;
use steve_modules::contacts::mcp::McpCx;
use steve_modules::testkit::{ME, OTHER, WS};
use steve_store::decision_repo::DecisionChange;
use steve_store::digest::{TodoFields, TodoInput, Todos};
use steve_store::goals::GoalPendingTicks;
use steve_store::outbox::Dispatcher;
use steve_store::{DecisionRows, LifecycleWrite, NewDecision, StoreError, lifecycle_write_in};
use steve_types::{
    GOAL_PROPOSAL_SUBJECT_TYPE, GOAL_STEPS_MAX, GOAL_TICK_COALESCE_MS, GoalLogEntry, ItemOrigin,
    ItemPhase, PartyId, RequestedBy, STEP_STALE_DEFAULT_MS, STEP_STALE_MIN_SAMPLES,
    STEVE_ACTIVE_GOALS_MAX, StepState, StepWait, TodoAssignee, TurnCause,
};

#[derive(Default)]
struct RecordingSink {
    wakes: Mutex<Vec<String>>,
}

impl RecordingSink {
    fn take_wakes(&self) -> Vec<String> {
        std::mem::take(&mut *self.wakes.lock().unwrap())
    }
}

impl GoalTickSink for RecordingSink {
    fn wake_goal_tick(&self, ws: &str) {
        self.wakes.lock().unwrap().push(ws.to_owned());
    }
}

fn queued_goal_ticks(env: &Env) -> Vec<(String, Vec<String>)> {
    let tasks = env
        .e
        .store()
        .read(|r| steve_store::thread::list_active_tasks(r, WS))
        .unwrap();
    tasks
        .into_iter()
        .filter(|t| t.turn_cause == TurnCause::GoalTick.as_str())
        .map(|t| {
            let route: Value = t
                .route_json
                .as_deref()
                .and_then(|s| serde_json::from_str(s).ok())
                .unwrap_or_else(|| json!({}));
            let goal_id = route["goal_id"].as_str().unwrap_or_default().to_owned();
            let triggers = route["triggers"]
                .as_array()
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default();
            (goal_id, triggers)
        })
        .collect()
}

fn assert_no_raw_internal_ids(entries: &[GoalLogEntry]) {
    const PREFIXES: [&str; 7] = ["usr_", "td_", "dec_", "pty_", "gp_", "rule:", "system:"];
    for entry in entries {
        for p in PREFIXES {
            assert!(
                !entry.actor.contains(p),
                "goal_log actor leaked internal prefix `{p}`: {:?}",
                entry
            );
            assert!(
                !entry.summary.contains(p),
                "goal_log summary leaked internal prefix `{p}`: {:?}",
                entry
            );
        }
    }
}

struct Env {
    t0: i64,
    e: TestEnv,
    sink: Arc<RecordingSink>,
    dispatcher: Dispatcher,
    sources: AlarmSources,
}

fn env() -> Env {
    let e = TestEnv::new(|reg| {
        reg.decision(GOAL_PROPOSAL_SUBJECT_TYPE, Box::new(GoalProposalDecisions));
    });
    let sink = Arc::new(RecordingSink::default());
    let dispatcher = Dispatcher::new(vec![
        Arc::new(GoalWatchConsumer::default()),
        Arc::new(GoalAlarmConsumer::new(sink.clone())),
    ]);
    dispatcher.register(e.store()).unwrap();

    let t0 = steve_store::now();
    e.clock.set(t0);

    let mut sources = AlarmSources::default();
    sources.add(Arc::new(GoalStepAlarms));
    sources.add(Arc::new(GoalTickAlarms));

    Env {
        t0,
        e,
        sink,
        dispatcher,
        sources,
    }
}

impl Env {
    fn insert_item(&self, title: &str) -> String {
        self.e
            .store()
            .items()
            .create(
                WS,
                &steve_store::NewItem {
                    title: title.into(),
                    goal: title.into(),
                    bot_id: String::new(),
                    project_id: None,
                    kind: None,
                    phase: Some(ItemPhase::Active),
                    source: None,
                    parent: None,
                    tags: vec![],
                    requested_by: Some(ME.into()),
                    title_fallback: false,
                    origin: ItemOrigin::Requested {
                        by: RequestedBy::Member { id: ME.into() },
                    },
                },
            )
            .unwrap()
            .unwrap()
            .id
    }

    fn cx(&self, user: &str, turn_cause: TurnCause) -> McpCx {
        McpCx {
            ws: WS.into(),
            user: user.into(),
            bot_id: "steve".into(),
            item_id: Some("ST-1".into()),
            session_id: Some("ses_goal".into()),
            turn_cause,
        }
    }

    fn tool(
        &self,
        user: &str,
        turn_cause: TurnCause,
        name: &str,
        args: Value,
    ) -> Result<Value, String> {
        todo_tools::call_sync(&self.e.modules, &self.cx(user, turn_cause), name, &args)
            .map(|s| serde_json::from_str(&s).unwrap())
            .map_err(|e| e.to_string())
    }

    fn pump_at(&self, now: i64) {
        self.e.clock.set(now);
        self.dispatcher.pump(self.e.store(), now).unwrap();
        alarms::replan_dirty(self.e.store(), &self.sources, now).unwrap();
        alarms::claim_due(self.e.store(), &self.sources, now).unwrap();
        self.dispatcher.pump(self.e.store(), now).unwrap();
    }

    fn create_steve_goal(&self, owner: &str, text: &str) -> String {
        self.e
            .store()
            .write(|tx| {
                todo::create(
                    tx,
                    &todo::NewTodo {
                        ws: WS,
                        owner,
                        text,
                        kind: "goal",
                        assignee: TodoAssignee::Steve,
                        writer: owner,
                        ..todo::NewTodo::with_origin(steve_types::TodoOrigin::requested_owner())
                    },
                    self.t0,
                )
            })
            .unwrap()
    }

    fn create_steve_step(
        &self,
        owner: &str,
        goal_id: &str,
        text: &str,
        item_id: Option<&str>,
        waits: Vec<StepWait>,
    ) -> String {
        self.e
            .store()
            .write(|tx| {
                let id = todo::create(
                    tx,
                    &todo::NewTodo {
                        ws: WS,
                        owner,
                        text,
                        kind: "todo",
                        assignee: TodoAssignee::Steve,
                        waits,
                        parent: Some(goal_id),
                        writer: "steve",
                        ..todo::NewTodo::with_origin(steve_types::TodoOrigin::derived(goal_id))
                    },
                    self.t0,
                )?;
                if let Some(item_id) = item_id {
                    Todos(tx).set_state_with_writer(
                        WS,
                        &id,
                        "open",
                        Some(item_id),
                        None,
                        self.t0,
                    )?;
                }
                Ok::<_, StoreError>(id)
            })
            .unwrap()
    }
}

#[test]
fn linked_item_closing_as_finished_makes_step_done_with_rule_item_writer() {
    let env = env();
    let item_id = env.insert_item("Billing PR merge");
    let goal = env.create_steve_goal(ME, "Ship billing fix");
    let step = env.create_steve_step(
        ME,
        &goal,
        "Monitor billing PR merge",
        Some(&item_id),
        vec![StepWait::Item(item_id.clone().into())],
    );

    env.e
        .store()
        .write(|w| {
            lifecycle_write_in(
                w,
                &item_id,
                &LifecycleWrite {
                    phase: ItemPhase::Closed,
                    cycle: 1,
                    delivery_revision: 1,
                    outcome: Some("completed".into()),
                    acceptance: Some("automatic".into()),
                    closing: None,
                    closed_at: Some(env.t0 + 5_000),
                    closed_reason: None,
                },
            )?;
            Ok::<_, StoreError>(())
        })
        .unwrap();

    env.pump_at(env.t0 + 5_000);

    let row = env
        .e
        .store()
        .read(|r| Todos(r).get(WS, &step))
        .unwrap()
        .unwrap();
    assert_eq!(row.state, "done");
    assert_eq!(row.writer, "rule:item");

    let log = env.e.store().read(|r| goal_log(r, WS, &goal)).unwrap();
    assert!(
        log.iter().any(|l| l.kind == "todo_state"
            && matches!(l.actor.as_str(), "规则推进" | "Automation rule"))
    );
    assert_no_raw_internal_ids(&log);
}

#[test]
fn cancelled_item_makes_step_cancelled_and_queues_one_planning_turn() {
    let env = env();
    let item_id = env.insert_item("Legacy migration script");
    let goal = env.create_steve_goal(ME, "Automate nightly sync");
    let step = env.create_steve_step(
        ME,
        &goal,
        "Run legacy migration script",
        Some(&item_id),
        vec![StepWait::Item(item_id.clone().into())],
    );

    env.e
        .store()
        .write(|w| {
            lifecycle_write_in(
                w,
                &item_id,
                &LifecycleWrite {
                    phase: ItemPhase::Closed,
                    cycle: 1,
                    delivery_revision: 0,
                    outcome: Some("cancelled".into()),
                    acceptance: None,
                    closing: None,
                    closed_at: Some(env.t0 + 2_000),
                    closed_reason: Some("owner cancelled".into()),
                },
            )?;
            Ok::<_, StoreError>(())
        })
        .unwrap();

    env.pump_at(env.t0 + 2_000);

    let step_row = env
        .e
        .store()
        .read(|r| Todos(r).get(WS, &step))
        .unwrap()
        .unwrap();
    assert_eq!(step_row.writer, "rule:item");
    let goal_row = env
        .e
        .store()
        .read(|r| Todos(r).get(WS, &goal))
        .unwrap()
        .unwrap();
    let summary = env
        .e
        .store()
        .read(|r| compute_goal_summary(r, WS, &goal_row, env.t0 + 2_000))
        .unwrap();
    assert_eq!(summary.cancelled_count, 1);
    assert_eq!(summary.steps[0].state, StepState::Cancelled);

    // Before coalesce window expires, no turn dispatched yet; at window expiry, exactly 1 turn fires.
    let tick = env
        .e
        .store()
        .read(|r| GoalPendingTicks(r).get(WS, &goal))
        .unwrap()
        .expect("pending tick queued");
    assert_eq!(tick.fire_at, tick.first_at + GOAL_TICK_COALESCE_MS);
    env.pump_at(tick.fire_at - 1);
    assert!(env.sink.take_wakes().is_empty());
    assert!(queued_goal_ticks(&env).is_empty());
    env.pump_at(tick.fire_at);
    assert_eq!(env.sink.take_wakes(), vec![WS.to_owned()]);
    let ticks = queued_goal_ticks(&env);
    assert_eq!(ticks.len(), 1);
    assert_eq!(ticks[0].0, goal);
}

#[test]
fn open_decision_shows_needs_you_1_on_goal_and_appears_once_in_decide() {
    let env = env();
    let item_id = env.insert_item("Production deploy");
    let goal = env.create_steve_goal(ME, "Deploy checkout v2");
    let step1 = env.create_steve_step(
        ME,
        &goal,
        "Wait production deploy approval",
        Some(&item_id),
        vec![StepWait::Item(item_id.clone().into())],
    );
    let _step2 = env.create_steve_step(ME, &goal, "Verify metrics", None, vec![]);

    env.e
        .store()
        .write(|w| {
            DecisionRows(w).open_in(&NewDecision {
                workspace_id: WS.into(),
                kind: "approve".into(),
                subject_type: "deploy".into(),
                subject_id: "dep_1".into(),
                item_id: Some(item_id.clone()),
                session_id: Some("ses_1".into()),
                question: "Approve production deploy?".into(),
                question_template: None,
                draft: None,
                options: Some(vec!["approve".into(), "reject".into()]),
                requested_by: "bot_1".into(),
                source: None,
                wait: None,
                card: None,
            })?;
            Ok::<_, StoreError>(())
        })
        .unwrap();

    env.pump_at(env.t0 + 1_000);

    let goal_row = env
        .e
        .store()
        .read(|r| Todos(r).get(WS, &goal))
        .unwrap()
        .unwrap();
    let summary = env
        .e
        .store()
        .read(|r| compute_goal_summary(r, WS, &goal_row, env.t0 + 1_000))
        .unwrap();
    assert_eq!(summary.needs_owner_count, 1);
    assert_eq!(summary.top_state, StepState::NeedsOwner);
    assert_eq!(
        summary.steps.iter().find(|s| s.id == step1).unwrap().state,
        StepState::NeedsOwner
    );

    // Card exists once in Decide (`decisions` table), not duplicated in todos.
    let open_dec_count = env
        .e
        .store()
        .read(|r| steve_store::decision_repo::open_count(r, WS))
        .unwrap();
    assert_eq!(open_dec_count, 1);
}

#[test]
fn five_state_changes_within_60s_coalesce_into_one_planning_turn() {
    let env = env();
    let goal = env.create_steve_goal(ME, "Multi-service rollout");
    let mut item_ids = Vec::new();
    for idx in 10..15 {
        let item_id = env.insert_item(&format!("Service {idx}"));
        let _ = env.create_steve_step(
            ME,
            &goal,
            &format!("Wait service {idx}"),
            Some(&item_id),
            vec![StepWait::Item(item_id.clone().into())],
        );
        item_ids.push(item_id);
    }

    for (offset_idx, item_id) in item_ids.iter().enumerate() {
        let ts = env.t0 + (offset_idx as i64) * 10_000; // 0s, 10s, 20s, 30s, 40s (all within 60s)
        env.e
            .store()
            .write(|w| {
                lifecycle_write_in(
                    w,
                    item_id,
                    &LifecycleWrite {
                        phase: ItemPhase::Closed,
                        cycle: 1,
                        delivery_revision: 1,
                        outcome: Some("completed".into()),
                        acceptance: Some("automatic".into()),
                        closing: None,
                        closed_at: Some(ts),
                        closed_reason: None,
                    },
                )?;
                Ok::<_, StoreError>(())
            })
            .unwrap();
        env.pump_at(ts);
    }

    let tick = env
        .e
        .store()
        .read(|r| GoalPendingTicks(r).get(WS, &goal))
        .unwrap()
        .expect("pending tick queued");
    assert_eq!(tick.triggers.len(), 5);
    assert_eq!(tick.fire_at, tick.first_at + GOAL_TICK_COALESCE_MS);

    assert_eq!(
        flush_due_ticks(env.e.store(), env.sink.as_ref(), tick.fire_at - 1).unwrap(),
        0
    );
    assert!(env.sink.take_wakes().is_empty());

    // Advance past coalesce window from first event: alarm clock delivers exactly ONE turn.
    env.pump_at(tick.fire_at);
    assert_eq!(env.sink.take_wakes(), vec![WS.to_owned()]);
    let ticks = queued_goal_ticks(&env);
    assert_eq!(ticks.len(), 1);
    assert_eq!(ticks[0].0, goal);
    assert_eq!(ticks[0].1.len(), 5);
}

#[test]
fn steve_todo_complete_refused_while_linked_item_is_open() {
    let env = env();
    let item_id = env.insert_item("PR audit");
    let goal = env.create_steve_goal(ME, "Finish audit cleanup");
    let step = env.create_steve_step(
        ME,
        &goal,
        "Complete PR audit",
        Some(&item_id),
        vec![StepWait::Item(item_id.as_str().into())],
    );

    let err = env
        .tool(
            ME,
            TurnCause::UserMessage,
            todo_tools::COMPLETE,
            json!({ "todo": step, "state": "done" }),
        )
        .unwrap_err();
    assert!(
        err.contains("open") || err.contains("开着") || err.contains("linked"),
        "unexpected error: {err}"
    );
}

#[test]
fn goal_tick_turn_cannot_create_goal_opens_propose_card_instead() {
    let env = env();
    let out = env
        .tool(
            ME,
            TurnCause::GoalTick,
            todo_tools::ADD,
            json!({
                "text": "Monitor downstream schema drift",
                "kind": "goal",
                "assignee": "steve"
            }),
        )
        .unwrap();

    assert_eq!(out["proposed"], true);
    let decision_id = out["decision_id"].as_str().unwrap().to_string();

    // No active Steve goal created directly during GoalTick.
    let goals = env
        .e
        .store()
        .read(|r| Todos(r).steve_goals(WS, ME))
        .unwrap();
    assert!(goals.is_empty());

    // Accepting the propose decision card activates the Steve goal.
    steve_modules::decisions::resolve(
        &env.e.modules,
        &Caller {
            ws: WS.into(),
            me: ME.into(),
        },
        &decision_id,
        1,
        "accept",
        "",
    )
    .unwrap();

    let goals_after = env
        .e
        .store()
        .read(|r| Todos(r).steve_goals(WS, ME))
        .unwrap();
    assert_eq!(goals_after.len(), 1);
    assert_eq!(
        goals_after[0].fields.text,
        "Monitor downstream schema drift"
    );
    assert_eq!(goals_after[0].fields.assignee, "steve");
}

#[test]
fn member_a_cannot_read_member_b_goals() {
    let env = env();
    let goal_b = env.create_steve_goal(OTHER, "Private member B goal");

    let list_a = env
        .tool(
            ME,
            TurnCause::UserMessage,
            todo_tools::LIST,
            json!({ "kind": "goal", "assignee": "steve" }),
        )
        .unwrap();
    assert!(list_a["todos"].as_array().unwrap().is_empty());

    assert!(
        env.e
            .store()
            .read(|r| todo::get_own(r, WS, ME, &goal_b))
            .unwrap()
            .is_none()
    );

    let err = env
        .tool(
            ME,
            TurnCause::UserMessage,
            todo_tools::UPDATE,
            json!({ "todo": goal_b, "text": "tamper" }),
        )
        .unwrap_err();
    assert!(!err.is_empty());
}

#[test]
fn pure_step_state_covers_all_9_states_and_p90_stale() {
    let env = env();
    let goal = env.create_steve_goal(ME, "Check all states");

    let step_id = env.create_steve_step(ME, &goal, "Step A", None, vec![]);
    let step = env
        .e
        .store()
        .read(|r| Todos(r).get(WS, &step_id))
        .unwrap()
        .unwrap();

    // 1. NotStarted when nothing linked.
    assert_eq!(
        step_state(
            &StepSnapshot {
                todo: &step,
                waits: &[]
            },
            &StepLinks::default(),
            STEP_STALE_DEFAULT_MS,
            env.t0
        ),
        StepState::NotStarted
    );

    // 2. WaitingUntil(t) for future Time wait, even before stale check.
    let time_wait = vec![steve_store::digest::TodoWaitRow {
        todo_id: step_id.clone(),
        kind: "time".into(),
        r#ref: (env.t0 + 300_000).to_string(),
        since: env.t0,
    }];
    assert_eq!(
        step_state(
            &StepSnapshot {
                todo: &step,
                waits: &time_wait
            },
            &StepLinks::default(),
            STEP_STALE_DEFAULT_MS,
            env.t0 + 10_000
        ),
        StepState::WaitingUntil(env.t0 + 300_000)
    );

    // 3. WaitingOn(Party) -> Stuck after stale window.
    let party_wait = vec![steve_store::digest::TodoWaitRow {
        todo_id: step_id.clone(),
        kind: "party".into(),
        r#ref: "pty_alice".into(),
        since: env.t0,
    }];
    assert_eq!(
        step_state(
            &StepSnapshot {
                todo: &step,
                waits: &party_wait
            },
            &StepLinks::default(),
            STEP_STALE_DEFAULT_MS,
            env.t0 + 60_000
        ),
        StepState::WaitingOn(PartyId::from("pty_alice"))
    );
    assert_eq!(
        step_state(
            &StepSnapshot {
                todo: &step,
                waits: &party_wait
            },
            &StepLinks::default(),
            STEP_STALE_DEFAULT_MS,
            env.t0 + STEP_STALE_DEFAULT_MS + 1
        ),
        StepState::Stuck
    );

    // 4. Member p90 threshold kicks in at STEP_STALE_MIN_SAMPLES (5) closed waits.
    assert_eq!(
        env.e
            .store()
            .read(|r| member_stale_after_ms(r, WS, ME))
            .unwrap(),
        STEP_STALE_DEFAULT_MS
    );
    env.e
        .store()
        .write(|w| {
            for (idx, dur) in [120_000_i64, 180_000, 240_000, 300_000, 600_000]
                .into_iter()
                .enumerate()
            {
                let tid = Todos(w).insert(TodoInput {
                    ws: WS,
                    owner: ME,
                    fields: &TodoFields {
                        text: format!("hist {idx}"),
                        kind: "todo".into(),
                        assignee: "steve".into(),
                        parent: Some(goal.clone()),
                        ..Default::default()
                    },
                    origin: steve_types::TodoOrigin::derived(&goal),
                    writer: "steve",
                    packet: None,
                    inferred_kind: None,
                    sync: Default::default(),
                    now: env.t0,
                })?;
                Todos(w).add_wait(&tid, "time", "0", env.t0)?;
                Todos(w).set_state(WS, &tid, "done", None, env.t0 + dur)?;
            }
            Ok::<_, StoreError>(())
        })
        .unwrap();
    let p90 = env
        .e
        .store()
        .read(|r| member_stale_after_ms(r, WS, ME))
        .unwrap();
    assert!(STEP_STALE_MIN_SAMPLES == 5);
    assert_eq!(p90, 600_000);
}

#[test]
fn step_state_p1_5_precedence_multi_waits_and_party_name() {
    let env = env();
    let goal = env.create_steve_goal(ME, "Ship P1.5 verified goal");

    // 1. Explicit `dropped` beats failed item and open decision -> Cancelled.
    let failed_item = env.insert_item("Failed CI job");
    let step_dropped = env.create_steve_step(
        ME,
        &goal,
        "Abandoned rollout",
        Some(&failed_item),
        vec![StepWait::Item(failed_item.as_str().into())],
    );
    env.e
        .store()
        .write(|w| {
            lifecycle_write_in(
                w,
                &failed_item,
                &LifecycleWrite {
                    phase: ItemPhase::Closed,
                    cycle: 1,
                    delivery_revision: 1,
                    outcome: Some("failed".into()),
                    acceptance: None,
                    closing: None,
                    closed_at: Some(env.t0 + 1_000),
                    closed_reason: Some("build error".into()),
                },
            )?;
            let dec = DecisionRows(w).open(&NewDecision {
                workspace_id: WS.into(),
                kind: "approve".into(),
                subject_type: "deploy".into(),
                subject_id: "dep_drop".into(),
                item_id: None,
                session_id: None,
                question: "Retry?".into(),
                question_template: None,
                draft: None,
                options: Some(vec!["approve".into(), "reject".into()]),
                requested_by: "steve".into(),
                source: None,
                wait: None,
                card: None,
            })?;
            Todos(w).add_wait(&step_dropped, "decision", &dec.id, env.t0)?;
            todo::complete_by(w, WS, &step_dropped, "dropped", None, ME, env.t0 + 2_000)?;
            Ok::<_, StoreError>(())
        })
        .unwrap();

    // 2. Rejected decision -> Cancelled; Expired decision -> Stuck (neither is Done).
    let (dec_rej, dec_exp) = env
        .e
        .store()
        .write(|w| {
            let d1 = DecisionRows(w).open(&NewDecision {
                workspace_id: WS.into(),
                kind: "approve".into(),
                subject_type: "deploy".into(),
                subject_id: "dep_rej".into(),
                item_id: None,
                session_id: None,
                question: "Proceed?".into(),
                question_template: None,
                draft: None,
                options: Some(vec!["approve".into(), "reject".into()]),
                requested_by: "steve".into(),
                source: None,
                wait: None,
                card: None,
            })?;
            DecisionRows(w).apply_by(
                &d1,
                DecisionChange::Resolve,
                &json!({"choice": "reject"}),
                None,
                Some(ME),
            )?;
            let d2 = DecisionRows(w).open(&NewDecision {
                workspace_id: WS.into(),
                kind: "approve".into(),
                subject_type: "deploy".into(),
                subject_id: "dep_exp".into(),
                item_id: None,
                session_id: None,
                question: "Timed out?".into(),
                question_template: None,
                draft: None,
                options: Some(vec!["approve".into(), "reject".into()]),
                requested_by: "steve".into(),
                source: None,
                wait: None,
                card: None,
            })?;
            DecisionRows(w).apply_by(
                &d2,
                DecisionChange::Expire,
                &json!({}),
                None,
                Some("system"),
            )?;
            Ok::<_, StoreError>((d1.id, d2.id))
        })
        .unwrap();
    let step_rej = env.create_steve_step(
        ME,
        &goal,
        "Rejected gate",
        None,
        vec![StepWait::Decision(dec_rej.into())],
    );
    let step_exp = env.create_steve_step(
        ME,
        &goal,
        "Expired gate",
        None,
        vec![StepWait::Decision(dec_exp.into())],
    );

    // 3. Multi-item wait [finished, open] stays Running (does not short-circuit on finished).
    let item_done = env.insert_item("Finished precheck");
    let item_open = env.insert_item("Active soak");
    env.e
        .store()
        .write(|w| {
            lifecycle_write_in(
                w,
                &item_done,
                &LifecycleWrite {
                    phase: ItemPhase::Closed,
                    cycle: 1,
                    delivery_revision: 1,
                    outcome: Some("completed".into()),
                    acceptance: Some("automatic".into()),
                    closing: None,
                    closed_at: Some(env.t0 + 1_000),
                    closed_reason: None,
                },
            )?;
            Ok::<_, StoreError>(())
        })
        .unwrap();
    let step_multi_item = env.create_steve_step(
        ME,
        &goal,
        "Wait both checks",
        Some(&item_done),
        vec![
            StepWait::Item(item_done.as_str().into()),
            StepWait::Item(item_open.into()),
        ],
    );

    // 4. Multi-decision [approved, open] -> NeedsOwner.
    let (dec_ok, dec_open) = env
        .e
        .store()
        .write(|w| {
            let d1 = DecisionRows(w).open(&NewDecision {
                workspace_id: WS.into(),
                kind: "approve".into(),
                subject_type: "deploy".into(),
                subject_id: "dep_ok".into(),
                item_id: None,
                session_id: None,
                question: "Stage ok?".into(),
                question_template: None,
                draft: None,
                options: Some(vec!["approve".into(), "reject".into()]),
                requested_by: "steve".into(),
                source: None,
                wait: None,
                card: None,
            })?;
            DecisionRows(w).apply_by(
                &d1,
                DecisionChange::Resolve,
                &json!({"choice": "approve"}),
                None,
                Some(ME),
            )?;
            let d2 = DecisionRows(w).open(&NewDecision {
                workspace_id: WS.into(),
                kind: "approve".into(),
                subject_type: "deploy".into(),
                subject_id: "dep_open".into(),
                item_id: None,
                session_id: None,
                question: "Prod ok?".into(),
                question_template: None,
                draft: None,
                options: Some(vec!["approve".into(), "reject".into()]),
                requested_by: "steve".into(),
                source: None,
                wait: None,
                card: None,
            })?;
            Ok::<_, StoreError>((d1.id, d2.id))
        })
        .unwrap();
    let step_multi_dec = env.create_steve_step(
        ME,
        &goal,
        "Dual approval",
        None,
        vec![
            StepWait::Decision(dec_ok.into()),
            StepWait::Decision(dec_open.into()),
        ],
    );

    // 5. Due `time` wait within [until, until + stale_after) -> Running (not NotStarted).
    let due_at = env.t0 + 10_000;
    let step_due_time = env.create_steve_step(
        ME,
        &goal,
        "Timed follow-up",
        None,
        vec![StepWait::Time(due_at)],
    );

    // 6. Party wait resolves contact display name from `parties` (never leaks raw pty_*).
    let (_, party) = steve_modules::contacts::service::start(
        &env.e.modules,
        &Caller {
            ws: WS.into(),
            me: ME.into(),
        },
    )
    .unwrap();
    assert!(!party.name.is_empty() && !party.name.starts_with("pty_"));
    let step_party = env.create_steve_step(
        ME,
        &goal,
        "Wait partner confirmation",
        None,
        vec![StepWait::Party(PartyId::from(party.id.as_str()))],
    );

    let eval_now = env.t0 + 15_000;
    let goal_row = env
        .e
        .store()
        .read(|r| Todos(r).get(WS, &goal))
        .unwrap()
        .unwrap();
    let summary = env
        .e
        .store()
        .read(|r| compute_goal_summary(r, WS, &goal_row, eval_now))
        .unwrap();
    let by_id = |sid: &str| summary.steps.iter().find(|s| s.id == sid).unwrap();

    assert_eq!(by_id(&step_dropped).state, StepState::Cancelled);
    assert_eq!(by_id(&step_rej).state, StepState::Cancelled);
    assert_eq!(by_id(&step_exp).state, StepState::Stuck);
    assert_eq!(by_id(&step_multi_item).state, StepState::Running);
    assert_eq!(by_id(&step_multi_dec).state, StepState::NeedsOwner);
    assert_eq!(by_id(&step_due_time).state, StepState::Running);

    let p_step = by_id(&step_party);
    assert_eq!(
        p_step.state,
        StepState::WaitingOn(PartyId::from(party.id.as_str()))
    );
    assert_eq!(p_step.waits[0].label.as_deref(), Some(party.name.as_str()));
}

#[test]
fn alarms_p1_6_downtime_past_grace_self_heals_closed_goal_suppressed_and_todo_alarms_filtered() {
    let env = env();
    let mut sources = env.sources.clone();
    sources.add(Arc::new(TodoAlarms));

    let goal_open = env.create_steve_goal(ME, "Resilient background goal");
    let due_time = env.t0 + 60_000;
    let step = env.create_steve_step(
        ME,
        &goal_open,
        "Wait past downtime",
        None,
        vec![StepWait::Time(due_time)],
    );

    // Queue a pending tick, then simulate downtime longer than PAST_GRACE_MS.
    env.e
        .store()
        .write(|w| {
            GoalPendingTicks(w).upsert_coalesced(
                WS,
                &goal_open,
                ME,
                "time_due:manual",
                env.t0,
                GOAL_TICK_COALESCE_MS,
            )?;
            Ok::<_, StoreError>(())
        })
        .unwrap();

    let after_downtime = env.t0 + GOAL_TICK_COALESCE_MS + PAST_GRACE_MS + 120_000;
    env.e.clock.set(after_downtime);
    env.dispatcher.pump(env.e.store(), after_downtime).unwrap();
    alarms::replan_dirty(env.e.store(), &sources, after_downtime).unwrap();
    alarms::claim_due(env.e.store(), &sources, after_downtime).unwrap();
    env.dispatcher.pump(env.e.store(), after_downtime).unwrap();

    // Overdue GoalTick was clamped and fired instead of deadlocking on PAST_GRACE_MS.
    assert_eq!(env.sink.take_wakes(), vec![WS.to_owned()]);
    let expected_stale_trigger = format!("step_stale:{step}");
    let ticks_before = queued_goal_ticks(&env);
    assert_eq!(ticks_before.len(), 1);
    assert!(!ticks_before[0].1.contains(&expected_stale_trigger));
    let pending_before = env
        .e
        .store()
        .read(|r| GoalPendingTicks(r).get(WS, &goal_open))
        .unwrap()
        .map(|t| t.triggers)
        .unwrap_or_default();
    assert!(!pending_before.contains(&expected_stale_trigger));

    // Jump past stale window + PAST_GRACE_MS: overdue goal_stale still fires.
    let way_late = due_time + STEP_STALE_DEFAULT_MS + PAST_GRACE_MS + 60_000;
    env.e.clock.set(way_late);
    env.dispatcher.pump(env.e.store(), way_late).unwrap();
    alarms::replan_dirty(env.e.store(), &sources, way_late).unwrap();
    alarms::claim_due(env.e.store(), &sources, way_late).unwrap();
    env.dispatcher.pump(env.e.store(), way_late).unwrap();

    let pending_triggers = env
        .e
        .store()
        .read(|r| GoalPendingTicks(r).get(WS, &goal_open))
        .unwrap()
        .map(|t| t.triggers)
        .unwrap_or_default();
    let new_queued_triggers: Vec<String> = queued_goal_ticks(&env)
        .into_iter()
        .skip(ticks_before.len())
        .filter(|(gid, _)| gid == &goal_open)
        .flat_map(|(_, triggers)| triggers)
        .collect();
    let in_pending = pending_triggers.contains(&expected_stale_trigger);
    let in_new_queued = new_queued_triggers.contains(&expected_stale_trigger);
    assert!(
        in_pending ^ in_new_queued,
        "expected {expected_stale_trigger} exclusively in GoalPendingTicks ({pending_triggers:?}) or new queued GoalTick tasks ({new_queued_triggers:?})"
    );
    if in_new_queued {
        assert_eq!(env.sink.take_wakes(), vec![WS.to_owned()]);
    }

    // Closed Steve goal suppresses late item completion watches & GoalPendingTicks.
    let closed_goal = env.create_steve_goal(ME, "Already closed goal");
    let item_late = env.insert_item("Late item completion");
    let _late_step = env.create_steve_step(
        ME,
        &closed_goal,
        "Step under closed goal",
        Some(&item_late),
        vec![StepWait::Item(item_late.as_str().into())],
    );
    env.e
        .store()
        .write(|w| todo::complete_by(w, WS, &closed_goal, "done", None, ME, way_late + 100))
        .unwrap();
    env.e
        .store()
        .write(|w| {
            lifecycle_write_in(
                w,
                &item_late,
                &LifecycleWrite {
                    phase: ItemPhase::Closed,
                    cycle: 1,
                    delivery_revision: 1,
                    outcome: Some("completed".into()),
                    acceptance: Some("automatic".into()),
                    closing: None,
                    closed_at: Some(way_late + 200),
                    closed_reason: None,
                },
            )?;
            Ok::<_, StoreError>(())
        })
        .unwrap();
    env.pump_at(way_late + 200 + GOAL_TICK_COALESCE_MS + 10);
    assert!(
        env.e
            .store()
            .read(|r| GoalPendingTicks(r).get(WS, &closed_goal))
            .unwrap()
            .is_none()
    );
    assert!(
        queued_goal_ticks(&env)
            .iter()
            .all(|(gid, _)| gid != &closed_goal)
    );

    // TodoAlarms excludes assignee = "steve" steps even when remind_at is set.
    let reminded_steve_step = env
        .e
        .store()
        .write(|w| {
            let td_steve = Todos(w).insert(TodoInput {
                ws: WS,
                owner: ME,
                fields: &TodoFields {
                    text: "Steve reminded step".into(),
                    kind: "todo".into(),
                    assignee: "steve".into(),
                    parent: Some(goal_open.clone()),
                    remind_at: Some(way_late + 500),
                    ..Default::default()
                },
                origin: steve_types::TodoOrigin::derived(&goal_open),
                writer: "steve",
                packet: None,
                inferred_kind: None,
                sync: Default::default(),
                now: way_late,
            })?;
            steve_store::Alarms(w).mark(WS, &format!("todo:{td_steve}"))?;
            Ok::<_, StoreError>(td_steve)
        })
        .unwrap();
    let wants_steve = env
        .e
        .store()
        .write(|w| TodoAlarms.plan(w, WS, &reminded_steve_step, way_late + 500))
        .unwrap();
    assert!(wants_steve.is_empty());
}

#[test]
fn goal_tick_todo_update_limits_assignee_parity_and_personal_handed() {
    let env = env();

    // 1. GoalTick cannot promote an ordinary todo or owner goal via todo_update.
    let personal_todo = env
        .e
        .store()
        .write(|w| {
            todo::create(
                w,
                &todo::NewTodo {
                    ws: WS,
                    owner: ME,
                    text: "Normal todo",
                    writer: ME,
                    ..todo::NewTodo::with_origin(steve_types::TodoOrigin::requested_owner())
                },
                env.t0,
            )
        })
        .unwrap();
    let owner_goal = env
        .e
        .store()
        .write(|w| {
            todo::create(
                w,
                &todo::NewTodo {
                    ws: WS,
                    owner: ME,
                    text: "Owner personal goal",
                    kind: "goal",
                    assignee: TodoAssignee::Owner,
                    writer: ME,
                    ..todo::NewTodo::with_origin(steve_types::TodoOrigin::requested_owner())
                },
                env.t0,
            )
        })
        .unwrap();

    assert!(
        env.tool(
            ME,
            TurnCause::GoalTick,
            todo_tools::UPDATE,
            json!({ "todo": personal_todo, "kind": "goal", "assignee": "steve" }),
        )
        .is_err()
    );
    assert!(
        env.tool(
            ME,
            TurnCause::GoalTick,
            todo_tools::UPDATE,
            json!({ "todo": owner_goal, "assignee": "steve" }),
        )
        .is_err()
    );

    // 2. Active goal limit (7) & step limit (12) enforced across edit/reopen & assignee parity.
    let mut active_steve_goals = Vec::new();
    for i in 0..STEVE_ACTIVE_GOALS_MAX {
        active_steve_goals.push(env.create_steve_goal(ME, &format!("Steve goal {i}")));
    }
    let replacement_steve_goal = env
        .e
        .store()
        .write(|w| {
            todo::complete_by(
                w,
                WS,
                &active_steve_goals[0],
                "dropped",
                None,
                ME,
                env.t0 + 1,
            )?;
            let extra = todo::create(
                w,
                &todo::NewTodo {
                    ws: WS,
                    owner: ME,
                    text: "Replacement Steve goal",
                    kind: "goal",
                    assignee: TodoAssignee::Steve,
                    writer: ME,
                    ..todo::NewTodo::with_origin(steve_types::TodoOrigin::requested_owner())
                },
                env.t0 + 2,
            )?;
            Ok::<_, StoreError>(extra)
        })
        .unwrap();
    let reopen_err = env
        .e
        .store()
        .write(|w| todo::complete_by(w, WS, &active_steve_goals[0], "open", None, ME, env.t0 + 3))
        .unwrap_err();
    assert!(todo::message(&reopen_err).is_some());

    let promote_err = env
        .e
        .store()
        .write(|w| {
            todo::edit(
                w,
                WS,
                &owner_goal,
                &todo::Patch {
                    assignee: Some(TodoAssignee::Steve),
                    ..Default::default()
                },
                env.t0 + 4,
            )
        })
        .unwrap_err();
    assert!(todo::message(&promote_err).is_some());

    for i in 0..GOAL_STEPS_MAX {
        env.create_steve_step(
            ME,
            &replacement_steve_goal,
            &format!("Step {i}"),
            None,
            vec![],
        );
    }
    let step_13 = env
        .e
        .store()
        .write(|w| {
            todo::create(
                w,
                &todo::NewTodo {
                    ws: WS,
                    owner: ME,
                    text: "Loose Steve todo",
                    assignee: TodoAssignee::Steve,
                    writer: "steve",
                    ..todo::NewTodo::with_origin(steve_types::TodoOrigin::requested_agent())
                },
                env.t0 + 5,
            )
        })
        .unwrap();
    let move_err = env
        .e
        .store()
        .write(|w| {
            todo::edit(
                w,
                WS,
                &step_13,
                &todo::Patch {
                    parent: Some(Some(replacement_steve_goal.clone())),
                    ..Default::default()
                },
                env.t0 + 6,
            )
        })
        .unwrap_err();
    assert!(todo::message(&move_err).is_some());

    // Owner todo cannot be parented under Steve goal (assignee mismatch).
    let mismatch_err = env
        .e
        .store()
        .write(|w| {
            todo::edit(
                w,
                WS,
                &personal_todo,
                &todo::Patch {
                    parent: Some(Some(active_steve_goals[1].clone())),
                    ..Default::default()
                },
                env.t0 + 7,
            )
        })
        .unwrap_err();
    assert!(todo::message(&mismatch_err).is_some());

    // 3. Personal handed todo linked to an open item can still be marked done manually.
    let handed_item = env.insert_item("Personal handed work");
    let handed_todo = env
        .e
        .store()
        .write(|w| {
            let tid = todo::create(
                w,
                &todo::NewTodo {
                    ws: WS,
                    owner: ME,
                    text: "Delegate draft review",
                    assignee: TodoAssignee::Owner,
                    writer: ME,
                    ..todo::NewTodo::with_origin(steve_types::TodoOrigin::requested_owner())
                },
                env.t0 + 8,
            )?;
            Todos(w).set_state(WS, &tid, "handed", Some(&handed_item), env.t0 + 9)?;
            Ok::<_, StoreError>(tid)
        })
        .unwrap();
    assert!(
        env.e
            .store()
            .write(|w| todo::complete_by(w, WS, &handed_todo, "done", None, ME, env.t0 + 10))
            .is_ok()
    );

    // 4. Goal log renders human text cleanly (including goal_state.done) with zero internal IDs.
    env.tool(
        ME,
        TurnCause::UserMessage,
        todo_tools::COMPLETE,
        json!({ "todo": replacement_steve_goal, "state": "done" }),
    )
    .unwrap();
    let log = env
        .e
        .store()
        .read(|r| goal_log(r, WS, &replacement_steve_goal))
        .unwrap();
    assert_no_raw_internal_ids(&log);
    assert!(
        log.iter()
            .any(|l| matches!(l.summary.as_str(), "目标已完成" | "Goal completed"))
    );
}
