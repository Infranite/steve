//! Group `T.live_turn`: Platform-agnostic live turn streaming, long-answer continuation,
//! fail-closed approval/human-input prompts, proactive notifications, and interactive callback
//! actions (`turns.*`).

use std::collections::BTreeMap;

use steve_channel_api::{
    AccountMode, ActivityStatus, ApprovalOutcome, CapabilityGapReason, ChannelDriver,
    ChannelErrorCode, ChannelHello, CloseTurnReq, DEFAULT_HUMAN_INPUT_TIMEOUT_SECS,
    DEFAULT_LIVE_TURN_MAX_ANSWER_CHARS, HumanInputOption, HumanInputOutcome, HumanInputQuestion,
    InboundEvent, InteractionAck, InteractionAction, InteractionEvent, InteractionId,
    MAX_HUMAN_INPUT_QUESTIONS, MAX_PROACTIVE_SUMMARY_CHARS, MessageLocator, NoticeCode,
    OpenTurnReq, OutboundTarget, PrincipalId, ProactiveNotifyKind, ProactiveNotifyReq,
    PromptApprovalReq, PromptHumanInputReq, PromptRequestId, SettleApprovalReq,
    SettleHumanInputReq, SubscribeFrom, SubscribeReq, ToolCategory, TurnEvent, TurnEventReq,
    TurnFooter, TurnId, TurnPlanItem, TurnPlanStatus, TurnTerminalStatus, TurnUsage, WritePolicy,
};

use crate::{
    CaseReport, ConformanceConfig, ConformanceHarness, DEFAULT_EVENT_TIMEOUT, SkipReason,
    SuiteGroup, next_matching_event,
};

pub async fn run(
    driver: &dyn ChannelDriver,
    hello: &ChannelHello,
    harness: Option<&dyn ConformanceHarness>,
    cfg: &ConformanceConfig,
) -> Vec<CaseReport> {
    let mut out = Vec::new();
    let g = SuiteGroup::TLiveTurn;

    let Some(spec) = hello.capabilities.live_turn.spec() else {
        let gap = hello
            .capabilities
            .live_turn
            .gap_reason()
            .cloned()
            .unwrap_or(CapabilityGapReason::PlatformUnsupported);
        out.push(CaseReport::skip(
            g,
            "live_turn_open_stream_close_lifecycle",
            SkipReason::CapabilityUnavailable(gap.clone()),
        ));
        out.push(CaseReport::skip(
            g,
            "live_turn_long_answer_continuation",
            SkipReason::CapabilityUnavailable(gap.clone()),
        ));
        out.push(CaseReport::skip(
            g,
            "live_turn_identity_and_mode_guard",
            SkipReason::CapabilityUnavailable(gap.clone()),
        ));
        out.push(CaseReport::skip(
            g,
            "live_turn_approval_and_human_input_lifecycle",
            SkipReason::CapabilityUnavailable(gap.clone()),
        ));
        out.push(CaseReport::skip(
            g,
            "live_turn_proactive_notify_idempotency",
            SkipReason::CapabilityUnavailable(gap.clone()),
        ));
        out.push(CaseReport::skip(
            g,
            "live_turn_stop_interaction_callback",
            SkipReason::CapabilityUnavailable(gap),
        ));
        return out;
    };

    if hello.write_policy == WritePolicy::Forbidden {
        for name in [
            "live_turn_open_stream_close_lifecycle",
            "live_turn_long_answer_continuation",
            "live_turn_identity_and_mode_guard",
            "live_turn_approval_and_human_input_lifecycle",
            "live_turn_proactive_notify_idempotency",
            "live_turn_stop_interaction_callback",
        ] {
            out.push(CaseReport::skip(
                g,
                name,
                SkipReason::WritePolicyRestricted(hello.write_policy),
            ));
        }
        return out;
    }

    let self_id = hello.self_principal.id.clone();
    let mode = hello.account_mode;
    let requester = cfg.peer.clone();
    let target = OutboundTarget::main_timeline(cfg.space_id.clone());

    // 1. Open -> idempotent open replay -> sequenced stream events -> close -> idempotent close.
    let turn_id = TurnId::new(format!("turn_conf_{}", cfg.idem_key("open").as_str()));
    let open_idem = cfg.idem_key("turn-open-1");
    let open_req = OpenTurnReq {
        turn_id: turn_id.clone(),
        idempotency_key: open_idem,
        expected_sender: self_id.clone(),
        expected_mode: mode,
        target: target.clone(),
        requester: requester.clone(),
        can_stop: spec.supports_stop_action,
        locale: Some("zh-CN".to_owned()),
    };
    match driver.open_turn(open_req.clone()).await {
        Ok(handle1) => {
            let mut errs = Vec::new();
            if handle1.turn_id != turn_id {
                errs.push(format!(
                    "turn_id mismatch: expected {}, got {}",
                    turn_id, handle1.turn_id
                ));
            }
            match driver.open_turn(open_req).await {
                Ok(handle2) => {
                    if handle2.locator != handle1.locator || handle2.turn_id != handle1.turn_id {
                        errs.push("idempotent open_turn replay drifted".to_owned());
                    }
                }
                Err(e) => errs.push(format!("idempotent open_turn replay failed: {e}")),
            }

            let events = [
                TurnEvent::ReasoningDelta {
                    text: "Analyzing workspace layout...".to_owned(),
                },
                TurnEvent::PlanReplaced {
                    items: vec![
                        TurnPlanItem {
                            content: "Inspect files".to_owned(),
                            status: TurnPlanStatus::Completed,
                        },
                        TurnPlanItem {
                            content: "Summarize findings".to_owned(),
                            status: TurnPlanStatus::InProgress,
                        },
                    ],
                },
                TurnEvent::ActivityStarted {
                    activity_id: "act_1".to_owned(),
                    category: ToolCategory::Read,
                    name: "read_file".to_owned(),
                    detail: Some("src/lib.rs".to_owned()),
                },
                TurnEvent::ActivityUpdated {
                    activity_id: "act_1".to_owned(),
                    detail: "src/lib.rs (lines 1-120)".to_owned(),
                },
                TurnEvent::ActivityFinished {
                    activity_id: "act_1".to_owned(),
                    status: ActivityStatus::Succeeded,
                    duration_ms: Some(180),
                    detail: Some("120 lines".to_owned()),
                    error: None,
                },
                TurnEvent::AnswerDelta {
                    text: "Here is the ".to_owned(),
                },
                TurnEvent::AnswerCommitted {
                    markdown: "Here is the **complete** summary.".to_owned(),
                },
                TurnEvent::UsageUpdated {
                    usage: TurnUsage {
                        elapsed_ms: Some(1_240),
                        context_used: Some(12_000),
                        context_window: Some(200_000),
                        input_tokens: Some(10_000),
                        cache_read_tokens: Some(4_000),
                        cache_write_tokens: Some(500),
                        output_tokens: Some(240),
                        reasoning_tokens: Some(80),
                    },
                },
            ];
            for (idx, event) in events.into_iter().enumerate() {
                if let Err(e) = driver
                    .push_turn_event(TurnEventReq {
                        turn_id: turn_id.clone(),
                        seq: (idx + 1) as u64,
                        event,
                    })
                    .await
                {
                    errs.push(format!("push_turn_event seq={} failed: {e}", idx + 1));
                    break;
                }
            }

            let close_req = CloseTurnReq {
                turn_id: turn_id.clone(),
                idempotency_key: cfg.idem_key("turn-close-1"),
                expected_sender: self_id.clone(),
                expected_mode: mode,
                status: TurnTerminalStatus::Completed,
                final_markdown: Some("Here is the **complete** summary.".to_owned()),
                error: None,
                usage: Some(TurnUsage {
                    elapsed_ms: Some(1_320),
                    context_used: Some(12_240),
                    context_window: Some(200_000),
                    input_tokens: Some(10_000),
                    cache_read_tokens: Some(4_000),
                    cache_write_tokens: Some(500),
                    output_tokens: Some(280),
                    reasoning_tokens: Some(80),
                }),
                footer: Some(TurnFooter {
                    signature: Some("Steve".to_owned()),
                    show_ai_mark: false,
                }),
            };
            match driver.close_turn(close_req.clone()).await {
                Ok(receipt1) => {
                    if receipt1.turn_id != turn_id {
                        errs.push("close_turn turn_id mismatch".to_owned());
                    }
                    match driver.close_turn(close_req).await {
                        Ok(receipt2) => {
                            if receipt2.primary_locator != receipt1.primary_locator
                                || receipt2.continuation_locators != receipt1.continuation_locators
                            {
                                errs.push("idempotent close_turn replay drifted".to_owned());
                            }
                        }
                        Err(e) => errs.push(format!("idempotent close_turn replay failed: {e}")),
                    }
                }
                Err(e) => errs.push(format!("close_turn failed: {e}")),
            }

            if errs.is_empty() {
                out.push(CaseReport::pass(g, "live_turn_open_stream_close_lifecycle"));
            } else {
                out.push(CaseReport::fail(
                    g,
                    "live_turn_open_stream_close_lifecycle",
                    errs.join("; "),
                ));
            }
        }
        Err(e) => out.push(CaseReport::fail(
            g,
            "live_turn_open_stream_close_lifecycle",
            format!("open_turn failed: {e}"),
        )),
    }

    // 2. Long answer continuation: closing with > max_card_answer_chars must deliver cleanly and
    //    emit continuation_locators whenever answer_truncated_in_card is set.
    let long_turn_id = TurnId::new(format!("turn_long_{}", cfg.idem_key("long").as_str()));
    let open_long = OpenTurnReq {
        turn_id: long_turn_id.clone(),
        idempotency_key: cfg.idem_key("turn-long-open"),
        expected_sender: self_id.clone(),
        expected_mode: mode,
        target: target.clone(),
        requester: requester.clone(),
        can_stop: false,
        locale: Some("zh-CN".to_owned()),
    };
    match driver.open_turn(open_long).await {
        Ok(_) => {
            let cap = spec
                .max_card_answer_chars
                .unwrap_or(DEFAULT_LIVE_TURN_MAX_ANSWER_CHARS) as usize;
            let long_body = format!("Long answer header\n\n{}", "A".repeat(cap + 800));
            match driver
                .close_turn(CloseTurnReq {
                    turn_id: long_turn_id,
                    idempotency_key: cfg.idem_key("turn-long-close"),
                    expected_sender: self_id.clone(),
                    expected_mode: mode,
                    status: TurnTerminalStatus::Completed,
                    final_markdown: Some(long_body),
                    error: None,
                    usage: None,
                    footer: None,
                })
                .await
            {
                Ok(receipt) => {
                    if receipt.answer_truncated_in_card && receipt.continuation_locators.is_empty()
                    {
                        out.push(CaseReport::fail(
                            g,
                            "live_turn_long_answer_continuation",
                            "answer_truncated_in_card=true but continuation_locators is empty",
                        ));
                    } else if spec.max_card_answer_chars.is_some()
                        && !receipt.answer_truncated_in_card
                    {
                        out.push(CaseReport::fail(
                            g,
                            "live_turn_long_answer_continuation",
                            "payload exceeded advertised max_card_answer_chars but answer_truncated_in_card was false",
                        ));
                    } else {
                        out.push(CaseReport::pass(g, "live_turn_long_answer_continuation"));
                    }
                }
                Err(e) => out.push(CaseReport::fail(
                    g,
                    "live_turn_long_answer_continuation",
                    format!("close_turn on long answer failed: {e}"),
                )),
            }
        }
        Err(e) => out.push(CaseReport::fail(
            g,
            "live_turn_long_answer_continuation",
            format!("open_turn for long answer failed: {e}"),
        )),
    }

    // 3. Identity & mode guard on `turns.open` and `turns.notify`.
    let mut guard_errs = Vec::new();
    let wrong_sender = driver
        .open_turn(OpenTurnReq {
            turn_id: TurnId::new(format!("turn_bad_{}", cfg.idem_key("bad-id").as_str())),
            idempotency_key: cfg.idem_key("turn-bad-sender"),
            expected_sender: PrincipalId::new("u_wrong_identity_guard"),
            expected_mode: mode,
            target: target.clone(),
            requester: requester.clone(),
            can_stop: false,
            locale: None,
        })
        .await;
    if !matches!(wrong_sender, Err(ref e) if e.code == ChannelErrorCode::AccountChanged) {
        guard_errs.push(format!(
            "turns.open wrong expected_sender expected AccountChanged, got {wrong_sender:?}"
        ));
    }

    if spec.supports_proactive_notify {
        let wrong_mode = match mode {
            AccountMode::Bot => AccountMode::DelegatedUser,
            AccountMode::DelegatedUser => AccountMode::Bot,
        };
        let bad_notify = driver
            .send_proactive_notify(ProactiveNotifyReq {
                idempotency_key: cfg.idem_key("notify-bad-mode"),
                expected_sender: self_id.clone(),
                expected_mode: wrong_mode,
                target: target.clone(),
                kind: ProactiveNotifyKind::Completion,
                summary: "Should be rejected by mode guard".to_owned(),
                mention: None,
                locale: None,
            })
            .await;
        if !matches!(bad_notify, Err(ref e) if e.code == ChannelErrorCode::AccountChanged) {
            guard_errs.push(format!(
                "turns.notify wrong expected_mode expected AccountChanged, got {bad_notify:?}"
            ));
        }
    }
    if guard_errs.is_empty() {
        out.push(CaseReport::pass(g, "live_turn_identity_and_mode_guard"));
    } else {
        out.push(CaseReport::fail(
            g,
            "live_turn_identity_and_mode_guard",
            guard_errs.join("; "),
        ));
    }

    // 4. Approval & structured human-input lifecycle + bounds rejection.
    if !spec.supports_approval_prompt && !spec.supports_human_input_form {
        out.push(CaseReport::skip(
            g,
            "live_turn_approval_and_human_input_lifecycle",
            SkipReason::CapabilityUnavailable(CapabilityGapReason::PlatformUnsupported),
        ));
    } else {
        let mut prompt_errs = Vec::new();
        if spec.supports_approval_prompt {
            let req_id = PromptRequestId::new(format!("apr_{}", cfg.idem_key("apr").as_str()));
            let apr_req = PromptApprovalReq {
                request_id: req_id.clone(),
                idempotency_key: cfg.idem_key("prompt-apr"),
                expected_sender: self_id.clone(),
                expected_mode: mode,
                turn_id: None,
                target: target.clone(),
                requester: requester.clone(),
                tool_name: "shell.exec".to_owned(),
                reason: "Run workspace test suite".to_owned(),
                rule_note: Some("Authorize this invocation once.".to_owned()),
                locale: Some("zh-CN".to_owned()),
            };
            match driver.prompt_approval(apr_req.clone()).await {
                Ok(rcpt1) => {
                    match driver.prompt_approval(apr_req).await {
                        Ok(rcpt2) if rcpt2.locator == rcpt1.locator => {}
                        other => prompt_errs.push(format!(
                            "idempotent prompt_approval replay mismatch: {other:?}"
                        )),
                    }
                    if let Err(e) = driver
                        .settle_approval(SettleApprovalReq {
                            request_id: req_id,
                            idempotency_key: cfg.idem_key("settle-apr"),
                            expected_sender: self_id.clone(),
                            expected_mode: mode,
                            target: rcpt1.locator,
                            tool_name: "shell.exec".to_owned(),
                            outcome: ApprovalOutcome::Approved,
                            locale: Some("zh-CN".to_owned()),
                        })
                        .await
                    {
                        prompt_errs.push(format!("settle_approval failed: {e}"));
                    }
                }
                Err(e) => prompt_errs.push(format!("prompt_approval failed: {e}")),
            }
        }

        if spec.supports_human_input_form {
            let ask_id = PromptRequestId::new(format!("ask_{}", cfg.idem_key("ask").as_str()));
            let q1 = HumanInputQuestion {
                id: "mode".to_owned(),
                prompt: "Choose rollout strategy".to_owned(),
                options: vec![
                    HumanInputOption {
                        value: "canary".to_owned(),
                        label: "Canary".to_owned(),
                        description: Some("Gradual rollout".to_owned()),
                    },
                    HumanInputOption {
                        value: "full".to_owned(),
                        label: "Full".to_owned(),
                        description: None,
                    },
                ],
                multi_select: false,
                allow_free_text: true,
                required: true,
            };
            let ask_req = PromptHumanInputReq {
                request_id: ask_id.clone(),
                idempotency_key: cfg.idem_key("prompt-ask"),
                expected_sender: self_id.clone(),
                expected_mode: mode,
                turn_id: None,
                target: target.clone(),
                requester: requester.clone(),
                title: Some("Need clarification".to_owned()),
                questions: vec![q1.clone()],
                timeout_secs: DEFAULT_HUMAN_INPUT_TIMEOUT_SECS,
                locale: Some("zh-CN".to_owned()),
            };
            match driver.prompt_human_input(ask_req).await {
                Ok(rcpt) => {
                    if let Err(e) = driver
                        .settle_human_input(SettleHumanInputReq {
                            request_id: ask_id,
                            idempotency_key: cfg.idem_key("settle-ask"),
                            expected_sender: self_id.clone(),
                            expected_mode: mode,
                            target: rcpt.locator,
                            outcome: HumanInputOutcome::Submitted,
                            locale: Some("zh-CN".to_owned()),
                        })
                        .await
                    {
                        prompt_errs.push(format!("settle_human_input failed: {e}"));
                    }
                }
                Err(e) => prompt_errs.push(format!("prompt_human_input failed: {e}")),
            }

            // Over-limit question count (> MAX_HUMAN_INPUT_QUESTIONS) MUST return InvalidRequest.
            let too_many_questions = (0..=MAX_HUMAN_INPUT_QUESTIONS)
                .map(|i| {
                    let mut q = q1.clone();
                    q.id = format!("q{i}");
                    q
                })
                .collect();
            let bad_ask = driver
                .prompt_human_input(PromptHumanInputReq {
                    request_id: PromptRequestId::new("ask_invalid_count"),
                    idempotency_key: cfg.idem_key("prompt-ask-bad"),
                    expected_sender: self_id.clone(),
                    expected_mode: mode,
                    turn_id: None,
                    target: target.clone(),
                    requester: requester.clone(),
                    title: None,
                    questions: too_many_questions,
                    timeout_secs: DEFAULT_HUMAN_INPUT_TIMEOUT_SECS,
                    locale: None,
                })
                .await;
            if !matches!(bad_ask, Err(ref e) if e.code == ChannelErrorCode::InvalidRequest) {
                prompt_errs.push(format!(
                    "prompt_human_input with >3 questions expected InvalidRequest, got {bad_ask:?}"
                ));
            }
        }

        if prompt_errs.is_empty() {
            out.push(CaseReport::pass(
                g,
                "live_turn_approval_and_human_input_lifecycle",
            ));
        } else {
            out.push(CaseReport::fail(
                g,
                "live_turn_approval_and_human_input_lifecycle",
                prompt_errs.join("; "),
            ));
        }
    }

    // 5. Proactive completion/attention notify idempotency & summary length bound.
    if !spec.supports_proactive_notify {
        out.push(CaseReport::skip(
            g,
            "live_turn_proactive_notify_idempotency",
            SkipReason::CapabilityUnavailable(CapabilityGapReason::PlatformUnsupported),
        ));
    } else {
        let mut notify_errs = Vec::new();
        let notify_req = ProactiveNotifyReq {
            idempotency_key: cfg.idem_key("notify-done"),
            expected_sender: self_id.clone(),
            expected_mode: mode,
            target: target.clone(),
            kind: ProactiveNotifyKind::Completion,
            summary: "Background build finished cleanly.".to_owned(),
            mention: Some(requester.clone()),
            locale: Some("zh-CN".to_owned()),
        };
        match driver.send_proactive_notify(notify_req.clone()).await {
            Ok(rcpt1) => match driver.send_proactive_notify(notify_req).await {
                Ok(rcpt2) if rcpt2.locator == rcpt1.locator => {}
                other => notify_errs.push(format!(
                    "idempotent send_proactive_notify replay mismatch: {other:?}"
                )),
            },
            Err(e) => notify_errs.push(format!("send_proactive_notify failed: {e}")),
        }

        let oversize = driver
            .send_proactive_notify(ProactiveNotifyReq {
                idempotency_key: cfg.idem_key("notify-oversize"),
                expected_sender: self_id.clone(),
                expected_mode: mode,
                target: target.clone(),
                kind: ProactiveNotifyKind::Attention,
                summary: "x".repeat(MAX_PROACTIVE_SUMMARY_CHARS + 1),
                mention: None,
                locale: None,
            })
            .await;
        if !matches!(oversize, Err(ref e) if e.code == ChannelErrorCode::InvalidRequest) {
            notify_errs.push(format!(
                "oversize proactive notify expected InvalidRequest, got {oversize:?}"
            ));
        }

        if notify_errs.is_empty() {
            out.push(CaseReport::pass(
                g,
                "live_turn_proactive_notify_idempotency",
            ));
        } else {
            out.push(CaseReport::fail(
                g,
                "live_turn_proactive_notify_idempotency",
                notify_errs.join("; "),
            ));
        }
    }

    // 6. Stop interaction callback round-trip via `InteractionAction::TurnStop`.
    if !spec.supports_stop_action || !hello.capabilities.interactivity.is_usable() {
        out.push(CaseReport::skip(
            g,
            "live_turn_stop_interaction_callback",
            SkipReason::CapabilityUnavailable(CapabilityGapReason::PlatformUnsupported),
        ));
    } else if let Some(h) = harness {
        match driver
            .subscribe(SubscribeReq {
                from: SubscribeFrom::Now,
            })
            .await
        {
            Ok((_sub, mut rx)) => {
                let stop_turn = TurnId::new(format!("turn_stop_{}", cfg.idem_key("stop").as_str()));
                let stop_action = InteractionAction::TurnStop {
                    turn_id: stop_turn.clone(),
                };
                let (action_id, values) = stop_action.to_action_and_values();
                let int_id =
                    InteractionId::new(format!("int_{}", cfg.idem_key("int-stop").as_str()));
                let ev = InteractionEvent {
                    interaction_id: int_id.clone(),
                    deadline_ms: hello
                        .capabilities
                        .interactivity
                        .spec()
                        .map_or(2_500, |s| s.ack_deadline_ms),
                    space_id: cfg.space_id.clone(),
                    thread_id: None,
                    target: MessageLocator::from_source(cfg.space_id.clone(), "src_live_stop"),
                    actor: requester.clone(),
                    action_id,
                    values,
                };
                if !h.inject_interaction(ev).await {
                    out.push(CaseReport::skip(
                        g,
                        "live_turn_stop_interaction_callback",
                        SkipReason::HarnessNotProvided,
                    ));
                } else {
                    let received = next_matching_event(driver, &mut rx, DEFAULT_EVENT_TIMEOUT, |e| {
                        matches!(e, InboundEvent::InteractionTriggered(i) if i.interaction_id == int_id)
                    })
                    .await;
                    match received {
                        Some(InboundEvent::InteractionTriggered(got)) => {
                            match InteractionAction::from_interaction_event(&got) {
                                Some(Ok(parsed)) if parsed == stop_action => {
                                    match driver
                                        .ack_interaction(
                                            &got.interaction_id,
                                            InteractionAck::Toast {
                                                code: NoticeCode::ActionCancelled,
                                                params: BTreeMap::new(),
                                            },
                                        )
                                        .await
                                    {
                                        Ok(()) => out.push(CaseReport::pass(
                                            g,
                                            "live_turn_stop_interaction_callback",
                                        )),
                                        Err(e) => out.push(CaseReport::fail(
                                            g,
                                            "live_turn_stop_interaction_callback",
                                            format!("ack_interaction failed: {e}"),
                                        )),
                                    }
                                }
                                other => out.push(CaseReport::fail(
                                    g,
                                    "live_turn_stop_interaction_callback",
                                    format!("unexpected parsed InteractionAction: {other:?}"),
                                )),
                            }
                        }
                        _ => out.push(CaseReport::fail(
                            g,
                            "live_turn_stop_interaction_callback",
                            "did not receive injected TurnStop InteractionTriggered event",
                        )),
                    }
                }
            }
            Err(e) => out.push(CaseReport::fail(
                g,
                "live_turn_stop_interaction_callback",
                format!("subscribe failed: {e}"),
            )),
        }
    } else {
        out.push(CaseReport::skip(
            g,
            "live_turn_stop_interaction_callback",
            SkipReason::HarnessNotProvided,
        ));
    }

    out
}
