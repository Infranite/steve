//! Groups `G3` (Three-Layer Content Model, Unknown/System Fidelity, Conformance Translation
//! Assertions) and `T-Rich / T-Card / T-Media` (rich styles, semantic cards, and out-of-band
//! media upload -> send -> download with SHA-256 & oversize rejection).

use sha2::{Digest, Sha256};
use steve_channel_api::{
    ActionId, AssetId, AttachmentRef, CapabilityGapReason, CardAction, CardActionStyle, CardField,
    CardHeader, CardTone, ChannelDriver, ChannelErrorCode, ChannelHello, ContentBlock,
    ContentFidelity, ContentProvenance, GetMessagesReq, InboundEvent, InlineNode, MediaDownloadReq,
    MediaKind, MediaUploadReq, MessageContent, OutboundTarget, SemanticCard, SendMessageReq,
    SubscribeFrom, SubscribeReq, SystemNoticeEvent, SystemNoticeKind, TextStyleFlags,
    UnsupportedBlock, UnsupportedCategory, WritePolicy,
};

use crate::{
    CaseReport, ConformanceConfig, ConformanceHarness, SkipReason, SuiteGroup,
    check_conformance_plain_translation, next_matching_event, source_only_locator,
};

/// Test media byte payload for `T-Media` upload/send/download SHA-256 verification.
const TEST_MEDIA_BYTES: &[u8] = b"\x89PNG\r\n\x1a\nchannel-v2-conformance-image-payload-0123456789";

/// Tight download cap used to verify `ContentTooLarge` enforcement.
const OVERSIZE_PROBE_MAX_BYTES: u64 = 8;

pub async fn run(
    driver: &dyn ChannelDriver,
    hello: &ChannelHello,
    harness: Option<&dyn ConformanceHarness>,
    cfg: &ConformanceConfig,
) -> Vec<CaseReport> {
    let mut out = Vec::new();
    let g3 = SuiteGroup::G3ContentModel;
    let t_rcm = SuiteGroup::TRichCardMedia;
    let self_id = hello.self_principal.id.clone();

    // -----------------------------------------------------------------------------------------
    // G3: Inbound content fidelity (requires harness for deterministic stimulus).
    if let Some(harness) = harness {
        let (_sub, mut rx) = match driver
            .subscribe(SubscribeReq {
                from: SubscribeFrom::Now,
            })
            .await
        {
            Ok(pair) => pair,
            Err(err) => {
                out.push(CaseReport::fail(
                    g3,
                    "subscribe_for_content_tests",
                    format!("subscribe failed: {err}"),
                ));
                return out;
            }
        };

        // 1. Mention resolution: readable `@name`, `mentions_self == true`, zero raw mention tokens.
        let mention_content = MessageContent::from_blocks(
            vec![ContentBlock::Paragraph {
                inlines: vec![
                    InlineNode::text("Hello "),
                    InlineNode::mention_user(hello.self_principal.clone(), true),
                    InlineNode::text(" check this"),
                ],
            }],
            ContentProvenance::default(),
        );
        let loc = harness
            .inject_peer_message(&cfg.space_id, mention_content, None, None)
            .await;
        match next_matching_event(
            driver,
            &mut rx,
            cfg.event_timeout,
            |ev| matches!(ev, InboundEvent::MessageCreated(m) if m.locator.matches(&loc)),
        )
        .await
        {
            Some(InboundEvent::MessageCreated(ev)) => {
                let valid_struct = ev.content.validate().is_ok();
                let clean_plain = check_conformance_plain_translation(&ev.content.plain_fallback);
                let has_readable_at = ev
                    .content
                    .plain_fallback
                    .contains(&format!("@{}", hello.self_principal.readable_label()));
                if valid_struct && clean_plain.is_ok() && ev.mentions_self && has_readable_at {
                    out.push(CaseReport::pass(
                        g3,
                        "inbound_mentions_readable_and_zero_raw_tokens",
                    ));
                } else {
                    out.push(CaseReport::fail(
                        g3,
                        "inbound_mentions_readable_and_zero_raw_tokens",
                        format!(
                            "valid={valid_struct}, clean_plain={clean_plain:?}, mentions_self={}, plain={:?}",
                            ev.mentions_self, ev.content.plain_fallback
                        ),
                    ));
                }
            }
            _ => out.push(CaseReport::fail(
                g3,
                "inbound_mentions_readable_and_zero_raw_tokens",
                "timed out waiting for injected mention message",
            )),
        }

        // 2. Rich post with embedded multi-images preserves all attachments & text styles.
        if hello
            .capabilities
            .attachments
            .spec()
            .is_some_and(|a| a.supports_embedded_rich_media)
        {
            let rich_post = MessageContent::from_blocks(
                vec![
                    ContentBlock::Paragraph {
                        inlines: vec![
                            InlineNode::styled(
                                TextStyleFlags::NONE.strike(),
                                vec![InlineNode::text("old")],
                            ),
                            InlineNode::text(" "),
                            InlineNode::styled(
                                TextStyleFlags::NONE.bold().italic(),
                                vec![InlineNode::text("new")],
                            ),
                        ],
                    },
                    ContentBlock::Attachment {
                        attachment: AttachmentRef {
                            asset_id: AssetId::from("img_embed_1"),
                            kind: MediaKind::Image,
                            downloadable: true,
                            name: Some("first.png".to_owned()),
                            mime: Some("image/png".to_owned()),
                            size_bytes: Some(128),
                            width: Some(800),
                            height: Some(600),
                            duration_ms: None,
                            is_voice_note: false,
                            transcript: None,
                            caption: None,
                        },
                    },
                    ContentBlock::Attachment {
                        attachment: AttachmentRef {
                            asset_id: AssetId::from("img_embed_2"),
                            kind: MediaKind::Image,
                            downloadable: true,
                            name: Some("second.png".to_owned()),
                            mime: Some("image/png".to_owned()),
                            size_bytes: Some(256),
                            width: Some(1024),
                            height: Some(768),
                            duration_ms: None,
                            is_voice_note: false,
                            transcript: None,
                            caption: None,
                        },
                    },
                ],
                ContentProvenance::default(),
            );
            let loc = harness
                .inject_peer_message(&cfg.space_id, rich_post, None, None)
                .await;
            match next_matching_event(
                driver,
                &mut rx,
                cfg.event_timeout,
                |ev| matches!(ev, InboundEvent::MessageCreated(m) if m.locator.matches(&loc)),
            )
            .await
            {
                Some(InboundEvent::MessageCreated(ev)) => {
                    let atts = ev.content.attachments();
                    let ids: Vec<&str> = atts.iter().map(|a| a.asset_id.as_str()).collect();
                    if ids == vec!["img_embed_1", "img_embed_2"]
                        && ev.content.plain_fallback.contains("~~old~~")
                    {
                        out.push(CaseReport::pass(
                            g3,
                            "inbound_rich_post_preserves_embedded_multi_attachments",
                        ));
                    } else {
                        out.push(CaseReport::fail(
                            g3,
                            "inbound_rich_post_preserves_embedded_multi_attachments",
                            format!(
                                "expected 2 ordered attachments + strike fallback, got ids={ids:?}, plain={:?}",
                                ev.content.plain_fallback
                            ),
                        ));
                    }
                }
                _ => out.push(CaseReport::fail(
                    g3,
                    "inbound_rich_post_preserves_embedded_multi_attachments",
                    "timed out waiting for rich post event",
                )),
            }
        } else {
            out.push(CaseReport::skip(
                g3,
                "inbound_rich_post_preserves_embedded_multi_attachments",
                SkipReason::CapabilityUnavailable(
                    hello
                        .capabilities
                        .attachments
                        .gap_reason()
                        .cloned()
                        .unwrap_or(CapabilityGapReason::PlatformUnsupported),
                ),
            ));
        }

        // 3. Inbound interactive card extracts readable summary & SemanticCard (when declared).
        if hello
            .capabilities
            .cards
            .spec()
            .is_some_and(|c| c.can_extract_inbound)
        {
            let card_content = MessageContent::from_blocks(
                vec![ContentBlock::Card {
                    card: SemanticCard {
                        header: Some(CardHeader {
                            title: "Deploy Approval".to_owned(),
                            subtitle: Some("Production".to_owned()),
                            tone: CardTone::Warn,
                        }),
                        body: vec![ContentBlock::Paragraph {
                            inlines: vec![InlineNode::text("Release ready for rollout.")],
                        }],
                        fields: vec![CardField {
                            label: "Env".to_owned(),
                            value: "prod".to_owned(),
                            short: true,
                        }],
                        actions: vec![CardAction::Button {
                            action_id: ActionId::from("approve"),
                            label: "Approve".to_owned(),
                            style: CardActionStyle::Primary,
                            disabled: false,
                        }],
                        footer: None,
                    },
                }],
                ContentProvenance {
                    fidelity: ContentFidelity::Full,
                    native_url: Some("https://example.invalid/cards/1".to_owned()),
                    platform_type: Some("interactive".to_owned()),
                },
            );
            let loc = harness
                .inject_peer_message(&cfg.space_id, card_content, None, None)
                .await;
            match next_matching_event(
                driver,
                &mut rx,
                cfg.event_timeout,
                |ev| matches!(ev, InboundEvent::MessageCreated(m) if m.locator.matches(&loc)),
            )
            .await
            {
                Some(InboundEvent::MessageCreated(ev)) => {
                    let has_card = ev
                        .content
                        .blocks
                        .iter()
                        .any(|b| matches!(b, ContentBlock::Card { .. }));
                    let readable = ev.content.plain_fallback.contains("Deploy Approval");
                    let clean = check_conformance_plain_translation(&ev.content.plain_fallback);
                    if has_card && readable && clean.is_ok() {
                        out.push(CaseReport::pass(
                            g3,
                            "inbound_card_extracted_with_readable_fallback",
                        ));
                    } else {
                        out.push(CaseReport::fail(
                            g3,
                            "inbound_card_extracted_with_readable_fallback",
                            format!("has_card={has_card}, readable={readable}, clean={clean:?}"),
                        ));
                    }
                }
                _ => out.push(CaseReport::fail(
                    g3,
                    "inbound_card_extracted_with_readable_fallback",
                    "timed out waiting for card event",
                )),
            }
        } else {
            out.push(CaseReport::skip(
                g3,
                "inbound_card_extracted_with_readable_fallback",
                SkipReason::CapabilityUnavailable(
                    hello
                        .capabilities
                        .cards
                        .gap_reason()
                        .cloned()
                        .unwrap_or(CapabilityGapReason::PlatformUnsupported),
                ),
            ));
        }

        // 4. Unknown/platform-exclusive message preserves structured `UnsupportedBlock`, never
        //    generic placeholders.
        let unknown_msg = MessageContent::unsupported(UnsupportedBlock {
            platform_type: "custom_vote".to_owned(),
            category: UnsupportedCategory::AppObject,
            title: Some("Team Lunch Poll".to_owned()),
            summary: Some("3 options open until 12:00".to_owned()),
            native_url: Some("https://example.invalid/polls/9".to_owned()),
        });
        let loc = harness
            .inject_peer_message(&cfg.space_id, unknown_msg, None, None)
            .await;
        match next_matching_event(
            driver,
            &mut rx,
            cfg.event_timeout,
            |ev| matches!(ev, InboundEvent::MessageCreated(m) if m.locator.matches(&loc)),
        )
        .await
        {
            Some(InboundEvent::MessageCreated(ev)) => {
                let has_structured = ev.content.blocks.iter().any(|b| {
                    matches!(
                        b,
                        ContentBlock::Unsupported { unsupported }
                            if unsupported.platform_type == "custom_vote"
                                && unsupported.title.is_some()
                    )
                });
                let clean = check_conformance_plain_translation(&ev.content.plain_fallback);
                let summary_prov = matches!(
                    ev.content.provenance.fidelity,
                    ContentFidelity::SummaryOnly | ContentFidelity::Partial { .. }
                );
                if has_structured && summary_prov && ev.content.validate().is_ok() && clean.is_ok()
                {
                    out.push(CaseReport::pass(
                        g3,
                        "unknown_message_structured_without_placeholder",
                    ));
                } else {
                    out.push(CaseReport::fail(
                        g3,
                        "unknown_message_structured_without_placeholder",
                        format!(
                            "has_structured={has_structured}, summary_prov={summary_prov}, clean={clean:?}"
                        ),
                    ));
                }
            }
            _ => out.push(CaseReport::fail(
                g3,
                "unknown_message_structured_without_placeholder",
                "timed out waiting for unsupported message event",
            )),
        }

        // 5. System notice arrives as `InboundEvent::SystemNotice`, never as bot chat.
        let notice = SystemNoticeEvent {
            space_id: cfg.space_id.clone(),
            thread_id: None,
            notice_kind: SystemNoticeKind::SpaceRenamed,
            content: MessageContent::plain("Ada renamed the group to Engineering"),
            actor: Some(cfg.peer.clone()),
        };
        if harness.inject_system_notice(notice).await {
            let got = next_matching_event(driver, &mut rx, cfg.event_timeout, |ev| {
                matches!(
                    ev,
                    InboundEvent::SystemNotice(sn)
                        if sn.space_id == cfg.space_id
                            && sn.notice_kind == SystemNoticeKind::SpaceRenamed
                            && check_conformance_plain_translation(&sn.content.plain_fallback).is_ok()
                )
            })
            .await;
            if got.is_some() {
                out.push(CaseReport::pass(
                    g3,
                    "system_notice_delivered_distinct_from_bot_chat",
                ));
            } else {
                out.push(CaseReport::fail(
                    g3,
                    "system_notice_delivered_distinct_from_bot_chat",
                    "injected SystemNotice did not arrive with clean translated text",
                ));
            }
        } else {
            out.push(CaseReport::skip(
                g3,
                "system_notice_delivered_distinct_from_bot_chat",
                SkipReason::HarnessNotProvided,
            ));
        }
    } else {
        for name in [
            "inbound_mentions_readable_and_zero_raw_tokens",
            "inbound_rich_post_preserves_embedded_multi_attachments",
            "inbound_card_extracted_with_readable_fallback",
            "unknown_message_structured_without_placeholder",
            "system_notice_delivered_distinct_from_bot_chat",
        ] {
            out.push(CaseReport::skip(g3, name, SkipReason::HarnessNotProvided));
        }
    }

    // -----------------------------------------------------------------------------------------
    // T-Rich / T-Card / T-Media (outbound & media transfer; respects WritePolicy).
    if hello.write_policy == WritePolicy::Forbidden {
        for name in [
            "outbound_rich_text_round_trip",
            "outbound_semantic_card_or_honest_degradation",
            "media_upload_send_download_sha256_and_oversize_rejection",
        ] {
            out.push(CaseReport::skip(
                t_rcm,
                name,
                SkipReason::WritePolicyRestricted(hello.write_policy),
            ));
        }
        return out;
    }

    // 1. T-Rich: Send rich inline styles + footer; verify text & core styles survive read-back
    //    (without forcing platforms to keep `Footer` as an isolated AST node).
    if let Some(rich_spec) = hello.capabilities.rich_text.spec() {
        let mut blocks = vec![ContentBlock::Paragraph {
            inlines: vec![
                InlineNode::styled(
                    TextStyleFlags::NONE.bold(),
                    vec![InlineNode::text("Status:")],
                ),
                InlineNode::text(" "),
                InlineNode::styled(
                    TextStyleFlags::NONE.strike(),
                    vec![InlineNode::text("pending")],
                ),
                InlineNode::text(" "),
                InlineNode::styled(TextStyleFlags::NONE.code(), vec![InlineNode::text("done")]),
            ],
        }];
        if rich_spec.supports_footer_block {
            blocks.push(ContentBlock::Footer {
                inlines: vec![InlineNode::text("Steve Worker")],
            });
        }
        let rich_out = MessageContent::from_blocks(blocks, ContentProvenance::default());
        let res = driver
            .send_message(SendMessageReq {
                idempotency_key: cfg.idem_key("t-rich-out"),
                expected_sender: self_id.clone(),
                expected_mode: hello.account_mode,
                target: OutboundTarget::main_timeline(cfg.space_id.clone()),
                content: rich_out,
                silent: false,
                suppress_link_previews: false,
            })
            .await;
        match res {
            Ok(receipt) => {
                let fetched = driver
                    .get_messages(GetMessagesReq {
                        locators: vec![source_only_locator(&receipt.locator)],
                    })
                    .await;
                let ok = matches!(
                    fetched,
                    Ok(list)
                        if list.first().and_then(|o| o.as_ref()).is_some_and(|m| {
                            let plain = &m.content.plain_fallback;
                            let has_core = plain.contains("Status:") && plain.contains("done");
                            let footer_ok = !rich_spec.supports_footer_block
                                || plain.contains("Steve Worker");
                            has_core && footer_ok
                        })
                );
                if ok {
                    out.push(CaseReport::pass(t_rcm, "outbound_rich_text_round_trip"));
                } else {
                    out.push(CaseReport::fail(
                        t_rcm,
                        "outbound_rich_text_round_trip",
                        "read-back message lost core rich-text content or footer text",
                    ));
                }
            }
            Err(err) => out.push(CaseReport::fail(
                t_rcm,
                "outbound_rich_text_round_trip",
                format!("rich text send failed: {err}"),
            )),
        }
    } else {
        out.push(CaseReport::skip(
            t_rcm,
            "outbound_rich_text_round_trip",
            SkipReason::CapabilityUnavailable(
                hello
                    .capabilities
                    .rich_text
                    .gap_reason()
                    .cloned()
                    .unwrap_or(CapabilityGapReason::PlatformUnsupported),
            ),
        ));
    }

    // 2. T-Card: Outbound SemanticCard succeeds cleanly when `can_send_outbound` is true.
    if hello
        .capabilities
        .cards
        .spec()
        .is_some_and(|c| c.can_send_outbound)
    {
        let card_out = MessageContent::from_blocks(
            vec![ContentBlock::Card {
                card: SemanticCard {
                    header: Some(CardHeader {
                        title: "Task Progress".to_owned(),
                        subtitle: None,
                        tone: CardTone::Info,
                    }),
                    body: vec![ContentBlock::Paragraph {
                        inlines: vec![InlineNode::text("Step 1/3 complete")],
                    }],
                    fields: Vec::new(),
                    actions: Vec::new(),
                    footer: Some(vec![InlineNode::text("Steve")]),
                },
            }],
            ContentProvenance::default(),
        );
        match driver
            .send_message(SendMessageReq {
                idempotency_key: cfg.idem_key("t-card-out"),
                expected_sender: self_id.clone(),
                expected_mode: hello.account_mode,
                target: OutboundTarget::main_timeline(cfg.space_id.clone()),
                content: card_out,
                silent: false,
                suppress_link_previews: false,
            })
            .await
        {
            Ok(_) => out.push(CaseReport::pass(
                t_rcm,
                "outbound_semantic_card_or_honest_degradation",
            )),
            Err(err) => out.push(CaseReport::fail(
                t_rcm,
                "outbound_semantic_card_or_honest_degradation",
                format!("card send failed despite can_send_outbound=true: {err}"),
            )),
        }
    } else {
        out.push(CaseReport::skip(
            t_rcm,
            "outbound_semantic_card_or_honest_degradation",
            SkipReason::CapabilityUnavailable(
                hello
                    .capabilities
                    .cards
                    .gap_reason()
                    .cloned()
                    .unwrap_or(CapabilityGapReason::PlatformUnsupported),
            ),
        ));
    }

    // 3. T-Media: Upload -> send real message referencing the uploaded asset -> download via real
    //    `sent_receipt.locator` -> verify SHA-256 + oversize `ContentTooLarge` rejection.
    if let Some(att_spec) = hello.capabilities.attachments.spec()
        && att_spec.writable_kinds.contains(&MediaKind::Image)
        && att_spec.readable_kinds.contains(&MediaKind::Image)
    {
        let expected_sha = hex::encode(Sha256::digest(TEST_MEDIA_BYTES));
        let upload = driver
            .upload_media(MediaUploadReq {
                expected_sender: self_id.clone(),
                expected_mode: hello.account_mode,
                kind: MediaKind::Image,
                name: Some("conformance.png".to_owned()),
                mime: "image/png".to_owned(),
                bytes: TEST_MEDIA_BYTES.to_vec(),
            })
            .await;
        match upload {
            Ok(up)
                if up.sha256_hex == expected_sha
                    && up.size_bytes == TEST_MEDIA_BYTES.len() as u64 =>
            {
                // Send a real message referencing the uploaded asset so real platforms bind the
                // asset to a valid message locator before download.
                let media_msg = MessageContent::from_blocks(
                    vec![ContentBlock::Attachment {
                        attachment: AttachmentRef {
                            asset_id: up.asset_id.clone(),
                            kind: MediaKind::Image,
                            downloadable: true,
                            name: Some("conformance.png".to_owned()),
                            mime: Some("image/png".to_owned()),
                            size_bytes: Some(up.size_bytes),
                            width: None,
                            height: None,
                            duration_ms: None,
                            is_voice_note: false,
                            transcript: None,
                            caption: None,
                        },
                    }],
                    ContentProvenance::default(),
                );
                let sent_loc = match driver
                    .send_message(SendMessageReq {
                        idempotency_key: cfg.idem_key("t-media-send"),
                        expected_sender: self_id,
                        expected_mode: hello.account_mode,
                        target: OutboundTarget::main_timeline(cfg.space_id.clone()),
                        content: media_msg,
                        silent: false,
                        suppress_link_previews: false,
                    })
                    .await
                {
                    Ok(r) => r.locator,
                    Err(err) => {
                        out.push(CaseReport::fail(
                            t_rcm,
                            "media_upload_send_download_sha256_and_oversize_rejection",
                            format!("sending uploaded attachment message failed: {err}"),
                        ));
                        return out;
                    }
                };
                let dl = driver
                    .download_media(MediaDownloadReq {
                        locator: sent_loc.clone(),
                        asset_id: up.asset_id.clone(),
                        max_bytes: 1024,
                    })
                    .await;
                let oversize = driver
                    .download_media(MediaDownloadReq {
                        locator: sent_loc,
                        asset_id: up.asset_id,
                        max_bytes: OVERSIZE_PROBE_MAX_BYTES,
                    })
                    .await;
                let dl_ok = matches!(
                    dl,
                    Ok(p) if p.bytes == TEST_MEDIA_BYTES && p.sha256_hex == expected_sha
                );
                let over_ok =
                    matches!(oversize, Err(e) if e.code == ChannelErrorCode::ContentTooLarge);
                if dl_ok && over_ok {
                    out.push(CaseReport::pass(
                        t_rcm,
                        "media_upload_send_download_sha256_and_oversize_rejection",
                    ));
                } else {
                    out.push(CaseReport::fail(
                        t_rcm,
                        "media_upload_send_download_sha256_and_oversize_rejection",
                        format!("dl_ok={dl_ok}, over_ok={over_ok}"),
                    ));
                }
            }
            other => out.push(CaseReport::fail(
                t_rcm,
                "media_upload_send_download_sha256_and_oversize_rejection",
                format!("upload failed or sha mismatch: {other:?}"),
            )),
        }
    } else {
        out.push(CaseReport::skip(
            t_rcm,
            "media_upload_send_download_sha256_and_oversize_rejection",
            SkipReason::CapabilityUnavailable(
                hello
                    .capabilities
                    .attachments
                    .gap_reason()
                    .cloned()
                    .unwrap_or(CapabilityGapReason::PlatformUnsupported),
            ),
        ));
    }

    out
}
