use serde_json::{Value, json};

use crate::repo::{Session, WS};
use crate::runtime::AgentRuntime;
use crate::testkit::Kit;
use crate::{Core, CoreConfig, ItemAction, patch};

#[test]
fn owner_finish_closes_paused_items_even_after_a_dropped_prerequisite_left_a_wait() {
    for stale_wait in [false, true] {
        let k = Kit::new();
        let (item, dep, session) = setup(&k);
        if stale_wait {
            wait(&k, &session, &[&dep], "automatic");
            k.core.item_action(&dep, ItemAction::Drop, "me").unwrap();
            k.db().dep_remove(&item, &dep).unwrap();
            assert_eq!(
                k.db()
                    .store()
                    .dependency_waits()
                    .get(&item)
                    .unwrap()
                    .unwrap()
                    .state,
                "waiting"
            );
        }
        k.core.item_action(&item, ItemAction::Pause, "me").unwrap();
        assert_eq!(k.item_label(&item), "pause");
        let before = k.core.tx().item(&item).unwrap();
        let finish = |core: &Core| {
            core.lifecycle_command(
                &item,
                "finish",
                before.cycle,
                before.cas_revision,
                None,
                None,
                None,
                "me",
            )
            .unwrap()
        };
        let closed = finish(&k.core);
        assert_eq!(closed.phase.as_str(), "closed");
        assert_eq!(closed.outcome.as_deref(), Some("completed"));
        assert_eq!(closed.acceptance.as_deref(), Some("owner"));
        assert!(
            k.db()
                .store()
                .dependency_waits()
                .get(&item)
                .unwrap()
                .is_none()
        );
        let reopened = k.reopened();
        reopened.lifecycle_tick().unwrap();
        assert_eq!(finish(&reopened).cas_revision, closed.cas_revision);
        assert_eq!(k.db().store().items().cycles(&item).unwrap().len(), 1);
    }
}

#[test]
fn creation_saves_prerequisites_before_admission_and_starts_once_after_restart() {
    let k = Kit::new();
    let first = k.item("run", "执行", None);
    let second = k.item("run", "执行", None);
    let attachment = crate::repo::FileRef {
        id: "fixture-file".into(),
        name: "input.txt".into(),
        mime: "text/plain".into(),
        size: 5,
    };
    let i = k
        .core
        .create_item(crate::CreateItem {
            ws: WS.into(),
            title: "dependent".into(),
            goal: "work after prerequisites".into(),
            bot: Some("dev".into()),
            deps: vec![first.clone(), second.clone()],
            opening: Some("original dispatch context".into()),
            files: vec![attachment.clone()],
            ..crate::CreateItem::test_me("", "", "")
        })
        .unwrap();
    assert_eq!(k.item_label(&i.id), "block");
    assert_eq!(k.db().deps_of(&i.id).unwrap().len(), 2);
    assert!(k.db().sessions_of_item(&i.id).unwrap().is_empty());
    assert!(k.open_kinds(&i.id).is_empty());
    assert!(k.rt.st().created.is_empty());
    assert!(!k.core.config().scratch.join(&i.id).exists());
    assert!(k.core.start_session(&i.id, None, None, &[]).is_err());
    let reopened = k.reopened();
    reopened.lifecycle_tick().unwrap();
    complete(&k, &first);
    reopened.lifecycle_tick().unwrap();
    assert!(k.db().sessions_of_item(&i.id).unwrap().is_empty());
    complete(&k, &second);
    // A crash between status admission and the first session insert still owes the initial
    // start, rather than a question to the owner or an untracked idle item.
    reopened.lifecycle_tick().unwrap();
    reopened.lifecycle_tick().unwrap();
    let sessions = k.db().sessions_of_item(&i.id).unwrap();
    assert_eq!(sessions.len(), 1);
    let prompts = k.rt.prompts_of(&sessions[0].id);
    assert_eq!(prompts.len(), 1);
    assert!(prompts[0].contains("original dispatch context"));
    assert!(prompts[0].contains("无需为核对进度读取其他事项或请求扩大读取范围"));
    assert!(
        k.rt.st()
            .files
            .iter()
            .any(|(sid, files)| sid == &sessions[0].id && files == &vec![attachment.clone()])
    );
    assert!(k.open_kinds(&i.id).is_empty());
}

#[test]
fn adding_a_prerequisite_to_a_running_item_blocks_questions_and_followups() {
    for asked_before_wait in [false, true] {
        let k = Kit::new();
        let (item, dep, s) = setup(&k);
        if asked_before_wait {
            k.core
                .tool_ask(&s, "Can I read the prerequisite?", &[])
                .unwrap();
        }
        let gate = k.rt.stop_gate.write().unwrap();
        k.core.add_dep(&item, &dep, "me").unwrap();
        assert_eq!(k.item_label(&item), "block");
        assert!(k.open_kinds(&item).is_empty());
        assert!(
            k.core
                .tool_ask(&s, "Can I expand access to the prerequisite?", &[])
                .is_err()
        );
        assert!(
            k.core
                .tool_request_approval(&s, "Restore prerequisite read scope", "Check progress")
                .is_err()
        );
        drop(gate);
        k.rt.end_turn(&k.core, &s.id, "cancelled", None);
        k.core.check_stalls().unwrap();
        assert!(k.open_kinds(&item).is_empty());
        assert_eq!(k.rt.prompts_of(&s.id).len(), 1);
        complete(&k, &dep);
        k.core.lifecycle_tick().unwrap();
        k.core.lifecycle_tick().unwrap();
        assert_eq!(k.rt.prompts_of(&s.id).len(), 2);
        assert_eq!(k.db().sessions_of_item(&item).unwrap().len(), 1);
    }
}

#[test]
fn creation_obeys_disabled_continuation_when_completion_calls_back_directly() {
    let k = Kit::with(|c| c.no_resume = true);
    let dep = k.item("run", "执行", None);
    let item = k
        .core
        .create_item(crate::CreateItem {
            ws: WS.into(),
            title: "blocked snapshot".into(),
            goal: "wait".into(),
            deps: vec![dep.clone()],
            ..crate::CreateItem::test_me("", "", "")
        })
        .unwrap();
    k.finish(&dep).unwrap();
    k.core.lifecycle_tick().unwrap();
    assert_eq!(k.item_label(&item.id), "block");
    assert!(k.db().sessions_of_item(&item.id).unwrap().is_empty());
    assert!(k.open_kinds(&item.id).is_empty());
}

#[test]
fn creation_rejects_an_invalid_prerequisite_batch_without_leaving_an_item_or_session() {
    let k = Kit::new();
    let valid = k.item("done", "收尾", None);
    steve_store::core_fixture::workspace(k.db().store(), "other", "Other", "OT", 0, 1);
    let foreign = k
        .db()
        .item_create(
            "other",
            &crate::repo::NewItem {
                title: "foreign".into(),
                goal: "private".into(),
                bot_id: "steve".into(),
                project_id: None,
                kind: None,
                phase: None,
                source: None,
                parent: None,
                tags: k.task_tags("other"),
                requested_by: Some("me".into()),
                title_fallback: false,
                origin: steve_types::ItemOrigin::Requested {
                    by: steve_types::RequestedBy::Member { id: "me".into() },
                },
            },
        )
        .unwrap();
    let before = k.db().items_all(WS).unwrap().len();
    for invalid in ["missing", foreign.id.as_str()] {
        assert!(
            k.core
                .create_item(crate::CreateItem {
                    ws: WS.into(),
                    title: "invalid".into(),
                    goal: "invalid prerequisites".into(),
                    deps: vec![valid.clone(), invalid.into()],
                    ..crate::CreateItem::test_me("", "", "")
                })
                .is_err()
        );
        assert_eq!(k.db().items_all(WS).unwrap().len(), before);
        assert!(k.rt.st().created.is_empty());
    }
}

#[test]
fn creation_waits_for_success_and_respects_notify_and_proposal_decisions() {
    let k = Kit::new();
    let dep = k.item("drop", "收尾", None);
    let make = |propose| {
        k.core
            .create_item(crate::CreateItem {
                ws: WS.into(),
                title: "dependent".into(),
                goal: "wait for success".into(),
                bot: Some("dev".into()),
                deps: vec![dep.clone()],
                propose,
                ..crate::CreateItem::test_me("", "", "")
            })
            .unwrap()
    };
    let automatic = make(false);
    let proposal = make(true);
    k.core.lifecycle_tick().unwrap();
    assert_eq!(k.item_label(&automatic.id), "block");
    assert!(k.db().sessions_of_item(&automatic.id).unwrap().is_empty());
    assert!(k.db().sessions_of_item(&proposal.id).unwrap().is_empty());
    k.db()
        .settings_set(
            WS,
            json!({"depsAfter":"提醒我开始"}).as_object().unwrap(),
            "me",
        )
        .unwrap();
    complete(&k, &dep);
    k.core.lifecycle_tick().unwrap();
    k.core.lifecycle_tick().unwrap();
    assert_eq!(k.open_kinds(&automatic.id), ["propose"]);
    assert_eq!(k.open_kinds(&proposal.id), ["propose"]);
    assert!(k.rt.st().created.is_empty());
    let d = k
        .db()
        .decisions_of_item(&automatic.id)
        .unwrap()
        .into_iter()
        .find(|d| d.status == steve_types::DecisionStatus::Open)
        .unwrap();
    k.core.resolve(&d.id, "yes", "", "me").unwrap();
    assert_eq!(k.db().sessions_of_item(&automatic.id).unwrap().len(), 1);
}

fn setup(k: &Kit) -> (String, String, Session) {
    let item = k.item("run", "执行", None);
    let dep = k.item("run", "执行", None);
    let sid = k.session(&item, "idle");
    let session = k.db().session(&sid).unwrap().unwrap();
    k.rt.prompt(&sid, "开始", "steve", &[]).unwrap();
    (item, dep, session)
}

fn wait(k: &Kit, s: &Session, deps: &[&str], resume: &str) -> Value {
    k.core
        .tool_item_dependencies(
            s,
            json!({
                "action":"wait","deps":deps,"reason":"等待隔离执行就绪","resume":resume
            }),
        )
        .unwrap()
}

fn complete(k: &Kit, id: &str) {
    steve_store::core_fixture::item(
        k.db().store(),
        &id,
        steve_store::core_fixture::ItemState::Closed {
            outcome: "completed",
        },
    );
}

#[test]
fn item_page_registers_the_existing_dependency_without_running_a_turn() {
    let k = Kit::new();
    let (item, dep, s) = setup(&k);
    k.rt.end_turn(&k.core, &s.id, "end_turn", None);
    k.core.add_dep(&item, &dep, "me").unwrap();
    let initial = k.core.dependency_get(&item).unwrap();
    assert_eq!(initial["waiting"], true);
    assert_eq!(initial["resume_source"], "workspace");
    assert_eq!(initial["resume_mode"], "automatic");
    let cycle = initial["cycle"].as_i64().unwrap();
    let before = k.rt.prompts_of(&s.id);
    assert!(
        k.core
            .dependency_wait(&item, cycle + 1, "automatic", "isolation")
            .is_err()
    );
    assert!(
        k.db()
            .store()
            .dependency_waits()
            .get(&item)
            .unwrap()
            .is_some_and(|wait| wait.session_id.is_none())
    );
    let view = k
        .core
        .dependency_wait(&item, cycle, "automatic", "isolation")
        .unwrap();
    assert_eq!(view["waiting"], true);
    assert_eq!(view["resume_source"], "item");
    assert_eq!(view["resume_override"], "automatic");
    let saved = k
        .db()
        .store()
        .dependency_waits()
        .get(&item)
        .unwrap()
        .unwrap();
    assert_eq!(saved.session_id.as_deref(), Some(s.id.as_str()));
    assert_eq!(saved.reason, "isolation");
    assert_eq!(k.db().deps_of(&item).unwrap(), [dep.clone()]);
    assert_eq!(k.rt.prompts_of(&s.id), before);
    k.core
        .dependency_wait(&item, cycle, "automatic", "isolation")
        .unwrap();
    assert_eq!(
        k.core.dependency_get(&item).unwrap()["wait_state"],
        "waiting"
    );
    assert!(k.db().queued(&s.id).unwrap().is_empty());
    complete(&k, &dep);
    k.core.lifecycle_tick().unwrap();
    k.core.lifecycle_tick().unwrap();
    assert_eq!(
        k.core.dependency_get(&item).unwrap()["wait_state"],
        "started"
    );
    assert_eq!(k.rt.prompts_of(&s.id).len(), before.len() + 1);
    assert!(
        k.rt.prompts_of(&s.id)
            .last()
            .unwrap()
            .contains("无需为核对进度读取其他事项或请求扩大读取范围")
    );
}

#[test]
fn busy_turn_yields_to_block_without_watchdog_or_early_delivery() {
    let k = Kit::new();
    let (item, dep, s) = setup(&k);
    k.db()
        .store()
        .diagnostics()
        .capture(WS, &item, "test", None)
        .unwrap();
    k.decision(&item, Some(&s.id), "ask", "question", &["a"]);
    let view = wait(&k, &s, &[&dep], "automatic");
    assert_eq!(view["waiting"], true);
    assert_eq!(view["active_turn"], true);
    assert_eq!(view["end_turn"], true);
    assert_eq!(view["resume_source"], "item");
    assert_eq!(view["open_dependencies"], json!([dep]));
    assert!(k.open_kinds(&item).is_empty());
    assert!(
        k.core
            .tool_ask(
                &s,
                "Can I expand access to check prerequisite progress?",
                &[]
            )
            .is_err()
    );
    assert!(k.open_kinds(&item).is_empty());
    assert!(k.core.tool_deliver(&s, "不能提前", &[], &[], &[]).is_err());
    assert!(
        k.core
            .tool_publish(&s, "steve/example", "不能提前发布")
            .unwrap_err()
            .to_string()
            .contains("不能请求发布")
    );
    assert!(
        steve_store::core_fixture::try_item(
            k.db().store(),
            &item,
            steve_store::core_fixture::ItemState::Closed {
                outcome: "completed"
            }
        )
        .is_err()
    );
    k.rt.end_turn(&k.core, &s.id, "end_turn", None);
    k.core.check_stalls().unwrap();
    assert_eq!(k.item_label(&item), "block");
    assert!(k.open_kinds(&item).is_empty());
    assert_eq!(k.rt.prompts_of(&s.id).len(), 1);
    assert!(k.rt.prompt(&s.id, "抢跑", "steve", &[]).is_err());
    // Read-only diagnosis must explain this real wait without prompting, settling or
    // manufacturing another card. Reuse this scenario instead of duplicating its setup.
    let before = (
        k.item_label(&item),
        k.timeline_texts(&item),
        k.rt.prompts_of(&s.id),
    );
    let snapshot = k.core.diagnostic_snapshot(&item).unwrap();
    assert_eq!(snapshot["dependencies"]["resume_mode"], "automatic");
    assert_eq!(snapshot["dependencies"]["open_dependencies"], json!([dep]));
    let until = std::time::Instant::now() + std::time::Duration::from_secs(3);
    loop {
        let events = k
            .db()
            .store()
            .diagnostics()
            .events(
                WS,
                &item,
                steve_store::diagnostics::Filter {
                    reason_code: Some("dependency_wait".into()),
                    ..Default::default()
                },
            )
            .unwrap();
        if !events["events"].as_array().unwrap().is_empty() {
            break;
        }
        assert!(
            std::time::Instant::now() < until,
            "missing persisted wait evidence: {events}"
        );
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    assert_eq!(
        (
            k.item_label(&item),
            k.timeline_texts(&item),
            k.rt.prompts_of(&s.id)
        ),
        before
    );
}

#[test]
fn automatic_override_resumes_exactly_once_after_active_turn_even_if_deps_already_done() {
    let k = Kit::new();
    let (item, dep, s) = setup(&k);
    k.db()
        .settings_set(
            WS,
            json!({"depsAfter":"提醒我开始"}).as_object().unwrap(),
            "me",
        )
        .unwrap();
    complete(&k, &dep);
    wait(&k, &s, &[&dep], "automatic");
    assert!(
        steve_store::core_fixture::try_item(
            k.db().store(),
            &item,
            steve_store::core_fixture::ItemState::Closed {
                outcome: "completed"
            }
        )
        .is_err(),
        "a completed prerequisite cannot close the parent before the registered wait has been consumed"
    );
    k.core.lifecycle_tick().unwrap();
    assert_eq!(k.rt.prompts_of(&s.id).len(), 1);
    let notes = k.timeline_texts(&item).len();
    wait(&k, &s, &[&dep], "automatic");
    assert_eq!(
        k.timeline_texts(&item).len(),
        notes,
        "repeated registration is idempotent"
    );
    k.rt.end_turn(&k.core, &s.id, "end_turn", None);
    assert_eq!(k.item_label(&item), "run");
    assert_eq!(k.rt.prompts_of(&s.id).len(), 2);
    assert!(k.rt.prompts_of(&s.id)[1].contains("不要重复"));
    k.core.lifecycle_tick().unwrap();
    let retry = wait(&k, &s, &[&dep], "automatic");
    assert_eq!(retry["wait_state"], "started");
    assert_eq!(retry["end_turn"], false);
    assert_eq!(k.rt.prompts_of(&s.id).len(), 2);
    assert_eq!(
        k.db().setting(WS, "depsAfter", "").unwrap(),
        "提醒我开始",
        "item override never alters workspace policy"
    );
}

#[test]
fn bot_membership_allows_wait_and_resume_across_home_workspaces_and_revocation_stops_it() {
    for revoke in [false, true] {
        let k = Kit::new();
        let (item, dep, s) = setup(&k);
        steve_store::core_fixture::workspace(k.db().store(), "other", "Other", "OT", 0, 1);
        k.db()
            .store()
            .bots()
            .seed(
                "shared",
                false,
                &steve_store::NewBot {
                    name: "Shared worker".into(),
                    harness: "test-adapter".into(),
                    ..Default::default()
                },
                "other",
            )
            .unwrap();
        k.db()
            .store()
            .bots()
            .set_workspaces("shared", &["other".into(), WS.into()])
            .unwrap();
        k.db().item_patch(&item, patch![bot_id:"shared"]).unwrap();
        steve_store::core_fixture::session(
            k.db().store(),
            &s.id,
            steve_store::core_fixture::SessionState::Bot(Some("shared")),
        );
        let s = k.db().session(&s.id).unwrap().unwrap();
        assert_eq!(wait(&k, &s, &[&dep], "automatic")["waiting"], true);
        if revoke {
            k.db()
                .store()
                .bots()
                .set_workspaces("shared", &["other".into()])
                .unwrap();
        }
        complete(&k, &dep);
        k.rt.end_turn(&k.core, &s.id, "end_turn", None);
        k.core.lifecycle_tick().unwrap();
        assert_eq!(k.rt.prompts_of(&s.id).len(), if revoke { 1 } else { 2 });
        assert_eq!(k.item_label(&item), if revoke { "wait" } else { "run" });
        assert_eq!(
            k.db()
                .store()
                .dependency_waits()
                .get(&item)
                .unwrap()
                .unwrap()
                .state,
            if revoke { "notified" } else { "started" }
        );
    }
}

#[test]
fn notify_and_workspace_modes_prompt_once_and_user_can_start() {
    for mode in ["notify", "workspace"] {
        let k = Kit::new();
        let (item, dep, s) = setup(&k);
        if mode == "workspace" {
            k.db()
                .settings_set(
                    WS,
                    json!({"depsAfter":"提醒我开始"}).as_object().unwrap(),
                    "me",
                )
                .unwrap();
        }
        wait(&k, &s, &[&dep], mode);
        k.rt.end_turn(&k.core, &s.id, "end_turn", None);
        complete(&k, &dep);
        k.core.lifecycle_tick().unwrap();
        k.core.lifecycle_tick().unwrap();
        assert_eq!(k.item_label(&item), "wait");
        assert_eq!(k.open_kinds(&item), vec!["propose"]);
        assert_eq!(k.rt.prompts_of(&s.id).len(), 1);
        let d = k
            .db()
            .decisions_of_item(&item)
            .unwrap()
            .into_iter()
            .find(|d| d.status == steve_types::DecisionStatus::Open)
            .unwrap();
        k.core.resolve(&d.id, "yes", "", "me").unwrap();
        assert_eq!(k.item_label(&item), "run");
        assert!(k.rt.prompts_of(&s.id).len() > 1);
    }
}

#[test]
fn invalid_batch_missing_self_cross_workspace_and_cycle_leave_no_partial_changes() {
    for invalid in ["missing", "self", "workspace", "cycle"] {
        let k = Kit::new();
        let (item, dep, s) = setup(&k);
        let other = k.item("run", "执行", None);
        let bad = match invalid {
            "missing" => "missing-item".into(),
            "self" => item.clone(),
            "workspace" => {
                steve_store::core_fixture::item(
                    k.db().store(),
                    &other,
                    steve_store::core_fixture::ItemState::Workspace("other-workspace"),
                );
                other.clone()
            }
            "cycle" => {
                k.db().dep_add(&other, &item).unwrap();
                other.clone()
            }
            _ => unreachable!(),
        };
        assert!(
            k.core
                .tool_item_dependencies(
                    &s,
                    json!({"action":"wait","deps":[dep,bad],"reason":"bad"})
                )
                .is_err()
        );
        assert!(k.db().deps_of(&item).unwrap().is_empty());
        assert!(
            k.db()
                .store()
                .dependency_waits()
                .get(&item)
                .unwrap()
                .is_none()
        );
        assert_eq!(k.item_label(&item), "run");
    }
}

#[test]
fn retained_dependencies_and_old_sessions_cannot_be_rewritten_by_stale_tokens() {
    let k = Kit::new();
    let (item, dep, s) = setup(&k);
    let old = k.item("run", "执行", None);
    k.db().dep_add(&item, &old).unwrap();
    wait(&k, &s, &[&dep], "automatic");
    assert_eq!(k.db().deps_of(&item).unwrap().len(), 2);
    let newer = k.session(&item, "idle");
    assert!(
        k.core
            .tool_item_dependencies(&s, json!({"action":"get"}))
            .is_err()
    );
    let current = k.db().session(&newer).unwrap().unwrap();
    steve_store::core_fixture::session(
        k.db().store(),
        &newer,
        steve_store::core_fixture::SessionState::Readonly,
    );
    assert!(
        k.core
            .tool_item_dependencies(&current, json!({"action":"get"}))
            .is_err()
    );
}

#[test]
fn owner_bot_and_session_authority_are_rechecked_in_database() {
    for mutate in [
        "bot",
        "workspace",
        "disabled",
        "membership",
        "deleted",
        "source",
        "device",
        "ended",
    ] {
        let k = Kit::new();
        let (item, dep, s) = setup(&k);
        match mutate {
            "bot" => {
                k.db().item_patch(&item, patch![bot_id:"steve"]).unwrap();
            }
            "workspace" => {
                steve_store::core_fixture::session(
                    k.db().store(),
                    &s.id,
                    steve_store::core_fixture::SessionState::Workspace("other"),
                );
            }
            "disabled" => {
                steve_store::core_fixture::bot_enabled(k.db().store(), "dev", false);
            }
            "membership" => {
                steve_store::core_fixture::unbind_bot(k.db().store(), "dev");
            }
            "deleted" => {
                steve_store::core_fixture::bot_deleted(k.db().store(), "dev");
            }
            "source" => {
                steve_store::core_fixture::session(
                    k.db().store(),
                    &s.id,
                    steve_store::core_fixture::SessionState::Source("import"),
                );
            }
            "device" => {
                steve_store::core_fixture::session(
                    k.db().store(),
                    &s.id,
                    steve_store::core_fixture::SessionState::Device("other"),
                );
            }
            "ended" => {
                k.db().session_patch(&s.id, patch![status:"ended"]).unwrap();
            }
            _ => unreachable!(),
        }
        assert!(
            k.core
                .tool_item_dependencies(&s, json!({"action":"wait","deps":[dep],"reason":"bad"}))
                .is_err(),
            "{mutate}"
        );
        assert!(k.db().deps_of(&item).unwrap().is_empty());
    }
}

#[test]
fn interrupted_wait_recovers_durably_without_losing_or_duplicating_wakeup() {
    let k = Kit::new();
    let (item, dep, s) = setup(&k);
    wait(&k, &s, &[&dep], "automatic");
    // Rebuild the Core: no in-memory markers survive. Runtime recovery finds the saved session.
    k.rt.st().turning.clear();
    k.rt.st().attempts.clear();
    let mut cfg = CoreConfig::for_home(k.home());
    cfg.disk.floor = 0;
    cfg.disk.low = 0;
    let reopened =
        steve_store::Store::open(k.db().store().path(), steve_store::NoPublisher).unwrap();
    let core = Core::new(
        crate::repo::Db::new(reopened),
        k.rt.clone(),
        k.gw.clone(),
        cfg,
    );
    core.recover().unwrap();
    core.ready();
    assert_eq!(k.item_label(&item), "block");
    assert_eq!(k.rt.prompts_of(&s.id).len(), 1);
    assert!(k.open_kinds(&item).is_empty());
    complete(&k, &dep);
    core.lifecycle_tick().unwrap();
    assert_eq!(k.rt.prompts_of(&s.id).len(), 2);
    core.lifecycle_tick().unwrap();
    assert_eq!(k.rt.prompts_of(&s.id).len(), 2);
    assert_eq!(
        core.tool_item_dependencies(&s, json!({"action":"get"}))
            .unwrap()["wait_state"],
        "started"
    );
}

#[test]
fn wakeup_queue_survives_a_restart_after_transaction_before_runtime_flush() {
    let k = Kit::new();
    let (item, dep, s) = setup(&k);
    wait(&k, &s, &[&dep], "automatic");
    k.rt.end_turn(&k.core, &s.id, "end_turn", None);
    complete(&k, &dep);
    k.rt.st().flush_stuck = true;
    k.core.lifecycle_tick().unwrap();
    assert_eq!(k.item_label(&item), "run");
    assert_eq!(k.db().queued(&s.id).unwrap().len(), 1);
    k.core.lifecycle_tick().unwrap();
    assert_eq!(k.db().queued(&s.id).unwrap().len(), 1);
    k.rt.st().flush_stuck = false;
    k.core.recover().unwrap();
    k.core.ready();
    assert_eq!(k.rt.prompts_of(&s.id).len(), 2);
    assert!(k.db().queued(&s.id).unwrap().is_empty());
}

#[test]
fn previous_cycle_wait_does_not_override_a_new_cycle() {
    let k = Kit::new();
    let (item, dep, s) = setup(&k);
    wait(&k, &s, &[&dep], "notify");
    // A new cycle has separate state. Real lifecycle coverage owns the reopen/stop handshake.
    steve_store::core_fixture::item(
        k.db().store(),
        &item,
        steve_store::core_fixture::ItemState::RunningNextCycle,
    );
    let v = k
        .core
        .tool_item_dependencies(&s, json!({"action":"get"}))
        .unwrap();
    assert_eq!(v["resume_source"], "workspace");
    assert_eq!(v["waiting"], false);
}

#[test]
fn reopened_prerequisite_can_be_waited_on_again_with_the_same_request() {
    let k = Kit::new();
    let (item, dep, s) = setup(&k);
    complete(&k, &dep);
    wait(&k, &s, &[&dep], "automatic");
    k.rt.end_turn(&k.core, &s.id, "end_turn", None);
    assert_eq!(k.item_label(&item), "run");
    steve_store::core_fixture::item(
        k.db().store(),
        &dep,
        steve_store::core_fixture::ItemState::ResumeCycle,
    );
    let v = wait(&k, &s, &[&dep], "automatic");
    assert_eq!(v["waiting"], true);
    assert_eq!(v["waiting"], true);
    k.rt.end_turn(&k.core, &s.id, "end_turn", None);
    assert_eq!(k.rt.prompts_of(&s.id).len(), 2);
    complete(&k, &dep);
    k.core.lifecycle_tick().unwrap();
    assert_eq!(k.rt.prompts_of(&s.id).len(), 3);
}

#[test]
fn revocation_during_wait_never_starts_execution_and_fallback_is_explicit() {
    for revoke in ["disabled", "member", "ended"] {
        let k = Kit::new();
        let (item, dep, s) = setup(&k);
        wait(&k, &s, &[&dep], "automatic");
        k.rt.end_turn(&k.core, &s.id, "end_turn", None);
        match revoke {
            "disabled" => {
                steve_store::core_fixture::bot_enabled(k.db().store(), "dev", false);
            }
            "member" => {
                steve_store::core_fixture::unbind_bot(k.db().store(), "dev");
            }
            "ended" => {
                k.db().session_patch(&s.id, patch![status:"ended"]).unwrap();
            }
            _ => unreachable!(),
        }
        complete(&k, &dep);
        k.core.lifecycle_tick().unwrap();
        assert_eq!(k.item_label(&item), "wait");
        assert_eq!(k.rt.prompts_of(&s.id).len(), 1);
        let view = k.core.tx().dependency_view(&item).unwrap();
        assert_eq!(view["resume_mode"], "notify");
        assert_eq!(view["resume_override"], "automatic");
        assert_eq!(view["resume_source"], "fallback");
        assert_eq!(
            view["resume_fallback_reason"],
            "本次等待已转为提醒开始，请查看待处理卡片"
        );
        let en_view = steve_i18n::with(steve_i18n::EN, || {
            k.core.tx().dependency_view(&item).unwrap()
        });
        assert_eq!(
            en_view["resume_fallback_reason"],
            "This wait now reminds you to start instead; see the card in your inbox"
        );
    }
}

#[test]
fn dependency_wait_blockers_and_errors_localize_in_zh_and_en() {
    let k = Kit::with(|c| c.no_resume = true);
    let item = k.item("run", "执行", None);
    let sid = k.session(&item, "idle");
    let s = k.db().session(&sid).unwrap().unwrap();

    // Without prerequisites: register_blocker + resume_blocker localize cleanly.
    let zh = k
        .core
        .tool_item_dependencies(&s, json!({"action":"get"}))
        .unwrap();
    assert_eq!(zh["register_blocker"], "请先添加前置事项");
    assert_eq!(zh["resume_blocker"], "实例已禁用自动续跑");
    let en = steve_i18n::with(steve_i18n::EN, || {
        k.core
            .tool_item_dependencies(&s, json!({"action":"get"}))
            .unwrap()
    });
    assert_eq!(en["register_blocker"], "Add a prerequisite first");
    assert_eq!(
        en["resume_blocker"],
        "This instance has automatic resume turned off"
    );

    // With open approval/acceptance decision: wait command refuses with localized copy.
    let dep = k.item("run", "执行", None);
    k.core
        .tool_request_approval(&s, "批准发布", "需要确认")
        .unwrap();
    let err_zh = k
        .core
        .tool_item_dependencies(
            &s,
            json!({"action":"wait", "deps":[dep.clone()], "reason":"等发布"}),
        )
        .unwrap_err();
    assert_eq!(
        err_zh.to_string(),
        "事项还有验收或授权待处理，不能改为前置等待"
    );
    let err_en = steve_i18n::with(steve_i18n::EN, || {
        k.core
            .tool_item_dependencies(
                &s,
                json!({"action":"wait", "deps":[dep], "reason":"wait release"}),
            )
            .unwrap_err()
    });
    assert_eq!(
        err_en.to_string(),
        "The item still has open decisions to resolve before it can wait on prerequisites"
    );
}

#[test]
fn pause_then_resume_consumes_wait_only_when_prerequisites_are_complete() {
    for completed in [false, true] {
        let k = Kit::new();
        let (item, dep, s) = setup(&k);
        wait(&k, &s, &[&dep], "automatic");
        k.rt.end_turn(&k.core, &s.id, "end_turn", None);
        k.core.item_action(&item, ItemAction::Pause, "me").unwrap();
        if completed {
            complete(&k, &dep);
        }
        k.core.lifecycle_tick().unwrap();
        assert_eq!(k.item_label(&item), "pause");
        assert_eq!(k.rt.prompts_of(&s.id).len(), 1);
        k.core.item_action(&item, ItemAction::Resume, "me").unwrap();
        assert_eq!(k.item_label(&item), if completed { "run" } else { "block" });
        assert_eq!(k.rt.prompts_of(&s.id).len(), if completed { 2 } else { 1 });
        if completed {
            k.core.tool_deliver(&s, "已完成", &[], &[], &[]).unwrap();
        }
    }
}

#[test]
fn ordinary_dependency_added_after_wakeup_rearms_the_saved_policy() {
    for mode in ["automatic", "notify"] {
        let k = Kit::new();
        let (item, dep, s) = setup(&k);
        complete(&k, &dep);
        wait(&k, &s, &[&dep], mode);
        k.rt.end_turn(&k.core, &s.id, "end_turn", None);
        let next = k.item("run", "执行", None);
        k.core.add_dep(&item, &next, "me").unwrap();
        assert_eq!(k.item_label(&item), "block");
        assert!(k.open_kinds(&item).is_empty());
        assert!(k.core.tx().dependency_waiting(&item).unwrap());
        if mode == "automatic" {
            k.rt.end_turn(&k.core, &s.id, "end_turn", None);
        }
        complete(&k, &next);
        k.core.lifecycle_tick().unwrap();
        if mode == "automatic" {
            assert_eq!(k.item_label(&item), "run");
            assert_eq!(k.rt.prompts_of(&s.id).len(), 3);
        } else {
            assert_eq!(k.item_label(&item), "wait");
            assert_eq!(k.open_kinds(&item), vec!["propose"]);
            assert_eq!(k.rt.prompts_of(&s.id).len(), 1);
        }
    }
}

#[test]
fn relation_crud_atomicity_rollback_task_guard_and_noop_remove() {
    use steve_types::{ItemRelationDirection, ItemRelationKind};

    let k = Kit::new();
    let a = k.item("run", "事项 A", None);
    let b = k.item("run", "事项 B", None);
    let c = k.item("run", "事项 C", None);
    let chat_item = k
        .db()
        .store()
        .items()
        .create(
            WS,
            &steve_store::NewItem {
                title: "Chat".into(),
                goal: "chat".into(),
                bot_id: "dev".into(),
                project_id: None,
                kind: Some("chat".into()),
                phase: None,
                source: None,
                parent: None,
                tags: Vec::new(),
                requested_by: Some("me".into()),
                title_fallback: false,
                origin: steve_types::ItemOrigin::Requested {
                    by: steve_types::RequestedBy::Member { id: "me".into() },
                },
            },
        )
        .unwrap()
        .unwrap()
        .id;

    // Non-task item is rejected with 404.
    assert!(matches!(
        k.core.add_item_relation(
            WS,
            &a,
            &chat_item,
            ItemRelationKind::Relates,
            "",
            "manual",
            "me",
            None,
        ),
        Err(crate::CoreError::Status(404, _))
    ));
    assert!(matches!(
        k.core.item_relations(WS, &chat_item),
        Err(crate::CoreError::Status(404, _))
    ));

    // Removing non-existent blocks/relates writes zero timeline entries.
    let tl_before = k.timeline_texts(&a).len();
    k.core
        .remove_item_relation(
            WS,
            &a,
            &b,
            ItemRelationKind::Blocks,
            ItemRelationDirection::Outgoing,
            "me",
        )
        .unwrap();
    assert_eq!(k.timeline_texts(&a).len(), tl_before);

    // Retype missing edge -> 404; cycle -> CoreError::DepCycle preserving old relates edge.
    assert!(matches!(
        k.core.retype_item_relation(
            WS,
            &a,
            &b,
            ItemRelationKind::From,
            ItemRelationKind::Blocks,
            ItemRelationDirection::Outgoing,
            None,
            "me",
        ),
        Err(crate::CoreError::Status(404, _))
    ));
    k.core
        .add_item_relation(
            WS,
            &a,
            &b,
            ItemRelationKind::Blocks,
            "ab",
            "manual",
            "me",
            None,
        )
        .unwrap();
    k.core
        .add_item_relation(
            WS,
            &b,
            &c,
            ItemRelationKind::Blocks,
            "bc",
            "manual",
            "me",
            None,
        )
        .unwrap();
    k.core
        .add_item_relation(
            WS,
            &c,
            &a,
            ItemRelationKind::Relates,
            "ca",
            "manual",
            "me",
            None,
        )
        .unwrap();
    assert!(matches!(
        k.core.retype_item_relation(
            WS,
            &c,
            &a,
            ItemRelationKind::Relates,
            ItemRelationKind::Blocks,
            ItemRelationDirection::Outgoing,
            None,
            "me",
        ),
        Err(crate::CoreError::DepCycle)
    ));
    assert!(
        k.core
            .item_relations(WS, &c)
            .unwrap()
            .iter()
            .any(|r| r.item_id.as_str() == a && r.kind == ItemRelationKind::Relates)
    );
}

#[test]
fn relations_self_remove_forbidden_localized_retype_timeline_order_and_reason_clear() {
    use steve_types::{ItemRelationDirection, ItemRelationKind};

    let k = Kit::new();
    let prereq = k.item("run", "未完成前置", None);
    let dep = k
        .core
        .create_item(crate::CreateItem {
            ws: WS.into(),
            title: "被阻塞事项".into(),
            goal: "等待前置完成".into(),
            bot: Some("dev".into()),
            deps: vec![prereq.clone()],
            ..crate::CreateItem::test_me("", "", "")
        })
        .unwrap()
        .id;

    // 1. Cycle-reopen self-`From` link cannot be deleted through `remove_item_relation` (400).
    k.core
        .add_item_relation(
            WS,
            &dep,
            &dep,
            ItemRelationKind::From,
            "cycle reopen",
            "structured",
            "me",
            Some(json!({"prev_cycle": 1, "new_cycle": 2})),
        )
        .unwrap();
    for kind in [
        ItemRelationKind::From,
        ItemRelationKind::Relates,
        ItemRelationKind::Blocks,
    ] {
        assert!(matches!(
            k.core.remove_item_relation(
                WS,
                &dep,
                &dep,
                kind,
                ItemRelationDirection::Outgoing,
                "me",
            ),
            Err(crate::CoreError::Status(400, _))
        ));
    }
    assert!(
        k.core
            .item_relations(WS, &dep)
            .unwrap()
            .iter()
            .any(|r| r.item_id.as_str() == dep && r.kind == ItemRelationKind::From),
        "self-reopen origin link must stay intact after rejected DELETE"
    );

    // 2. Retype `blocks -> relates` records localized Chinese text (no raw "relates")
    //    strictly BEFORE the automatic unblock timeline entry.
    steve_i18n::with(steve_i18n::ZH_CN, || {
        k.core
            .retype_item_relation(
                WS,
                &dep,
                &prereq,
                ItemRelationKind::Blocks,
                ItemRelationKind::Relates,
                ItemRelationDirection::Outgoing,
                Some("改为参考"),
                "me",
            )
            .unwrap();
    });
    let lines = k.timeline_texts(&dep);
    let retype_idx = lines
        .iter()
        .position(|t| t.contains(&prereq) && t.contains("相关事项"))
        .unwrap_or_else(|| panic!("expected localized relates timeline entry, got: {lines:?}"));
    assert!(
        !lines[retype_idx].contains("relates"),
        "raw enum must not appear in zh-CN timeline: {}",
        lines[retype_idx]
    );
    let unblock_idx = lines
        .iter()
        .position(|t| t.contains("前置事项都已完成"))
        .unwrap_or_else(|| panic!("expected unblock timeline entry, got: {lines:?}"));
    assert!(
        retype_idx < unblock_idx,
        "retype entry ({retype_idx}) must precede unblock entry ({unblock_idx}): {lines:?}"
    );

    // 3. Same-kind retype with `Some("")` clears reason once, then becomes Noop (0 extra timeline lines).
    let before_clear = k.timeline_texts(&dep).len();
    steve_i18n::with(steve_i18n::EN, || {
        k.core
            .retype_item_relation(
                WS,
                &dep,
                &prereq,
                ItemRelationKind::Relates,
                ItemRelationKind::Relates,
                ItemRelationDirection::Outgoing,
                Some(""),
                "me",
            )
            .unwrap();
    });
    let after_clear = k.timeline_texts(&dep);
    assert_eq!(after_clear.len(), before_clear + 1);
    assert!(
        after_clear.last().unwrap().contains("to related item"),
        "expected English localized retype entry, got: {:?}",
        after_clear.last()
    );
    let rel = k
        .core
        .item_relations(WS, &dep)
        .unwrap()
        .into_iter()
        .find(|r| r.item_id.as_str() == prereq && r.kind == ItemRelationKind::Relates)
        .unwrap();
    assert_eq!(rel.reason, None);

    k.core
        .retype_item_relation(
            WS,
            &dep,
            &prereq,
            ItemRelationKind::Relates,
            ItemRelationKind::Relates,
            ItemRelationDirection::Outgoing,
            Some(""),
            "me",
        )
        .unwrap();
    assert_eq!(
        k.timeline_texts(&dep).len(),
        after_clear.len(),
        "repeated empty-reason clear must be Noop with no duplicate timeline entry"
    );

    // 4. Verify `retyped_from` and `retyped_blocks` localized entries contain no raw enum in zh-CN.
    steve_i18n::with(steve_i18n::ZH_CN, || {
        k.core
            .retype_item_relation(
                WS,
                &dep,
                &prereq,
                ItemRelationKind::Relates,
                ItemRelationKind::From,
                ItemRelationDirection::Outgoing,
                None,
                "me",
            )
            .unwrap();
        k.core
            .retype_item_relation(
                WS,
                &dep,
                &prereq,
                ItemRelationKind::From,
                ItemRelationKind::Blocks,
                ItemRelationDirection::Outgoing,
                None,
                "me",
            )
            .unwrap();
    });
    let tail = k.timeline_texts(&dep);
    assert!(
        tail.iter()
            .any(|t| t.contains("调整为来源") && !t.contains("from"))
    );
    assert!(
        tail.iter()
            .any(|t| t.contains("调整为前置依赖") && !t.contains("blocks"))
    );
}
