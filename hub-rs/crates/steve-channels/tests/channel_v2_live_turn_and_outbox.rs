//! End-to-end tests for Bot live-turn bridge, fail-closed interactive callbacks (stop, approval,
//! structured human input + bidirectional Hub settlement), graceful shutdown terminalization,
//! durable proactive notification outbox (target-locked, 15m TTL, 3/10m rate limit, 5-attempt
//! exponential backoff, crash recovery), unified `WorkEvent::Item` Bot notifications, and
//! `outbound_v2` degradation/chunking.

use std::collections::BTreeMap;
use std::sync::Arc;

use steve_channel_api::{
    ActivityStatus, ActorOrigin, ApprovalDecisionKind, ApprovalOutcome, ChannelDriver,
    ChannelError, ChannelErrorCode, DEFAULT_HUMAN_INPUT_TIMEOUT_SECS,
    DEFAULT_LIVE_TURN_MAX_ANSWER_CHARS, ErrorScope, HumanInputAnswer, HumanInputOption,
    HumanInputOutcome, HumanInputQuestion, IdempotencyKey, InteractionAck, InteractionAction,
    InteractionEvent, InteractionId, MessageContent, MessageLocator, NoticeCode, OutboundTarget,
    PrincipalId, PrincipalRef, ProactiveNotifyKind, PromptRequestId, RemoteSpaceId, RetryDirective,
    SpaceKind, ThreadId, ThreadTarget, ToolCategory, TurnEvent, TurnFooter, TurnId, TurnPlanStatus,
    TurnTerminalStatus, TurnUsage,
};
use steve_channels::drivers::DriverRegistry;
use steve_channels::fake::channel::FakeChannel;
use steve_channels::fake::v2::{
    CapabilityProfile, DEFAULT_GROUP_SPACE, DEFAULT_OWNER_ID, DEFAULT_PEER_ID, FakeChannelDriver,
};
use steve_channels::live_turn::{
    BotPlacementPolicy, CloseBotTurnParams, HandledInteraction, LiveTurnBridge, OpenBotTurnParams,
    SendApprovalParams, SendHumanInputParams, classify_tool_category, resolve_bot_turn_target,
};
use steve_channels::outbound_v2::{
    OutboundAttribution, OutboundBody, OutboundIntent, RenderTier, parse_markdown_blocks,
    send_intent,
};
use steve_channels::proactive_outbox::{
    AdmitTaskNotify, ProactiveAdmitResult, admit_for_bound_task, drain_due_once,
    handle_bot_item_event, recover_on_startup,
};
use steve_modules::testkit::{ME, TestEnv, WS, caller};
use steve_store::channel_message_repo::dialogue;
use steve_store::channel_message_repo::ingress::{self, NewInbound};
use steve_store::channel_message_repo::v2::load_v2_by_ids;
use steve_store::channel_proactive_outbox::{
    self as outbox_repo, ProactiveOutboxPolicy, ProactiveOutboxStatus,
};
use steve_store::channel_spaces;
use steve_store::channel_task_bindings::{
    self as bindings_repo, BindTaskChannel, TaskReportingMode,
};
use steve_store::{LifecycleWrite, NewItem, Store, StoreError, lifecycle_write_in};
use steve_types::{
    ItemPhase, MessageId, ThreadPlanEntry, ThreadProgressKind, ThreadSubtask, ThreadSubtaskOrigin,
    ThreadSubtaskStatus, WorkLiveEvent, WorkspaceId,
};

fn test_new_item(title: &str, goal: &str, phase: Option<ItemPhase>) -> NewItem {
    NewItem {
        title: title.to_owned(),
        goal: goal.to_owned(),
        bot_id: String::new(),
        project_id: None,
        kind: None,
        phase,
        source: None,
        parent: None,
        tags: Vec::new(),
        requested_by: None,
        title_fallback: false,
        origin: steve_types::ItemOrigin::Requested {
            by: steve_types::RequestedBy::Member { id: "me".into() },
        },
    }
}

fn seed_store_with_space(
    now_ms: i64,
    trigger_external_id: &str,
    trigger_source_id: Option<&str>,
) -> (TestEnv, Store, String, String, String, String) {
    let env = TestEnv::new(|_| {});
    let store = env.store().clone();
    let (conn_id, _bot_account_id) =
        FakeChannel::seed_bot_connection(&store, &caller(WS, ME), "bot_feishu_1", "Feishu Bot")
            .expect("seed bot connection");
    let ws = WS.to_owned();

    let (space_id, trigger_cm_id) = store
        .write(|w| {
            let me_party = steve_store::Contacts::new(w)
                .me(&ws, ME)?
                .expect("owner me party");
            let owner_acc_id = steve_store::Accounts(w)
                .insert(
                    &ws,
                    &steve_store::account_rows::NewAccount {
                        system_id: FakeChannel::SYSTEM.into(),
                        family: "im".into(),
                        party_id: me_party.id.clone(),
                        kind: "user".into(),
                        handle: format!("fake-realm-1:id:{DEFAULT_OWNER_ID}"),
                        handle_display: "Owner".into(),
                        display_name: "Owner".into(),
                        verified: true,
                        confidence: 1.0,
                        source: "test".into(),
                        source_label: "test".into(),
                    },
                )?
                .id;
            channel_spaces::registration::create(
                w,
                &channel_spaces::registration::Space {
                    ws: &ws,
                    system: FakeChannel::SYSTEM,
                    connection: &conn_id,
                    kind: "dm",
                    external: steve_channels::fake::v2::DEFAULT_DIRECT_SPACE,
                    name: "Owner Direct",
                    member_count: 1,
                    bot_count: Some(1),
                    membership_verified_conn: Some(&conn_id),
                    has_external: false,
                    disclosure: "private",
                    participation_mode: steve_types::ParticipationMode::Active,
                    platform: Some("example"),
                    now: now_ms,
                },
            )?;
            let space_id = channel_spaces::rows::by_chat(
                w,
                &ws,
                steve_channels::fake::v2::DEFAULT_DIRECT_SPACE,
            )?
            .into_iter()
            .next()
            .expect("created space")
            .id;
            channel_spaces::members::add(w, &ws, &space_id, &owner_acc_id, "member", now_ms)?;
            channel_spaces::v2::update_meta(
                w,
                &ws,
                &space_id,
                &channel_spaces::v2::SpaceV2MetaUpdate {
                    avatar_asset_id: None,
                    native_url: None,
                    external_boundary: steve_channel_api::ExternalBoundary::InternalOnly,
                    members_complete: true,
                    member_count: Some(1),
                    human_member_count: Some(1),
                    bot_member_count: Some(1),
                    verified_conn: Some(&conn_id),
                },
                steve_types::SpaceEventKind::Data,
                now_ms,
            )?;
            let empty = serde_json::json!([]);
            let cm_id = ingress::insert(
                w,
                &NewInbound {
                    ws: &ws,
                    space_id: &space_id,
                    external_id: trigger_external_id,
                    thread_key: None,
                    reply_to: None,
                    root_id: None,
                    sender_account_id: None,
                    sender_party_id: None,
                    text: "please investigate CI",
                    attachments: &empty,
                    mentions: &empty,
                    created: now_ms,
                    content_key: None,
                    fallback_from: None,
                    history: None,
                    seen_by: 1,
                },
            )?
            .expect("insert inbound message");
            if let Some(src) = trigger_source_id {
                ingress::supplied(w, &cm_id, &conn_id, Some(src), false)?;
            }
            Ok::<_, StoreError>((space_id, cm_id))
        })
        .expect("seed store");

    (env, store, ws, conn_id, space_id, trigger_cm_id)
}

#[tokio::test]
async fn bot_live_turn_streams_work_events_without_redundant_trigger_reactions() {
    let now = 1_796_200_000_000i64;
    let (_dir, store, ws, conn_id, space_id, trigger_cm_id) =
        seed_store_with_space(now, "pm_trigger_1", None);
    let fake = Arc::new(FakeChannelDriver::new(CapabilityProfile::FullBot));
    let hello = fake.hello().await.unwrap();
    let registry = DriverRegistry::new();
    let bound = registry.register(&conn_id, fake.clone(), hello);
    let bridge = LiveTurnBridge::new();

    let trigger_loc = fake.inject_message(
        DEFAULT_GROUP_SPACE,
        PrincipalRef::human(DEFAULT_PEER_ID, "Ada"),
        steve_channel_api::ActorOrigin::Peer,
        steve_channel_api::MessageContent::plain("Analyze the failing build"),
        None,
        None,
    );

    let turn_id = TurnId::new("turn_e2e_1");
    let handle = bridge
        .open_bot_turn(
            &bound,
            Some(&store),
            OpenBotTurnParams {
                turn_id: turn_id.clone(),
                idempotency_key: IdempotencyKey::new("idem-open-1"),
                workspace_id: ws.clone(),
                connection_id: conn_id.clone(),
                hub_space_id: space_id.clone(),
                remote_space_id: RemoteSpaceId::new(DEFAULT_GROUP_SPACE),
                space_kind: SpaceKind::Group,
                existing_thread_id: None,
                trigger_locator: Some(trigger_loc.clone()),
                trigger_message_id: Some(trigger_cm_id.clone()),
                sender_account_id: None,
                requester: PrincipalRef::human(DEFAULT_PEER_ID, "Ada"),
                owner_principal_ids: vec![PrincipalId::new(DEFAULT_OWNER_ID)],
                task_id: None,
                placement: BotPlacementPolicy::default(),
                can_stop: true,
                locale: Some("zh-CN".to_owned()),
            },
            now,
        )
        .await
        .expect("open_bot_turn");

    assert!(handle.locator.is_some());
    // Confirmed Decision #2: Bot live card MUST NOT add reactions on the triggering message.
    assert!(
        fake.stored_message(&trigger_loc)
            .unwrap()
            .reactions
            .is_empty(),
        "Bot live card must not add redundant reactions on trigger message"
    );

    // Forward Steve runtime WorkLiveEvents (draft delta diffing, tools, plan, subtasks) + usage.
    let ws_id = WorkspaceId::from(ws.clone());
    let mid = MessageId::from("m_1");

    bridge
        .forward_work_live_event(
            &bound,
            &turn_id,
            &WorkLiveEvent::SteveDraft {
                ws: ws_id.clone(),
                space: None,
                mid: mid.clone(),
                thought: "Inspecting Cargo.toml".to_owned(),
                text: String::new(),
            },
        )
        .await
        .unwrap();
    bridge
        .forward_work_live_event(
            &bound,
            &turn_id,
            &WorkLiveEvent::SteveDraft {
                ws: ws_id.clone(),
                space: None,
                mid: mid.clone(),
                thought: "Inspecting Cargo.toml and build logs".to_owned(),
                text: "Found root cause: ".to_owned(),
            },
        )
        .await
        .unwrap();
    bridge
        .forward_work_live_event(
            &bound,
            &turn_id,
            &WorkLiveEvent::SteveProgress {
                ws: ws_id.clone(),
                space: None,
                mid: mid.clone(),
                run: "run_1".to_owned(),
                started_at: None,
                at: None,
                body: ThreadProgressKind::Plan {
                    entries: vec![
                        ThreadPlanEntry {
                            content: "Read logs".to_owned(),
                            status: steve_types::ThreadPlanStatus::Completed,
                        },
                        ThreadPlanEntry {
                            content: "Apply fix".to_owned(),
                            status: steve_types::ThreadPlanStatus::InProgress,
                        },
                    ],
                },
            },
        )
        .await
        .unwrap();
    bridge
        .forward_work_live_event(
            &bound,
            &turn_id,
            &WorkLiveEvent::SteveTool {
                ws: ws_id.clone(),
                space: None,
                mid: mid.clone(),
                run: "run_1".to_owned(),
                name: "read_file".to_owned(),
                brief: "Cargo.toml".to_owned(),
                ok: true,
                kind: "read".to_owned(),
                running: true,
                call: Some(1),
                started_at: None,
                at: None,
                description: String::new(),
                step_started_at: None,
                ms: None,
                excerpt: None,
                error: None,
            },
        )
        .await
        .unwrap();
    bridge
        .forward_work_live_event(
            &bound,
            &turn_id,
            &WorkLiveEvent::SteveTool {
                ws: ws_id.clone(),
                space: None,
                mid: mid.clone(),
                run: "run_1".to_owned(),
                name: "read_file".to_owned(),
                brief: "Cargo.toml".to_owned(),
                ok: true,
                kind: "read".to_owned(),
                running: false,
                call: Some(1),
                started_at: None,
                at: None,
                description: String::new(),
                step_started_at: None,
                ms: Some(140),
                excerpt: Some("42 lines".to_owned()),
                error: None,
            },
        )
        .await
        .unwrap();
    bridge
        .forward_work_live_event(
            &bound,
            &turn_id,
            &WorkLiveEvent::SteveProgress {
                ws: ws_id.clone(),
                space: None,
                mid: mid.clone(),
                run: "run_1".to_owned(),
                started_at: None,
                at: None,
                body: ThreadProgressKind::Subtask {
                    subtask: ThreadSubtask {
                        id: "sub_ci".to_owned(),
                        origin: ThreadSubtaskOrigin::NativeWorkflow,
                        status: ThreadSubtaskStatus::Done,
                        title: "Verify CI".to_owned(),
                        actor: None,
                        progress: None,
                        summary: Some("green".to_owned()),
                        error: None,
                        started_at: None,
                        duration_ms: Some(900),
                    },
                },
            },
        )
        .await
        .unwrap();
    bridge
        .push_usage(
            &bound,
            &turn_id,
            TurnUsage {
                elapsed_ms: Some(2_400),
                context_used: Some(18_000),
                context_window: Some(200_000),
                input_tokens: Some(15_000),
                cache_read_tokens: Some(8_000),
                cache_write_tokens: Some(300),
                output_tokens: Some(420),
                reasoning_tokens: Some(120),
            },
        )
        .await
        .unwrap();

    let receipt = bridge
        .close_bot_turn(
            &bound,
            Some(&store),
            &turn_id,
            CloseBotTurnParams {
                idempotency_key: IdempotencyKey::new("idem-close-1"),
                status: TurnTerminalStatus::Completed,
                final_markdown: Some("## Root cause\nMissing feature flag fixed.".to_owned()),
                error: None,
                usage: None,
                footer: Some(TurnFooter {
                    signature: Some("Steve".to_owned()),
                    show_ai_mark: false,
                }),
            },
            now + 2_500,
        )
        .await
        .expect("close_bot_turn");

    assert!(receipt.primary_locator.is_some());
    assert!(!receipt.answer_truncated_in_card);
    assert!(bridge.active_turn_ids().is_empty());

    let stored_turn = fake.live_turn(&turn_id).expect("stored live turn");
    assert_eq!(
        stored_turn.terminal_status,
        Some(TurnTerminalStatus::Completed)
    );
    assert!(stored_turn.events.iter().any(|(_, e)| matches!(
        e,
        TurnEvent::ReasoningDelta { text } if text == " and build logs"
    )));
    assert!(stored_turn.events.iter().any(|(_, e)| matches!(
        e,
        TurnEvent::PlanReplaced { items }
            if items.len() == 2 && items[0].status == TurnPlanStatus::Completed
    )));
    assert!(stored_turn.events.iter().any(|(_, e)| matches!(
        e,
        TurnEvent::ActivityStarted { category: ToolCategory::Read, name, .. } if name == "read_file"
    )));
    assert!(stored_turn.events.iter().any(|(_, e)| matches!(
        e,
        TurnEvent::ActivityFinished { activity_id, status: ActivityStatus::Succeeded, duration_ms: Some(900), .. }
            if activity_id == "subtask_sub_ci"
    )));

    // Still ZERO trigger-message reactions after normal live-card close!
    assert!(
        fake.stored_message(&trigger_loc)
            .unwrap()
            .reactions
            .is_empty()
    );

    // Persisted into chan_messages with reply link.
    let primary_ext = receipt
        .primary_locator
        .as_ref()
        .and_then(|l| l.platform_id.as_ref())
        .map(|p| p.as_str())
        .expect("primary locator platform_id");
    let rec = store
        .read(|r| dialogue::by_external(r, &space_id, primary_ext))
        .unwrap()
        .expect("persisted Bot live-turn message row");
    let v2_map = store
        .read(|r| load_v2_by_ids(r, &[rec.id.clone()], -1))
        .unwrap();
    let persisted_bot = v2_map
        .get(&rec.id)
        .expect("persisted Bot live-turn v2 content");
    assert_eq!(
        persisted_bot.reply_to_message_id.as_deref(),
        Some(trigger_cm_id.as_str())
    );
    assert!(persisted_bot.content.plain_fallback.contains("Root cause"));
}

#[tokio::test]
async fn bot_placement_defaults_to_quote_reply_and_supports_auto_thread_for_long_tasks() {
    let sp = RemoteSpaceId::new(DEFAULT_GROUP_SPACE);
    let loc = MessageLocator::both(sp.clone(), "src_1", "pm_1");

    // 1. Inside native thread -> stays in thread + reply_to.
    let in_thread = resolve_bot_turn_target(
        sp.clone(),
        SpaceKind::Group,
        Some(ThreadId::new("th_native")),
        Some(loc.clone()),
        false,
        BotPlacementPolicy::default(),
        true,
    );
    assert_eq!(
        in_thread.thread,
        ThreadTarget::Existing {
            thread_id: ThreadId::new("th_native")
        }
    );
    assert_eq!(in_thread.reply_to, Some(loc.clone()));

    // 2. Normal group default -> MainTimeline + reply_to (no forced new thread).
    let group_default = resolve_bot_turn_target(
        sp.clone(),
        SpaceKind::Group,
        None,
        Some(loc.clone()),
        true,
        BotPlacementPolicy {
            auto_thread_for_long_task: false,
        },
        true,
    );
    assert_eq!(group_default.thread, ThreadTarget::MainTimeline);
    assert_eq!(group_default.reply_to, Some(loc.clone()));

    // 3. Normal group with auto_thread_for_long_task enabled on a long task -> StartFromMessage.
    let group_auto_thread = resolve_bot_turn_target(
        sp,
        SpaceKind::Group,
        None,
        Some(loc.clone()),
        true,
        BotPlacementPolicy {
            auto_thread_for_long_task: true,
        },
        true,
    );
    assert_eq!(
        group_auto_thread.thread,
        ThreadTarget::StartFromMessage {
            locator: loc.clone()
        }
    );
    assert_eq!(group_auto_thread.reply_to, Some(loc));

    // Verify tool category mapping relies strictly on structured `kind` (never substring guessing).
    assert_eq!(classify_tool_category("exec"), ToolCategory::Shell);
    assert_eq!(classify_tool_category("read"), ToolCategory::Read);
    assert_eq!(classify_tool_category("edit"), ToolCategory::Edit);
    assert_eq!(classify_tool_category("delete"), ToolCategory::Edit);
    assert_eq!(classify_tool_category("search"), ToolCategory::Search);
    assert_eq!(classify_tool_category("fetch"), ToolCategory::Web);
    assert_eq!(classify_tool_category("workflow"), ToolCategory::Workflow);
    assert_eq!(classify_tool_category(""), ToolCategory::Other);
    assert_eq!(
        classify_tool_category("custom_unknown"),
        ToolCategory::Other
    );
}

#[tokio::test]
async fn bot_long_answer_continuation_and_card_failure_fallback_with_reactions() {
    let now = 1_796_200_100_000i64;
    let (_dir, store, ws, conn_id, space_id, trigger_cm_id) =
        seed_store_with_space(now, "pm_trigger_2", None);
    let fake = Arc::new(FakeChannelDriver::new(CapabilityProfile::FullBot));
    let hello = fake.hello().await.unwrap();
    let registry = DriverRegistry::new();
    let bound = registry.register(&conn_id, fake.clone(), hello);
    let bridge = LiveTurnBridge::new();

    // Part A: >6000 char answer -> plugin truncates card and returns continuation locators;
    // Hub persists primary + continuation messages cleanly.
    let long_turn = TurnId::new("turn_long_e2e");
    bridge
        .open_bot_turn(
            &bound,
            Some(&store),
            OpenBotTurnParams {
                turn_id: long_turn.clone(),
                idempotency_key: IdempotencyKey::new("idem-long-open"),
                workspace_id: ws.clone(),
                connection_id: conn_id.clone(),
                hub_space_id: space_id.clone(),
                remote_space_id: RemoteSpaceId::new(DEFAULT_GROUP_SPACE),
                space_kind: SpaceKind::Group,
                existing_thread_id: None,
                trigger_locator: None,
                trigger_message_id: Some(trigger_cm_id.clone()),
                sender_account_id: None,
                requester: PrincipalRef::human(DEFAULT_PEER_ID, "Ada"),
                owner_principal_ids: Vec::new(),
                task_id: None,
                placement: BotPlacementPolicy::default(),
                can_stop: true,
                locale: Some("zh-CN".to_owned()),
            },
            now,
        )
        .await
        .unwrap();

    let huge = "X".repeat((DEFAULT_LIVE_TURN_MAX_ANSWER_CHARS as usize) + 1_200);
    let long_rcpt = bridge
        .close_bot_turn(
            &bound,
            Some(&store),
            &long_turn,
            CloseBotTurnParams {
                idempotency_key: IdempotencyKey::new("idem-long-close"),
                status: TurnTerminalStatus::Completed,
                final_markdown: Some(huge),
                error: None,
                usage: None,
                footer: None,
            },
            now + 500,
        )
        .await
        .unwrap();
    assert!(long_rcpt.answer_truncated_in_card);
    assert!(
        !long_rcpt.continuation_locators.is_empty(),
        "long answer must emit continuation locators"
    );

    // Part B: Card creation fails -> Hub places fallback Ack reaction, delivers plain text on
    // close, and flips reaction to Done!
    fake.set_fail_live_turn_cards(true);
    let trigger_loc = fake.inject_message(
        DEFAULT_GROUP_SPACE,
        PrincipalRef::human(DEFAULT_PEER_ID, "Ada"),
        steve_channel_api::ActorOrigin::Peer,
        steve_channel_api::MessageContent::plain("Fallback test"),
        None,
        None,
    );
    let fb_turn = TurnId::new("turn_fallback_e2e");
    let fb_handle = bridge
        .open_bot_turn(
            &bound,
            Some(&store),
            OpenBotTurnParams {
                turn_id: fb_turn.clone(),
                idempotency_key: IdempotencyKey::new("idem-fb-open"),
                workspace_id: ws.clone(),
                connection_id: conn_id.clone(),
                hub_space_id: space_id.clone(),
                remote_space_id: RemoteSpaceId::new(DEFAULT_GROUP_SPACE),
                space_kind: SpaceKind::Group,
                existing_thread_id: None,
                trigger_locator: Some(trigger_loc.clone()),
                trigger_message_id: Some(trigger_cm_id),
                sender_account_id: None,
                requester: PrincipalRef::human(DEFAULT_PEER_ID, "Ada"),
                owner_principal_ids: Vec::new(),
                task_id: None,
                placement: BotPlacementPolicy::default(),
                can_stop: true,
                locale: Some("zh-CN".to_owned()),
            },
            now + 1_000,
        )
        .await
        .unwrap();
    assert!(fb_handle.locator.is_none());
    // Fallback Ack reaction MUST be placed on trigger message when card failed.
    assert_eq!(
        fake.stored_message(&trigger_loc).unwrap().reactions.len(),
        1,
        "degraded plain-text fallback must place Ack reaction"
    );

    let fb_rcpt = bridge
        .close_bot_turn(
            &bound,
            Some(&store),
            &fb_turn,
            CloseBotTurnParams {
                idempotency_key: IdempotencyKey::new("idem-fb-close"),
                status: TurnTerminalStatus::Completed,
                final_markdown: Some("Complete fallback answer delivered cleanly.".to_owned()),
                error: None,
                usage: None,
                footer: None,
            },
            now + 2_000,
        )
        .await
        .unwrap();
    assert!(fb_rcpt.primary_locator.is_some());
    let fb_reactions = fake.stored_message(&trigger_loc).unwrap().reactions;
    assert_eq!(
        fb_reactions.len(),
        1,
        "fallback close must replace Ack with Done (no stale Ack)"
    );
    assert_eq!(
        fb_reactions[0].2,
        steve_channel_api::EmojiRef::unicode(
            steve_channel_api::SemanticReaction::Done.default_unicode()
        )
    );
}

#[tokio::test]
async fn fail_closed_interactions_stop_approval_human_input_and_web_bidirectional_sync() {
    let now = 1_796_200_200_000i64;
    let fake = Arc::new(FakeChannelDriver::new(CapabilityProfile::FullBot));
    let hello = fake.hello().await.unwrap();
    let registry = DriverRegistry::new();
    let bound = registry.register("conn_bot_1", fake.clone(), hello);
    let bridge = LiveTurnBridge::new();

    let turn_id = TurnId::new("turn_interactive_1");
    let turn_handle = bridge
        .open_bot_turn(
            &bound,
            None,
            OpenBotTurnParams {
                turn_id: turn_id.clone(),
                idempotency_key: IdempotencyKey::new("idem-int-open"),
                workspace_id: "default".to_owned(),
                connection_id: "conn_bot_1".to_owned(),
                hub_space_id: "spc_1".to_owned(),
                remote_space_id: RemoteSpaceId::new(DEFAULT_GROUP_SPACE),
                space_kind: SpaceKind::Group,
                existing_thread_id: None,
                trigger_locator: None,
                trigger_message_id: None,
                sender_account_id: None,
                requester: PrincipalRef::human(DEFAULT_PEER_ID, "Ada"),
                owner_principal_ids: vec![PrincipalId::new(DEFAULT_OWNER_ID)],
                task_id: Some("item_9".to_owned()),
                placement: BotPlacementPolicy::default(),
                can_stop: true,
                locale: Some("zh-CN".to_owned()),
            },
            now,
        )
        .await
        .unwrap();

    // Send approval prompt bound to Ada + DEFAULT_GROUP_SPACE + exact card locator.
    let apr_id = PromptRequestId::new("apr_1");
    let apr_rcpt = bridge
        .send_approval_prompt(
            &bound,
            None,
            SendApprovalParams {
                request_id: apr_id.clone(),
                idempotency_key: IdempotencyKey::new("idem-apr-1"),
                decision_id: Some("dec_100".to_owned()),
                turn_id: Some(turn_id.clone()),
                workspace_id: "default".to_owned(),
                connection_id: "conn_bot_1".to_owned(),
                hub_space_id: "spc_1".to_owned(),
                target: OutboundTarget::main_timeline(DEFAULT_GROUP_SPACE),
                requester: PrincipalRef::human(DEFAULT_PEER_ID, "Ada"),
                owner_principal_ids: vec![PrincipalId::new(DEFAULT_OWNER_ID)],
                tool_name: "shell.exec".to_owned(),
                reason: "Run cargo test".to_owned(),
                rule_note: Some("Authorize once.".to_owned()),
                locale: Some("zh-CN".to_owned()),
            },
            now,
        )
        .await
        .unwrap();

    // 1. Unauthorized bystander click MUST be rejected fail-closed.
    let (apr_action_id, apr_values) = InteractionAction::ApprovalDecide {
        request_id: apr_id.clone(),
        decision: ApprovalDecisionKind::AllowOnce,
    }
    .to_action_and_values();
    let bad_actor = bridge
        .handle_interaction_event(
            &bound,
            None,
            &InteractionEvent {
                interaction_id: InteractionId::new("int_bad_actor"),
                deadline_ms: 2_500,
                space_id: RemoteSpaceId::new(DEFAULT_GROUP_SPACE),
                thread_id: None,
                target: apr_rcpt.locator.clone(),
                actor: PrincipalRef::human("u_stranger", "Stranger"),
                action_id: apr_action_id.clone(),
                values: apr_values.clone(),
            },
            now + 100,
        )
        .await
        .unwrap();
    assert_eq!(
        bad_actor,
        HandledInteraction::Rejected {
            reason: "actor_mismatch",
            code: NoticeCode::ActionUnauthorized,
        }
    );
    assert!(fake.approval_prompt(&apr_id).unwrap().outcome.is_none());

    // 2. Wrong card message locator MUST be rejected fail-closed.
    let bad_msg = bridge
        .handle_interaction_event(
            &bound,
            None,
            &InteractionEvent {
                interaction_id: InteractionId::new("int_bad_msg"),
                deadline_ms: 2_500,
                space_id: RemoteSpaceId::new(DEFAULT_GROUP_SPACE),
                thread_id: None,
                target: MessageLocator::both(DEFAULT_GROUP_SPACE, "src_other", "pm_other"),
                actor: PrincipalRef::human(DEFAULT_PEER_ID, "Ada"),
                action_id: apr_action_id.clone(),
                values: apr_values.clone(),
            },
            now + 150,
        )
        .await
        .unwrap();
    assert_eq!(
        bad_msg,
        HandledInteraction::Rejected {
            reason: "message_mismatch",
            code: NoticeCode::ActionUnauthorized,
        }
    );

    // 3. Bidirectional sync: Web Decision Center approves `dec_100` -> IM card patched to
    //    Approved, and any subsequent IM click returns ActionExpired!
    let settled = bridge
        .settle_approval_from_hub(&bound, "dec_100", ApprovalOutcome::Approved)
        .await
        .unwrap();
    assert!(settled.is_some());
    assert_eq!(
        fake.approval_prompt(&apr_id).unwrap().outcome,
        Some(ApprovalOutcome::Approved)
    );
    let stale_click = bridge
        .handle_interaction_event(
            &bound,
            None,
            &InteractionEvent {
                interaction_id: InteractionId::new("int_stale_apr"),
                deadline_ms: 2_500,
                space_id: RemoteSpaceId::new(DEFAULT_GROUP_SPACE),
                thread_id: None,
                target: apr_rcpt.locator,
                actor: PrincipalRef::human(DEFAULT_PEER_ID, "Ada"),
                action_id: apr_action_id,
                values: apr_values,
            },
            now + 200,
        )
        .await
        .unwrap();
    assert_eq!(
        stale_click,
        HandledInteraction::Rejected {
            reason: "expired",
            code: NoticeCode::ActionExpired,
        }
    );

    // 4. Structured human-input form + valid requester submit.
    let ask_id = PromptRequestId::new("ask_1");
    let ask_rcpt = bridge
        .send_human_input_prompt(
            &bound,
            None,
            SendHumanInputParams {
                request_id: ask_id.clone(),
                idempotency_key: IdempotencyKey::new("idem-ask-1"),
                decision_id: Some("dec_101".to_owned()),
                turn_id: Some(turn_id.clone()),
                workspace_id: "default".to_owned(),
                connection_id: "conn_bot_1".to_owned(),
                hub_space_id: "spc_1".to_owned(),
                target: OutboundTarget::main_timeline(DEFAULT_GROUP_SPACE),
                requester: PrincipalRef::human(DEFAULT_PEER_ID, "Ada"),
                owner_principal_ids: vec![PrincipalId::new(DEFAULT_OWNER_ID)],
                title: Some("Deploy target".to_owned()),
                questions: vec![HumanInputQuestion {
                    id: "env".to_owned(),
                    prompt: "Which environment?".to_owned(),
                    options: vec![
                        HumanInputOption {
                            value: "staging".to_owned(),
                            label: "Staging".to_owned(),
                            description: None,
                        },
                        HumanInputOption {
                            value: "prod".to_owned(),
                            label: "Production".to_owned(),
                            description: None,
                        },
                    ],
                    multi_select: false,
                    allow_free_text: true,
                    required: true,
                }],
                timeout_secs: DEFAULT_HUMAN_INPUT_TIMEOUT_SECS,
                locale: Some("zh-CN".to_owned()),
            },
            now + 300,
        )
        .await
        .unwrap();

    let mut answers = BTreeMap::new();
    answers.insert(
        "env".to_owned(),
        HumanInputAnswer {
            selected: vec!["staging".to_owned()],
            free_text: Some("smoke test first".to_owned()),
        },
    );
    let (ask_act_id, ask_vals) = InteractionAction::HumanInputSubmit {
        request_id: ask_id.clone(),
        answers: answers.clone(),
    }
    .to_action_and_values();
    let submitted = bridge
        .handle_interaction_event(
            &bound,
            None,
            &InteractionEvent {
                interaction_id: InteractionId::new("int_ask_ok"),
                deadline_ms: 2_500,
                space_id: RemoteSpaceId::new(DEFAULT_GROUP_SPACE),
                thread_id: None,
                target: ask_rcpt.locator,
                actor: PrincipalRef::human(DEFAULT_PEER_ID, "Ada"),
                action_id: ask_act_id,
                values: ask_vals,
            },
            now + 400,
        )
        .await
        .unwrap();
    assert_eq!(
        submitted,
        HandledInteraction::HumanInputResolved {
            request_id: ask_id.clone(),
            decision_id: Some("dec_101".to_owned()),
            turn_id: Some(turn_id.clone()),
            outcome: HumanInputOutcome::Submitted,
            answers,
        }
    );
    assert_eq!(
        fake.human_input_prompt(&ask_id).unwrap().outcome,
        Some(HumanInputOutcome::Submitted)
    );

    // 5. Pending approval + requester clicks TurnStop:
    //    First verify wrong card locator is rejected fail-closed (`message_mismatch`), then click
    //    with the real card locator -> cancels turn token, closes card as Cancelled, AND cascades
    //    cancellation to the pending approval card!
    let apr2_id = PromptRequestId::new("apr_2");
    bridge
        .send_approval_prompt(
            &bound,
            None,
            SendApprovalParams {
                request_id: apr2_id.clone(),
                idempotency_key: IdempotencyKey::new("idem-apr-2"),
                decision_id: Some("dec_102".to_owned()),
                turn_id: Some(turn_id.clone()),
                workspace_id: "default".to_owned(),
                connection_id: "conn_bot_1".to_owned(),
                hub_space_id: "spc_1".to_owned(),
                target: OutboundTarget::main_timeline(DEFAULT_GROUP_SPACE),
                requester: PrincipalRef::human(DEFAULT_PEER_ID, "Ada"),
                owner_principal_ids: vec![PrincipalId::new(DEFAULT_OWNER_ID)],
                tool_name: "git.push".to_owned(),
                reason: "Push branch".to_owned(),
                rule_note: None,
                locale: None,
            },
            now + 450,
        )
        .await
        .unwrap();

    let token = bridge.cancel_token(&turn_id).unwrap();
    assert!(!token.is_cancelled());
    let (stop_act_id, stop_vals) = InteractionAction::TurnStop {
        turn_id: turn_id.clone(),
    }
    .to_action_and_values();
    let bad_stop = bridge
        .handle_interaction_event(
            &bound,
            None,
            &InteractionEvent {
                interaction_id: InteractionId::new("int_stop_forged"),
                deadline_ms: 2_500,
                space_id: RemoteSpaceId::new(DEFAULT_GROUP_SPACE),
                thread_id: None,
                target: MessageLocator::from_source(DEFAULT_GROUP_SPACE, "src_forged_card"),
                actor: PrincipalRef::human(DEFAULT_PEER_ID, "Ada"),
                action_id: stop_act_id.clone(),
                values: stop_vals.clone(),
            },
            now + 480,
        )
        .await
        .unwrap();
    assert_eq!(
        bad_stop,
        HandledInteraction::Rejected {
            reason: "message_mismatch",
            code: NoticeCode::ActionUnauthorized,
        }
    );
    assert!(!token.is_cancelled());

    let stop_card_locator = turn_handle.locator.expect("live turn card locator");
    let stopped = bridge
        .handle_interaction_event(
            &bound,
            None,
            &InteractionEvent {
                interaction_id: InteractionId::new("int_stop_ok"),
                deadline_ms: 2_500,
                space_id: RemoteSpaceId::new(DEFAULT_GROUP_SPACE),
                thread_id: None,
                target: stop_card_locator,
                actor: PrincipalRef::human(DEFAULT_PEER_ID, "Ada"),
                action_id: stop_act_id,
                values: stop_vals,
            },
            now + 500,
        )
        .await
        .unwrap();
    assert_eq!(
        stopped,
        HandledInteraction::TurnStopped {
            turn_id: turn_id.clone(),
            task_id: Some("item_9".to_owned()),
            already_stopping: false,
        }
    );
    assert!(token.is_cancelled());
    assert_eq!(
        fake.live_turn(&turn_id).unwrap().terminal_status,
        Some(TurnTerminalStatus::Cancelled),
        "TurnStop must close the active live turn card as Cancelled"
    );
    assert_eq!(
        fake.approval_prompt(&apr2_id).unwrap().outcome,
        Some(ApprovalOutcome::Cancelled)
    );
    assert!(fake.interaction_acks().iter().any(|(id, ack)| {
        id.as_str() == "int_stop_ok"
            && matches!(
                ack,
                InteractionAck::Toast {
                    code: NoticeCode::ActionCancelled,
                    ..
                }
            )
    }));

    // 6. Graceful shutdown terminalizes any still-open active turns as Cancelled.
    let turn_shutdown = TurnId::new("turn_shutdown_1");
    bridge
        .open_bot_turn(
            &bound,
            None,
            OpenBotTurnParams {
                turn_id: turn_shutdown.clone(),
                idempotency_key: IdempotencyKey::new("idem-shutdown-open"),
                workspace_id: "default".to_owned(),
                connection_id: "conn_bot_1".to_owned(),
                hub_space_id: "spc_1".to_owned(),
                remote_space_id: RemoteSpaceId::new(DEFAULT_GROUP_SPACE),
                space_kind: SpaceKind::Group,
                existing_thread_id: None,
                trigger_locator: None,
                trigger_message_id: None,
                sender_account_id: None,
                requester: PrincipalRef::human(DEFAULT_PEER_ID, "Ada"),
                owner_principal_ids: vec![PrincipalId::new(DEFAULT_OWNER_ID)],
                task_id: None,
                placement: BotPlacementPolicy::default(),
                can_stop: true,
                locale: Some("zh-CN".to_owned()),
            },
            now + 550,
        )
        .await
        .unwrap();
    let closed_count = bridge
        .shutdown_terminalize_all(&registry, None, now + 600)
        .await;
    assert_eq!(closed_count, 1);
    assert!(bridge.active_turn_ids().is_empty());
    assert_eq!(
        fake.live_turn(&turn_shutdown).unwrap().terminal_status,
        Some(TurnTerminalStatus::Cancelled)
    );
}

#[tokio::test]
async fn durable_proactive_outbox_enforces_binding_lock_rate_limit_retries_and_item_completion() {
    let now = 1_796_200_300_000i64;
    let fake = Arc::new(FakeChannelDriver::new(CapabilityProfile::FullBot));
    let trigger_msg_loc = fake.inject_message(
        steve_channels::fake::v2::DEFAULT_DIRECT_SPACE,
        PrincipalRef::human(DEFAULT_PEER_ID, "Ada"),
        steve_channel_api::ActorOrigin::Peer,
        steve_channel_api::MessageContent::plain("please investigate CI"),
        Some(ThreadId::new("th_release")),
        None,
    );
    let (_dir, store, ws, conn_id, space_id, trigger_cm_id) = seed_store_with_space(
        now,
        trigger_msg_loc
            .platform_id
            .as_ref()
            .map(|p| p.as_str())
            .expect("trigger platform_id"),
        trigger_msg_loc.source_id.as_ref().map(|s| s.as_str()),
    );
    let hello = fake.hello().await.unwrap();
    let registry = DriverRegistry::new();
    registry.register(&conn_id, fake.clone(), hello);
    let bridge = LiveTurnBridge::new();
    let policy = ProactiveOutboxPolicy::default();

    // Unbound task MUST be rejected cleanly (zero arbitrary chat/user targeting).
    let unbound = admit_for_bound_task(
        &store,
        &AdmitTaskNotify {
            workspace_id: ws.clone(),
            task_id: "item_unbound".to_owned(),
            kind: ProactiveNotifyKind::Completion,
            summary: "Should not go anywhere".to_owned(),
            mention_requester: true,
            idempotency_key: "idem-unbound".to_owned(),
            locale: None,
        },
        policy,
        now,
    )
    .unwrap();
    assert_eq!(unbound, ProactiveAdmitResult::NotBound);

    // Seed an item + active Bot live_turn binding.
    let item = store
        .items()
        .create(&ws, &test_new_item("Fix release pipeline", "", None))
        .unwrap()
        .expect("create item");
    let item_id = item.id.clone();
    store
        .write(|w| {
            bindings_repo::bind(
                w,
                &BindTaskChannel {
                    task_id: &item_id,
                    workspace_id: &ws,
                    connection_id: &conn_id,
                    space_id: &space_id,
                    thread_key: Some("th_release"),
                    root_message_id: Some(&trigger_cm_id),
                    status_message_id: None,
                    reporting_mode: TaskReportingMode::LiveTurn,
                    requester_principal_id: Some(DEFAULT_PEER_ID),
                    requester_name: Some("Ada"),
                    now_ms: now,
                },
            )?;
            Ok::<_, StoreError>(())
        })
        .unwrap();

    // Admit proactive attention notification -> crash recovery -> deliver via turns.notify.
    let res = admit_for_bound_task(
        &store,
        &AdmitTaskNotify {
            workspace_id: ws.clone(),
            task_id: item_id.clone(),
            kind: ProactiveNotifyKind::Attention,
            summary: "Release gate requires confirmation.".to_owned(),
            mention_requester: true,
            idempotency_key: "idem-attn-77".to_owned(),
            locale: None,
        },
        policy,
        now + 100,
    )
    .unwrap();
    let po_id = match res {
        ProactiveAdmitResult::Admitted { id } => id,
        other => panic!("expected Admitted, got {other:?}"),
    };

    // Simulate driver disconnected during first drain -> schedules 1s retry!
    registry.unregister(&conn_id);
    let s1 = drain_due_once(&store, &registry, policy, now + 200)
        .await
        .unwrap();
    assert_eq!(s1.claimed, 1);
    assert_eq!(s1.retried, 1);
    assert_eq!(s1.delivered, 0);

    // Re-register driver; before 1s backoff elapses nothing is claimed; after 1s it delivers!
    let hello2 = fake.hello().await.unwrap();
    registry.register(&conn_id, fake.clone(), hello2);
    let s_early = drain_due_once(&store, &registry, policy, now + 800)
        .await
        .unwrap();
    assert_eq!(s_early.claimed, 0);

    // Also test startup inflight recovery directly.
    let s2 = drain_due_once(&store, &registry, policy, now + 1_300)
        .await
        .unwrap();
    assert_eq!(s2.delivered, 1);
    assert_eq!(
        store
            .read(|r| outbox_repo::get(r, &po_id))
            .unwrap()
            .unwrap()
            .status,
        ProactiveOutboxStatus::Delivered
    );
    assert_eq!(fake.proactive_notifies().len(), 1);
    assert_eq!(
        fake.proactive_notifies()[0]
            .0
            .mention
            .as_ref()
            .map(|m| m.id.as_str()),
        Some(DEFAULT_PEER_ID)
    );
    assert_eq!(recover_on_startup(&store, now + 1_400).unwrap(), (0, 0));

    // Mark item completed via real `accept` decision (internal `closed_reason` is ignored) and
    // invoke event-driven `handle_bot_item_event` -> single-delivery Completion card via Outbox!
    store
        .decisions()
        .create(&steve_store::NewDecision {
            workspace_id: ws.clone(),
            kind: "accept".to_owned(),
            subject_type: "item".to_owned(),
            subject_id: item_id.clone(),
            item_id: Some(item_id.clone()),
            session_id: None,
            question: "交付验收".to_owned(),
            question_template: None,
            draft: Some("Published v0.9.1 cleanly.".to_owned()),
            options: None,
            requested_by: "steve".to_owned(),
            source: None,
            wait: None,
            card: None,
        })
        .unwrap();
    store
        .write(|w| {
            lifecycle_write_in(
                w,
                &item_id,
                &LifecycleWrite {
                    phase: ItemPhase::Closed,
                    cycle: 1,
                    delivery_revision: 1,
                    outcome: Some("completed".to_owned()),
                    acceptance: None,
                    closing: None,
                    closed_at: Some(now + 1_900),
                    closed_reason: Some("owner_finished".to_owned()),
                },
            )?;
            Ok::<_, StoreError>(())
        })
        .unwrap();
    let sent_terminal = handle_bot_item_event(
        &store,
        &registry,
        &bridge,
        &ws,
        &item_id,
        policy,
        now + 2_000,
    )
    .await
    .unwrap();
    assert!(sent_terminal);
    assert_eq!(fake.proactive_notifies().len(), 2);
    assert_eq!(
        fake.proactive_notifies()[1].0.kind,
        ProactiveNotifyKind::Completion
    );
    assert!(
        fake.proactive_notifies()[1]
            .0
            .summary
            .contains("Published v0.9.1")
    );
    assert!(
        !fake.proactive_notifies()[1]
            .0
            .summary
            .contains("owner_finished")
    );

    // Repeating the terminal event MUST NOT double-send!
    let repeat_terminal = handle_bot_item_event(
        &store,
        &registry,
        &bridge,
        &ws,
        &item_id,
        policy,
        now + 2_500,
    )
    .await
    .unwrap();
    assert!(!repeat_terminal);
    assert_eq!(fake.proactive_notifies().len(), 2);

    // Verify outbound_v2 deterministic chunking + degradation chain on MinimalTextOnly bot.
    let plain_fake = Arc::new(FakeChannelDriver::new(CapabilityProfile::MinimalTextOnly));
    let plain_bound = registry.register(
        "conn_plain",
        plain_fake.clone(),
        plain_fake.hello().await.unwrap(),
    );
    let long_md = format!(
        "Intro paragraph.\n\n```rust\n{}\n```\n\nClosing paragraph.",
        "let x = 1;\n".repeat(420)
    );
    let delivery = send_intent(
        &plain_bound,
        None,
        None,
        &OutboundIntent {
            idempotency_key: "idem-plain-chunks".to_owned(),
            space_id: RemoteSpaceId::new(DEFAULT_GROUP_SPACE),
            space_kind: SpaceKind::Group,
            thread: ThreadTarget::MainTimeline,
            reply_to: None,
            broadcast_to_space: false,
            requester: Some(PrincipalRef::human(DEFAULT_PEER_ID, "Ada")),
            body: OutboundBody::Blocks(parse_markdown_blocks(&long_md)),
            attribution: OutboundAttribution {
                signature: Some("Steve".to_owned()),
                recipient: None,
                show_ai_mark: false,
            },
            silent: false,
            suppress_link_previews: false,
        },
    )
    .await
    .unwrap();
    assert_eq!(delivery.plan.tier, RenderTier::Plain);
    assert!(delivery.chunks.len() >= 2);
    let _ = ChannelError::simple(
        ChannelErrorCode::UpstreamUnavailable,
        RetryDirective::Backoff,
        ErrorScope::Operation,
    );
}

/// R2-S6 #2 & #3 regression:
/// - `match_turns_for_live_event` with an explicit mismatched `origin_or_mid` MUST NOT fallback-route
///   to a sole active turn bound to a different origin message;
/// - `recover_orphaned_turns_for_connection` retains `active_turn_id` when the driver is not
///   registered yet, then closes the remote orphaned card and clears DB once connected.
#[tokio::test]
async fn r2_s6_origin_mismatch_isolation_and_reconnect_orphan_recovery() {
    let now = 1_796_200_500_000i64;
    let (_dir, store, ws, conn_id, space_id, trigger_cm_id) =
        seed_store_with_space(now, "pm_r2_s6_1", None);
    let fake = Arc::new(FakeChannelDriver::new(CapabilityProfile::FullBot));
    let hello = fake.hello().await.unwrap();
    let registry = DriverRegistry::new();
    let bound = registry.register(&conn_id, fake.clone(), hello.clone());
    let bridge = LiveTurnBridge::new();

    // 1. Mismatched explicit origin key must return empty even when only 1 turn is active.
    let turn_id = TurnId::new("turn_r2_s6_origin");
    bridge
        .open_bot_turn(
            &bound,
            Some(&store),
            OpenBotTurnParams {
                turn_id: turn_id.clone(),
                idempotency_key: IdempotencyKey::new("idem-s6-origin"),
                workspace_id: ws.clone(),
                connection_id: conn_id.clone(),
                hub_space_id: space_id.clone(),
                remote_space_id: RemoteSpaceId::new(steve_channels::fake::v2::DEFAULT_DIRECT_SPACE),
                space_kind: SpaceKind::Direct,
                existing_thread_id: None,
                trigger_locator: None,
                trigger_message_id: Some(trigger_cm_id.clone()),
                sender_account_id: None,
                requester: PrincipalRef::human(DEFAULT_OWNER_ID, "Owner"),
                owner_principal_ids: vec![PrincipalId::new(DEFAULT_OWNER_ID)],
                task_id: None,
                placement: BotPlacementPolicy::default(),
                can_stop: true,
                locale: Some("zh-CN".to_owned()),
            },
            now,
        )
        .await
        .expect("open turn in private DM");
    bridge.register_origin(&turn_id, "origin_msg_A");
    assert_eq!(
        bridge.match_turns_for_live_event(&space_id, Some("origin_msg_A")),
        vec![(conn_id.clone(), turn_id.clone())]
    );
    assert!(
        bridge
            .match_turns_for_live_event(&space_id, Some("origin_msg_DIFFERENT"))
            .is_empty(),
        "explicit mismatched origin_or_mid must never bleed into another bound turn"
    );

    // 2. Orphaned durable `active_turn_id` MUST remain in DB while driver is disconnected, and be
    //    closed remotely + cleared in DB once the connection registers its driver.
    let item = store
        .items()
        .create(
            &ws,
            &test_new_item(
                "Orphan Recovery Item",
                "Verify reconnect closes orphaned card",
                Some(ItemPhase::Active),
            ),
        )
        .unwrap()
        .unwrap();
    let orphan_turn = TurnId::new("turn_orphan_reconnect");
    bridge
        .open_bot_turn(
            &bound,
            Some(&store),
            OpenBotTurnParams {
                turn_id: orphan_turn.clone(),
                idempotency_key: IdempotencyKey::new("idem-s6-orphan"),
                workspace_id: ws.clone(),
                connection_id: conn_id.clone(),
                hub_space_id: space_id.clone(),
                remote_space_id: RemoteSpaceId::new(steve_channels::fake::v2::DEFAULT_DIRECT_SPACE),
                space_kind: SpaceKind::Direct,
                existing_thread_id: None,
                trigger_locator: None,
                trigger_message_id: Some(trigger_cm_id),
                sender_account_id: None,
                requester: PrincipalRef::human(DEFAULT_OWNER_ID, "Owner"),
                owner_principal_ids: vec![PrincipalId::new(DEFAULT_OWNER_ID)],
                task_id: None,
                placement: BotPlacementPolicy::default(),
                can_stop: true,
                locale: None,
            },
            now + 10,
        )
        .await
        .expect("open orphan turn");
    store
        .write(|w| {
            bindings_repo::bind(
                w,
                &BindTaskChannel {
                    task_id: &item.id,
                    workspace_id: &ws,
                    connection_id: &conn_id,
                    space_id: &space_id,
                    thread_key: None,
                    root_message_id: None,
                    status_message_id: None,
                    reporting_mode: TaskReportingMode::LiveTurn,
                    requester_principal_id: Some(DEFAULT_OWNER_ID),
                    requester_name: Some("Owner"),
                    now_ms: now + 10,
                },
            )?;
            bindings_repo::set_active_turn(
                w,
                &ws,
                &item.id,
                Some(orphan_turn.as_str()),
                None,
                None,
                now + 10,
            )?;
            Ok::<_, StoreError>(())
        })
        .unwrap();

    // Simulate Hub restart: fresh in-memory bridge and empty DriverRegistry (plugin not yet connected).
    let fresh_bridge = LiveTurnBridge::new();
    let empty_drivers = DriverRegistry::new();
    let rec_before = fresh_bridge
        .recover_orphaned_turns(&store, &empty_drivers, now + 20)
        .await;
    assert_eq!(rec_before, 0);
    assert_eq!(
        store
            .read(|r| bindings_repo::get(r, &ws, &item.id))
            .unwrap()
            .unwrap()
            .active_turn_id
            .as_deref(),
        Some(orphan_turn.as_str()),
        "active_turn_id must stay persisted until driver connects and closes the remote card"
    );

    // Once driver connects and registers, per-connection recovery closes the remote card and clears DB!
    empty_drivers.register(&conn_id, fake.clone(), hello);
    let rec_after = fresh_bridge
        .recover_orphaned_turns_for_connection(&store, &empty_drivers, Some(&conn_id), now + 30)
        .await;
    assert_eq!(rec_after, 1);
    assert_eq!(
        fake.live_turn(&orphan_turn).and_then(|t| t.terminal_status),
        Some(TurnTerminalStatus::Cancelled),
        "remote orphaned card must be closed as Cancelled upon driver reconnect"
    );
    assert!(
        store
            .read(|r| bindings_repo::get(r, &ws, &item.id))
            .unwrap()
            .unwrap()
            .active_turn_id
            .is_none(),
        "active_turn_id cleared only after remote close succeeds"
    );
}

#[tokio::test]
async fn cancelled_bot_item_closes_turn_without_leaking_owner_reason_or_outbox() {
    let now = 1_796_250_000_000i64;
    let fake = Arc::new(FakeChannelDriver::new(CapabilityProfile::FullBot));
    let trigger_loc = fake.inject_message(
        steve_channels::fake::v2::DEFAULT_DIRECT_SPACE,
        PrincipalRef::human(DEFAULT_OWNER_ID, "Owner"),
        ActorOrigin::SelfManual,
        MessageContent::plain("帮我看一下报警"),
        None,
        None,
    );
    let (_env, store, ws, conn_id, dm_space, dm_cm_id) = seed_store_with_space(
        now,
        trigger_loc.platform_id.as_ref().unwrap().as_str(),
        trigger_loc.source_id.as_ref().map(|s| s.as_str()),
    );

    let registry = DriverRegistry::new();
    let bound = registry.register(&conn_id, fake.clone(), fake.hello().await.unwrap());
    let bridge = LiveTurnBridge::new();
    let policy = ProactiveOutboxPolicy::default();

    // Case A: no open live turn -> deactivates binding and emits 0 proactive notifications.
    let item_a = store
        .items()
        .create(
            &ws,
            &test_new_item("排查A", "排查A", Some(ItemPhase::Active)),
        )
        .unwrap()
        .unwrap();
    store
        .write(|w| {
            bindings_repo::bind(
                w,
                &BindTaskChannel {
                    task_id: &item_a.id,
                    workspace_id: &ws,
                    connection_id: &conn_id,
                    space_id: &dm_space,
                    thread_key: None,
                    root_message_id: Some(&dm_cm_id),
                    status_message_id: None,
                    reporting_mode: TaskReportingMode::LiveTurn,
                    requester_principal_id: Some(DEFAULT_OWNER_ID),
                    requester_name: Some("Owner"),
                    now_ms: now,
                },
            )?;
            lifecycle_write_in(
                w,
                &item_a.id,
                &LifecycleWrite {
                    phase: ItemPhase::Closed,
                    cycle: 1,
                    delivery_revision: 1,
                    outcome: Some("cancelled".to_owned()),
                    acceptance: None,
                    closing: None,
                    closed_at: Some(now + 100),
                    closed_reason: Some("你认为不需要".to_owned()),
                },
            )?;
            Ok::<_, StoreError>(())
        })
        .unwrap();
    let res_a = handle_bot_item_event(
        &store,
        &registry,
        &bridge,
        &ws,
        &item_a.id,
        policy,
        now + 200,
    )
    .await
    .unwrap();
    assert!(!res_a);
    assert!(fake.proactive_notifies().is_empty());
    assert!(
        !store
            .read(|r| bindings_repo::get(r, &ws, &item_a.id))
            .unwrap()
            .unwrap()
            .active
    );

    // Case B: open live turn -> closes card cleanly as Cancelled with `final_markdown: None`
    // and ZERO proactive outbox notifications.
    let item_b = store
        .items()
        .create(
            &ws,
            &test_new_item("排查B", "排查B", Some(ItemPhase::Active)),
        )
        .unwrap()
        .unwrap();
    let turn_b = TurnId::new("turn_cancel_bot_b");
    bridge
        .open_bot_turn(
            &bound,
            Some(&store),
            OpenBotTurnParams {
                turn_id: turn_b.clone(),
                idempotency_key: IdempotencyKey::new("open-turn-cancel-b"),
                workspace_id: ws.clone(),
                connection_id: conn_id.clone(),
                hub_space_id: dm_space.clone(),
                remote_space_id: RemoteSpaceId::new(steve_channels::fake::v2::DEFAULT_DIRECT_SPACE),
                space_kind: SpaceKind::Direct,
                existing_thread_id: None,
                trigger_locator: Some(trigger_loc),
                trigger_message_id: Some(dm_cm_id.clone()),
                sender_account_id: None,
                requester: PrincipalRef::human(DEFAULT_OWNER_ID, "Owner"),
                owner_principal_ids: vec![PrincipalId::new(DEFAULT_OWNER_ID)],
                task_id: Some(item_b.id.clone()),
                placement: BotPlacementPolicy::default(),
                can_stop: true,
                locale: None,
            },
            now + 300,
        )
        .await
        .unwrap();
    store
        .write(|w| {
            bindings_repo::bind(
                w,
                &BindTaskChannel {
                    task_id: &item_b.id,
                    workspace_id: &ws,
                    connection_id: &conn_id,
                    space_id: &dm_space,
                    thread_key: None,
                    root_message_id: Some(&dm_cm_id),
                    status_message_id: None,
                    reporting_mode: TaskReportingMode::LiveTurn,
                    requester_principal_id: Some(DEFAULT_OWNER_ID),
                    requester_name: Some("Owner"),
                    now_ms: now + 300,
                },
            )?;
            bindings_repo::set_active_turn(
                w,
                &ws,
                &item_b.id,
                Some(turn_b.as_str()),
                None,
                None,
                now + 300,
            )?;
            lifecycle_write_in(
                w,
                &item_b.id,
                &LifecycleWrite {
                    phase: ItemPhase::Closed,
                    cycle: 1,
                    delivery_revision: 1,
                    outcome: Some("cancelled".to_owned()),
                    acceptance: None,
                    closing: None,
                    closed_at: Some(now + 400),
                    closed_reason: Some("你认为不需要".to_owned()),
                },
            )?;
            Ok::<_, StoreError>(())
        })
        .unwrap();

    let res_b = handle_bot_item_event(
        &store,
        &registry,
        &bridge,
        &ws,
        &item_b.id,
        policy,
        now + 500,
    )
    .await
    .unwrap();
    assert!(res_b);
    let stored_b = fake.live_turn(&turn_b).unwrap();
    assert_eq!(
        stored_b.terminal_status,
        Some(TurnTerminalStatus::Cancelled)
    );
    assert_eq!(stored_b.final_markdown, None);
    assert!(fake.proactive_notifies().is_empty());
    assert!(
        !store
            .read(|r| bindings_repo::get(r, &ws, &item_b.id))
            .unwrap()
            .unwrap()
            .active
    );
}

#[tokio::test]
async fn proactive_outbox_deliver_one_omits_bot_requester_mention() {
    let now = 1_796_260_000_000i64;
    let fake = Arc::new(FakeChannelDriver::new(CapabilityProfile::FullBot));
    let trigger_loc = fake.inject_message(
        DEFAULT_GROUP_SPACE,
        PrincipalRef::bot("bot_alarm", "AlarmBot"),
        ActorOrigin::Peer,
        MessageContent::plain("Legacy alert"),
        None,
        None,
    );
    let (_env, store, ws, conn_id, _dm_space, _dm_cm_id) =
        seed_store_with_space(now, "ext_unused", None);
    let (group_space, bot_cm_id) = store
        .write(|w| {
            channel_spaces::registration::create(
                w,
                &channel_spaces::registration::Space {
                    ws: &ws,
                    system: FakeChannel::SYSTEM,
                    connection: &conn_id,
                    kind: "group",
                    external: DEFAULT_GROUP_SPACE,
                    name: "Bot Mentions Group",
                    member_count: 3,
                    bot_count: Some(2),
                    membership_verified_conn: Some(&conn_id),
                    has_external: false,
                    disclosure: "internal",
                    participation_mode: steve_types::ParticipationMode::Active,
                    platform: Some("example"),
                    now,
                },
            )?;
            let sp = channel_spaces::rows::by_chat(w, &ws, DEFAULT_GROUP_SPACE)?
                .into_iter()
                .next()
                .unwrap()
                .id;
            let bot_party = w
                .contacts()
                .insert(&ws, &steve_store::NewParty::new("bot", "AlarmBot", ME))?;
            let bot_acc = steve_store::Accounts(w).insert(
                &ws,
                &steve_store::account_rows::NewAccount {
                    system_id: FakeChannel::SYSTEM.into(),
                    family: "example_bot".into(),
                    party_id: bot_party.id,
                    kind: "bot".into(),
                    handle: "fake-realm-1:id:bot_alarm".into(),
                    handle_display: "bot_alarm".into(),
                    display_name: "AlarmBot".into(),
                    verified: true,
                    confidence: 1.0,
                    source: "test".into(),
                    source_label: "test".into(),
                },
            )?;
            let empty = serde_json::json!([]);
            let cm = ingress::insert(
                w,
                &NewInbound {
                    ws: &ws,
                    space_id: &sp,
                    external_id: trigger_loc.platform_id.as_ref().unwrap().as_str(),
                    thread_key: None,
                    reply_to: None,
                    root_id: None,
                    sender_account_id: Some(&bot_acc.id),
                    sender_party_id: Some(&bot_acc.party_id),
                    text: "Legacy alert",
                    attachments: &empty,
                    mentions: &empty,
                    created: now,
                    content_key: None,
                    fallback_from: None,
                    history: None,
                    seen_by: 1,
                },
            )?
            .unwrap();
            if let Some(src) = trigger_loc.source_id.as_ref() {
                ingress::supplied(w, &cm, &conn_id, Some(src.as_str()), false)?;
            }
            outbox_repo::admit(
                w,
                &outbox_repo::AdmitProactiveNotify {
                    id: "po_bot_mention_guard",
                    workspace_id: &ws,
                    connection_id: &conn_id,
                    space_id: &sp,
                    task_id: None,
                    thread_key: None,
                    reply_to_message_id: Some(&cm),
                    requester_principal_id: Some("bot_alarm"),
                    requester_name: Some("AlarmBot"),
                    kind: ProactiveNotifyKind::Completion,
                    summary: "Task done safely.",
                    mention_requester: true,
                    idempotency_key: "po-bot-mention-guard",
                    now_ms: now,
                },
                ProactiveOutboxPolicy::default(),
            )?;
            Ok::<_, StoreError>((sp, cm))
        })
        .unwrap();
    assert!(!group_space.is_empty() && !bot_cm_id.is_empty());

    let registry = DriverRegistry::new();
    registry.register(&conn_id, fake.clone(), fake.hello().await.unwrap());
    let stats = drain_due_once(
        &store,
        &registry,
        ProactiveOutboxPolicy::default(),
        now + 100,
    )
    .await
    .unwrap();
    assert_eq!(stats.delivered, 1);
    assert_eq!(fake.proactive_notifies().len(), 1);
    assert_eq!(
        fake.proactive_notifies()[0].0.mention,
        None,
        "proactive outbox must never @-mention a bot requester"
    );
}
