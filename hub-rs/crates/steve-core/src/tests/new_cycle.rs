//! A new cycle (ST-49): reopened, the item waits for your word only until work starts on it. A message,
//! the bot taking it up or its progress make it run again with a summary of now; only an open card keeps
//! it waiting on you. The plan of the cycle before is kept as an earlier round, not shown as this one's.

use crate::repo::PlanStep;
use crate::testkit::Kit;

fn step(s: &str, done: bool) -> PlanStep {
    PlanStep {
        step: s.into(),
        done,
        left: false,
    }
}

/// A delivered item with a finished plan, accepted and closed, then reopened by you.
fn reopened(k: &Kit) -> (String, String) {
    let x = k.delivered(false);
    let s = k.db().session(&x.session).unwrap().unwrap();
    k.core
        .tool_update(&s, "交付了", &[step("a", true), step("b", true)])
        .unwrap();
    k.core.resolve(&x.decision, "pass", "", "me").unwrap();
    assert_eq!(k.phase(&x.id), "closed");
    let i = k.new_cycle(&x.id).unwrap();
    assert_eq!((i.phase.as_str(), i.cycle), ("ready", 2));
    (x.id, x.session)
}

fn open_cards(k: &Kit, item: &str) -> usize {
    k.db()
        .decisions_of_item(item)
        .unwrap()
        .iter()
        .filter(|d| d.status == steve_types::DecisionStatus::Open)
        .count()
}

#[test]
fn reopened_it_waits_for_your_word_with_the_last_plan_kept_as_a_round() {
    let k = Kit::new();
    let (id, _) = reopened(&k);
    assert_eq!(k.phase(&id), "ready");
    let i = k.db().item(&id).unwrap().unwrap();
    assert!(i.plan.is_empty(), "the finished plan is not this cycle's");
    let rounds = k.db().plan_rounds(&id).unwrap();
    assert_eq!(
        rounds
            .iter()
            .map(|r| (r.end.as_str(), r.steps.len()))
            .collect::<Vec<_>>(),
        vec![("done", 2)]
    );
}

#[test]
fn a_message_to_the_reopened_item_makes_it_run_and_progress_keeps_it_so() {
    let k = Kit::new();
    let (id, sid) = reopened(&k);
    k.core
        .session_message(
            &sid,
            "这明明构建失败了，任务咋还完成了呢？",
            false,
            &[],
            "me",
        )
        .unwrap();
    let status = k.item_label(&id);
    assert_eq!(k.phase(&id), "active");
    assert_eq!(status, "run");
    let s = k
        .core
        .tx()
        .active_session(&id)
        .unwrap()
        .expect("cycle 2 session");
    assert_ne!(s.id, sid);
    assert_eq!(s.cycle, 2);
    k.core
        .tool_update(&s, "查构建日志", &[step("查日志", false)])
        .unwrap();
    let status = k.item_label(&id);
    assert_eq!(status, "run");
    let i = k.db().item(&id).unwrap().unwrap();
    assert_eq!(i.plan.len(), 1, "the new cycle's own plan");
}

#[test]
fn a_supplement_to_the_reopened_item_makes_it_run() {
    let k = Kit::new();
    let (id, sid) = reopened(&k);
    k.core
        .supplement(&id, "再看看", crate::SupplementMode::Auto, &[], "me")
        .unwrap();
    assert_eq!(k.item_label(&id), "run");
    assert_eq!(k.phase(&id), "active");
    let s2 = k
        .core
        .tx()
        .active_session(&id)
        .unwrap()
        .expect("cycle 2 session");
    assert_ne!(s2.id, sid);
    assert_eq!(s2.cycle, 2);
}

#[test]
fn only_an_open_card_makes_the_new_cycle_wait_on_you_and_answering_it_runs_again() {
    let k = Kit::new();
    let (id, sid) = reopened(&k);
    k.core
        .session_message(&sid, "修一下", false, &[], "me")
        .unwrap();
    assert_eq!(k.db().session(&sid).unwrap().unwrap().status, "ended");
    let s = k
        .core
        .tx()
        .active_session(&id)
        .unwrap()
        .expect("cycle 2 session");
    assert_ne!(s.id, sid);
    k.core
        .tool_request_approval(&s, "推送到 main", "git push")
        .unwrap();
    assert!(!k.open_kinds(&id).is_empty(), "an approval is a real wait");
    assert_eq!(open_cards(&k, &id), 1, "and you have its card");
    /* progress while the approval is open keeps it waiting */
    k.core.tool_update(&s, "等批准", &[]).unwrap();
    assert!(!k.open_kinds(&id).is_empty());
    let d = k
        .db()
        .decisions_of_item(&id)
        .unwrap()
        .into_iter()
        .find(|d| d.status == steve_types::DecisionStatus::Open)
        .unwrap();
    k.core.resolve(&d.id, "yes", "", "me").unwrap();
    assert_eq!(k.item_label(&id), "run");
    assert_eq!(open_cards(&k, &id), 0);
}

#[test]
fn b2_cycle_isolation_guards_all_session_entry_points_and_reverse_revert() {
    use crate::repo::{NewSession, WS};

    let k = Kit::new();
    let (id, old_sid) = reopened(&k);
    k.core
        .supplement(&id, "开第二轮", crate::SupplementMode::Auto, &[], "me")
        .unwrap();
    let cur = k
        .core
        .tx()
        .active_session(&id)
        .unwrap()
        .expect("cycle 2 session");
    k.rt.end_turn(&k.core, &cur.id, "end_turn", None);
    assert_ne!(cur.id, old_sid);
    assert_eq!(cur.cycle, 2);

    // 1. session_message on earlier-cycle session reroutes to current cycle without waking old session.
    let old_prompts_before = k.rt.prompts_of(&old_sid).len();
    let cur_prompts_before = k.rt.prompts_of(&cur.id).len();
    k.core
        .session_message(&old_sid, "发给旧周期会话", false, &[], "me")
        .unwrap();
    assert_eq!(k.db().session(&old_sid).unwrap().unwrap().status, "ended");
    assert_eq!(k.rt.prompts_of(&old_sid).len(), old_prompts_before);
    assert_eq!(k.rt.prompts_of(&cur.id).len(), cur_prompts_before + 1);
    k.rt.end_turn(&k.core, &cur.id, "end_turn", None);

    // 2. continue_in_new_session, fork(as_session=true), and queued_send_now refuse stale cycle.
    assert!(k.core.continue_in_new_session(&old_sid, "me").is_err());
    assert!(k.core.fork(WS, &old_sid, 0, "分叉", true, "me").is_err());

    k.db()
        .session_patch(&old_sid, crate::patch![status: "idle"])
        .unwrap();
    k.db().queue_add(&old_sid, "旧排队", "me", &[]).unwrap();
    let qid = k.db().queued(&old_sid).unwrap().pop().unwrap().id;
    assert!(k.core.queued_send_now(&old_sid, &qid).is_err());
    k.db()
        .session_patch(&old_sid, crate::patch![status: "ended"])
        .unwrap();
    assert!(k.core.queued_send_now(&old_sid, &qid).is_err());
    assert_eq!(k.rt.prompts_of(&old_sid).len(), old_prompts_before);
    assert_eq!(k.db().session(&old_sid).unwrap().unwrap().status, "ended");

    // 3. send_to_session targeting old_sid reroutes to cur without waking old_sid.
    k.core
        .tx()
        .send_to_session(None, Some(&old_sid), "系统续发")
        .unwrap();
    assert_eq!(k.db().session(&old_sid).unwrap().unwrap().status, "ended");
    assert_eq!(k.rt.prompts_of(&cur.id).len(), cur_prompts_before + 2);
    k.rt.end_turn(&k.core, &cur.id, "end_turn", None);

    // 4. hand_over_from_offline ignores stale session, flush_held skips queued stale session,
    //    and not_continued ends stale session instead of reviving it.
    assert!(
        k.core
            .hand_over_from_offline(&old_sid, "offline-node", 10)
            .unwrap()
            .is_none()
    );
    k.core.tx().flush_held(&old_sid).unwrap();
    assert!(k.rt.prompts_of(&old_sid).is_empty());

    let orphan_c3 = k
        .db()
        .session_create(&NewSession {
            workspace_id: WS.into(),
            item_id: Some(id.clone()),
            cycle: 3,
            bot_id: Some("steve".into()),
            harness: "claude-code".into(),
            cwd: k.db().item(&id).unwrap().unwrap().cwd.unwrap_or_default(),
            title: "reverted".into(),
            token: steve_store::uid("tok"),
            model: None,
            reasoning_effort: steve_types::ReasoningEffort::Default,
        })
        .unwrap();
    k.db()
        .session_patch(&orphan_c3.id, crate::patch![status: "running"])
        .unwrap();
    // Reverse case (`s.cycle > item.cycle` e.g. after UndoReopen): must end, never leave idle.
    k.core.tx().not_continued(&orphan_c3).unwrap();
    assert_eq!(
        k.db().session(&orphan_c3.id).unwrap().unwrap().status,
        "ended"
    );
    assert!(k.core.continue_in_new_session(&orphan_c3.id, "me").is_err());
    k.core.tx().flush_held(&orphan_c3.id).unwrap();
    assert!(
        k.core
            .tx()
            .send_to_session(None, Some(&orphan_c3.id), "反方向旧会话")
            .is_ok()
    );
    assert_eq!(
        k.db().session(&orphan_c3.id).unwrap().unwrap().status,
        "ended"
    );

    // 5. Closing the item refuses send_to_session and drops stale decision recovery safely.
    k.finish(&id).unwrap();
    assert!(k.db().item(&id).unwrap().unwrap().is_closed());
    assert!(
        k.core
            .tx()
            .send_to_session(Some(&id), None, "已关事项不应唤醒")
            .is_err()
    );
}

#[test]
fn secondary_cycle_isolation_guards_quota_takeover_and_turn_end() {
    use crate::repo::WS;

    let k = Kit::new();
    let (id, old_sid) = reopened(&k);
    k.core
        .supplement(&id, "第二轮开始", crate::SupplementMode::Auto, &[], "me")
        .unwrap();
    let cur = k
        .core
        .tx()
        .active_session(&id)
        .unwrap()
        .expect("cycle 2 session");
    k.rt.end_turn(&k.core, &cur.id, "end_turn", None);

    // Simulate a leftover non-ended cycle-1 session (e.g. crash/race before end_and_release).
    k.db()
        .session_patch(&old_sid, crate::patch![status: "idle"])
        .unwrap();
    let old_prompts = k.rt.prompts_of(&old_sid).len();
    let cur_prompts = k.rt.prompts_of(&cur.id).len();

    // 1. quota_wake must ignore stale-cycle session even when non-ended and idle.
    let wake_at = crate::util::now() + 1_000;
    k.core
        .tx()
        .quota_wait(&id, &old_sid, wake_at, "429 rate limit")
        .unwrap();
    let woken = k.core.tx().quota_wake(wake_at + 1).unwrap();
    assert!(
        woken.is_empty(),
        "stale-cycle session must not wake: {woken:?}"
    );
    assert_eq!(k.rt.prompts_of(&old_sid).len(), old_prompts);

    // 2. takeover must ignore stale-cycle session without prompting or opening a card.
    let cards_before = open_cards(&k, &id);
    let card = k
        .core
        .tx()
        .takeover(
            &id,
            &old_sid,
            crate::takeover::Stop::Idle {
                why: "stale idle".into(),
            },
        )
        .unwrap();
    assert!(
        card.is_none(),
        "stale-cycle takeover must not open card: {card:?}"
    );
    assert_eq!(k.rt.prompts_of(&old_sid).len(), old_prompts);
    assert_eq!(k.rt.prompts_of(&cur.id).len(), cur_prompts);
    assert_eq!(open_cards(&k, &id), cards_before);

    // 3. Late turn_ended on stale-cycle session must not steal cycle-2 `forwarded` marker
    //    or create a stop/failure card on cycle 2.
    k.db()
        .store()
        .write(|w| {
            steve_store::thread::set_forwarded(w, &id, WS, "msg_c2", "0", crate::util::now())
        })
        .unwrap();
    k.rt.end_turn(&k.core, &old_sid, "end_turn", Some("stale error"));
    let still_forwarded = k
        .db()
        .store()
        .write(|w| steve_store::thread::take_forwarded(w, &id))
        .unwrap();
    assert_eq!(
        still_forwarded.as_ref().map(|(m, _)| m.as_str()),
        Some("msg_c2"),
        "stale-cycle turn_ended must not consume cycle-2 forwarded entry"
    );
    assert_eq!(open_cards(&k, &id), cards_before);
    assert_eq!(k.rt.prompts_of(&old_sid).len(), old_prompts);
}
