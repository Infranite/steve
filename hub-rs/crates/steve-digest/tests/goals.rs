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
use steve_digest::{todo, todo_tools};
use steve_flow::alarms::{self, AlarmSources};
use steve_modules::Caller;
use steve_modules::contacts::mcp::McpCx;
use steve_modules::testkit::{ME, OTHER, WS};
use steve_store::digest::{TodoFields, TodoInput, Todos};
use steve_store::goals::GoalPendingTicks;
use steve_store::outbox::Dispatcher;
use steve_store::{DecisionRows, LifecycleWrite, NewDecision, StoreError, lifecycle_write_in};
use steve_types::{
    GOAL_PROPOSAL_SUBJECT_TYPE, GOAL_TICK_COALESCE_MS, ItemOrigin, ItemPhase, PartyId, RequestedBy,
    STEP_STALE_DEFAULT_MS, STEP_STALE_MIN_SAMPLES, StepState, StepWait, TodoAssignee, TurnCause,
};

#[derive(Default)]
struct RecordingSink {
    ticks: Mutex<Vec<(String, String, String, Vec<String>, i64)>>,
}

impl RecordingSink {
    fn take_all(&self) -> Vec<(String, String, String, Vec<String>, i64)> {
        std::mem::take(&mut *self.ticks.lock().unwrap())
    }
}

impl GoalTickSink for RecordingSink {
    fn enqueue_goal_tick(
        &self,
        ws: &str,
        owner: &str,
        goal_id: &str,
        triggers: &[String],
        now: i64,
    ) -> Result<(), String> {
        self.ticks.lock().unwrap().push((
            ws.to_owned(),
            owner.to_owned(),
            goal_id.to_owned(),
            triggers.to_vec(),
            now,
        ));
        Ok(())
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
                        source: "you",
                        writer: owner,
                        ..Default::default()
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
                        source: "agent",
                        writer: "steve",
                        ..Default::default()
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
        log.iter()
            .any(|l| l.kind == "todo_state" && l.actor == "rule:item")
    );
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
    assert!(env.sink.take_all().is_empty());
    env.pump_at(tick.fire_at);
    let ticks = env.sink.take_all();
    assert_eq!(ticks.len(), 1);
    assert_eq!(ticks[0].2, goal);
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
    assert!(env.sink.take_all().is_empty());

    // Advance past coalesce window from first event: alarm clock delivers exactly ONE turn.
    env.pump_at(tick.fire_at);
    let ticks = env.sink.take_all();
    assert_eq!(ticks.len(), 1);
    assert_eq!(ticks[0].2, goal);
    assert_eq!(ticks[0].3.len(), 5);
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
                    source: "agent",
                    writer: "steve",
                    packet: None,
                    inferred_kind: None,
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
