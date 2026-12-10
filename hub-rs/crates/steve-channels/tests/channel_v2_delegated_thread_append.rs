//! End-to-end acceptance tests for DelegatedUser (`Mode::Own`) same-thread key-node appends:
//! 1. Three-message full long-task loop (handoff + single concise milestone + mandatory
//!    `@requester` multi-paragraph final report with evidence URLs; zero cards, zero `live_turn`
//!    calls, shared `thread_id`, Ack -> Done reactions).
//! 2. Space `[AI]` mark toggle (`show_ai_mark` on/off controls `🤖 ` prefix on every message).
//! 3. Strict conversation-language consistency (English thread stays 100% English; Chinese thread
//!    stays 100% Chinese).
//! 4. Cooldown, dedup, and single-delivery terminal guard (15s milestone debounce, 5min identical
//!    error dedup, single terminal summary even on repeated `WorkEvent::Item`).
//! 5. Withdrawn-root fail-closed stop (`MessageNotFound` deactivates binding and never degrades to
//!    `ThreadTarget::MainTimeline`).
//! 6. Deterministic >4000-char chunking preserving fenced code blocks, evidence links, `(k/N)`
//!    markers, per-chunk `🤖 ` prefix, and chunk-1-only `@requester` mention.

use std::sync::Arc;

use steve_channel_api::{
    ActorOrigin, ChannelDriver, ChannelError, ChannelErrorCode, ContentBlock, ErrorScope,
    InlineNode, MentionTarget, MessageContent, PrincipalRef, RemoteSpaceId, RetryDirective,
    SpaceKind, ThreadTarget,
};
use steve_channels::drivers::DriverRegistry;
use steve_channels::fake::channel::FakeChannel;
use steve_channels::fake::v2::{
    CapabilityProfile, DEFAULT_GROUP_SPACE, DEFAULT_PEER_ID, FakeChannelDriver,
};
use steve_channels::thread_append::{
    AI_MARK_PREFIX, ConversationLanguage, THREAD_APPEND_MAX_TEXT_CHARS, TerminalSummarySections,
    ThreadAppendCoordinator, ThreadAppendNode, ThreadAppendOutcome, ThreadAppendPolicy,
    ThreadAppendStartParams,
};
use steve_modules::testkit::{ME, TestEnv, WS, caller};
use steve_store::channel_message_repo::ingress::{self, NewInbound};
use steve_store::channel_spaces::preferences::{self as space_prefs, Preference};
use steve_store::channel_spaces::{self, registration};
use steve_store::channel_task_bindings::{self as bindings_repo, TaskStage};
use steve_store::{LifecycleWrite, NewItem, Store, StoreError, lifecycle_write_in};
use steve_types::ItemPhase;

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

fn seed_delegated_space(
    now_ms: i64,
    trigger_external_id: &str,
    trigger_source_id: Option<&str>,
    trigger_text: &str,
) -> (TestEnv, Store, String, String, String, String) {
    let env = TestEnv::new(|_| {});
    let store = env.store().clone();
    let (conn_id, _acc_id) =
        FakeChannel::seed_connection(&store, &caller(WS, ME), Some("u_owner_personal"))
            .expect("seed personal delegated connection");
    let ws = WS.to_owned();

    let (space_id, trigger_cm_id) = store
        .write(|w| {
            registration::create(
                w,
                &registration::Space {
                    ws: &ws,
                    system: FakeChannel::SYSTEM,
                    connection: &conn_id,
                    kind: "group",
                    external: DEFAULT_GROUP_SPACE,
                    name: "Release Ops",
                    member_count: 5,
                    bot_count: Some(0),
                    membership_verified_conn: None,
                    has_external: false,
                    disclosure: "internal",
                    participation_mode: steve_types::ParticipationMode::Active,
                    platform: Some("example"),
                    now: now_ms,
                },
            )?;
            let space_id = channel_spaces::rows::by_chat(w, &ws, DEFAULT_GROUP_SPACE)?
                .into_iter()
                .next()
                .expect("created space")
                .id;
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
                    text: trigger_text,
                    attachments: &empty,
                    mentions: &empty,
                    created: now_ms,
                    content_key: None,
                    fallback_from: None,
                    history: None,
                    seen_by: 1,
                },
            )?
            .expect("insert trigger message");
            if let Some(src) = trigger_source_id {
                ingress::supplied(w, &cm_id, &conn_id, Some(src), false)?;
            }
            Ok::<_, StoreError>((space_id, cm_id))
        })
        .expect("seed delegated space");

    (env, store, ws, conn_id, space_id, trigger_cm_id)
}

fn has_card_block(content: &MessageContent) -> bool {
    content
        .blocks
        .iter()
        .any(|b| matches!(b, ContentBlock::Card { .. }))
}

fn has_user_mention(content: &MessageContent, principal_id: &str) -> bool {
    content.blocks.iter().any(|b| match b {
        ContentBlock::Paragraph { inlines } => inlines.iter().any(|n| {
            matches!(
                n,
                InlineNode::Mention {
                    target: MentionTarget::User { principal, .. }
                } if principal.id.as_str() == principal_id
            )
        }),
        _ => false,
    })
}

fn contains_cjk(s: &str) -> bool {
    s.chars()
        .any(|ch| matches!(ch, '\u{3400}'..='\u{4DBF}' | '\u{4E00}'..='\u{9FFF}'))
}

#[tokio::test]
async fn acceptance_1_three_message_chinese_thread_loop_matches_owner_example() {
    let now = 1_796_300_000_000i64;
    let fake = Arc::new(FakeChannelDriver::new(CapabilityProfile::DelegatedUser));
    let trigger_text = "! 修一下";
    let trigger_loc = fake.inject_message(
        DEFAULT_GROUP_SPACE,
        PrincipalRef::human(DEFAULT_PEER_ID, "Ada"),
        ActorOrigin::Peer,
        MessageContent::plain(trigger_text),
        None,
        None,
    );
    let (_env, store, ws, conn_id, space_id, trigger_cm_id) = seed_delegated_space(
        now,
        trigger_loc.platform_id.as_ref().unwrap().as_str(),
        trigger_loc.source_id.as_ref().map(|s| s.as_str()),
        trigger_text,
    );
    let registry = DriverRegistry::new();
    let bound = registry.register(&conn_id, fake.clone(), fake.hello().await.unwrap());
    let coord = ThreadAppendCoordinator::new();
    let policy = ThreadAppendPolicy::default();

    // 1. Immediate handoff confirmation + Ack reaction.
    let started = coord
        .start_bound_task(
            &store,
            &bound,
            ThreadAppendStartParams {
                workspace_id: ws.clone(),
                task_id: "item_example_1".to_owned(),
                connection_id: conn_id.clone(),
                hub_space_id: space_id.clone(),
                remote_space_id: RemoteSpaceId::new(DEFAULT_GROUP_SPACE),
                space_kind: SpaceKind::Group,
                existing_thread_id: None,
                trigger_locator: Some(trigger_loc.clone()),
                trigger_message_id: Some(trigger_cm_id),
                sender_account_id: None,
                requester: PrincipalRef::human(DEFAULT_PEER_ID, "Ada"),
                trigger_text: trigger_text.to_owned(),
                locale: None,
                show_ai_mark: None,
                idempotency_key: None,
            },
            policy,
            now,
        )
        .await
        .unwrap();
    let thread_id = match started {
        ThreadAppendOutcome::Sent {
            thread_id,
            chunks_sent: 1,
            ..
        } => thread_id.expect("thread created from trigger message"),
        other => panic!("expected Sent(1), got {other:?}"),
    };
    assert_eq!(
        fake.stored_message(&trigger_loc).unwrap().reactions.len(),
        1
    );

    // 2. Single concise mid-flight milestone sentence in Chinese (zero tool spam, zero English mix).
    let ms = coord
        .append_node(
            &store,
            &bound,
            &ws,
            "item_example_1",
            ThreadAppendNode::Milestone {
                text: "修复已推送，接下来等 13:37 的自动发布跑完确认。".to_owned(),
                idempotency_key: None,
            },
            None,
            policy,
            now + 20_000,
        )
        .await
        .unwrap();
    assert!(matches!(
        ms,
        ThreadAppendOutcome::Sent { chunks_sent: 1, .. }
    ));

    // 3. Final multi-paragraph plain-text report with @requester + cause + fix + evidence URLs.
    let final_body = TerminalSummarySections {
        result: "已修复，13:37 的自动发布已完成并验证通过。",
        cause: Some("发布脚本遗漏了构建产物校验步骤导致流水线提前退出。"),
        fix: Some("已补齐校验并在 CI 中回归通过。"),
        evidence_urls: &[
            "https://example.invalid/org/repo/commit/abc1234",
            "https://example.invalid/org/repo/actions/runs/987654",
        ],
    }
    .render(ConversationLanguage::Zh);
    let done = coord
        .append_node(
            &store,
            &bound,
            &ws,
            "item_example_1",
            ThreadAppendNode::Terminal {
                stage: TaskStage::Completed,
                body: final_body,
                mention_requester: true,
                diag_seq: None,
                idempotency_key: None,
            },
            None,
            policy,
            now + 60_000,
        )
        .await
        .unwrap();
    assert!(matches!(
        done,
        ThreadAppendOutcome::Sent { chunks_sent: 1, .. }
    ));

    // Verify all 3 messages: zero live_turn calls, zero cards, same thread_id, exact content shape.
    assert!(fake.live_turns().is_empty());
    let sent = fake.sent_messages();
    assert_eq!(sent.len(), 3);
    for (req, rcpt) in &sent {
        assert!(!has_card_block(&req.content));
        assert!(req.content.plain_fallback.starts_with(AI_MARK_PREFIX));
        assert_eq!(rcpt.thread_id.as_ref(), Some(&thread_id));
    }
    assert!(
        sent[0]
            .0
            .content
            .plain_fallback
            .contains("收到，开始处理：! 修一下")
    );
    assert!(sent[1].0.content.plain_fallback.contains("修复已推送"));
    assert!(has_user_mention(&sent[2].0.content, DEFAULT_PEER_ID));
    assert!(sent[2].0.content.plain_fallback.contains("@Ada"));
    assert!(
        sent[2]
            .0
            .content
            .plain_fallback
            .contains("https://example.invalid/org/repo/commit/abc1234")
    );
    assert!(
        sent[2]
            .0
            .content
            .plain_fallback
            .contains("https://example.invalid/org/repo/actions/runs/987654")
    );
    // Initial intent reaction is preserved while Done is appended without removal.
    let final_reactions = fake.stored_message(&trigger_loc).unwrap().reactions;
    assert_eq!(final_reactions.len(), 2);
    assert_eq!(
        final_reactions[0].2,
        steve_channel_api::EmojiRef::unicode(steve_types::ReactionIntent::Action.emoji())
    );
    assert_eq!(
        final_reactions[1].2,
        steve_channel_api::EmojiRef::unicode(
            steve_channel_api::SemanticReaction::Done.default_unicode()
        )
    );
}

#[tokio::test]
async fn acceptance_2_ai_mark_toggle_controls_robot_prefix_on_every_message() {
    let now = 1_796_300_100_000i64;
    let fake = Arc::new(FakeChannelDriver::new(CapabilityProfile::DelegatedUser));
    let trigger_loc = fake.inject_message(
        DEFAULT_GROUP_SPACE,
        PrincipalRef::human(DEFAULT_PEER_ID, "Ada"),
        ActorOrigin::Peer,
        MessageContent::plain("排查一下延迟"),
        None,
        None,
    );
    let (_env, store, ws, conn_id, space_id, trigger_cm_id) = seed_delegated_space(
        now,
        trigger_loc.platform_id.as_ref().unwrap().as_str(),
        trigger_loc.source_id.as_ref().map(|s| s.as_str()),
        "排查一下延迟",
    );
    // Explicitly disable space `[AI]` toggle in SQLite preferences.
    store
        .write(|w| space_prefs::set(w, &ws, &space_id, Preference::AiMark(Some(false)), now))
        .unwrap();

    let registry = DriverRegistry::new();
    let bound = registry.register(&conn_id, fake.clone(), fake.hello().await.unwrap());
    let coord = ThreadAppendCoordinator::new();
    let policy = ThreadAppendPolicy::default();

    coord
        .start_bound_task(
            &store,
            &bound,
            ThreadAppendStartParams {
                workspace_id: ws.clone(),
                task_id: "item_no_ai".to_owned(),
                connection_id: conn_id,
                hub_space_id: space_id,
                remote_space_id: RemoteSpaceId::new(DEFAULT_GROUP_SPACE),
                space_kind: SpaceKind::Group,
                existing_thread_id: None,
                trigger_locator: Some(trigger_loc),
                trigger_message_id: Some(trigger_cm_id),
                sender_account_id: None,
                requester: PrincipalRef::human(DEFAULT_PEER_ID, "Ada"),
                trigger_text: "排查一下延迟".to_owned(),
                locale: None,
                show_ai_mark: None,
                idempotency_key: None,
            },
            policy,
            now,
        )
        .await
        .unwrap();
    coord
        .append_node(
            &store,
            &bound,
            &ws,
            "item_no_ai",
            ThreadAppendNode::Milestone {
                text: "已定位慢查询索引缺失。".to_owned(),
                idempotency_key: None,
            },
            None,
            policy,
            now + 20_000,
        )
        .await
        .unwrap();
    coord
        .append_node(
            &store,
            &bound,
            &ws,
            "item_no_ai",
            ThreadAppendNode::Terminal {
                stage: TaskStage::Completed,
                body: "索引已补齐，P99 恢复正常。".to_owned(),
                mention_requester: true,
                diag_seq: None,
                idempotency_key: None,
            },
            None,
            policy,
            now + 40_000,
        )
        .await
        .unwrap();

    let sent = fake.sent_messages();
    assert_eq!(sent.len(), 3);
    for (req, _) in &sent {
        assert!(
            !req.content.plain_fallback.starts_with(AI_MARK_PREFIX),
            "when show_ai_mark=false, no message may carry 🤖 prefix: {}",
            req.content.plain_fallback
        );
    }
    assert!(has_user_mention(&sent[2].0.content, DEFAULT_PEER_ID));
}

#[tokio::test]
async fn acceptance_3_english_thread_stays_strictly_english_without_chinese_mix() {
    let now = 1_796_300_200_000i64;
    let fake = Arc::new(FakeChannelDriver::new(CapabilityProfile::DelegatedUser));
    let trigger_text = "Please investigate the flaky integration test";
    let trigger_loc = fake.inject_message(
        DEFAULT_GROUP_SPACE,
        PrincipalRef::human(DEFAULT_PEER_ID, "Ada"),
        ActorOrigin::Peer,
        MessageContent::plain(trigger_text),
        None,
        None,
    );
    let (_env, store, ws, conn_id, space_id, trigger_cm_id) = seed_delegated_space(
        now,
        trigger_loc.platform_id.as_ref().unwrap().as_str(),
        trigger_loc.source_id.as_ref().map(|s| s.as_str()),
        trigger_text,
    );
    let registry = DriverRegistry::new();
    let bound = registry.register(&conn_id, fake.clone(), fake.hello().await.unwrap());
    let coord = ThreadAppendCoordinator::new();
    let policy = ThreadAppendPolicy::default();

    coord
        .start_bound_task(
            &store,
            &bound,
            ThreadAppendStartParams {
                workspace_id: ws.clone(),
                task_id: "item_en_1".to_owned(),
                connection_id: conn_id,
                hub_space_id: space_id,
                remote_space_id: RemoteSpaceId::new(DEFAULT_GROUP_SPACE),
                space_kind: SpaceKind::Group,
                existing_thread_id: None,
                trigger_locator: Some(trigger_loc),
                trigger_message_id: Some(trigger_cm_id),
                sender_account_id: None,
                requester: PrincipalRef::human(DEFAULT_PEER_ID, "Ada"),
                trigger_text: trigger_text.to_owned(),
                locale: None,
                show_ai_mark: Some(true),
                idempotency_key: None,
            },
            policy,
            now,
        )
        .await
        .unwrap();
    coord
        .append_node(
            &store,
            &bound,
            &ws,
            "item_en_1",
            ThreadAppendNode::Blocked {
                error: "Waiting for staging runner quota".to_owned(),
                diag_seq: Some(1),
                idempotency_key: None,
            },
            Some(true),
            policy,
            now + 5_000,
        )
        .await
        .unwrap();
    let summary_en = TerminalSummarySections {
        result: "Fixed and verified on staging.",
        cause: Some("Unbounded retry timer raced with shutdown."),
        fix: Some("Cancelled the retry timer cleanly on drop."),
        evidence_urls: &["https://example.invalid/commit/deadbeef"],
    }
    .render(ConversationLanguage::En);
    coord
        .append_node(
            &store,
            &bound,
            &ws,
            "item_en_1",
            ThreadAppendNode::Terminal {
                stage: TaskStage::Completed,
                body: summary_en,
                mention_requester: true,
                diag_seq: None,
                idempotency_key: None,
            },
            Some(true),
            policy,
            now + 30_000,
        )
        .await
        .unwrap();

    let sent = fake.sent_messages();
    assert_eq!(sent.len(), 3);
    assert!(
        sent[0]
            .0
            .content
            .plain_fallback
            .contains("Got it, working on:")
    );
    assert!(sent[1].0.content.plain_fallback.contains("Blocked:"));
    assert!(sent[2].0.content.plain_fallback.contains("Cause:"));
    assert!(sent[2].0.content.plain_fallback.contains("Fix:"));
    assert!(sent[2].0.content.plain_fallback.contains("References:"));
    for (req, _) in &sent {
        assert!(
            !contains_cjk(&req.content.plain_fallback),
            "English conversation must contain zero Chinese characters: {}",
            req.content.plain_fallback
        );
    }
}

#[tokio::test]
async fn acceptance_4_cooldown_dedup_and_single_delivery_terminal_guard() {
    let now = 1_796_300_300_000i64;
    let fake = Arc::new(FakeChannelDriver::new(CapabilityProfile::DelegatedUser));
    let trigger_loc = fake.inject_message(
        DEFAULT_GROUP_SPACE,
        PrincipalRef::human(DEFAULT_PEER_ID, "Ada"),
        ActorOrigin::Peer,
        MessageContent::plain("跟踪一下发布"),
        None,
        None,
    );
    let (_env, store, ws, conn_id, space_id, trigger_cm_id) = seed_delegated_space(
        now,
        trigger_loc.platform_id.as_ref().unwrap().as_str(),
        trigger_loc.source_id.as_ref().map(|s| s.as_str()),
        "跟踪一下发布",
    );
    let item = store
        .items()
        .create(&ws, &test_new_item("Release tracking", "", None))
        .unwrap()
        .expect("create item");
    let item_id = item.id;

    let registry = DriverRegistry::new();
    let bound = registry.register(&conn_id, fake.clone(), fake.hello().await.unwrap());
    let coord = ThreadAppendCoordinator::new();
    let policy = ThreadAppendPolicy::default();

    coord
        .start_bound_task(
            &store,
            &bound,
            ThreadAppendStartParams {
                workspace_id: ws.clone(),
                task_id: item_id.clone(),
                connection_id: conn_id.clone(),
                hub_space_id: space_id,
                remote_space_id: RemoteSpaceId::new(DEFAULT_GROUP_SPACE),
                space_kind: SpaceKind::Group,
                existing_thread_id: None,
                trigger_locator: Some(trigger_loc),
                trigger_message_id: Some(trigger_cm_id),
                sender_account_id: None,
                requester: PrincipalRef::human(DEFAULT_PEER_ID, "Ada"),
                trigger_text: "跟踪一下发布".to_owned(),
                locale: None,
                show_ai_mark: Some(true),
                idempotency_key: None,
            },
            policy,
            now,
        )
        .await
        .unwrap();

    // First milestone sends immediately; another within 15s is suppressed by cooldown;
    // identical milestone after 20s is suppressed as duplicate.
    let m1 = coord
        .append_node(
            &store,
            &bound,
            &ws,
            &item_id,
            ThreadAppendNode::Milestone {
                text: "构建已通过。".to_owned(),
                idempotency_key: None,
            },
            Some(true),
            policy,
            now + 5_000,
        )
        .await
        .unwrap();
    assert!(matches!(m1, ThreadAppendOutcome::Sent { .. }));

    let m2_cool = coord
        .append_node(
            &store,
            &bound,
            &ws,
            &item_id,
            ThreadAppendNode::Milestone {
                text: "部署开始。".to_owned(),
                idempotency_key: None,
            },
            Some(true),
            policy,
            now + 12_000,
        )
        .await
        .unwrap();
    assert_eq!(m2_cool, ThreadAppendOutcome::SkippedCooldown);

    let m3_dup = coord
        .append_node(
            &store,
            &bound,
            &ws,
            &item_id,
            ThreadAppendNode::Milestone {
                text: "构建已通过。".to_owned(),
                idempotency_key: None,
            },
            Some(true),
            policy,
            now + 25_000,
        )
        .await
        .unwrap();
    assert_eq!(m3_dup, ThreadAppendOutcome::SkippedDuplicate);

    // Same blocked error is suppressed within 5 minutes.
    let b1 = coord
        .append_node(
            &store,
            &bound,
            &ws,
            &item_id,
            ThreadAppendNode::Blocked {
                error: "镜像仓库临时不可达".to_owned(),
                diag_seq: Some(10),
                idempotency_key: None,
            },
            Some(true),
            policy,
            now + 30_000,
        )
        .await
        .unwrap();
    assert!(matches!(b1, ThreadAppendOutcome::Sent { .. }));

    let b2_same = coord
        .append_node(
            &store,
            &bound,
            &ws,
            &item_id,
            ThreadAppendNode::Blocked {
                error: "镜像仓库临时不可达".to_owned(),
                diag_seq: Some(11),
                idempotency_key: None,
            },
            Some(true),
            policy,
            now + 120_000,
        )
        .await
        .unwrap();
    assert_eq!(b2_same, ThreadAppendOutcome::SkippedCooldown);

    // Close item via real `accept` decision summary (internal `closed_reason` is ignored) and
    // fire WorkEvent::Item twice -> strictly ONE terminal message!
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
            draft: Some("发布已全部验证通过。".to_owned()),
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
                    closed_at: Some(now + 200_000),
                    closed_reason: Some("owner_finished".to_owned()),
                },
            )?;
            Ok::<_, StoreError>(())
        })
        .unwrap();

    let first_item_ev = coord
        .handle_item_event(&store, &registry, &ws, &item_id, policy, now + 201_000)
        .await
        .unwrap();
    assert!(matches!(
        first_item_ev,
        Some(ThreadAppendOutcome::Sent { chunks_sent: 1, .. })
    ));

    let second_item_ev = coord
        .handle_item_event(&store, &registry, &ws, &item_id, policy, now + 202_000)
        .await
        .unwrap();
    assert_eq!(second_item_ev, None);

    let manual_repeat = coord
        .append_node(
            &store,
            &bound,
            &ws,
            &item_id,
            ThreadAppendNode::Terminal {
                stage: TaskStage::Completed,
                body: "重复终态".to_owned(),
                mention_requester: true,
                diag_seq: None,
                idempotency_key: None,
            },
            Some(true),
            policy,
            now + 203_000,
        )
        .await
        .unwrap();
    assert_eq!(manual_repeat, ThreadAppendOutcome::SkippedAlreadyTerminal);

    // Total sent: 1 handoff + 1 milestone + 1 blocked + 1 terminal = 4.
    assert_eq!(fake.sent_messages().len(), 4);
}

#[tokio::test]
async fn acceptance_5_withdrawn_root_stops_fail_closed_and_never_falls_back_to_main_timeline() {
    let now = 1_796_300_400_000i64;
    let fake = Arc::new(FakeChannelDriver::new(CapabilityProfile::DelegatedUser));
    let trigger_loc = fake.inject_message(
        DEFAULT_GROUP_SPACE,
        PrincipalRef::human(DEFAULT_PEER_ID, "Ada"),
        ActorOrigin::Peer,
        MessageContent::plain("修一下配置"),
        None,
        None,
    );
    let (_env, store, ws, conn_id, space_id, trigger_cm_id) = seed_delegated_space(
        now,
        trigger_loc.platform_id.as_ref().unwrap().as_str(),
        trigger_loc.source_id.as_ref().map(|s| s.as_str()),
        "修一下配置",
    );
    let registry = DriverRegistry::new();
    let bound = registry.register(&conn_id, fake.clone(), fake.hello().await.unwrap());
    let coord = ThreadAppendCoordinator::new();
    let policy = ThreadAppendPolicy::default();

    coord
        .start_bound_task(
            &store,
            &bound,
            ThreadAppendStartParams {
                workspace_id: ws.clone(),
                task_id: "item_withdrawn".to_owned(),
                connection_id: conn_id,
                hub_space_id: space_id,
                remote_space_id: RemoteSpaceId::new(DEFAULT_GROUP_SPACE),
                space_kind: SpaceKind::Group,
                existing_thread_id: None,
                trigger_locator: Some(trigger_loc),
                trigger_message_id: Some(trigger_cm_id),
                sender_account_id: None,
                requester: PrincipalRef::human(DEFAULT_PEER_ID, "Ada"),
                trigger_text: "修一下配置".to_owned(),
                locale: None,
                show_ai_mark: Some(true),
                idempotency_key: None,
            },
            policy,
            now,
        )
        .await
        .unwrap();
    assert_eq!(fake.sent_messages().len(), 1);

    // Simulate upstream withdrawn root message (MessageNotFound).
    fake.fail_next_send_with(ChannelError::simple(
        ChannelErrorCode::MessageNotFound,
        RetryDirective::Never,
        ErrorScope::Operation,
    ));

    let stopped = coord
        .append_node(
            &store,
            &bound,
            &ws,
            "item_withdrawn",
            ThreadAppendNode::Milestone {
                text: "已修改配置。".to_owned(),
                idempotency_key: None,
            },
            Some(true),
            policy,
            now + 20_000,
        )
        .await
        .unwrap();
    assert_eq!(
        stopped,
        ThreadAppendOutcome::StoppedRootWithdrawn {
            error_code: ChannelErrorCode::MessageNotFound,
        }
    );

    // Binding MUST now be inactive in SQLite.
    let binding = store
        .read(|r| bindings_repo::get(r, &ws, "item_withdrawn"))
        .unwrap()
        .unwrap();
    assert!(!binding.active);

    // Subsequent Terminal attempt MUST NOT send or degrade to MainTimeline!
    let after = coord
        .append_node(
            &store,
            &bound,
            &ws,
            "item_withdrawn",
            ThreadAppendNode::Terminal {
                stage: TaskStage::Completed,
                body: "不应落到顶层主群。".to_owned(),
                mention_requester: true,
                diag_seq: None,
                idempotency_key: None,
            },
            Some(true),
            policy,
            now + 40_000,
        )
        .await
        .unwrap();
    assert_eq!(after, ThreadAppendOutcome::SkippedInactive);
    assert_eq!(fake.sent_messages().len(), 1);
    assert!(
        fake.sent_messages()
            .iter()
            .all(|(req, _)| !matches!(req.target.thread, ThreadTarget::MainTimeline))
    );
}

#[tokio::test]
async fn acceptance_6_long_final_summary_chunks_safely_preserving_code_fences_and_links() {
    let now = 1_796_300_500_000i64;
    let fake = Arc::new(FakeChannelDriver::new(CapabilityProfile::DelegatedUser));
    let trigger_loc = fake.inject_message(
        DEFAULT_GROUP_SPACE,
        PrincipalRef::human(DEFAULT_PEER_ID, "Ada"),
        ActorOrigin::Peer,
        MessageContent::plain("分析完整差异"),
        None,
        None,
    );
    let (_env, store, ws, conn_id, space_id, trigger_cm_id) = seed_delegated_space(
        now,
        trigger_loc.platform_id.as_ref().unwrap().as_str(),
        trigger_loc.source_id.as_ref().map(|s| s.as_str()),
        "分析完整差异",
    );
    let registry = DriverRegistry::new();
    let bound = registry.register(&conn_id, fake.clone(), fake.hello().await.unwrap());
    let coord = ThreadAppendCoordinator::new();
    let policy = ThreadAppendPolicy::default();

    let start_out = coord
        .start_bound_task(
            &store,
            &bound,
            ThreadAppendStartParams {
                workspace_id: ws.clone(),
                task_id: "item_long_code".to_owned(),
                connection_id: conn_id,
                hub_space_id: space_id,
                remote_space_id: RemoteSpaceId::new(DEFAULT_GROUP_SPACE),
                space_kind: SpaceKind::Group,
                existing_thread_id: None,
                trigger_locator: Some(trigger_loc),
                trigger_message_id: Some(trigger_cm_id),
                sender_account_id: None,
                requester: PrincipalRef::human(DEFAULT_PEER_ID, "Ada"),
                trigger_text: "分析完整差异".to_owned(),
                locale: None,
                show_ai_mark: Some(true),
                idempotency_key: None,
            },
            policy,
            now,
        )
        .await
        .unwrap();
    let thread_id = match start_out {
        ThreadAppendOutcome::Sent { thread_id, .. } => thread_id.unwrap(),
        other => panic!("unexpected: {other:?}"),
    };

    let code_lines: String = (0..180)
        .map(|i| format!("let checked_step_{i:03} = validate_contract_invariant({i});\n"))
        .collect();
    let evidence_url = "https://example.invalid/org/repo/actions/runs/555666777";
    let huge_body =
        format!("已全部排查并修复完毕。\n\n```rust\n{code_lines}```\n\n参考链接：\n{evidence_url}");
    assert!(huge_body.chars().count() > THREAD_APPEND_MAX_TEXT_CHARS);

    let done = coord
        .append_node(
            &store,
            &bound,
            &ws,
            "item_long_code",
            ThreadAppendNode::Terminal {
                stage: TaskStage::Completed,
                body: huge_body,
                mention_requester: true,
                diag_seq: None,
                idempotency_key: None,
            },
            Some(true),
            policy,
            now + 30_000,
        )
        .await
        .unwrap();
    let chunks_sent = match done {
        ThreadAppendOutcome::Sent { chunks_sent, .. } => chunks_sent,
        other => panic!("expected Sent, got {other:?}"),
    };
    assert!(
        chunks_sent >= 2,
        "expected multi-chunk split, got {chunks_sent}"
    );

    let sent = fake.sent_messages();
    let final_chunks = &sent[1..];
    assert_eq!(final_chunks.len(), chunks_sent);

    let mut found_url = false;
    let mut found_rust_code_blocks = 0usize;
    for (idx, (req, rcpt)) in final_chunks.iter().enumerate() {
        assert!(!has_card_block(&req.content));
        assert_eq!(rcpt.thread_id.as_ref(), Some(&thread_id));
        assert!(
            req.content.plain_fallback.chars().count() <= THREAD_APPEND_MAX_TEXT_CHARS,
            "chunk {} exceeded 4000 chars: {}",
            idx + 1,
            req.content.plain_fallback.chars().count()
        );
        assert!(
            req.content.plain_fallback.starts_with(AI_MARK_PREFIX),
            "every chunk must keep 🤖 prefix when show_ai_mark=true"
        );
        assert!(
            req.content
                .plain_fallback
                .contains(&format!("({}/{})", idx + 1, chunks_sent)),
            "chunk must carry (k/N) continuation badge"
        );
        if idx == 0 {
            assert!(has_user_mention(&req.content, DEFAULT_PEER_ID));
        } else {
            assert!(!has_user_mention(&req.content, DEFAULT_PEER_ID));
        }
        for block in &req.content.blocks {
            if let ContentBlock::CodeBlock { language, .. } = block {
                assert_eq!(language.as_deref(), Some("rust"));
                found_rust_code_blocks += 1;
            }
        }
        if req.content.plain_fallback.contains(evidence_url) {
            found_url = true;
        }
    }
    assert!(
        found_rust_code_blocks >= 2,
        "split code fence must stay valid CodeBlock on every piece"
    );
    assert!(found_url, "evidence URL must be preserved verbatim");
}

#[tokio::test]
async fn bot_requester_start_bound_task_is_silent_and_unbound() {
    let now = 1_796_300_600_000i64;
    let fake = Arc::new(FakeChannelDriver::new(CapabilityProfile::DelegatedUser));
    let trigger_loc = fake.inject_message(
        DEFAULT_GROUP_SPACE,
        PrincipalRef::bot("bot_alarm", "AlarmBot"),
        ActorOrigin::Peer,
        MessageContent::plain("Service alert card"),
        None,
        None,
    );
    let (_env, store, ws, conn_id, space_id, trigger_cm_id) = seed_delegated_space(
        now,
        trigger_loc.platform_id.as_ref().unwrap().as_str(),
        trigger_loc.source_id.as_ref().map(|s| s.as_str()),
        "Service alert card",
    );
    let registry = DriverRegistry::new();
    let bound = registry.register(&conn_id, fake.clone(), fake.hello().await.unwrap());
    let coord = ThreadAppendCoordinator::new();

    let out = coord
        .start_bound_task(
            &store,
            &bound,
            ThreadAppendStartParams {
                workspace_id: ws.clone(),
                task_id: "item_bot_start_blocked".to_owned(),
                connection_id: conn_id,
                hub_space_id: space_id,
                remote_space_id: RemoteSpaceId::new(DEFAULT_GROUP_SPACE),
                space_kind: SpaceKind::Group,
                existing_thread_id: None,
                trigger_locator: Some(trigger_loc.clone()),
                trigger_message_id: Some(trigger_cm_id),
                sender_account_id: None,
                requester: PrincipalRef::bot("bot_alarm", "AlarmBot"),
                trigger_text: "Service alert card".to_owned(),
                locale: None,
                show_ai_mark: Some(true),
                idempotency_key: None,
            },
            ThreadAppendPolicy::default(),
            now,
        )
        .await
        .unwrap();

    assert_eq!(out, ThreadAppendOutcome::SkippedInactive);
    assert!(
        store
            .read(|r| bindings_repo::get(r, &ws, "item_bot_start_blocked"))
            .unwrap()
            .is_none(),
        "bot requester must not create a task_channel_bindings row"
    );
    assert!(fake.sent_messages().is_empty());
    assert!(
        fake.stored_message(&trigger_loc)
            .unwrap()
            .reactions
            .is_empty()
    );
}

#[tokio::test]
async fn cancelled_bound_item_deactivates_silently_without_relaying_owner_reason() {
    let now = 1_796_300_700_000i64;
    let fake = Arc::new(FakeChannelDriver::new(CapabilityProfile::DelegatedUser));
    let trigger_loc = fake.inject_message(
        DEFAULT_GROUP_SPACE,
        PrincipalRef::human(DEFAULT_PEER_ID, "Ada"),
        ActorOrigin::Peer,
        MessageContent::plain("帮忙排查一下服务状态"),
        None,
        None,
    );
    let (_env, store, ws, conn_id, space_id, trigger_cm_id) = seed_delegated_space(
        now,
        trigger_loc.platform_id.as_ref().unwrap().as_str(),
        trigger_loc.source_id.as_ref().map(|s| s.as_str()),
        "帮忙排查一下服务状态",
    );
    let item_id = store
        .items()
        .create(
            &ws,
            &test_new_item("排查服务状态", "排查服务状态", Some(ItemPhase::Active)),
        )
        .unwrap()
        .unwrap()
        .id;
    let registry = DriverRegistry::new();
    let bound = registry.register(&conn_id, fake.clone(), fake.hello().await.unwrap());
    let coord = ThreadAppendCoordinator::new();
    let policy = ThreadAppendPolicy::default();

    coord
        .start_bound_task(
            &store,
            &bound,
            ThreadAppendStartParams {
                workspace_id: ws.clone(),
                task_id: item_id.clone(),
                connection_id: conn_id,
                hub_space_id: space_id,
                remote_space_id: RemoteSpaceId::new(DEFAULT_GROUP_SPACE),
                space_kind: SpaceKind::Group,
                existing_thread_id: None,
                trigger_locator: Some(trigger_loc),
                trigger_message_id: Some(trigger_cm_id),
                sender_account_id: None,
                requester: PrincipalRef::human(DEFAULT_PEER_ID, "Ada"),
                trigger_text: "帮忙排查一下服务状态".to_owned(),
                locale: None,
                show_ai_mark: Some(true),
                idempotency_key: None,
            },
            policy,
            now,
        )
        .await
        .unwrap();
    assert_eq!(fake.sent_messages().len(), 1);

    // Cancel item with internal owner-facing reason `"你认为不需要"` (must never be sent to chat).
    store
        .write(|w| {
            lifecycle_write_in(
                w,
                &item_id,
                &LifecycleWrite {
                    phase: ItemPhase::Closed,
                    cycle: 1,
                    delivery_revision: 1,
                    outcome: Some("cancelled".to_owned()),
                    acceptance: None,
                    closing: None,
                    closed_at: Some(now + 10_000),
                    closed_reason: Some("你认为不需要".to_owned()),
                },
            )?;
            Ok::<_, StoreError>(())
        })
        .unwrap();

    let ev_out = coord
        .handle_item_event(&store, &registry, &ws, &item_id, policy, now + 11_000)
        .await
        .unwrap();
    assert_eq!(ev_out, None);
    assert_eq!(
        fake.sent_messages().len(),
        1,
        "cancelling a bound item must send zero extra messages"
    );
    assert!(
        !fake
            .sent_messages()
            .iter()
            .any(|(req, _)| req.content.plain_fallback.contains("你认为不需要"))
    );
    let binding = store
        .read(|r| bindings_repo::get(r, &ws, &item_id))
        .unwrap()
        .unwrap();
    assert!(!binding.active, "cancelled item must deactivate binding");

    // Repeat event remains silent.
    let repeat = coord
        .handle_item_event(&store, &registry, &ws, &item_id, policy, now + 12_000)
        .await
        .unwrap();
    assert_eq!(repeat, None);
    assert_eq!(fake.sent_messages().len(), 1);
}

#[tokio::test]
async fn completed_bound_item_ignores_internal_closed_reason_without_accept_decision() {
    let now = 1_796_300_800_000i64;
    let fake = Arc::new(FakeChannelDriver::new(CapabilityProfile::DelegatedUser));
    let trigger_loc = fake.inject_message(
        DEFAULT_GROUP_SPACE,
        PrincipalRef::human(DEFAULT_PEER_ID, "Ada"),
        ActorOrigin::Peer,
        MessageContent::plain("帮忙看下构建脚本"),
        None,
        None,
    );
    let (_env, store, ws, conn_id, space_id, trigger_cm_id) = seed_delegated_space(
        now,
        trigger_loc.platform_id.as_ref().unwrap().as_str(),
        trigger_loc.source_id.as_ref().map(|s| s.as_str()),
        "帮忙看下构建脚本",
    );
    let item_id = store
        .items()
        .create(
            &ws,
            &test_new_item("修复报警脚本", "修复报警脚本", Some(ItemPhase::Active)),
        )
        .unwrap()
        .unwrap()
        .id;
    let registry = DriverRegistry::new();
    let bound = registry.register(&conn_id, fake.clone(), fake.hello().await.unwrap());
    let coord = ThreadAppendCoordinator::new();
    let policy = ThreadAppendPolicy::default();

    coord
        .start_bound_task(
            &store,
            &bound,
            ThreadAppendStartParams {
                workspace_id: ws.clone(),
                task_id: item_id.clone(),
                connection_id: conn_id,
                hub_space_id: space_id,
                remote_space_id: RemoteSpaceId::new(DEFAULT_GROUP_SPACE),
                space_kind: SpaceKind::Group,
                existing_thread_id: None,
                trigger_locator: Some(trigger_loc),
                trigger_message_id: Some(trigger_cm_id),
                sender_account_id: None,
                requester: PrincipalRef::human(DEFAULT_PEER_ID, "Ada"),
                trigger_text: "帮忙看下构建脚本".to_owned(),
                locale: None,
                show_ai_mark: Some(true),
                idempotency_key: None,
            },
            policy,
            now,
        )
        .await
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
                    closed_at: Some(now + 10_000),
                    closed_reason: Some("owner_finished".to_owned()),
                },
            )?;
            Ok::<_, StoreError>(())
        })
        .unwrap();

    let out = coord
        .handle_item_event(&store, &registry, &ws, &item_id, policy, now + 11_000)
        .await
        .unwrap();
    assert!(matches!(out, Some(ThreadAppendOutcome::Sent { .. })));

    let sent = fake.sent_messages();
    assert_eq!(sent.len(), 2);
    assert!(sent[1].0.content.plain_fallback.contains("修复报警脚本"));
    assert!(
        !sent[1].0.content.plain_fallback.contains("owner_finished"),
        "internal closed_reason must never leak externally: {}",
        sent[1].0.content.plain_fallback
    );
}

#[tokio::test]
async fn legacy_bot_binding_never_mentions_bot_and_suppresses_item_events() {
    let now = 1_796_300_900_000i64;
    let fake = Arc::new(FakeChannelDriver::new(CapabilityProfile::DelegatedUser));
    let trigger_loc = fake.inject_message(
        DEFAULT_GROUP_SPACE,
        PrincipalRef::bot("bot_alarm", "AlarmBot"),
        ActorOrigin::Peer,
        MessageContent::plain("Alert notice"),
        Some(steve_channel_api::ThreadId::new("th_legacy_bot")),
        None,
    );
    let (_env, store, ws, conn_id, space_id, _human_cm_id) =
        seed_delegated_space(now, "ext_unused_seed", None, "unused");

    let item_direct = store
        .items()
        .create(
            &ws,
            &test_new_item(
                "Direct append bot check",
                "Direct append bot check",
                Some(ItemPhase::Active),
            ),
        )
        .unwrap()
        .unwrap()
        .id;
    let item_cancel = store
        .items()
        .create(
            &ws,
            &test_new_item("Legacy cancel", "Legacy cancel", Some(ItemPhase::Active)),
        )
        .unwrap()
        .unwrap()
        .id;
    let item_completed = store
        .items()
        .create(
            &ws,
            &test_new_item(
                "Legacy complete",
                "Legacy complete",
                Some(ItemPhase::Active),
            ),
        )
        .unwrap()
        .unwrap()
        .id;

    let bot_cm_id = store
        .write(|w| {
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
            let bot_cm_id = ingress::insert(
                w,
                &NewInbound {
                    ws: &ws,
                    space_id: &space_id,
                    external_id: trigger_loc.platform_id.as_ref().unwrap().as_str(),
                    thread_key: Some("th_legacy_bot"),
                    reply_to: None,
                    root_id: None,
                    sender_account_id: Some(&bot_acc.id),
                    sender_party_id: Some(&bot_acc.party_id),
                    text: "Alert notice",
                    attachments: &empty,
                    mentions: &empty,
                    created: now,
                    content_key: None,
                    fallback_from: None,
                    history: None,
                    seen_by: 1,
                },
            )?
            .expect("insert bot inbound message");
            if let Some(src) = trigger_loc.source_id.as_ref() {
                ingress::supplied(w, &bot_cm_id, &conn_id, Some(src.as_str()), false)?;
            }

            for (tid, outcome, reason) in [
                (&item_cancel, "cancelled", "你认为不需要"),
                (&item_completed, "completed", "owner_finished"),
            ] {
                lifecycle_write_in(
                    w,
                    tid,
                    &LifecycleWrite {
                        phase: ItemPhase::Closed,
                        cycle: 1,
                        delivery_revision: 1,
                        outcome: Some(outcome.to_owned()),
                        acceptance: None,
                        closing: None,
                        closed_at: Some(now + 1_000),
                        closed_reason: Some(reason.to_owned()),
                    },
                )?;
            }

            for tid in [&item_direct, &item_cancel, &item_completed] {
                bindings_repo::bind(
                    w,
                    &steve_store::channel_task_bindings::BindTaskChannel {
                        task_id: tid,
                        workspace_id: &ws,
                        connection_id: &conn_id,
                        space_id: &space_id,
                        thread_key: Some("th_legacy_bot"),
                        root_message_id: Some(&bot_cm_id),
                        status_message_id: None,
                        reporting_mode:
                            steve_store::channel_task_bindings::TaskReportingMode::ThreadAppend,
                        requester_principal_id: Some("bot_alarm"),
                        requester_name: Some("AlarmBot"),
                        now_ms: now,
                    },
                )?;
            }

            Ok::<_, StoreError>(bot_cm_id)
        })
        .unwrap();

    assert!(!bot_cm_id.is_empty());
    let registry = DriverRegistry::new();
    let bound = registry.register(&conn_id, fake.clone(), fake.hello().await.unwrap());
    let coord = ThreadAppendCoordinator::new();
    let policy = ThreadAppendPolicy::default();

    // 1. Direct `append_node` on a legacy bot binding omits any `@bot` mention.
    let direct_out = coord
        .append_node(
            &store,
            &bound,
            &ws,
            &item_direct,
            ThreadAppendNode::Terminal {
                stage: TaskStage::Completed,
                body: "Done cleanly".to_owned(),
                mention_requester: true,
                diag_seq: None,
                idempotency_key: None,
            },
            Some(true),
            policy,
            now + 2_000,
        )
        .await
        .unwrap();
    assert!(matches!(direct_out, ThreadAppendOutcome::Sent { .. }));
    assert_eq!(fake.sent_messages().len(), 1);
    assert!(
        !has_user_mention(&fake.sent_messages()[0].0.content, "bot_alarm"),
        "legacy bot binding must never @-mention the bot"
    );

    // 2. `handle_item_event` suppresses both Cancelled and Completed on legacy bot bindings and
    //    deactivates them silently with zero extra messages or reactions.
    assert_eq!(
        coord
            .handle_item_event(&store, &registry, &ws, &item_cancel, policy, now + 3_000)
            .await
            .unwrap(),
        None
    );
    assert_eq!(
        coord
            .handle_item_event(&store, &registry, &ws, &item_completed, policy, now + 4_000)
            .await
            .unwrap(),
        None
    );
    assert_eq!(fake.sent_messages().len(), 1);
    assert!(
        fake.stored_message(&trigger_loc)
            .unwrap()
            .reactions
            .is_empty()
    );
    assert!(
        !store
            .read(|r| bindings_repo::get(r, &ws, &item_cancel))
            .unwrap()
            .unwrap()
            .active
    );
    assert!(
        !store
            .read(|r| bindings_repo::get(r, &ws, &item_completed))
            .unwrap()
            .unwrap()
            .active
    );
}
