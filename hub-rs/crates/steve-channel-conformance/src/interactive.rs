//! Group `T-Interactive`: card action callbacks (`InteractionTriggered`), single-use
//! `InteractionAck` fast-ack variants (`Toast`, `UpdateCard`, `Deferred`, `AcceptedSilent` —
//! each exercising a distinct `InteractionId`), and `CallbackDeadlineMissed` enforcement.

use std::collections::BTreeMap;

use steve_channel_api::{
    ActionId, CapabilityGapReason, CardHeader, CardTone, ChannelDriver, ChannelErrorCode,
    ChannelHello, ContentBlock, InboundEvent, InlineNode, InteractionAck, InteractionEvent,
    InteractionId, MessageLocator, NoticeCode, SemanticCard, SubscribeFrom, SubscribeReq,
};

use crate::{
    CaseReport, ConformanceConfig, ConformanceHarness, SkipReason, SuiteGroup, next_matching_event,
};

/// Extra elapsed time past `ack_deadline_ms` used to simulate an expired callback.
const EXPIRED_CALLBACK_OVERAGE_MS: u64 = 500;

pub async fn run(
    driver: &dyn ChannelDriver,
    hello: &ChannelHello,
    harness: Option<&dyn ConformanceHarness>,
    cfg: &ConformanceConfig,
) -> Vec<CaseReport> {
    let mut out = Vec::new();
    let g = SuiteGroup::TInteractive;

    let Some(spec) = hello.capabilities.interactivity.spec() else {
        let reason = hello
            .capabilities
            .interactivity
            .gap_reason()
            .cloned()
            .unwrap_or(CapabilityGapReason::PlatformUnsupported);
        out.push(CaseReport::skip(
            g,
            "interaction_callback_and_fast_acks",
            SkipReason::CapabilityUnavailable(reason.clone()),
        ));
        out.push(CaseReport::skip(
            g,
            "expired_interaction_returns_callback_deadline_missed",
            SkipReason::CapabilityUnavailable(reason),
        ));
        return out;
    };

    if !spec.card_actions {
        out.push(CaseReport::skip(
            g,
            "interaction_callback_and_fast_acks",
            SkipReason::CapabilityUnavailable(CapabilityGapReason::PlatformUnsupported),
        ));
        out.push(CaseReport::skip(
            g,
            "expired_interaction_returns_callback_deadline_missed",
            SkipReason::CapabilityUnavailable(CapabilityGapReason::PlatformUnsupported),
        ));
        return out;
    }

    let Some(harness) = harness else {
        out.push(CaseReport::skip(
            g,
            "interaction_callback_and_fast_acks",
            SkipReason::HarnessNotProvided,
        ));
        out.push(CaseReport::skip(
            g,
            "expired_interaction_returns_callback_deadline_missed",
            SkipReason::HarnessNotProvided,
        ));
        return out;
    };

    let (_sub, mut rx) = match driver
        .subscribe(SubscribeReq {
            from: SubscribeFrom::Now,
        })
        .await
    {
        Ok(pair) => pair,
        Err(e) => {
            out.push(CaseReport::fail(
                g,
                "interaction_callback_and_fast_acks",
                format!("subscribe failed: {e}"),
            ));
            return out;
        }
    };

    // 1. Trigger a DISTINCT `InteractionId` for each `InteractionAck` variant so single-use
    //    platform callback tokens are never reused across multiple acks.
    let mut ack_variants: Vec<(&str, InteractionAck)> = vec![
        (
            "toast",
            InteractionAck::Toast {
                code: NoticeCode::ActionAccepted,
                params: BTreeMap::new(),
            },
        ),
        (
            "deferred",
            InteractionAck::Deferred {
                loading_code: NoticeCode::ActionInProgress,
            },
        ),
        ("silent", InteractionAck::AcceptedSilent),
    ];
    if spec.supports_in_place_card_update {
        ack_variants.push((
            "update_card",
            InteractionAck::UpdateCard {
                card: SemanticCard {
                    header: Some(CardHeader {
                        title: "Approved".to_owned(),
                        subtitle: None,
                        tone: CardTone::Success,
                    }),
                    body: vec![ContentBlock::Paragraph {
                        inlines: vec![InlineNode::text("Action recorded")],
                    }],
                    fields: Vec::new(),
                    actions: Vec::new(),
                    footer: None,
                },
            },
        ));
    }

    let mut variant_failures = Vec::new();
    let mut supported_any = false;
    for (tag, ack) in ack_variants {
        let interaction_id = InteractionId::from(format!("int-{}-{tag}", cfg.run_nonce));
        let event = InteractionEvent {
            interaction_id: interaction_id.clone(),
            deadline_ms: spec.ack_deadline_ms,
            space_id: cfg.space_id.clone(),
            thread_id: None,
            target: MessageLocator::from_source(cfg.space_id.clone(), "src_card_target"),
            actor: cfg.peer.clone(),
            action_id: ActionId::from(format!("act_{tag}")),
            values: BTreeMap::from([("decision".to_owned(), tag.to_owned())]),
        };
        if !harness.inject_interaction(event).await {
            continue;
        }
        supported_any = true;
        let received = next_matching_event(driver, &mut rx, cfg.event_timeout, |ev| {
            matches!(
                ev,
                InboundEvent::InteractionTriggered(i) if i.interaction_id == interaction_id
            )
        })
        .await;
        if received.is_none() {
            variant_failures.push(format!("{tag}: InteractionTriggered not received"));
            continue;
        }
        if let Err(err) = driver.ack_interaction(&interaction_id, ack).await {
            variant_failures.push(format!("{tag}: ack_interaction failed ({err})"));
        }
    }

    if !supported_any {
        out.push(CaseReport::skip(
            g,
            "interaction_callback_and_fast_acks",
            SkipReason::HarnessNotProvided,
        ));
    } else if variant_failures.is_empty() {
        out.push(CaseReport::pass(g, "interaction_callback_and_fast_acks"));
    } else {
        out.push(CaseReport::fail(
            g,
            "interaction_callback_and_fast_acks",
            variant_failures.join("; "),
        ));
    }

    // 2. Expired callback deadline returns `CallbackDeadlineMissed`.
    let expired_id = InteractionId::from(format!("int-{}-expired", cfg.run_nonce));
    if harness
        .mark_interaction_expired(
            expired_id.clone(),
            spec.ack_deadline_ms,
            u64::from(spec.ack_deadline_ms) + EXPIRED_CALLBACK_OVERAGE_MS,
        )
        .await
    {
        match driver
            .ack_interaction(&expired_id, InteractionAck::AcceptedSilent)
            .await
        {
            Err(e) if e.code == ChannelErrorCode::CallbackDeadlineMissed => {
                out.push(CaseReport::pass(
                    g,
                    "expired_interaction_returns_callback_deadline_missed",
                ));
            }
            other => out.push(CaseReport::fail(
                g,
                "expired_interaction_returns_callback_deadline_missed",
                format!("expected CallbackDeadlineMissed, got {other:?}"),
            )),
        }
    } else {
        out.push(CaseReport::skip(
            g,
            "expired_interaction_returns_callback_deadline_missed",
            SkipReason::HarnessNotProvided,
        ));
    }

    out
}
