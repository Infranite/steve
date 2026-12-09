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
