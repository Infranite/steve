//! Unit tests for item-less foreground conversation scope sessions (#1267 r2).

use steve_store::NewBot;
use steve_types::{
    CommandBoundary, CommandToolScope, CommandToolTier, ConversationScopeRef, Level,
};

use crate::repo::WS;
use crate::testkit::Kit;
use crate::{CoreError, ScopeSessionStart};

fn sample_tool_scope(ws: &str, scope_space: &str) -> CommandToolScope {
    CommandToolScope {
        tier: CommandToolTier::FullReadOnly,
        boundary: CommandBoundary::Private,
        space_disclosure: Level::Public,
        ws: ws.into(),
        space_id: scope_space.into(),
        connection_id: "conn_scope".into(),
        user_id: "me".into(),
        owner_only: true,
        has_cal_read: true,
        external_or_unknown: false,
    }
}

fn sample_req(ws: &str, scope_hash: String, bot: Option<String>) -> ScopeSessionStart {
    ScopeSessionStart {
        ws: ws.into(),
        scope_hash,
        generation: 0,
        title: "IM scope test".into(),
        opening: Some("hello scope".into()),
        cwd: String::new(),
        bot,
        system_context: None,
        tool_scope: Some(sample_tool_scope(ws, "spc_1")),
        actor: "owner_1".into(),
    }
}

#[test]
fn start_scope_session_rejects_disabled_and_cross_workspace_bots() {
    let k = Kit::new();
    let scope_hash = ConversationScopeRef::im_dm(WS, "spc_1")
        .scope_hash()
        .unwrap();
    let disabled = k
        .db()
        .store()
        .bots()
        .create(
            WS,
            &NewBot {
                name: "Disabled".into(),
                harness: "claude".into(),
                ..Default::default()
            },
            "me",
        )
        .unwrap()
        .unwrap();
    k.db()
        .store()
        .bots()
        .patch(
            &disabled.id,
            &steve_store::BotPatch {
                enabled: Some(false),
                ..Default::default()
            },
            "me",
        )
        .unwrap();
    let err = k
        .core
        .start_scope_session(sample_req(WS, scope_hash.clone(), Some(disabled.id)))
        .unwrap_err();
    assert!(matches!(err, CoreError::Placement(_)), "got {err:?}");

    let owner_id = k
        .db()
        .store()
        .users()
        .create("scope_other_owner", "Other Owner", None, "owner")
        .unwrap();
    let other_ws = k
        .db()
        .store()
        .workspaces()
        .create(
            &steve_store::NewWorkspace {
                name: "Other".into(),
                description: None,
                item_prefix: None,
            },
            &owner_id,
        )
        .unwrap();
    let foreign = k
        .db()
        .store()
        .bots()
        .create(
            &other_ws.id,
            &NewBot {
                name: "Foreign".into(),
                harness: "claude".into(),
                ..Default::default()
            },
            "me",
        )
        .unwrap()
        .unwrap();
    let err = k
        .core
        .start_scope_session(sample_req(WS, scope_hash, Some(foreign.id)))
        .unwrap_err();
    assert!(matches!(err, CoreError::Placement(_)), "got {err:?}");
}

#[test]
fn start_scope_session_uses_steve_via_and_cleans_up_on_refusal_or_prompt_error() {
    let k = Kit::new();
    let scope_hash = ConversationScopeRef::im_dm(WS, "spc_1")
        .scope_hash()
        .unwrap();

    // Ensure main bot is linked to workspace.
    let main = k.db().main_bot().unwrap();
    if !k.db().bot_in_workspace(&main.id, WS).unwrap() {
        k.db()
            .store()
            .write(|w| steve_store::bot_dispatch::join_bot_to_workspace(w, WS, &main.id, &[]))
            .unwrap();
    }

    k.rt.st().refuse = Some("node unavailable".into());
    let err = k
        .core
        .start_scope_session(sample_req(WS, scope_hash.clone(), None))
        .unwrap_err();
    assert!(err.to_string().contains("node unavailable"), "got {err}");
    k.rt.st().refuse = None;

    // Trigger `rt().prompt` failure and confirm the created session row is ended cleanly.
    let before_ids: std::collections::HashSet<String> = k
        .db()
        .store()
        .sessions()
        .list(Some(WS))
        .unwrap()
        .into_iter()
        .map(|s| s.id)
        .collect();
    k.rt.st().prompt_error = Some("prompt boom".into());
    let err = k
        .core
        .start_scope_session(sample_req(WS, scope_hash.clone(), None))
        .unwrap_err();
    assert!(err.to_string().contains("prompt boom"), "got {err}");
    k.rt.st().prompt_error = None;
    for s in k.db().store().sessions().list(Some(WS)).unwrap() {
        if !before_ids.contains(&s.id) {
            assert_eq!(s.status, "ended", "leaked session {}", s.id);
        }
    }

    // Happy path records `via = "steve"` and never allows sending after `end_scope_session`.
    let session = k
        .core
        .start_scope_session(sample_req(WS, scope_hash, None))
        .unwrap();
    let prompts = k.rt.st().prompts.clone();
    let (_, text, via) = prompts
        .iter()
        .find(|(sid, _, _)| sid == &session.id)
        .expect("opening prompt recorded");
    assert_eq!(text, "hello scope");
    assert_eq!(via, "steve");

    // Wrong workspace returns 404 without mutating session.
    let wrong_ws = k
        .core
        .send_scope_session_message("ws_other", &session.id, "follow up", "me")
        .unwrap_err();
    assert!(
        matches!(wrong_ws, CoreError::Status(404, _)),
        "got {wrong_ws:?}"
    );

    k.core
        .send_scope_session_message(WS, &session.id, "follow up", "me")
        .unwrap();

    // Generic HTTP path (`Core::session_message`) must reject scope sessions (both live and ended).
    let generic_live = k
        .core
        .session_message(&session.id, "bypass queue", false, &[], "me")
        .unwrap_err();
    assert!(
        matches!(generic_live, CoreError::Status(409, _)),
        "expected 409 for live scope session via Core::session_message, got {generic_live:?}"
    );

    // Ending is idempotent; subsequent follow-up fails atomically with 409 without reviving.
    k.core.end_scope_session(WS, &session.id).unwrap();
    k.core.end_scope_session(WS, &session.id).unwrap();
    let generic_ended = k
        .core
        .session_message(&session.id, "revive bypass", false, &[], "me")
        .unwrap_err();
    assert!(
        matches!(generic_ended, CoreError::Status(409, _)),
        "expected 409 for ended scope session via Core::session_message, got {generic_ended:?}"
    );
    let ended_err = k
        .core
        .send_scope_session_message(WS, &session.id, "too late", "me")
        .unwrap_err();
    assert!(
        matches!(ended_err, CoreError::Status(409, _)),
        "got {ended_err:?}"
    );
    assert_eq!(
        k.db().session(&session.id).unwrap().unwrap().status,
        "ended"
    );

    // Non-scope item-less session cannot be operated through scope session APIs.
    let plain = k
        .db()
        .store()
        .sessions()
        .create(&steve_store::NewSession {
            workspace_id: WS.into(),
            item_id: None,
            bot_id: Some(main.id),
            harness: main.harness,
            model: None,
            reasoning_effort: Default::default(),
            cwd: String::new(),
            title: "plain".into(),
            token: "tok_plain".into(),
            cycle: 1,
        })
        .unwrap();
    assert!(matches!(
        k.core.send_scope_session_message(WS, &plain.id, "hi", "me"),
        Err(CoreError::Status(404, _))
    ));
    assert!(matches!(
        k.core.end_scope_session(WS, &plain.id),
        Err(CoreError::Status(404, _))
    ));
}

#[test]
fn spawn_scope_item_task_workspace_busy_rollback_propose_prompt_limit_and_drop_isolation() {
    let k = Kit::new();
    let store = k.db().store().clone();
    let main = k.db().main_bot().unwrap();
    if !k.db().bot_in_workspace(&main.id, WS).unwrap() {
        store
            .write(|w| steve_store::bot_dispatch::join_bot_to_workspace(w, WS, &main.id, &[]))
            .unwrap();
    }
    let project = store
        .projects()
        .create(
            WS,
            &steve_store::NewProject {
                name: "SharedRepo".into(),
                description: "No worktree".into(),
                device_id: "hub".into(),
                path: "/tmp/shared-repo".into(),
                kind: "git".into(),
                worktree: false,
                default_bot: Some(main.id.clone()),
                release: None,
                remote_url: None,
                default_branch: None,
                build_artifact_paths: vec![],
                review_skill_id: None,
                pre_merge_checks: vec![],
            },
        )
        .unwrap();

    let sref = ConversationScopeRef::web_topic(WS, "spc_spawn");
    let scope = store
        .write(|w| {
            steve_store::conversation_scopes::open_or_get(
                w,
                &steve_store::conversation_scopes::OpenScope {
                    scope_ref: &sref,
                    title: Some("Spawn test"),
                    connection_id: None,
                    owner_user_id: "me",
                    parent_scope_hash: None,
                    tool_scope: None,
                    now_ms: 1_000,
                },
            )
        })
        .unwrap()
        .scope;

    let too_long = "x".repeat(steve_types::MAX_TASK_PROMPT_CHARS + 1);
    let err = k
        .core
        .spawn_scope_item_task(crate::ScopeItemTaskSpawn {
            ws: WS.into(),
            scope_hash: scope.scope_hash.clone(),
            generation: 0,
            ref_code: "111111111111".into(),
            origin: steve_store::conversation_scopes::ScopeTaskOrigin::Explicit,
            title: "Too long".into(),
            prompt: too_long,
            bot: Some(main.id.clone()),
            project: Some(project.id.clone()),
            trigger_message_id: "cm_long".into(),
            trigger_external_id: None,
            source_label: "scope".into(),
            actor: "me".into(),
            requester: Some("me".into()),
            requested_by: steve_types::RequestedBy::Member { id: "me".into() },
            propose: false,
            max_running: 2,
            refs: vec![],
            now_ms: 1_010,
        })
        .unwrap_err();
    assert_eq!(err, steve_types::ScopeTaskError::PromptTooLong);

    let first = k
        .core
        .spawn_scope_item_task(crate::ScopeItemTaskSpawn {
            ws: WS.into(),
            scope_hash: scope.scope_hash.clone(),
            generation: 0,
            ref_code: "222222222222".into(),
            origin: steve_store::conversation_scopes::ScopeTaskOrigin::Explicit,
            title: "First task".into(),
            prompt: "Run first task".into(),
            bot: Some(main.id.clone()),
            project: Some(project.id.clone()),
            trigger_message_id: "cm_1".into(),
            trigger_external_id: Some("om_1".into()),
            source_label: "scope".into(),
            actor: "me".into(),
            requester: Some("me".into()),
            requested_by: steve_types::RequestedBy::Member { id: "me".into() },
            propose: false,
            max_running: 2,
            refs: vec![],
            now_ms: 1_020,
        })
        .unwrap();
    let (first_task, first_item_id) = match first {
        crate::ScopeItemTaskOutcome::Started { task, item_id, .. } => (task, item_id),
        other => panic!("expected Started, got {other:?}"),
    };
    assert!(first_task.workspace_key.is_some());
    let items_after_first = store.items().list(WS, true).unwrap().len();

    let busy = k
        .core
        .spawn_scope_item_task(crate::ScopeItemTaskSpawn {
            ws: WS.into(),
            scope_hash: scope.scope_hash.clone(),
            generation: 0,
            ref_code: "333333333333".into(),
            origin: steve_store::conversation_scopes::ScopeTaskOrigin::Explicit,
            title: "Second task".into(),
            prompt: "Run conflicting task".into(),
            bot: Some(main.id.clone()),
            project: Some(project.id.clone()),
            trigger_message_id: "cm_2".into(),
            trigger_external_id: Some("om_2".into()),
            source_label: "scope".into(),
            actor: "me".into(),
            requester: Some("me".into()),
            requested_by: steve_types::RequestedBy::Member { id: "me".into() },
            propose: false,
            max_running: 2,
            refs: vec![],
            now_ms: 1_030,
        })
        .unwrap_err();
    assert_eq!(
        busy,
        steve_types::ScopeTaskError::WorkspaceBusy {
            conflicting_ref: Some(first_task.ref_code.clone()),
        }
    );
    assert_eq!(
        store.items().list(WS, true).unwrap().len(),
        items_after_first,
        "WorkspaceBusy rollback must leave zero orphan items"
    );

    let proposed = k
        .core
        .spawn_scope_item_task(crate::ScopeItemTaskSpawn {
            ws: WS.into(),
            scope_hash: scope.scope_hash.clone(),
            generation: 0,
            ref_code: "444444444444".into(),
            origin: steve_store::conversation_scopes::ScopeTaskOrigin::Explicit,
            title: "Proposal".into(),
            prompt: "Proposed task on busy repo".into(),
            bot: Some(main.id),
            project: Some(project.id),
            trigger_message_id: "cm_3".into(),
            trigger_external_id: Some("om_3".into()),
            source_label: "scope".into(),
            actor: "me".into(),
            requester: Some("me".into()),
            requested_by: steve_types::RequestedBy::Member { id: "me".into() },
            propose: true,
            max_running: 2,
            refs: vec![],
            now_ms: 1_040,
        })
        .unwrap();
    assert!(matches!(
        proposed,
        crate::ScopeItemTaskOutcome::Proposed { .. }
    ));
    let running_tasks = store
        .read(|r| steve_store::conversation_scopes::list_running_tasks_in_workspace(r, WS, 10))
        .unwrap();
    assert_eq!(
        running_tasks.len(),
        1,
        "propose = true must not create a running conversation_scope_tasks row"
    );

    assert_eq!(
        k.core.drop_scope_item("ws_foreign", &first_item_id, "me"),
        Err(steve_types::ScopeTaskError::NotFound)
    );
    k.core.drop_scope_item(WS, &first_item_id, "me").unwrap();
    let after_drop = store.items().get(&first_item_id).unwrap().unwrap();
    assert!(
        after_drop.is_closed() || crate::cycle::stopping(&after_drop),
        "expected dropped item to be closing or closed, got phase={:?}",
        after_drop.phase
    );
    store
        .write(|w| {
            steve_store::lifecycle_write_in(
                w,
                &first_item_id,
                &steve_store::LifecycleWrite {
                    phase: steve_types::ItemPhase::Closed,
                    outcome: Some("dropped".into()),
                    closed_at: Some(2_000),
                    ..Default::default()
                },
            )
        })
        .unwrap();
    assert_eq!(
        k.core.drop_scope_item(WS, &first_item_id, "me"),
        Err(steve_types::ScopeTaskError::NotRunning)
    );
}

#[test]
fn compute_scope_item_workspace_key_uses_unique_project_node_or_fails_closed() {
    let k = Kit::new();
    let store = k.db().store().clone();
    let project = store
        .projects()
        .create(
            WS,
            &steve_store::NewProject {
                name: "NoDeviceRepo".into(),
                description: "Non-worktree project without device_id".into(),
                device_id: String::new(),
                path: "/tmp/no-device-repo/".into(),
                kind: "git".into(),
                worktree: false,
                default_bot: None,
                release: None,
                remote_url: None,
                default_branch: None,
                build_artifact_paths: vec![],
                review_skill_id: None,
                pre_merge_checks: vec![],
            },
        )
        .unwrap();
    let item = store
        .items()
        .create(
            WS,
            &steve_store::NewItem {
                title: "Probe".into(),
                goal: "Probe".into(),
                bot_id: String::new(),
                project_id: Some(project.id.clone()),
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
        .unwrap()
        .unwrap();
    let mat = crate::orchestrator::MaterializedItem {
        item,
        placement: None,
        bot: None,
        project: Some(project.clone()),
        blocked: None,
        dispatching: false,
        deferred_by_setting: false,
    };

    // 0 active bindings -> fail closed (`InvalidWorkspaceKey`).
    let zero_err = store
        .read(|r| {
            Ok::<_, steve_store::StoreError>(crate::orchestrator::compute_scope_item_workspace_key(
                r, WS, &mat,
            ))
        })
        .unwrap()
        .unwrap_err();
    assert_eq!(zero_err, steve_types::ScopeTaskError::InvalidWorkspaceKey);

    let add_binding = |node_id: &str| {
        store
            .write(|w| {
                steve_store::projects::upsert_binding(
                    w,
                    &steve_store::projects::UpsertProjectNodeBinding {
                        project_id: &project.id,
                        workspace_id: WS,
                        node_id,
                        status: steve_types::ProjectNodeBindingStatus::Active,
                        mode: steve_types::ProjectNodeBindingMode::Directory,
                        path: Some("/tmp/no-device-repo"),
                        access_status: steve_types::ProjectNodeAccessStatus::Unknown,
                        access_reason: None,
                        access_detail: None,
                        verified_at: None,
                        next_check_at: None,
                        proposed_by: None,
                        proposed_reason: None,
                        decision_id: None,
                    },
                )
            })
            .unwrap();
    };

    // Exactly 1 active binding -> use that unique node ID.
    add_binding("nod_only");
    let single = store
        .read(|r| {
            Ok::<_, steve_store::StoreError>(crate::orchestrator::compute_scope_item_workspace_key(
                r, WS, &mat,
            ))
        })
        .unwrap()
        .unwrap();
    assert_eq!(
        single,
        Some(steve_types::format_workspace_key("nod_only", "/tmp/no-device-repo").unwrap())
    );

    // 2 active bindings -> ambiguous target node -> fail closed (`InvalidWorkspaceKey`).
    add_binding("nod_second");
    let multi_err = store
        .read(|r| {
            Ok::<_, steve_store::StoreError>(crate::orchestrator::compute_scope_item_workspace_key(
                r, WS, &mat,
            ))
        })
        .unwrap()
        .unwrap_err();
    assert_eq!(multi_err, steve_types::ScopeTaskError::InvalidWorkspaceKey);
}
