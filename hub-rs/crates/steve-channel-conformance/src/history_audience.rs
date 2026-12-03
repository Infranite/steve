//! Group `T-History / T-Audience`: space history with precision-aware time bounds, thread
//! history, merged-forward expansion, platform search, space metadata (including human/bot member
//! split consistency), member roster completeness, and principal batch lookup.

use steve_channel_api::{
    CapabilityGapReason, ChannelDriver, ChannelErrorCode, ChannelHello, ExpandForwardReq,
    ForwardExpandRef, ForwardedBundle, ForwardedItem, HistoryOrder, HistoryReq, MemberListReq,
    MessageContent, MessageLocator, OutboundTarget, ProfileLookupReq, SearchReq, SendMessageReq,
    SpaceListReq, ThreadHistoryReq, ThreadTarget, TimestampMs, WritePolicy,
};

use crate::{
    CaseReport, ConformanceConfig, ConformanceHarness, SkipReason, SuiteGroup, source_only_locator,
};

pub async fn run(
    driver: &dyn ChannelDriver,
    hello: &ChannelHello,
    harness: Option<&dyn ConformanceHarness>,
    cfg: &ConformanceConfig,
) -> Vec<CaseReport> {
    let mut out = Vec::new();
    let g = SuiteGroup::THistoryAudience;
    let self_id = hello.self_principal.id.clone();

    // 1. Space history window & ordering (precision-aware bounds).
    if hello
        .capabilities
        .history
        .spec()
        .is_some_and(|h| h.supports_space_history)
    {
        if hello.write_policy == WritePolicy::Forbidden {
            let now = TimestampMs::now_utc();
            let res = driver
                .list_history(HistoryReq {
                    space_id: cfg.space_id.clone(),
                    from_ms: TimestampMs::new(now.as_i64() - 3_600_000),
                    to_ms: TimestampMs::new(now.as_i64() + 1_000),
                    limit: 20,
                    order: HistoryOrder::Asc,
                    page_token: None,
                })
                .await;
            match res {
                Ok(_) => out.push(CaseReport::pass(g, "space_history_window_and_order")),
                Err(e) => out.push(CaseReport::fail(
                    g,
                    "space_history_window_and_order",
                    format!("read-only list_history failed: {e}"),
                )),
            }
        } else {
            let tag1 = format!("t-hist-1-{}", cfg.run_nonce);
            let tag2 = format!("t-hist-2-{}", cfg.run_nonce);
            let m1 = driver
                .send_message(SendMessageReq {
                    idempotency_key: cfg.idem_key("t-hist-1"),
                    expected_sender: self_id.clone(),
                    expected_mode: hello.account_mode,
                    target: OutboundTarget::main_timeline(cfg.space_id.clone()),
                    content: MessageContent::plain(&tag1),
                    silent: false,
                    suppress_link_previews: false,
                })
                .await;
            let m2 = driver
                .send_message(SendMessageReq {
                    idempotency_key: cfg.idem_key("t-hist-2"),
                    expected_sender: self_id.clone(),
                    expected_mode: hello.account_mode,
                    target: OutboundTarget::main_timeline(cfg.space_id.clone()),
                    content: MessageContent::plain(&tag2),
                    silent: false,
                    suppress_link_previews: false,
                })
                .await;
            match (m1, m2) {
                (Ok(r1), Ok(r2)) => {
                    let pad = i64::from(hello.time_precision_ms.max(1));
                    let from_ms = TimestampMs::new(r1.sent_at.as_i64().saturating_sub(pad));
                    let to_ms = TimestampMs::new(r2.sent_at.as_i64().saturating_add(pad + 1));
                    let asc = driver
                        .list_history(HistoryReq {
                            space_id: cfg.space_id.clone(),
                            from_ms,
                            to_ms,
                            limit: 50,
                            order: HistoryOrder::Asc,
                            page_token: None,
                        })
                        .await;
                    let desc = driver
                        .list_history(HistoryReq {
                            space_id: cfg.space_id.clone(),
                            from_ms,
                            to_ms,
                            limit: 50,
                            order: HistoryOrder::Desc,
                            page_token: None,
                        })
                        .await;
                    match (asc, desc) {
                        (Ok(p_asc), Ok(p_desc)) => {
                            let pos_a1 = p_asc
                                .messages
                                .iter()
                                .position(|m| m.locator.matches(&r1.locator));
                            let pos_a2 = p_asc
                                .messages
                                .iter()
                                .position(|m| m.locator.matches(&r2.locator));
                            let pos_d1 = p_desc
                                .messages
                                .iter()
                                .position(|m| m.locator.matches(&r1.locator));
                            let pos_d2 = p_desc
                                .messages
                                .iter()
                                .position(|m| m.locator.matches(&r2.locator));
                            let asc_ok = matches!((pos_a1, pos_a2), (Some(a), Some(b)) if a < b);
                            let desc_ok = matches!((pos_d1, pos_d2), (Some(a), Some(b)) if b < a);
                            if asc_ok && desc_ok {
                                out.push(CaseReport::pass(g, "space_history_window_and_order"));
                            } else {
                                out.push(CaseReport::fail(
                                    g,
                                    "space_history_window_and_order",
                                    format!("ordering mismatch: asc=({pos_a1:?},{pos_a2:?}), desc=({pos_d1:?},{pos_d2:?})"),
                                ));
                            }
                        }
                        (a, d) => out.push(CaseReport::fail(
                            g,
                            "space_history_window_and_order",
                            format!("list_history failed: asc={a:?}, desc={d:?}"),
                        )),
                    }
                }
                (a, b) => out.push(CaseReport::fail(
                    g,
                    "space_history_window_and_order",
                    format!("seed sends failed: {a:?}, {b:?}"),
                )),
            }
        }
    } else {
        out.push(CaseReport::skip(
            g,
            "space_history_window_and_order",
            SkipReason::CapabilityUnavailable(
                hello
                    .capabilities
                    .history
                    .gap_reason()
                    .cloned()
                    .unwrap_or(CapabilityGapReason::PlatformUnsupported),
            ),
        ));
    }

    // 2. Thread history (gated by `threads.supports_thread_history` + `can_start_from_message`).
    let can_thread_hist = hello
        .capabilities
        .threads
        .spec()
        .is_some_and(|t| t.supports_thread_history && t.can_start_from_message);
    if !can_thread_hist {
        out.push(CaseReport::skip(
            g,
            "thread_history_lists_thread_replies",
            SkipReason::CapabilityUnavailable(
                hello
                    .capabilities
                    .threads
                    .gap_reason()
                    .cloned()
                    .unwrap_or(CapabilityGapReason::PlatformUnsupported),
            ),
        ));
    } else if hello.write_policy == WritePolicy::Forbidden {
        out.push(CaseReport::skip(
            g,
            "thread_history_lists_thread_replies",
            SkipReason::WritePolicyRestricted(hello.write_policy),
        ));
    } else {
        let root = driver
            .send_message(SendMessageReq {
                idempotency_key: cfg.idem_key("t-th-root"),
                expected_sender: self_id.clone(),
                expected_mode: hello.account_mode,
                target: OutboundTarget::main_timeline(cfg.space_id.clone()),
                content: MessageContent::plain("thread history root"),
                silent: false,
                suppress_link_previews: false,
            })
            .await;
        match root {
            Ok(root_r) => {
                let first = driver
                    .send_message(SendMessageReq {
                        idempotency_key: cfg.idem_key("t-th-r1"),
                        expected_sender: self_id.clone(),
                        expected_mode: hello.account_mode,
                        target: OutboundTarget {
                            space_id: cfg.space_id.clone(),
                            thread: ThreadTarget::StartFromMessage {
                                locator: source_only_locator(&root_r.locator),
                            },
                            reply_to: None,
                            broadcast_to_space: false,
                        },
                        content: MessageContent::plain("thread reply 1"),
                        silent: false,
                        suppress_link_previews: false,
                    })
                    .await;
                match first {
                    Ok(r1) if r1.thread_id.is_some() => {
                        let tid = r1.thread_id.clone().expect("thread_id");
                        let r2 = driver
                            .send_message(SendMessageReq {
                                idempotency_key: cfg.idem_key("t-th-r2"),
                                expected_sender: self_id.clone(),
                                expected_mode: hello.account_mode,
                                target: OutboundTarget::in_thread(
                                    cfg.space_id.clone(),
                                    tid.clone(),
                                ),
                                content: MessageContent::plain("thread reply 2"),
                                silent: false,
                                suppress_link_previews: false,
                            })
                            .await;
                        match r2 {
                            Ok(r2) => {
                                let page = driver
                                    .list_thread_messages(ThreadHistoryReq {
                                        space_id: cfg.space_id.clone(),
                                        thread_id: tid,
                                        limit: 20,
                                        order: HistoryOrder::Asc,
                                        page_token: None,
                                    })
                                    .await;
                                match page {
                                    Ok(p)
                                        if p.messages
                                            .iter()
                                            .any(|m| m.locator.matches(&r1.locator))
                                            && p.messages
                                                .iter()
                                                .any(|m| m.locator.matches(&r2.locator)) =>
                                    {
                                        out.push(CaseReport::pass(
                                            g,
                                            "thread_history_lists_thread_replies",
                                        ));
                                    }
                                    other => out.push(CaseReport::fail(
                                        g,
                                        "thread_history_lists_thread_replies",
                                        format!("thread replies missing from page: {other:?}"),
                                    )),
                                }
                            }
                            Err(e) => out.push(CaseReport::fail(
                                g,
                                "thread_history_lists_thread_replies",
                                format!("second thread send failed: {e}"),
                            )),
                        }
                    }
                    other => out.push(CaseReport::fail(
                        g,
                        "thread_history_lists_thread_replies",
                        format!("StartFromMessage failed: {other:?}"),
                    )),
                }
            }
            Err(e) => out.push(CaseReport::fail(
                g,
                "thread_history_lists_thread_replies",
                format!("root send failed: {e}"),
            )),
        }
    }

    // 3. Merged-forward expansion (gated by `history.supports_forward_expand`).
    if hello
        .capabilities
        .history
        .spec()
        .is_some_and(|h| h.supports_forward_expand)
    {
        let expand_ref = ForwardExpandRef::from(format!("fwd-{}", cfg.run_nonce));
        let seeded_bundle = ForwardedBundle {
            title: Some("Architecture Review".to_owned()),
            item_count: 2,
            items: vec![
                ForwardedItem {
                    sender: cfg.peer.clone(),
                    created_at: TimestampMs::new(hello.time_ms.as_i64() - 10_000),
                    content: MessageContent::plain("Ship channel.v2"),
                },
                ForwardedItem {
                    sender: hello.self_principal.clone(),
                    created_at: TimestampMs::new(hello.time_ms.as_i64() - 5_000),
                    content: MessageContent::plain("Confirmed"),
                },
            ],
            expand_ref: Some(expand_ref.clone()),
            native_url: None,
        };
        let seeded = match harness {
            Some(h) => {
                h.seed_forward(expand_ref.clone(), seeded_bundle.clone())
                    .await
            }
            None => false,
        };
        if seeded {
            let loc = MessageLocator::from_source(cfg.space_id.clone(), "src_fwd_1");
            match driver
                .expand_forward(ExpandForwardReq {
                    locator: loc,
                    expand_ref,
                })
                .await
            {
                Ok(bundle) if bundle.items.len() == 2 && bundle.item_count == 2 => {
                    out.push(CaseReport::pass(g, "expand_forward_returns_nested_items"));
                }
                other => out.push(CaseReport::fail(
                    g,
                    "expand_forward_returns_nested_items",
                    format!("unexpected expand_forward result: {other:?}"),
                )),
            }
        } else {
            out.push(CaseReport::skip(
                g,
                "expand_forward_returns_nested_items",
                SkipReason::HarnessNotProvided,
            ));
        }
    } else {
        out.push(CaseReport::skip(
            g,
            "expand_forward_returns_nested_items",
            SkipReason::CapabilityUnavailable(
                hello
                    .capabilities
                    .history
                    .gap_reason()
                    .cloned()
                    .unwrap_or(CapabilityGapReason::PlatformUnsupported),
            ),
        ));
    }

    // 4. Platform search (gated by `history.supports_platform_search`).
    if hello
        .capabilities
        .history
        .spec()
        .is_some_and(|h| h.supports_platform_search)
    {
        if hello.write_policy == WritePolicy::Forbidden {
            match driver
                .search_messages(SearchReq {
                    query: "status".to_owned(),
                    space_id: Some(cfg.space_id.clone()),
                    sender: None,
                    from_ms: None,
                    to_ms: None,
                    limit: 10,
                    page_token: None,
                })
                .await
            {
                Ok(_) => out.push(CaseReport::pass(g, "search_messages_finds_needle")),
                Err(e) => out.push(CaseReport::fail(
                    g,
                    "search_messages_finds_needle",
                    format!("read-only search_messages failed: {e}"),
                )),
            }
        } else {
            let needle = format!("needle-{}", cfg.run_nonce);
            let sent = driver
                .send_message(SendMessageReq {
                    idempotency_key: cfg.idem_key("t-search"),
                    expected_sender: self_id,
                    expected_mode: hello.account_mode,
                    target: OutboundTarget::main_timeline(cfg.space_id.clone()),
                    content: MessageContent::plain(format!("indexed {needle} content")),
                    silent: false,
                    suppress_link_previews: false,
                })
                .await;
            match sent {
                Ok(r) => {
                    let res = driver
                        .search_messages(SearchReq {
                            query: needle,
                            space_id: Some(cfg.space_id.clone()),
                            sender: None,
                            from_ms: None,
                            to_ms: None,
                            limit: 10,
                            page_token: None,
                        })
                        .await;
                    match res {
                        Ok(page) if page.messages.iter().any(|m| m.locator.matches(&r.locator)) => {
                            out.push(CaseReport::pass(g, "search_messages_finds_needle"));
                        }
                        other => out.push(CaseReport::fail(
                            g,
                            "search_messages_finds_needle",
                            format!("search did not return sent message: {other:?}"),
                        )),
                    }
                }
                Err(e) => out.push(CaseReport::fail(
                    g,
                    "search_messages_finds_needle",
                    format!("seed send failed: {e}"),
                )),
            }
        }
    } else {
        out.push(CaseReport::skip(
            g,
            "search_messages_finds_needle",
            SkipReason::CapabilityUnavailable(
                hello
                    .capabilities
                    .history
                    .gap_reason()
                    .cloned()
                    .unwrap_or(CapabilityGapReason::PlatformUnsupported),
            ),
        ));
    }

    // 5. Audience & directory facts: `get_space` (including human/bot member split consistency),
    //    `list_spaces`, `list_members` (`complete`), and `lookup_principals`.
    let mut audience_failures = Vec::new();
    match driver.get_space(&cfg.space_id).await {
        Ok(meta) if meta.space_id == cfg.space_id && !meta.name.trim().is_empty() => {
            if let (Some(total), Some(humans), Some(bots)) = (
                meta.member_count,
                meta.human_member_count,
                meta.bot_member_count,
            ) && u64::from(humans) + u64::from(bots) > total
            {
                audience_failures.push(format!(
                    "human_member_count ({humans}) + bot_member_count ({bots}) exceeds member_count ({total})"
                ));
            }
        }
        other => audience_failures.push(format!("get_space invalid: {other:?}")),
    }

    if hello
        .capabilities
        .audience
        .spec()
        .is_some_and(|a| a.can_list_spaces)
    {
        match driver.list_spaces(SpaceListReq::default()).await {
            Ok(page) if page.spaces.iter().any(|s| s.space_id == cfg.space_id) => {}
            other => audience_failures.push(format!("list_spaces missing target space: {other:?}")),
        }
    }

    if hello
        .capabilities
        .audience
        .spec()
        .is_some_and(|a| a.can_list_members)
    {
        match driver
            .list_members(MemberListReq {
                space_id: cfg.space_id.clone(),
                page_token: None,
                limit: Some(50),
            })
            .await
        {
            Ok(page) if !page.members.is_empty() => {}
            other => audience_failures.push(format!("list_members invalid: {other:?}")),
        }
    } else {
        match driver
            .list_members(MemberListReq {
                space_id: cfg.space_id.clone(),
                page_token: None,
                limit: Some(50),
            })
            .await
        {
            Err(e) if e.code == ChannelErrorCode::CapabilityUnsupported => {}
            other => audience_failures.push(format!(
                "unavailable list_members must reject with CapabilityUnsupported, got {other:?}"
            )),
        }
    }

    match driver
        .lookup_principals(ProfileLookupReq {
            principals: vec![hello.self_principal.id.clone(), cfg.peer.id.clone()],
        })
        .await
    {
        Ok(res) if res.principals.len() == 2 && res.principals[0].is_some() => {}
        other => audience_failures.push(format!("lookup_principals invalid: {other:?}")),
    }

    if audience_failures.is_empty() {
        out.push(CaseReport::pass(g, "audience_space_members_and_principals"));
    } else {
        out.push(CaseReport::fail(
            g,
            "audience_space_members_and_principals",
            audience_failures.join("; "),
        ));
    }

    out
}
