//! Items left in `run` with nothing going on get one “它停下了” card (crate::stall).

use crate::AgentRuntime;
use crate::stall::{STALL, STALL_AFTER_MS};
use crate::testkit::Kit;
use crate::util::now;

fn later() -> i64 {
    now() + STALL_AFTER_MS + 1_000
}

fn stall_cards(k: &Kit, item: &str) -> Vec<crate::repo::Decision> {
    k.db()
        .decisions_of_item(item)
        .unwrap()
        .into_iter()
        .filter(|d| d.subject_type == STALL)
        .collect()
}

/// A cancelled turn leaves the item `run` with an idle session: after two minutes it gets the card, once,
/// saying how the turn ended.
#[test]
fn a_stopped_item_gets_one_card_with_how_its_turn_ended() {
    let k = Kit::new();
    let i = k.item("run", "执行", None);
    let s = k.session(&i, "idle");
    k.rt.prompt(&s, "做事", "me", &[]).unwrap();
    k.rt.end_turn(&k.core, &s, "cancelled", None);
    assert!(
        k.core.tx().check_stalls(now()).unwrap().is_empty(),
        "not yet"
    );
    assert_eq!(
        k.core.tx().check_stalls(later()).unwrap(),
        std::slice::from_ref(&i)
    );
    let d = &stall_cards(&k, &i)[0];
    assert_eq!(
        (d.kind.as_str(), d.question.as_str(), d.status.as_str()),
        ("fail", "它停下了：你中断了这一回合", "open")
    );
    assert_eq!(d.options, ["continue", "look", "drop"]);
    assert_eq!(d.session_id.as_deref(), Some(s.as_str()));
    assert!(!k.open_kinds(&i).is_empty(), "the item waits on the user");
    assert!(
        k.core.tx().check_stalls(later()).unwrap().is_empty(),
        "one card per item"
    );
    assert_eq!(stall_cards(&k, &i).len(), 1);
}

#[test]
fn busy_queued_waiting_paused_or_releasing_items_are_not_stalled() {
    let k = Kit::new();
    // a turn running
    let busy = k.item("run", "执行", None);
    let bs = k.session(&busy, "idle");
    k.rt.prompt(&bs, "做事", "me", &[]).unwrap();
    // something queued (waits for a hold or a restart)
    let queued = k.item("run", "执行", None);
    let qs = k.session(&queued, "idle");
    k.db().queue_add(&qs, "排队的", "me", &[]).unwrap();
    // an open question
    let asked = k.item("run", "执行", None);
    let a = k.session(&asked, "idle");
    k.decision(&asked, Some(&a), "ask", "item", &[]);
    // paused, and an item without a live session
    let paused = k.item("pause", "执行", None);
    k.session(&paused, "idle");
    k.item("run", "执行", None);
    assert!(k.core.tx().check_stalls(later()).unwrap().is_empty());
    // while the Hub holds for a release nothing is flagged
    let idle = k.item("run", "执行", None);
    k.session(&idle, "idle");
    k.core.tx().set_hold(crate::occupancy::Hold::Release, true);
    assert!(k.core.tx().check_stalls(later()).unwrap().is_empty());
    k.core.tx().set_hold(crate::occupancy::Hold::Release, false);
    assert_eq!(k.core.tx().check_stalls(later()).unwrap(), [idle]);
}

#[test]
fn a_turn_starting_expires_the_card_and_continue_sends_a_turn() {
    let k = Kit::new();
    let i = k.item("run", "执行", None);
    let s = k.session(&i, "idle");
    k.core.tx().check_stalls(later()).unwrap();
    let d = stall_cards(&k, &i)[0].id.clone();
    k.events.lock().unwrap().clear();
    // 让它继续: the answer goes to the session
    k.core.resolve(&d, "continue", "", "me").unwrap();
    assert_eq!(
        k.rt.prompts_of(&s).last().unwrap(),
        "请继续。完成后用 steve_deliver 交付；需要决定时用 steve_ask。"
    );
    assert_eq!(k.item_label(&i), "run");
    // stalls again, then a turn starts some other way (the Hub calls expire_stall as the turn starts)
    k.rt.end_turn(&k.core, &s, "cancelled", None);
    k.core.tx().check_stalls(later()).unwrap();
    assert_eq!(
        stall_cards(&k, &i)
            .iter()
            .filter(|d| d.status == steve_types::DecisionStatus::Open)
            .count(),
        1
    );
    k.core.expire_stall(&s).unwrap();
    assert!(
        stall_cards(&k, &i)
            .iter()
            .all(|d| d.status != steve_types::DecisionStatus::Open)
    );
    assert_eq!(k.item_label(&i), "run");
    assert!(
        k.events.lock().unwrap().iter().any(|e| matches!(
            e,
            steve_types::BusEvent::Domain(steve_types::DomainEvent::Work(
                steve_types::WorkEvent::Decision { .. }
            ))
        )),
        "the web hears about it"
    );
}

#[test]
fn drop_gives_the_item_up() {
    let k = Kit::new();
    let i = k.item("run", "执行", None);
    let s = k.session(&i, "idle");
    k.core.tx().check_stalls(later()).unwrap();
    let d = stall_cards(&k, &i)[0].id.clone();
    k.core.resolve(&d, "drop", "", "me").unwrap();
    assert_eq!(k.item_label(&i), "drop");
    assert_eq!(k.db().session(&s).unwrap().unwrap().status, "ended");
}

#[test]
fn turn_stall_stop_reason_is_not_attributed_to_user_in_stall_watch_or_diagnostics() {
    use steve_types::orchestration::{
        STOP_REASON_STALL_NO_PROGRESS, STOP_REASON_STALL_REPEATED_FAILURE,
    };

    for (stop_reason, expected_zh, expected_en) in [
        (
            STOP_REASON_STALL_NO_PROGRESS,
            "可观察执行时间内无可核实进展，Steve 已请求停止",
            "No verified progress within the observable window; Steve requested a stop",
        ),
        (
            STOP_REASON_STALL_REPEATED_FAILURE,
            "同一工具操作连续累计失败五次，Steve 已请求停止",
            "The same tool action failed five times; Steve requested a stop",
        ),
    ] {
        let k = Kit::new();
        let i = k.item("run", "执行", None);
        let s = k.session(&i, "idle");
        k.rt.prompt(&s, "做事", "me", &[]).unwrap();
        let prompts_before = k.rt.prompts_of(&s).len();
        k.rt.end_turn(&k.core, &s, stop_reason, None);

        // Must never be attributed to the user, and must not trigger Steve takeover on turn end.
        assert_eq!(k.rt.prompts_of(&s).len(), prompts_before);
        let kept = k.db().store().sessions().stop(&s).unwrap().unwrap();
        assert!(!kept.yours, "{kept:?}");
        assert!(!crate::turn_wait::yours(&kept), "{kept:?}");
        assert!(!crate::turn_wait::held(&kept), "{kept:?}");
        assert!(crate::turn_wait::stall_reason(&kept).is_some(), "{kept:?}");

        // Diagnostic snapshot reports real stall reason and yours=false in both zh-CN and en.
        let snap_zh = k.core.diagnostic_snapshot(&i).unwrap();
        assert_eq!(snap_zh["last_stop"]["yours"], false);
        assert_eq!(snap_zh["last_stop"]["reason"], stop_reason);
        assert_eq!(snap_zh["last_stop"]["why"], expected_zh);
        let snap_en = steve_i18n::with("en", || k.core.diagnostic_snapshot(&i).unwrap());
        assert_eq!(snap_en["last_stop"]["yours"], false);
        assert_eq!(snap_en["last_stop"]["reason"], stop_reason);
        assert_eq!(snap_en["last_stop"]["why"], expected_en);

        // Idle stall watch opens a card with the real stall reason (never "你中断了这一回合")
        // and does not auto-continue via takeover.
        assert_eq!(
            k.core.tx().check_stalls(later()).unwrap(),
            std::slice::from_ref(&i)
        );
        assert_eq!(k.rt.prompts_of(&s).len(), prompts_before);
        let d = &stall_cards(&k, &i)[0];
        assert_eq!(d.question, format!("它停下了：{expected_zh}"));
        assert!(!d.question.contains("你中断了这一回合"));
    }
}

#[test]
fn parent_waiting_on_running_workflow_is_not_stalled() {
    use steve_store::workflow_runs::{NewWfAttempt, NewWfCall, WfAttemptStatus, WorkflowRuns};

    let k = Kit::with(|c| c.takeover_continues = 2);
    let i = k.item("run", "执行", None);
    let s = k.session(&i, "idle");
    let child = k.item("run", "执行", None);
    k.db()
        .store()
        .write(|w| {
            let mut repo = WorkflowRuns(w);
            let run = repo.create_run(
                crate::repo::WS,
                &i,
                1,
                1,
                "export default async function () { return 1; }",
                "sha-running",
                Some(&s),
            )?;
            let (call, _) = repo.ensure_call(&NewWfCall {
                run_id: &run.id,
                workspace_id: crate::repo::WS,
                identity_hash: "h-running-1",
                phase: Some("work"),
                title: Some("Active child"),
                prompt: "do work",
                options_canonical_json: "{}",
                schema_json: None,
                occurrence: 0,
                is_review: false,
                mutex_key: None,
            })?;
            repo.create_attempt(&NewWfAttempt {
                call_id: &call.id,
                run_id: &run.id,
                parent_item_id: &i,
                parent_cycle: 1,
                attempt_no: 1,
                child_item_id: Some(&child),
                bot_id: Some("dev"),
                placement_id: None,
                harness: None,
                model: None,
                status: WfAttemptStatus::Dispatched,
                dispatched_at_revision: 1,
                error_code: None,
                error_message: None,
            })?;
            Ok::<_, steve_store::StoreError>(())
        })
        .unwrap();

    // Parent ends turn cleanly while the workflow has a live child attempt (no delivery yet).
    k.rt.prompt(&s, "拆分子任务", "me", &[]).unwrap();
    let prompts_before = k.rt.prompts_of(&s).len();
    k.rt.end_turn(&k.core, &s, "end_turn", None);

    // Past STALL_AFTER_MS and even +7 days: active child keeps turn_has_wait true.
    let item = k.db().item(&i).unwrap().unwrap();
    assert!(k.core.tx().turn_has_wait(&item, false).unwrap());
    assert!(k.core.tx().check_stalls(later()).unwrap().is_empty());
    let seven_days_later = now() + 7 * 24 * 60 * 60 * 1_000;
    assert!(
        k.core
            .tx()
            .check_stalls(seven_days_later)
            .unwrap()
            .is_empty()
    );
    assert_eq!(k.rt.prompts_of(&s).len(), prompts_before);
    assert!(stall_cards(&k, &i).is_empty());
}

#[test]
fn parent_waiting_on_paused_workflow_with_open_card_or_no_executor_is_not_stalled() {
    use steve_store::decision_repo::DecisionChange;
    use steve_store::workflow_runs::{WfPauseReason, WorkflowRuns};
    use steve_store::{DecisionRows, DecisionSource, NewDecision};

    // 1. Paused with an open wf_run decision card -> waiting on owner, not stalled.
    let k = Kit::new();
    let i_card = k.item("run", "执行", None);
    let s_card = k.session(&i_card, "idle");
    let (run_card, dec_id) = k
        .db()
        .store()
        .write(|w| {
            let run = WorkflowRuns(w).create_run(
                crate::repo::WS,
                &i_card,
                1,
                1,
                "export default async function () { return 1; }",
                "sha-card",
                Some(&s_card),
            )?;
            WorkflowRuns(w).pause_run(&run.id, WfPauseReason::ScriptFault)?;
            let (dec, _) = DecisionRows(w).open_in(&NewDecision {
                workspace_id: crate::repo::WS.into(),
                kind: "fail".into(),
                subject_type: crate::workflow_run::WF_RUN_SUBJECT.into(),
                subject_id: run.id.clone(),
                item_id: Some(i_card.clone()),
                session_id: Some(s_card.clone()),
                question: "fault".into(),
                options: Some(vec!["revise".into(), "cancel".into()]),
                requested_by: "steve".into(),
                source: Some(DecisionSource::Revision {
                    revision: "script_fault:1".into(),
                }),
                ..Default::default()
            })?;
            Ok::<_, steve_store::StoreError>((run.id, dec.id))
        })
        .unwrap();

    // 2. Paused with PlacementBlocked + open workspace NO_EXECUTOR card -> waiting on owner, not stalled.
    let i_place = k.item("run", "执行", None);
    let s_place = k.session(&i_place, "idle");
    k.db()
        .store()
        .write(|w| {
            let run = WorkflowRuns(w).create_run(
                crate::repo::WS,
                &i_place,
                1,
                1,
                "export default async function () { return 1; }",
                "sha-place",
                Some(&s_place),
            )?;
            WorkflowRuns(w).pause_run(&run.id, WfPauseReason::PlacementBlocked)?;
            DecisionRows(w).open_in(&NewDecision {
                workspace_id: crate::repo::WS.into(),
                kind: "ask".into(),
                subject_type: steve_types::NO_EXECUTOR.into(),
                subject_id: crate::repo::WS.into(),
                item_id: None,
                session_id: None,
                question: "no executor".into(),
                options: Some(vec!["assign_bot".into(), "later".into()]),
                requested_by: "steve".into(),
                source: Some(DecisionSource::Revision {
                    revision: "no_executor:0".into(),
                }),
                ..Default::default()
            })?;
            Ok::<_, steve_store::StoreError>(())
        })
        .unwrap();

    for id in [&i_card, &i_place] {
        let item = k.db().item(id).unwrap().unwrap();
        assert!(
            k.core.tx().turn_has_wait(&item, false).unwrap(),
            "expected wait for {id}"
        );
    }
    assert!(k.core.tx().check_stalls(later()).unwrap().is_empty());

    // Once the wf_run card is resolved (e.g. Revise) with no open card left on i_card,
    // `Paused` no longer masks an idle parent past STALL_AFTER_MS.
    k.db()
        .store()
        .write(|w| {
            let d = DecisionRows(w).get(&dec_id)?.unwrap();
            DecisionRows(w).apply(
                &d,
                DecisionChange::Resolve,
                &serde_json::json!({"choice": "revise"}),
                None,
            )
        })
        .unwrap();
    let item_card = k.db().item(&i_card).unwrap().unwrap();
    assert!(!k.core.tx().turn_has_wait(&item_card, false).unwrap());
    let stalled = k.core.tx().check_stalls(later()).unwrap();
    assert_eq!(stalled, vec![i_card.clone()]);
    let run = k
        .db()
        .store()
        .read(|r| WorkflowRuns(r).get_run(&run_card))
        .unwrap()
        .unwrap();
    assert_eq!(run.status, steve_store::workflow_runs::WfRunStatus::Paused);
}

#[test]
fn parent_with_coordinator_paused_completed_or_override_workflow_stalls() {
    use steve_store::workflow_runs::{WfPauseReason, WorkflowRuns};

    let k = Kit::new();

    // OwnerPaused without an open decision card does not suppress stall watch.
    let i_owner = k.item("run", "执行", None);
    k.session(&i_owner, "idle");
    k.db()
        .store()
        .write(|w| {
            let run = WorkflowRuns(w).create_run(
                crate::repo::WS,
                &i_owner,
                1,
                1,
                "export default async function () { return 1; }",
                "sha-owner",
                None,
            )?;
            WorkflowRuns(w).pause_run(&run.id, WfPauseReason::OwnerPaused)
        })
        .unwrap();

    // CoordinatorPaused with no open owner decision -> parent is supposed to act, so it stalls.
    let i_coord = k.item("run", "执行", None);
    k.session(&i_coord, "idle");
    k.db()
        .store()
        .write(|w| {
            let run = WorkflowRuns(w).create_run(
                crate::repo::WS,
                &i_coord,
                1,
                1,
                "export default async function () { return 1; }",
                "sha-coord",
                None,
            )?;
            WorkflowRuns(w).pause_run(&run.id, WfPauseReason::CoordinatorPaused)
        })
        .unwrap();

    // Completed workflow -> parent should have delivered, so an idle parent stalls.
    let i_done = k.item("run", "执行", None);
    k.session(&i_done, "idle");
    k.db()
        .store()
        .write(|w| {
            let run = WorkflowRuns(w).create_run(
                crate::repo::WS,
                &i_done,
                1,
                1,
                "export default async function () { return 1; }",
                "sha-done",
                None,
            )?;
            WorkflowRuns(w).complete_run(&run.id, r#"{"ok":true}"#, None)
        })
        .unwrap();

    // Single-session override granted while run is active -> parent should deliver, so it stalls.
    let i_override = k.item("run", "执行", None);
    k.session(&i_override, "idle");
    k.db()
        .store()
        .write(|w| {
            let run = WorkflowRuns(w).create_run(
                crate::repo::WS,
                &i_override,
                1,
                1,
                "export default async function () { return 1; }",
                "sha-override",
                None,
            )?;
            WorkflowRuns(w).grant_single_session_override(&run.id)
        })
        .unwrap();

    for id in [&i_coord, &i_owner, &i_done, &i_override] {
        let item = k.db().item(id).unwrap().unwrap();
        assert!(
            !k.core.tx().turn_has_wait(&item, false).unwrap(),
            "unexpected wait for {id}"
        );
    }
    let stalled = k.core.tx().check_stalls(later()).unwrap();
    for id in [&i_coord, &i_owner, &i_done, &i_override] {
        assert!(
            stalled.contains(id),
            "expected {id} to stall, got {stalled:?}"
        );
    }
}

#[test]
fn parent_with_wedged_running_workflow_and_no_active_children_stalls() {
    use steve_store::workflow_runs::WorkflowRuns;

    let k = Kit::with(|c| c.takeover_continues = 2);
    let i = k.item("run", "执行", None);
    let s = k.session(&i, "idle");
    k.db()
        .store()
        .write(|w| {
            WorkflowRuns(w).create_run(
                crate::repo::WS,
                &i,
                1,
                1,
                "export default async function () { return 1; }",
                "sha-wedged",
                Some(&s),
            )
        })
        .unwrap();

    // Parent ends turn cleanly, but workflow has 0 active attempts (wedged in `Running`).
    k.rt.prompt(&s, "拆分子任务", "me", &[]).unwrap();
    let prompts_before = k.rt.prompts_of(&s).len();
    k.rt.end_turn(&k.core, &s, "end_turn", None);

    // After STALL_AFTER_MS (120s > 60s grace), check_stalls(later()) must catch it.
    assert!(
        k.core.tx().check_stalls(later()).unwrap().is_empty(),
        "takeover_continues=2 takes over on first stall pass"
    );
    assert!(
        k.rt.prompts_of(&s).len() > prompts_before,
        "wedged Running workflow with 0 active attempts must trigger stall takeover past STALL_AFTER_MS"
    );
}

#[test]
fn parent_with_running_workflow_waiting_on_active_mutex_is_not_stalled() {
    use steve_store::workflow_runs::{NewWfAttempt, NewWfCall, WfAttemptStatus, WorkflowRuns};

    let k = Kit::with(|c| c.takeover_continues = 2);
    let i_holder = k.item("run", "执行", None);
    let i_holder_child = k.item("run", "执行", None);
    let i_waiter = k.item("run", "执行", None);
    let s_waiter = k.session(&i_waiter, "idle");

    k.db()
        .store()
        .write(|w| {
            let mut repo = WorkflowRuns(w);
            let run_holder = repo.create_run(
                crate::repo::WS,
                &i_holder,
                1,
                1,
                "export default async function () { return 1; }",
                "sha-holder",
                None,
            )?;
            let (call_holder, _) = repo.ensure_call(&NewWfCall {
                run_id: &run_holder.id,
                workspace_id: crate::repo::WS,
                identity_hash: "h-mutex-holder",
                phase: Some("work"),
                title: Some("Holder"),
                prompt: "hold mutex",
                options_canonical_json: r#"{"mutex_key":"repo:main"}"#,
                schema_json: None,
                occurrence: 0,
                is_review: false,
                mutex_key: Some("repo:main"),
            })?;
            repo.create_attempt(&NewWfAttempt {
                call_id: &call_holder.id,
                run_id: &run_holder.id,
                parent_item_id: &i_holder,
                parent_cycle: 1,
                attempt_no: 1,
                child_item_id: Some(&i_holder_child),
                bot_id: Some("dev"),
                placement_id: None,
                harness: None,
                model: None,
                status: WfAttemptStatus::Dispatched,
                dispatched_at_revision: 1,
                error_code: None,
                error_message: None,
            })?;

            let run_waiter = repo.create_run(
                crate::repo::WS,
                &i_waiter,
                1,
                1,
                "export default async function () { return 1; }",
                "sha-waiter",
                Some(&s_waiter),
            )?;
            repo.ensure_call(&NewWfCall {
                run_id: &run_waiter.id,
                workspace_id: crate::repo::WS,
                identity_hash: "h-mutex-waiter",
                phase: Some("work"),
                title: Some("Waiter"),
                prompt: "wait mutex",
                options_canonical_json: r#"{"mutex_key":"repo:main"}"#,
                schema_json: None,
                occurrence: 0,
                is_review: false,
                mutex_key: Some("repo:main"),
            })?;
            Ok::<_, steve_store::StoreError>(())
        })
        .unwrap();

    k.rt.prompt(&s_waiter, "拆分子任务", "me", &[]).unwrap();
    let prompts_before = k.rt.prompts_of(&s_waiter).len();
    k.rt.end_turn(&k.core, &s_waiter, "end_turn", None);

    let item_waiter = k.db().item(&i_waiter).unwrap().unwrap();
    assert!(k.core.tx().turn_has_wait(&item_waiter, false).unwrap());
    assert!(k.core.tx().check_stalls(later()).unwrap().is_empty());
    assert_eq!(k.rt.prompts_of(&s_waiter).len(), prompts_before);
    assert!(stall_cards(&k, &i_waiter).is_empty());
}

#[test]
fn parent_with_fresh_running_workflow_within_grace_is_not_stalled_until_grace_expires() {
    use steve_store::workflow_runs::WorkflowRuns;

    let k = Kit::new();
    let i = k.item("run", "执行", None);
    let s = k.session(&i, "idle");
    let run = k
        .db()
        .store()
        .write(|w| {
            WorkflowRuns(w).create_run(
                crate::repo::WS,
                &i,
                1,
                1,
                "export default async function () { return 1; }",
                "sha-grace",
                Some(&s),
            )
        })
        .unwrap();

    let item = k.db().item(&i).unwrap().unwrap();
    let within_grace =
        run.updated_at + crate::workflow_run::WF_RUNNING_NO_ACTIVE_ATTEMPT_GRACE_MS - 1_000;
    assert!(
        k.core
            .tx()
            .turn_has_wait_at(&item, false, within_grace)
            .unwrap(),
        "fresh Running run within inter-step grace must wait"
    );
    assert!(
        !k.core.tx().turn_has_wait_at(&item, false, later()).unwrap(),
        "Running run with 0 active attempts past grace must not suppress stall watch"
    );
}
