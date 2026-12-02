//! Groups `G2` (Idempotency & Identity Guards) and `T-Thread / T-Reply` (four-quadrant
//! orthogonality of `thread` × `reply_to` and `source_id`-only locator resolution).

use steve_channel_api::{
    AccountMode, ChannelDriver, ChannelErrorCode, ChannelHello, GetMessagesReq, MessageContent,
    OutboundTarget, PrincipalId, SendMessageReq, ThreadTarget, WritePolicy,
};

use crate::{CaseReport, ConformanceConfig, SkipReason, SuiteGroup, source_only_locator};

pub async fn run(
    driver: &dyn ChannelDriver,
    hello: &ChannelHello,
    cfg: &ConformanceConfig,
) -> Vec<CaseReport> {
    let mut out = Vec::new();
    let g2 = SuiteGroup::G2IdempotencyIdentity;
    let t_tr = SuiteGroup::TThreadReply;
    let self_id = hello.self_principal.id.clone();

    // Respect `WritePolicy::Forbidden`: verify writes fail with `WriteForbidden` and skip mutations.
    if hello.write_policy == WritePolicy::Forbidden {
        let res = driver
            .send_message(SendMessageReq {
                idempotency_key: cfg.idem_key("g2-readonly-probe"),
                expected_sender: self_id,
                expected_mode: hello.account_mode,
                target: OutboundTarget::main_timeline(cfg.space_id.clone()),
                content: MessageContent::plain("read-only probe"),
                silent: false,
                suppress_link_previews: false,
            })
            .await;
        match res {
            Err(e) if e.code == ChannelErrorCode::WriteForbidden => {
                out.push(CaseReport::pass(
                    g2,
                    "write_policy_forbidden_rejects_writes",
                ));
            }
            other => out.push(CaseReport::fail(
                g2,
                "write_policy_forbidden_rejects_writes",
                format!("expected WriteForbidden under Forbidden policy, got {other:?}"),
            )),
        }
        for (grp, name) in [
            (g2, "idempotent_retry_dedup_and_conflict"),
            (g2, "identity_guard_rejects_sender_and_mode_mismatch"),
            (t_tr, "main_timeline_and_quote_reply"),
            (
                t_tr,
                "orthogonal_start_thread_and_quote_child_inside_existing_thread",
            ),
            (t_tr, "create_standalone_topic"),
        ] {
            out.push(CaseReport::skip(
                grp,
                name,
                SkipReason::WritePolicyRestricted(hello.write_policy),
            ));
        }
        return out;
    }

    // 1. G2: Idempotent retry returns identical receipt; same key with different payload fails with
    //    `IdempotencyConflict`.
    let idem_key = cfg.idem_key("g2-idem-1");
    let first_req = SendMessageReq {
        idempotency_key: idem_key.clone(),
        expected_sender: self_id.clone(),
        expected_mode: hello.account_mode,
        target: OutboundTarget::main_timeline(cfg.space_id.clone()),
        content: MessageContent::plain(format!("g2 idempotent send {}", cfg.run_nonce)),
        silent: false,
        suppress_link_previews: false,
    };
    let first_receipt = match driver.send_message(first_req.clone()).await {
        Ok(r) => r,
        Err(err) => {
            out.push(CaseReport::fail(
                g2,
                "idempotent_retry_dedup_and_conflict",
                format!("initial send failed: {err}"),
            ));
            return out;
        }
    };
    let retry_ok = match driver.send_message(first_req.clone()).await {
        Ok(r2) => r2.locator == first_receipt.locator && r2.sent_at == first_receipt.sent_at,
        Err(_) => false,
    };
    let mut conflict_req = first_req;
    conflict_req.content = MessageContent::plain(format!("g2 conflict payload {}", cfg.run_nonce));
    let conflict_ok = matches!(
        driver.send_message(conflict_req).await,
        Err(e) if e.code == ChannelErrorCode::IdempotencyConflict
    );
    if retry_ok && conflict_ok {
        out.push(CaseReport::pass(g2, "idempotent_retry_dedup_and_conflict"));
    } else {
        out.push(CaseReport::fail(
            g2,
            "idempotent_retry_dedup_and_conflict",
            format!("retry_ok={retry_ok}, conflict_ok={conflict_ok}"),
        ));
    }

    // 2. G2: `expected_sender` and `expected_mode` mismatch fail with `AccountChanged`.
    let wrong_sender = driver
        .send_message(SendMessageReq {
            idempotency_key: cfg.idem_key("g2-wrong-sender"),
            expected_sender: PrincipalId::from("u_impostor_999"),
            expected_mode: hello.account_mode,
            target: OutboundTarget::main_timeline(cfg.space_id.clone()),
            content: MessageContent::plain("must not send"),
            silent: false,
            suppress_link_previews: false,
        })
        .await;
    let opposite_mode = match hello.account_mode {
        AccountMode::Bot => AccountMode::DelegatedUser,
        AccountMode::DelegatedUser => AccountMode::Bot,
    };
    let wrong_mode = driver
        .send_message(SendMessageReq {
            idempotency_key: cfg.idem_key("g2-wrong-mode"),
            expected_sender: self_id.clone(),
            expected_mode: opposite_mode,
            target: OutboundTarget::main_timeline(cfg.space_id.clone()),
            content: MessageContent::plain("must not send"),
            silent: false,
            suppress_link_previews: false,
        })
        .await;
    if matches!(wrong_sender, Err(ref e) if e.code == ChannelErrorCode::AccountChanged)
        && matches!(wrong_mode, Err(ref e) if e.code == ChannelErrorCode::AccountChanged)
    {
        out.push(CaseReport::pass(
            g2,
            "identity_guard_rejects_sender_and_mode_mismatch",
        ));
    } else {
        out.push(CaseReport::fail(
            g2,
            "identity_guard_rejects_sender_and_mode_mismatch",
            format!("wrong_sender={wrong_sender:?}, wrong_mode={wrong_mode:?}"),
        ));
    }

    // 3. T-Reply: Main timeline quote reply using `source_id`-only locator.
    match hello.capabilities.reply_quote.spec() {
        Some(spec) if spec.supports_outbound_quote => {
            let source_only = source_only_locator(&first_receipt.locator);
            let q_res = driver
                .send_message(SendMessageReq {
                    idempotency_key: cfg.idem_key("t-reply-main-quote"),
                    expected_sender: self_id.clone(),
                    expected_mode: hello.account_mode,
                    target: OutboundTarget::main_timeline(cfg.space_id.clone())
                        .with_reply_to(source_only.clone()),
                    content: MessageContent::plain("quoting root on main timeline"),
                    silent: false,
                    suppress_link_previews: false,
                })
                .await;
            match q_res {
                Ok(receipt) => {
                    let fetched = driver
                        .get_messages(GetMessagesReq {
                            locators: vec![source_only_locator(&receipt.locator)],
                        })
                        .await;
                    let linked = matches!(
                        fetched,
                        Ok(list)
                            if list.first().and_then(|o| o.as_ref()).is_some_and(|m| {
                                m.reply_to
                                    .as_ref()
                                    .is_some_and(|r| r.matches(&first_receipt.locator))
                            })
                    );
                    if linked {
                        out.push(CaseReport::pass(t_tr, "main_timeline_and_quote_reply"));
                    } else {
                        out.push(CaseReport::fail(
                            t_tr,
                            "main_timeline_and_quote_reply",
                            "sent quote reply did not preserve reply_to link on get_messages",
                        ));
                    }
                }
                Err(err) => out.push(CaseReport::fail(
                    t_tr,
                    "main_timeline_and_quote_reply",
                    format!("quote reply failed: {err}"),
                )),
            }
        }
        _ => {
            let reason = hello
                .capabilities
                .reply_quote
                .gap_reason()
                .cloned()
                .unwrap_or(steve_channel_api::CapabilityGapReason::PlatformUnsupported);
            out.push(CaseReport::skip(
                t_tr,
                "main_timeline_and_quote_reply",
                SkipReason::CapabilityUnavailable(reason),
            ));
        }
    }

    // 4. T-Thread: Orthogonal `StartFromMessage` + `Existing(thread_id)` combined with `reply_to`
    //    quoting a child message inside that thread.
    match hello.capabilities.threads.spec() {
        Some(spec) if spec.can_start_from_message => {
            let start_res = driver
                .send_message(SendMessageReq {
                    idempotency_key: cfg.idem_key("t-thread-start"),
                    expected_sender: self_id.clone(),
                    expected_mode: hello.account_mode,
                    target: OutboundTarget {
                        space_id: cfg.space_id.clone(),
                        thread: ThreadTarget::StartFromMessage {
                            locator: source_only_locator(&first_receipt.locator),
                        },
                        reply_to: None,
                        broadcast_to_space: false,
                    },
                    content: MessageContent::plain("first reply starting thread"),
                    silent: false,
                    suppress_link_previews: false,
                })
                .await;
            let (child_loc, thread_id) = match start_res {
                Ok(r) => match r.thread_id {
                    Some(tid) => (r.locator, tid),
                    None => {
                        out.push(CaseReport::fail(
                            t_tr,
                            "orthogonal_start_thread_and_quote_child_inside_existing_thread",
                            "StartFromMessage succeeded without returning thread_id",
                        ));
                        return out;
                    }
                },
                Err(err) => {
                    out.push(CaseReport::fail(
                        t_tr,
                        "orthogonal_start_thread_and_quote_child_inside_existing_thread",
                        format!("StartFromMessage failed: {err}"),
                    ));
                    return out;
                }
            };

            let supports_quote_in_thread = hello
                .capabilities
                .reply_quote
                .spec()
                .is_some_and(|r| r.supports_quote_inside_thread);
            let quote_child = supports_quote_in_thread.then(|| source_only_locator(&child_loc));
            let followup = driver
                .send_message(SendMessageReq {
                    idempotency_key: cfg.idem_key("t-thread-quote-child"),
                    expected_sender: self_id.clone(),
                    expected_mode: hello.account_mode,
                    target: OutboundTarget {
                        space_id: cfg.space_id.clone(),
                        thread: ThreadTarget::Existing {
                            thread_id: thread_id.clone(),
                        },
                        reply_to: quote_child,
                        broadcast_to_space: false,
                    },
                    content: MessageContent::plain("replying inside thread while quoting child"),
                    silent: false,
                    suppress_link_previews: false,
                })
                .await;
            match followup {
                Ok(r2) => {
                    let fetched = driver
                        .get_messages(GetMessagesReq {
                            locators: vec![source_only_locator(&r2.locator)],
                        })
                        .await;
                    let ok = matches!(
                        fetched,
                        Ok(list)
                            if list.first().and_then(|o| o.as_ref()).is_some_and(|m| {
                                let same_thread = m.thread_id.as_ref() == Some(&thread_id);
                                let quote_ok = !supports_quote_in_thread
                                    || m.reply_to
                                        .as_ref()
                                        .is_some_and(|q| q.matches(&child_loc));
                                same_thread && quote_ok
                            })
                    );
                    if ok && r2.thread_id.as_ref() == Some(&thread_id) {
                        out.push(CaseReport::pass(
                            t_tr,
                            "orthogonal_start_thread_and_quote_child_inside_existing_thread",
                        ));
                    } else {
                        out.push(CaseReport::fail(
                            t_tr,
                            "orthogonal_start_thread_and_quote_child_inside_existing_thread",
                            "thread_id or nested reply_to link was dropped on Existing thread reply",
                        ));
                    }
                }
                Err(err) => out.push(CaseReport::fail(
                    t_tr,
                    "orthogonal_start_thread_and_quote_child_inside_existing_thread",
                    format!("Existing thread reply failed: {err}"),
                )),
            }
        }
        None => {
            // Threads unavailable: attempting StartFromMessage MUST return CapabilityUnsupported.
            let reject = driver
                .send_message(SendMessageReq {
                    idempotency_key: cfg.idem_key("t-thread-reject"),
                    expected_sender: self_id.clone(),
                    expected_mode: hello.account_mode,
                    target: OutboundTarget {
                        space_id: cfg.space_id.clone(),
                        thread: ThreadTarget::StartFromMessage {
                            locator: source_only_locator(&first_receipt.locator),
                        },
                        reply_to: None,
                        broadcast_to_space: false,
                    },
                    content: MessageContent::plain("should reject"),
                    silent: false,
                    suppress_link_previews: false,
                })
                .await;
            if matches!(reject, Err(ref e) if e.code == ChannelErrorCode::CapabilityUnsupported) {
                out.push(CaseReport::pass(
                    t_tr,
                    "unavailable_threads_rejects_honestly",
                ));
            } else {
                out.push(CaseReport::fail(
                    t_tr,
                    "unavailable_threads_rejects_honestly",
                    format!(
                        "expected CapabilityUnsupported when threads unavailable, got {reject:?}"
                    ),
                ));
            }
        }
        Some(_) => {
            out.push(CaseReport::skip(
                t_tr,
                "orthogonal_start_thread_and_quote_child_inside_existing_thread",
                SkipReason::CapabilityUnavailable(
                    steve_channel_api::CapabilityGapReason::PlatformUnsupported,
                ),
            ));
        }
    }

    // 5. Standalone topic creation (when declared).
    if hello
        .capabilities
        .threads
        .spec()
        .is_some_and(|s| s.can_create_standalone_topic)
    {
        let res = driver
            .send_message(SendMessageReq {
                idempotency_key: cfg.idem_key("t-thread-topic"),
                expected_sender: self_id,
                expected_mode: hello.account_mode,
                target: OutboundTarget {
                    space_id: cfg.space_id.clone(),
                    thread: ThreadTarget::CreateTopic {
                        title: format!("Conformance Topic {}", cfg.run_nonce),
                    },
                    reply_to: None,
                    broadcast_to_space: false,
                },
                content: MessageContent::plain("topic opener"),
                silent: false,
                suppress_link_previews: false,
            })
            .await;
        match res {
            Ok(r) if r.thread_id.is_some() => {
                out.push(CaseReport::pass(t_tr, "create_standalone_topic"));
            }
            other => out.push(CaseReport::fail(
                t_tr,
                "create_standalone_topic",
                format!("expected receipt with thread_id, got {other:?}"),
            )),
        }
    } else {
        out.push(CaseReport::skip(
            t_tr,
            "create_standalone_topic",
            SkipReason::CapabilityUnavailable(
                hello
                    .capabilities
                    .threads
                    .gap_reason()
                    .cloned()
                    .unwrap_or(steve_channel_api::CapabilityGapReason::PlatformUnsupported),
            ),
        ));
    }

    out
}
