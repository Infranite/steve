//! Groups `T-Lifecycle` (inbound/outbound edit, delete/recall, reactions, and read watermarks)
//! and `G4` (echo attribution: `SelfViaPlugin` vs `SelfManual`).

use steve_channel_api::{
    AccountMode, ActorOrigin, CapabilityGapReason, ChannelDriver, ChannelErrorCode, ChannelHello,
    DeleteMessageReq, DeleteReason, EditMessageReq, EmojiRef, GetMessagesReq, InboundEvent,
    MarkReadReq, MessageContent, OutboundTarget, ReactionOp, ReactionReq, ReactionValue,
    SemanticReaction, SendMessageReq, SubscribeFrom, SubscribeReq, WritePolicy,
};

use crate::{
    CaseReport, ConformanceConfig, ConformanceHarness, SkipReason, SuiteGroup, next_matching_event,
    source_only_locator,
};

pub async fn run(
    driver: &dyn ChannelDriver,
    hello: &ChannelHello,
    harness: Option<&dyn ConformanceHarness>,
    cfg: &ConformanceConfig,
) -> Vec<CaseReport> {
    let mut out = Vec::new();
    let t_lc = SuiteGroup::TLifecycleEditDelete;
    let g4 = SuiteGroup::G4EchoAttribution;
    let self_id = hello.self_principal.id.clone();

    let mut sub_rx = driver
        .subscribe(SubscribeReq {
            from: SubscribeFrom::Now,
        })
        .await
        .ok()
        .map(|(_, rx)| rx);

    // -----------------------------------------------------------------------------------------
    // 1. Outbound send -> Edit -> Reactions -> MarkRead -> Delete (respects WritePolicy).
    if hello.write_policy == WritePolicy::Forbidden {
        for (grp, name) in [
            (g4, "outbound_echo_attributed_as_self_via_plugin"),
            (t_lc, "outbound_edit_follows_capability"),
            (t_lc, "outbound_reactions_add_and_remove"),
            (t_lc, "outbound_mark_read_follows_capability"),
            (t_lc, "outbound_delete_follows_capability"),
        ] {
            out.push(CaseReport::skip(
                grp,
                name,
                SkipReason::WritePolicyRestricted(hello.write_policy),
            ));
        }
    } else {
        let send_key = cfg.idem_key("lc-send-1");
        let sent = match driver
            .send_message(SendMessageReq {
                idempotency_key: send_key.clone(),
                expected_sender: self_id.clone(),
                expected_mode: hello.account_mode,
                target: OutboundTarget::main_timeline(cfg.space_id.clone()),
                content: MessageContent::plain(format!("initial lifecycle body {}", cfg.run_nonce)),
                silent: false,
                suppress_link_previews: false,
            })
            .await
        {
            Ok(r) => r,
            Err(err) => {
                out.push(CaseReport::fail(
                    t_lc,
                    "lifecycle_seed_send",
                    format!("seed send failed: {err}"),
                ));
                return out;
            }
        };

        // G4: If an echo arrives for our outbound send, it MUST carry `SelfViaPlugin` (never
        // `SelfManual` or `Peer`). In `DelegatedUser` mode an echo with `SelfViaPlugin` is
        // expected when the stream is live; in `Bot` mode platforms that don't echo own sends
        // are accepted cleanly so long as no misattributed echo arrives.
        if let Some(rx) = sub_rx.as_mut() {
            let echo = next_matching_event(driver, rx, cfg.quiet_window * 3, |ev| {
                matches!(ev, InboundEvent::MessageCreated(m) if m.locator.matches(&sent.locator))
            })
            .await;
            match echo {
                Some(InboundEvent::MessageCreated(m)) => match &m.actor_origin {
                    ActorOrigin::SelfViaPlugin { idempotency_key }
                        if idempotency_key.as_ref().is_none_or(|k| k == &send_key) =>
                    {
                        out.push(CaseReport::pass(
                            g4,
                            "outbound_echo_attributed_as_self_via_plugin",
                        ));
                    }
                    other => out.push(CaseReport::fail(
                        g4,
                        "outbound_echo_attributed_as_self_via_plugin",
                        format!("outbound echo misattributed as {other:?}"),
                    )),
                },
                None if hello.account_mode == AccountMode::Bot => {
                    // Bot platforms commonly suppress self-echoes; no misattribution occurred.
                    out.push(CaseReport::pass(
                        g4,
                        "outbound_echo_attributed_as_self_via_plugin",
                    ));
                }
                None => out.push(CaseReport::fail(
                    g4,
                    "outbound_echo_attributed_as_self_via_plugin",
                    "delegated_user send produced no SelfViaPlugin echo on stream",
                )),
                _ => {}
            }
        }

        let loc_source_only = source_only_locator(&sent.locator);

        // Outbound Edit (gated by `editing.can_edit_text`).
        if hello
            .capabilities
            .editing
            .spec()
            .is_some_and(|e| e.can_edit_text)
        {
            let edited_text = format!("edited lifecycle body {}", cfg.run_nonce);
            let edit_res = driver
                .edit_message(EditMessageReq {
                    idempotency_key: cfg.idem_key("lc-edit-1"),
                    expected_sender: self_id.clone(),
                    expected_mode: hello.account_mode,
                    target: loc_source_only.clone(),
                    content: MessageContent::plain(&edited_text),
                })
                .await;
            match edit_res {
                Ok(_receipt) => {
                    let fetched = driver
                        .get_messages(GetMessagesReq {
                            locators: vec![loc_source_only.clone()],
                        })
                        .await;
                    let updated = matches!(
                        fetched,
                        Ok(list)
                            if list.first().and_then(|o| o.as_ref()).is_some_and(|m| {
                                m.content.plain_fallback == edited_text && m.edited_at.is_some()
                            })
                    );
                    if updated {
                        out.push(CaseReport::pass(t_lc, "outbound_edit_follows_capability"));
                    } else {
                        out.push(CaseReport::fail(
                            t_lc,
                            "outbound_edit_follows_capability",
                            "get_messages did not reflect edited content and edited_at",
                        ));
                    }
                }
                Err(err) => out.push(CaseReport::fail(
                    t_lc,
                    "outbound_edit_follows_capability",
                    format!("edit_message failed despite can_edit_text=true: {err}"),
                )),
            }
        } else {
            let reject = driver
                .edit_message(EditMessageReq {
                    idempotency_key: cfg.idem_key("lc-edit-reject"),
                    expected_sender: self_id.clone(),
                    expected_mode: hello.account_mode,
                    target: loc_source_only.clone(),
                    content: MessageContent::plain("should fail"),
                })
                .await;
            if matches!(reject, Err(ref e) if e.code == ChannelErrorCode::CapabilityUnsupported) {
                out.push(CaseReport::pass(t_lc, "outbound_edit_follows_capability"));
            } else {
                out.push(CaseReport::fail(
                    t_lc,
                    "outbound_edit_follows_capability",
                    format!(
                        "expected CapabilityUnsupported when editing unavailable, got {reject:?}"
                    ),
                ));
            }
        }

        // Outbound Reactions: Add (`SemanticReaction::Ack` + Unicode) and Remove.
        if hello
            .capabilities
            .reactions
            .spec()
            .is_some_and(|r| r.can_add_remove_reactions)
        {
            let add_sem = driver
                .mutate_reaction(ReactionReq {
                    idempotency_key: cfg.idem_key("lc-react-add-ack"),
                    expected_sender: self_id.clone(),
                    expected_mode: hello.account_mode,
                    target: loc_source_only.clone(),
                    op: ReactionOp::Add,
                    reaction: ReactionValue::Semantic {
                        semantic: SemanticReaction::Ack,
                    },
                    reaction_id: None,
                })
                .await;
            let add_uni = driver
                .mutate_reaction(ReactionReq {
                    idempotency_key: cfg.idem_key("lc-react-add-uni"),
                    expected_sender: self_id.clone(),
                    expected_mode: hello.account_mode,
                    target: loc_source_only.clone(),
                    op: ReactionOp::Add,
                    reaction: ReactionValue::Emoji {
                        emoji: EmojiRef::unicode("👍"),
                    },
                    reaction_id: None,
                })
                .await;
            let remove_sem = match &add_sem {
                Ok(receipt) => {
                    driver
                        .mutate_reaction(ReactionReq {
                            idempotency_key: cfg.idem_key("lc-react-rm-ack"),
                            expected_sender: self_id.clone(),
                            expected_mode: hello.account_mode,
                            target: loc_source_only.clone(),
                            op: ReactionOp::Remove,
                            reaction: ReactionValue::Semantic {
                                semantic: SemanticReaction::Ack,
                            },
                            reaction_id: receipt.as_ref().map(|r| r.reaction_id.clone()),
                        })
                        .await
                }
                Err(e) => Err(e.clone()),
            };
            if add_sem.is_ok() && add_uni.is_ok() && remove_sem.is_ok() {
                out.push(CaseReport::pass(t_lc, "outbound_reactions_add_and_remove"));
            } else {
                out.push(CaseReport::fail(
                    t_lc,
                    "outbound_reactions_add_and_remove",
                    format!("add_sem={add_sem:?}, add_uni={add_uni:?}, remove_sem={remove_sem:?}"),
                ));
            }
        } else {
            out.push(CaseReport::skip(
                t_lc,
                "outbound_reactions_add_and_remove",
                SkipReason::CapabilityUnavailable(
                    hello
                        .capabilities
                        .reactions
                        .gap_reason()
                        .cloned()
                        .unwrap_or(CapabilityGapReason::PlatformUnsupported),
                ),
            ));
        }

        // Outbound MarkRead (gated by `read_state.can_mark_read_outbound`).
        if hello
            .capabilities
            .read_state
            .spec()
            .is_some_and(|r| r.can_mark_read_outbound)
        {
            match driver
                .mark_read(MarkReadReq {
                    expected_sender: self_id.clone(),
                    expected_mode: hello.account_mode,
                    space_id: cfg.space_id.clone(),
                    thread_id: None,
                    up_to: loc_source_only.clone(),
                })
                .await
            {
                Ok(()) => out.push(CaseReport::pass(
                    t_lc,
                    "outbound_mark_read_follows_capability",
                )),
                Err(err) => out.push(CaseReport::fail(
                    t_lc,
                    "outbound_mark_read_follows_capability",
                    format!("mark_read failed despite can_mark_read_outbound=true: {err}"),
                )),
            }
        } else {
            out.push(CaseReport::skip(
                t_lc,
                "outbound_mark_read_follows_capability",
                SkipReason::CapabilityUnavailable(
                    hello
                        .capabilities
                        .read_state
                        .gap_reason()
                        .cloned()
                        .unwrap_or(CapabilityGapReason::PlatformUnsupported),
                ),
            ));
        }

        // Outbound Delete (gated by `deletion.can_delete_own_messages`, idempotent on retry).
        if hello
            .capabilities
            .deletion
            .spec()
            .is_some_and(|d| d.can_delete_own_messages)
        {
            let del_key = cfg.idem_key("lc-del-1");
            let del1 = driver
                .delete_message(DeleteMessageReq {
                    idempotency_key: del_key.clone(),
                    expected_sender: self_id.clone(),
                    expected_mode: hello.account_mode,
                    target: loc_source_only.clone(),
                })
                .await;
            let del2 = driver
                .delete_message(DeleteMessageReq {
                    idempotency_key: del_key,
                    expected_sender: self_id.clone(),
                    expected_mode: hello.account_mode,
                    target: loc_source_only,
                })
                .await;
            if del1.is_ok() && del2.is_ok() {
                out.push(CaseReport::pass(t_lc, "outbound_delete_follows_capability"));
            } else {
                out.push(CaseReport::fail(
                    t_lc,
                    "outbound_delete_follows_capability",
                    format!("del1={del1:?}, del2={del2:?}"),
                ));
            }
        } else {
            let reject = driver
                .delete_message(DeleteMessageReq {
                    idempotency_key: cfg.idem_key("lc-del-reject"),
                    expected_sender: self_id.clone(),
                    expected_mode: hello.account_mode,
                    target: loc_source_only,
                })
                .await;
            if matches!(reject, Err(ref e) if e.code == ChannelErrorCode::CapabilityUnsupported) {
                out.push(CaseReport::pass(t_lc, "outbound_delete_follows_capability"));
            } else {
                out.push(CaseReport::fail(
                    t_lc,
                    "outbound_delete_follows_capability",
                    format!(
                        "expected CapabilityUnsupported when deletion unavailable, got {reject:?}"
                    ),
                ));
            }
        }
    }

    // -----------------------------------------------------------------------------------------
    // 2. Inbound Edit, Delete, Reaction (`SelfManual`), and `SelfManual` Message Echo (G4).
    let Some(harness) = harness else {
        for (grp, name) in [
            (t_lc, "inbound_edit_and_delete_events"),
            (t_lc, "inbound_reaction_event_carries_origin"),
            (g4, "manual_owner_message_attributed_as_self_manual"),
        ] {
            out.push(CaseReport::skip(grp, name, SkipReason::HarnessNotProvided));
        }
        return out;
    };

    let Some(rx) = sub_rx.as_mut() else {
        out.push(CaseReport::fail(
            t_lc,
            "inbound_edit_and_delete_events",
            "subscribe() failed prior to inbound lifecycle checks",
        ));
        return out;
    };

    let peer_loc = harness
        .inject_peer_message(
            &cfg.space_id,
            MessageContent::plain("peer original"),
            None,
            None,
        )
        .await;
    let _ = next_matching_event(
        driver,
        rx,
        cfg.event_timeout,
        |ev| matches!(ev, InboundEvent::MessageCreated(m) if m.locator.matches(&peer_loc)),
    )
    .await;

    let mut inbound_lc_ok = true;
    if hello
        .capabilities
        .editing
        .spec()
        .is_some_and(|e| e.receives_inbound_edits)
    {
        harness
            .inject_peer_edit(peer_loc.clone(), MessageContent::plain("peer edited"))
            .await;
        let got_edit = next_matching_event(driver, rx, cfg.event_timeout, |ev| {
            matches!(
                ev,
                InboundEvent::MessageEdited(e)
                    if e.target.matches(&peer_loc) && e.new_content.plain_fallback == "peer edited"
            )
        })
        .await;
        if got_edit.is_none() {
            inbound_lc_ok = false;
        }
    }

    if hello
        .capabilities
        .deletion
        .spec()
        .is_some_and(|d| d.receives_inbound_deletes)
    {
        harness
            .inject_peer_delete(peer_loc.clone(), DeleteReason::RecalledBySender)
            .await;
        let got_del = next_matching_event(driver, rx, cfg.event_timeout, |ev| {
            matches!(
                ev,
                InboundEvent::MessageDeleted(d)
                    if d.target.matches(&peer_loc) && d.reason == DeleteReason::RecalledBySender
            )
        })
        .await;
        if got_del.is_none() {
            inbound_lc_ok = false;
        }
    }

    if inbound_lc_ok {
        out.push(CaseReport::pass(t_lc, "inbound_edit_and_delete_events"));
    } else {
        out.push(CaseReport::fail(
            t_lc,
            "inbound_edit_and_delete_events",
            "expected inbound edit/delete events were not received",
        ));
    }

    // Inbound ReactionChanged (including `SelfManual` distinction when declared).
    if let Some(react_spec) = hello.capabilities.reactions.spec()
        && react_spec.receives_inbound_reactions
    {
        let test_manual = react_spec.distinguishes_manual_origin;
        if harness
            .inject_reaction(
                peer_loc.clone(),
                EmojiRef::unicode("👀"),
                ReactionOp::Add,
                test_manual,
            )
            .await
        {
            let got = next_matching_event(driver, rx, cfg.event_timeout, |ev| {
                matches!(
                    ev,
                    InboundEvent::ReactionChanged(r)
                        if r.target.matches(&peer_loc)
                            && r.op == ReactionOp::Add
                            && (!test_manual || r.actor_origin == ActorOrigin::SelfManual)
                )
            })
            .await;
            if got.is_some() {
                out.push(CaseReport::pass(
                    t_lc,
                    "inbound_reaction_event_carries_origin",
                ));
            } else {
                out.push(CaseReport::fail(
                    t_lc,
                    "inbound_reaction_event_carries_origin",
                    "injected ReactionChanged did not arrive with expected ActorOrigin",
                ));
            }
        } else {
            out.push(CaseReport::skip(
                t_lc,
                "inbound_reaction_event_carries_origin",
                SkipReason::HarnessNotProvided,
            ));
        }
    } else {
        out.push(CaseReport::skip(
            t_lc,
            "inbound_reaction_event_carries_origin",
            SkipReason::CapabilityUnavailable(
                hello
                    .capabilities
                    .reactions
                    .gap_reason()
                    .cloned()
                    .unwrap_or(CapabilityGapReason::PlatformUnsupported),
            ),
        ));
    }

    // G4: Manual message from the account owner MUST be attributed as `ActorOrigin::SelfManual`.
    let manual_loc = harness
        .inject_self_manual_message(&cfg.space_id, MessageContent::plain("owner typed directly"))
        .await;
    let got_manual = next_matching_event(driver, rx, cfg.event_timeout, |ev| {
        matches!(
            ev,
            InboundEvent::MessageCreated(m)
                if m.locator.matches(&manual_loc) && m.actor_origin == ActorOrigin::SelfManual
        )
    })
    .await;
    if got_manual.is_some() {
        out.push(CaseReport::pass(
            g4,
            "manual_owner_message_attributed_as_self_manual",
        ));
    } else {
        out.push(CaseReport::fail(
            g4,
            "manual_owner_message_attributed_as_self_manual",
            "manual owner message was not attributed as ActorOrigin::SelfManual",
        ));
    }

    out
}
