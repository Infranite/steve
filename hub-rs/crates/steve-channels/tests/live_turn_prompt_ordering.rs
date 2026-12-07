//! Deterministic ordering tests for in-flight interactive prompts in `LiveTurnBridge` (#1192).

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use steve_channel_api::{
    AckBatchReq, ApprovalDecisionKind, ApprovalOutcome, ChannelCapabilities, ChannelDriver,
    ChannelError, ChannelErrorCode, ChannelHello, CloseTurnReq, ConfigureCapabilitiesReq,
    DeleteMessageReq, DepartmentListPage, DepartmentListReq, DepartmentMembersReq,
    DirectoryLookupReq, DirectoryLookupRes, DirectorySearchReq, DirectorySelfContext,
    DisconnectReq, DisconnectRes, DriverHealth, EditMessageReq, EditReceipt, ErrorScope,
    ExpandForwardReq, ForwardedBundle, GetMessagesReq, HistoryPage, HistoryReq, HumanInputAnswer,
    HumanInputOption, HumanInputQuestion, IdempotencyKey, InboundBatch, InteractionAck,
    InteractionAction, InteractionEvent, InteractionId, MarkReadReq, MediaDownloadReq,
    MediaPayload, MediaUploadReq, MediaUploadRes, MemberListPage, MemberListReq,
    MessageCreatedEvent, MessageLocator, MessageReceipt, NoticeCode, OpenDirectSpaceReq,
    OpenTurnReq, OrgPersonPage, OutboundTarget, PlatformMessageId, PrincipalId, PrincipalRef,
    ProactiveNotifyReq, ProfileCallReq, ProfileCallRes, ProfileLookupReq, ProfileLookupRes,
    PromptApprovalReq, PromptHumanInputReq, PromptRequestId, ReactionReceipt, ReactionReq,
    RemoteSpaceId, RetryDirective, SearchReq, SendMessageReq, SettleApprovalReq,
    SettleHumanInputReq, SpaceListPage, SpaceListReq, SpaceMetadata, SubscribeReq, SubscribeRes,
    ThreadHistoryReq, TimestampMs, TurnEventReq, TurnHandle, TurnId, TurnReceipt, TypingReq,
};
use steve_channels::drivers::DriverRegistry;
use steve_channels::fake::v2::{
    CapabilityProfile, DEFAULT_GROUP_SPACE, DEFAULT_OWNER_ID, DEFAULT_PEER_ID, FakeChannelDriver,
};
use steve_channels::live_turn::{
    HandledInteraction, LiveTurnBridge, PendingInteractionCheck, SendApprovalParams,
    SendHumanInputParams,
};
use tokio::sync::oneshot;

const TEST_PROMPT_TIMEOUT_SECS: u32 = 300;

type Gate = (
    oneshot::Sender<MessageReceipt>,
    oneshot::Receiver<Result<(), ChannelError>>,
);

struct GatedPromptDriver {
    inner: Arc<FakeChannelDriver>,
    approval_gate: Mutex<Option<Gate>>,
    human_input_gate: Mutex<Option<Gate>>,
}

impl GatedPromptDriver {
    fn new(inner: Arc<FakeChannelDriver>) -> Self {
        Self {
            inner,
            approval_gate: Mutex::new(None),
            human_input_gate: Mutex::new(None),
        }
    }

    fn arm_approval(
        &self,
    ) -> (
        oneshot::Receiver<MessageReceipt>,
        oneshot::Sender<Result<(), ChannelError>>,
    ) {
        let (started_tx, started_rx) = oneshot::channel();
        let (release_tx, release_rx) = oneshot::channel();
        *self.approval_gate.lock().unwrap() = Some((started_tx, release_rx));
        (started_rx, release_tx)
    }

    fn arm_human_input(
        &self,
    ) -> (
        oneshot::Receiver<MessageReceipt>,
        oneshot::Sender<Result<(), ChannelError>>,
    ) {
        let (started_tx, started_rx) = oneshot::channel();
        let (release_tx, release_rx) = oneshot::channel();
        *self.human_input_gate.lock().unwrap() = Some((started_tx, release_rx));
        (started_rx, release_tx)
    }
}

#[async_trait]
impl ChannelDriver for GatedPromptDriver {
    async fn hello(&self) -> Result<ChannelHello, ChannelError> {
        self.inner.hello().await
    }
    async fn ping(&self) -> Result<TimestampMs, ChannelError> {
        self.inner.ping().await
    }
    async fn health(&self) -> Result<DriverHealth, ChannelError> {
        self.inner.health().await
    }
    async fn disconnect(&self, req: DisconnectReq) -> Result<DisconnectRes, ChannelError> {
        self.inner.disconnect(req).await
    }
    async fn configure_capabilities(
        &self,
        req: ConfigureCapabilitiesReq,
    ) -> Result<ChannelCapabilities, ChannelError> {
        self.inner.configure_capabilities(req).await
    }
    async fn subscribe(
        &self,
        req: SubscribeReq,
    ) -> Result<(SubscribeRes, tokio::sync::mpsc::Receiver<InboundBatch>), ChannelError> {
        self.inner.subscribe(req).await
    }
    async fn ack(&self, req: AckBatchReq) -> Result<(), ChannelError> {
        self.inner.ack(req).await
    }
    async fn get_space(&self, space_id: &RemoteSpaceId) -> Result<SpaceMetadata, ChannelError> {
        self.inner.get_space(space_id).await
    }
    async fn list_spaces(&self, req: SpaceListReq) -> Result<SpaceListPage, ChannelError> {
        self.inner.list_spaces(req).await
    }
    async fn list_members(&self, req: MemberListReq) -> Result<MemberListPage, ChannelError> {
        self.inner.list_members(req).await
    }
    async fn lookup_principals(
        &self,
        req: ProfileLookupReq,
    ) -> Result<ProfileLookupRes, ChannelError> {
        self.inner.lookup_principals(req).await
    }
    async fn open_direct_space(
        &self,
        req: OpenDirectSpaceReq,
    ) -> Result<SpaceMetadata, ChannelError> {
        self.inner.open_direct_space(req).await
    }
    async fn directory_self_context(&self) -> Result<DirectorySelfContext, ChannelError> {
        self.inner.directory_self_context().await
    }
    async fn directory_lookup_people(
        &self,
        req: DirectoryLookupReq,
    ) -> Result<DirectoryLookupRes, ChannelError> {
        self.inner.directory_lookup_people(req).await
    }
    async fn directory_list_departments(
        &self,
        req: DepartmentListReq,
    ) -> Result<DepartmentListPage, ChannelError> {
        self.inner.directory_list_departments(req).await
    }
    async fn directory_list_department_members(
        &self,
        req: DepartmentMembersReq,
    ) -> Result<OrgPersonPage, ChannelError> {
        self.inner.directory_list_department_members(req).await
    }
    async fn directory_search_people(
        &self,
        req: DirectorySearchReq,
    ) -> Result<OrgPersonPage, ChannelError> {
        self.inner.directory_search_people(req).await
    }
    async fn get_messages(
        &self,
        req: GetMessagesReq,
    ) -> Result<Vec<Option<MessageCreatedEvent>>, ChannelError> {
        self.inner.get_messages(req).await
    }
    async fn list_history(&self, req: HistoryReq) -> Result<HistoryPage, ChannelError> {
        self.inner.list_history(req).await
    }
    async fn list_thread_messages(
        &self,
        req: ThreadHistoryReq,
    ) -> Result<HistoryPage, ChannelError> {
        self.inner.list_thread_messages(req).await
    }
    async fn expand_forward(&self, req: ExpandForwardReq) -> Result<ForwardedBundle, ChannelError> {
        self.inner.expand_forward(req).await
    }
    async fn search_messages(&self, req: SearchReq) -> Result<HistoryPage, ChannelError> {
        self.inner.search_messages(req).await
    }
    async fn send_message(&self, req: SendMessageReq) -> Result<MessageReceipt, ChannelError> {
        self.inner.send_message(req).await
    }
    async fn edit_message(&self, req: EditMessageReq) -> Result<EditReceipt, ChannelError> {
        self.inner.edit_message(req).await
    }
    async fn delete_message(&self, req: DeleteMessageReq) -> Result<(), ChannelError> {
        self.inner.delete_message(req).await
    }
    async fn mutate_reaction(
        &self,
        req: ReactionReq,
    ) -> Result<Option<ReactionReceipt>, ChannelError> {
        self.inner.mutate_reaction(req).await
    }
    async fn mark_read(&self, req: MarkReadReq) -> Result<(), ChannelError> {
        self.inner.mark_read(req).await
    }
    async fn send_typing(&self, req: TypingReq) -> Result<(), ChannelError> {
        self.inner.send_typing(req).await
    }
    async fn ack_interaction(
        &self,
        id: &InteractionId,
        ack: InteractionAck,
    ) -> Result<(), ChannelError> {
        self.inner.ack_interaction(id, ack).await
    }
    async fn open_turn(&self, req: OpenTurnReq) -> Result<TurnHandle, ChannelError> {
        self.inner.open_turn(req).await
    }
    async fn push_turn_event(&self, req: TurnEventReq) -> Result<(), ChannelError> {
        self.inner.push_turn_event(req).await
    }
    async fn close_turn(&self, req: CloseTurnReq) -> Result<TurnReceipt, ChannelError> {
        self.inner.close_turn(req).await
    }
    async fn prompt_approval(
        &self,
        req: PromptApprovalReq,
    ) -> Result<MessageReceipt, ChannelError> {
        let receipt = self.inner.prompt_approval(req).await?;
        let gate = self.approval_gate.lock().unwrap().take();
        if let Some((started_tx, release_rx)) = gate {
            let _ = started_tx.send(receipt.clone());
            release_rx.await.unwrap()?;
        }
        Ok(receipt)
    }
    async fn settle_approval(&self, req: SettleApprovalReq) -> Result<EditReceipt, ChannelError> {
        self.inner.settle_approval(req).await
    }
    async fn prompt_human_input(
        &self,
        req: PromptHumanInputReq,
    ) -> Result<MessageReceipt, ChannelError> {
        let receipt = self.inner.prompt_human_input(req).await?;
        let gate = self.human_input_gate.lock().unwrap().take();
        if let Some((started_tx, release_rx)) = gate {
            let _ = started_tx.send(receipt.clone());
            release_rx.await.unwrap()?;
        }
        Ok(receipt)
    }
    async fn settle_human_input(
        &self,
        req: SettleHumanInputReq,
    ) -> Result<EditReceipt, ChannelError> {
        self.inner.settle_human_input(req).await
    }
    async fn send_proactive_notify(
        &self,
        req: ProactiveNotifyReq,
    ) -> Result<MessageReceipt, ChannelError> {
        self.inner.send_proactive_notify(req).await
    }
    async fn download_media(&self, req: MediaDownloadReq) -> Result<MediaPayload, ChannelError> {
        self.inner.download_media(req).await
    }
    async fn upload_media(&self, req: MediaUploadReq) -> Result<MediaUploadRes, ChannelError> {
        self.inner.upload_media(req).await
    }
    async fn profile_call(&self, req: ProfileCallReq) -> Result<ProfileCallRes, ChannelError> {
        self.inner.profile_call(req).await
    }
}

fn approval_params(request_id: &PromptRequestId, decision_id: &str) -> SendApprovalParams {
    SendApprovalParams {
        request_id: request_id.clone(),
        idempotency_key: IdempotencyKey::new(format!("idem-{request_id}")),
        decision_id: Some(decision_id.to_owned()),
        turn_id: Some(TurnId::new("turn_race")),
        workspace_id: "default".to_owned(),
        connection_id: "conn_bot_1".to_owned(),
        hub_space_id: "spc_1".to_owned(),
        target: OutboundTarget::main_timeline(DEFAULT_GROUP_SPACE),
        requester: PrincipalRef::human(DEFAULT_PEER_ID, "Ada"),
        owner_principal_ids: vec![PrincipalId::new(DEFAULT_OWNER_ID)],
        tool_name: "shell.exec".to_owned(),
        reason: "Deploy".to_owned(),
        rule_note: None,
        locale: Some("en".to_owned()),
    }
}

fn human_input_params(request_id: &PromptRequestId, decision_id: &str) -> SendHumanInputParams {
    SendHumanInputParams {
        request_id: request_id.clone(),
        idempotency_key: IdempotencyKey::new(format!("idem-{request_id}")),
        decision_id: Some(decision_id.to_owned()),
        turn_id: Some(TurnId::new("turn_race")),
        workspace_id: "default".to_owned(),
        connection_id: "conn_bot_1".to_owned(),
        hub_space_id: "spc_1".to_owned(),
        target: OutboundTarget::main_timeline(DEFAULT_GROUP_SPACE),
        requester: PrincipalRef::human(DEFAULT_PEER_ID, "Ada"),
        owner_principal_ids: vec![PrincipalId::new(DEFAULT_OWNER_ID)],
        title: Some("Deploy target".to_owned()),
        questions: vec![HumanInputQuestion {
            id: "env".to_owned(),
            prompt: "Environment?".to_owned(),
            options: vec![
                HumanInputOption {
                    value: "prod".to_owned(),
                    label: "Prod".to_owned(),
                    description: None,
                },
                HumanInputOption {
                    value: "staging".to_owned(),
                    label: "Staging".to_owned(),
                    description: None,
                },
            ],
            multi_select: false,
            allow_free_text: false,
            required: true,
        }],
        timeout_secs: TEST_PROMPT_TIMEOUT_SECS,
        locale: Some("en".to_owned()),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn in_flight_approval_prompt_checks_actor_space_and_waits_for_receipt() {
    let now = 1_796_200_000_000i64;
    let fake = Arc::new(FakeChannelDriver::new(CapabilityProfile::FullBot));
    let hello = fake.hello().await.unwrap();
    let gated = Arc::new(GatedPromptDriver::new(fake.clone()));
    let registry = DriverRegistry::new();
    let bound = registry.register("conn_bot_1", gated.clone(), hello);
    let lt = Arc::new(LiveTurnBridge::new());

    // 1. Actor/space mismatches reject immediately with ActionUnauthorized while prompt_approval is in flight,
    //    and forged locator waits until receipt resolves to return message_mismatch.
    let apr1 = PromptRequestId::new("apr_order_1");
    let (started_rx, release_tx) = gated.arm_approval();
    let (lt_send, bound_send, apr1_send) = (lt.clone(), bound.clone(), apr1.clone());
    let send_task = tokio::spawn(async move {
        lt_send
            .send_approval_prompt(&bound_send, None, approval_params(&apr1_send, "dec_1"), now)
            .await
    });
    let receipt = started_rx.await.unwrap();
    assert!(lt.has_pending_decision("dec_1"));

    let (act_id, vals) = InteractionAction::ApprovalDecide {
        request_id: apr1.clone(),
        decision: ApprovalDecisionKind::AllowOnce,
    }
    .to_action_and_values();

    let intruder = lt
        .handle_interaction_event(
            &bound,
            None,
            &InteractionEvent {
                interaction_id: InteractionId::new("ix_intruder"),
                deadline_ms: 2_500,
                space_id: RemoteSpaceId::new(DEFAULT_GROUP_SPACE),
                thread_id: None,
                target: receipt.locator.clone(),
                actor: PrincipalRef::human("u_intruder", "Intruder"),
                action_id: act_id.clone(),
                values: vals.clone(),
            },
            now + 5,
        )
        .await
        .unwrap();
    assert_eq!(
        intruder,
        HandledInteraction::Rejected {
            reason: "actor_mismatch",
            code: NoticeCode::ActionUnauthorized,
        }
    );

    let wrong_space = lt
        .handle_interaction_event(
            &bound,
            None,
            &InteractionEvent {
                interaction_id: InteractionId::new("ix_wrong_space"),
                deadline_ms: 2_500,
                space_id: RemoteSpaceId::new("oc_other"),
                thread_id: None,
                target: receipt.locator.clone(),
                actor: PrincipalRef::human(DEFAULT_PEER_ID, "Ada"),
                action_id: act_id.clone(),
                values: vals.clone(),
            },
            now + 6,
        )
        .await
        .unwrap();
    assert_eq!(
        wrong_space,
        HandledInteraction::Rejected {
            reason: "space_mismatch",
            code: NoticeCode::ActionUnauthorized,
        }
    );

    let (lt_forged, bound_forged) = (lt.clone(), bound.clone());
    let (act_forged, vals_forged) = (act_id.clone(), vals.clone());
    let forged_task = tokio::spawn(async move {
        lt_forged
            .handle_interaction_event(
                &bound_forged,
                None,
                &InteractionEvent {
                    interaction_id: InteractionId::new("ix_forged"),
                    deadline_ms: 2_500,
                    space_id: RemoteSpaceId::new(DEFAULT_GROUP_SPACE),
                    thread_id: None,
                    target: MessageLocator::from_platform(
                        RemoteSpaceId::new(DEFAULT_GROUP_SPACE),
                        PlatformMessageId::new("om_forged"),
                    ),
                    actor: PrincipalRef::human(DEFAULT_PEER_ID, "Ada"),
                    action_id: act_forged,
                    values: vals_forged,
                },
                now + 7,
            )
            .await
    });

    release_tx.send(Ok(())).unwrap();
    send_task.await.unwrap().unwrap();
    assert_eq!(
        forged_task.await.unwrap().unwrap(),
        HandledInteraction::Rejected {
            reason: "message_mismatch",
            code: NoticeCode::ActionUnauthorized,
        }
    );

    // 2. Valid click arriving while prompt_approval is still in flight awaits the receipt and yields ReadyApproval.
    let apr2 = PromptRequestId::new("apr_order_2");
    let (started2, release2) = gated.arm_approval();
    let (lt2, bound2, apr2_send) = (lt.clone(), bound.clone(), apr2.clone());
    let send2 = tokio::spawn(async move {
        lt2.send_approval_prompt(&bound2, None, approval_params(&apr2_send, "dec_2"), now)
            .await
    });
    let rcpt2 = started2.await.unwrap();
    let (act2, vals2) = InteractionAction::ApprovalDecide {
        request_id: apr2.clone(),
        decision: ApprovalDecisionKind::AllowOnce,
    }
    .to_action_and_values();
    let (lt2_val, bound2_val, loc2) = (lt.clone(), bound.clone(), rcpt2.locator.clone());
    let valid_task = tokio::spawn(async move {
        lt2_val
            .validate_interaction_event(
                &bound2_val,
                None,
                &InteractionEvent {
                    interaction_id: InteractionId::new("ix_valid_early"),
                    deadline_ms: 2_500,
                    space_id: RemoteSpaceId::new(DEFAULT_GROUP_SPACE),
                    thread_id: None,
                    target: loc2,
                    actor: PrincipalRef::human(DEFAULT_PEER_ID, "Ada"),
                    action_id: act2,
                    values: vals2,
                },
                now + 8,
            )
            .await
    });
    release2.send(Ok(())).unwrap();
    send2.await.unwrap().unwrap();
    match valid_task.await.unwrap().unwrap() {
        PendingInteractionCheck::ReadyApproval {
            request_id,
            decision_id,
            decision,
            ..
        } => {
            assert_eq!(request_id, apr2);
            assert_eq!(decision_id.as_deref(), Some("dec_2"));
            assert_eq!(decision, ApprovalDecisionKind::AllowOnce);
        }
        other => panic!("expected ReadyApproval, got {other:?}"),
    }

    // 3. Driver failure removes the pre-registered approval and wakes an awaiting callback as expired.
    let apr3 = PromptRequestId::new("apr_order_3");
    let (started3, release3) = gated.arm_approval();
    let (lt3, bound3, apr3_send) = (lt.clone(), bound.clone(), apr3.clone());
    let send3 = tokio::spawn(async move {
        lt3.send_approval_prompt(&bound3, None, approval_params(&apr3_send, "dec_3"), now)
            .await
    });
    let rcpt3 = started3.await.unwrap();
    let (act3, vals3) = InteractionAction::ApprovalDecide {
        request_id: apr3.clone(),
        decision: ApprovalDecisionKind::AllowOnce,
    }
    .to_action_and_values();
    let (lt3_val, bound3_val) = (lt.clone(), bound.clone());
    let wait_err_task = tokio::spawn(async move {
        lt3_val
            .validate_interaction_event(
                &bound3_val,
                None,
                &InteractionEvent {
                    interaction_id: InteractionId::new("ix_err_waiter"),
                    deadline_ms: 2_500,
                    space_id: RemoteSpaceId::new(DEFAULT_GROUP_SPACE),
                    thread_id: None,
                    target: rcpt3.locator,
                    actor: PrincipalRef::human(DEFAULT_PEER_ID, "Ada"),
                    action_id: act3,
                    values: vals3,
                },
                now + 9,
            )
            .await
    });
    release3
        .send(Err(ChannelError::simple(
            ChannelErrorCode::UpstreamUnavailable,
            RetryDirective::Backoff,
            ErrorScope::Operation,
        )))
        .unwrap();
    assert!(send3.await.unwrap().is_err());
    assert!(!lt.has_pending_decision("dec_3"));
    assert_eq!(
        wait_err_task.await.unwrap().unwrap(),
        PendingInteractionCheck::AlreadyHandled(HandledInteraction::Rejected {
            reason: "expired",
            code: NoticeCode::ActionExpired,
        })
    );

    // 4. Hub settlement arriving while prompt_approval is in flight defers until the receipt returns.
    let apr4 = PromptRequestId::new("apr_order_4");
    let (started4, release4) = gated.arm_approval();
    let (lt4, bound4, apr4_send) = (lt.clone(), bound.clone(), apr4.clone());
    let send4 = tokio::spawn(async move {
        lt4.send_approval_prompt(&bound4, None, approval_params(&apr4_send, "dec_4"), now)
            .await
    });
    let _ = started4.await.unwrap();
    assert!(
        lt.settle_approval_from_hub(&bound, "dec_4", ApprovalOutcome::Denied)
            .await
            .unwrap()
            .is_none()
    );
    release4.send(Ok(())).unwrap();
    send4.await.unwrap().unwrap();
    assert!(!lt.has_pending_decision("dec_4"));
    assert_eq!(
        fake.approval_prompt(&apr4).unwrap().outcome,
        Some(ApprovalOutcome::Denied)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn in_flight_human_input_prompt_checks_actor_and_cleans_up_on_error() {
    let now = 1_796_200_000_000i64;
    let fake = Arc::new(FakeChannelDriver::new(CapabilityProfile::FullBot));
    let hello = fake.hello().await.unwrap();
    let gated = Arc::new(GatedPromptDriver::new(fake));
    let registry = DriverRegistry::new();
    let bound = registry.register("conn_bot_1", gated.clone(), hello);
    let lt = Arc::new(LiveTurnBridge::new());

    let ask1 = PromptRequestId::new("ask_order_1");
    let (started1, release1) = gated.arm_human_input();
    let (lt1, bound1, ask1_send) = (lt.clone(), bound.clone(), ask1.clone());
    let send1 = tokio::spawn(async move {
        lt1.send_human_input_prompt(
            &bound1,
            None,
            human_input_params(&ask1_send, "dec_hi_1"),
            now,
        )
        .await
    });
    let rcpt1 = started1.await.unwrap();

    let mut answers = BTreeMap::new();
    answers.insert(
        "env".to_owned(),
        HumanInputAnswer {
            selected: vec!["prod".to_owned()],
            free_text: None,
        },
    );
    let (act_id, vals) = InteractionAction::HumanInputSubmit {
        request_id: ask1.clone(),
        answers,
    }
    .to_action_and_values();

    let intruder = lt
        .handle_interaction_event(
            &bound,
            None,
            &InteractionEvent {
                interaction_id: InteractionId::new("ix_hi_intruder"),
                deadline_ms: 2_500,
                space_id: RemoteSpaceId::new(DEFAULT_GROUP_SPACE),
                thread_id: None,
                target: rcpt1.locator.clone(),
                actor: PrincipalRef::human("u_intruder", "Intruder"),
                action_id: act_id.clone(),
                values: vals.clone(),
            },
            now + 5,
        )
        .await
        .unwrap();
    assert_eq!(
        intruder,
        HandledInteraction::Rejected {
            reason: "actor_mismatch",
            code: NoticeCode::ActionUnauthorized,
        }
    );

    release1
        .send(Err(ChannelError::simple(
            ChannelErrorCode::UpstreamUnavailable,
            RetryDirective::Backoff,
            ErrorScope::Operation,
        )))
        .unwrap();
    assert!(send1.await.unwrap().is_err());
    assert!(!lt.has_pending_decision("dec_hi_1"));
}
