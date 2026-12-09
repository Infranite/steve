//! Executes planned `channel.v2` outbound sends, edits, and semantic reactions over a
//! [`BoundDriver`], chaining multi-chunk replies onto chunk 1's thread and persisting Layer 1
//! `content_json` + `reply_to_message_id` + `source_id` into `steve-store`.

use steve_channel_api::{
    ChannelError, EditMessageReq, EditReceipt, IdempotencyKey, MessageContent, MessageLocator,
    MessageReceipt, OutboundTarget, ReactionOp, ReactionReq, ReactionValue, SemanticReaction,
    SendMessageReq, ThreadId, ThreadTarget,
};
use steve_store::Store;
use steve_store::channel_message_repo::v2::{SentOutboundV2, apply_sent_edit, record_sent_v2};

use crate::drivers::BoundDriver;

use super::degrade::{OutboundIntent, OutboundPlan, RenderTier, plan_outbound};
use super::gate::{
    WriteGateCx, WriteGateDenial, WriteGatePath, WriteGateRequirement, check_driver_writable,
    check_driver_writable_detailed, enforce_write_gate, enforce_write_gate_detailed,
};

/// Typed error from [`send_intent_detailed`] distinguishing Hub-local gate refusals from
/// driver/upstream RPC errors (S-4).
#[derive(Debug, Clone)]
pub enum SendIntentError {
    LocalGate(WriteGateDenial),
    Driver(ChannelError),
}

impl SendIntentError {
    pub fn into_channel_error(self) -> ChannelError {
        match self {
            Self::LocalGate(d) => d.into_channel_error(),
            Self::Driver(e) => e,
        }
    }
}

/// Optional Hub storage context for persisting sent v2 messages into `chan_messages`.
#[derive(Debug, Clone)]
pub struct PersistOutboundCx {
    pub ws: String,
    pub connection_id: String,
    pub space_id: String,
    pub reply_to_message_id: Option<String>,
    pub sender_account_id: Option<String>,
    pub on_behalf: String,
    /// Optional explicit write-gate policy overriding the default derived from `on_behalf`.
    pub requirement: Option<WriteGateRequirement>,
}

/// One delivered chunk with its Hub `chan_messages.id` (when persisted) and plugin receipt.
#[derive(Debug, Clone)]
pub struct SentChunk {
    pub message_id: Option<String>,
    pub receipt: MessageReceipt,
    pub content: MessageContent,
}

/// Outcome of executing an [`OutboundIntent`] over `channel.v2`.
#[derive(Debug, Clone)]
pub struct OutboundDelivery {
    pub plan: OutboundPlan,
    pub chunks: Vec<SentChunk>,
    /// Effective thread ID locked by chunk 1's receipt (or the pre-existing target thread).
    pub thread_id: Option<ThreadId>,
}

/// Sends `intent` through `bound` using capability-driven degradation (`Card → RichText → Plain`),
/// deterministic chunking, thread-anchor continuity across chunks, and optional `chan_messages`
/// persistence.
pub async fn send_intent(
    bound: &BoundDriver,
    store: Option<&Store>,
    persist: Option<&PersistOutboundCx>,
    intent: &OutboundIntent,
) -> Result<OutboundDelivery, ChannelError> {
    send_intent_detailed(bound, store, persist, intent)
        .await
        .map_err(SendIntentError::into_channel_error)
}

/// [`send_intent`] preserving whether a refusal came from the local Hub write gate vs the channel
/// driver, so callers never misattribute local refusals as upstream `-32006` (`WriteForbidden`).
pub async fn send_intent_detailed(
    bound: &BoundDriver,
    store: Option<&Store>,
    persist: Option<&PersistOutboundCx>,
    intent: &OutboundIntent,
) -> Result<OutboundDelivery, SendIntentError> {
    let hello = bound.effective_hello();
    let plan = plan_outbound(intent, &hello);
    let combined_text: String = plan
        .chunks
        .iter()
        .map(|c| c.plain_fallback.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    if let (Some(st), Some(pcx)) = (store, persist) {
        let req_mode = pcx.requirement.unwrap_or_else(|| {
            if pcx.on_behalf == "proxy" {
                WriteGateRequirement::DelegatedUserProxy
            } else {
                WriteGateRequirement::MatchingHubMode
            }
        });
        enforce_write_gate_detailed(
            WriteGatePath::SendIntent,
            st,
            bound,
            &WriteGateCx {
                ws: &pcx.ws,
                connection_id: &pcx.connection_id,
                hub_space_id: &pcx.space_id,
                now_ms: steve_store::now(),
                requirement: req_mode,
                text: Some(&combined_text),
            },
        )
        .map_err(SendIntentError::LocalGate)?;
    } else {
        check_driver_writable_detailed(WriteGatePath::SendIntent, &hello)
            .map_err(SendIntentError::LocalGate)?;
    }
    let mode_label = hello.account_mode.as_label();
    let tier_label = plan.tier.as_label();

    let mut chunks_out = Vec::with_capacity(plan.chunks.len());
    let mut locked_thread: Option<ThreadId> = match &plan.first_target.thread {
        ThreadTarget::Existing { thread_id } => Some(thread_id.clone()),
        _ => None,
    };

    let total = plan.chunks.len();
    for (idx, content) in plan.chunks.iter().enumerate() {
        let target = if idx == 0 {
            plan.first_target.clone()
        } else if let Some(tid) = locked_thread.clone() {
            OutboundTarget::in_thread(plan.first_target.space_id.clone(), tid)
        } else {
            OutboundTarget::main_timeline(plan.first_target.space_id.clone())
        };

        let key_str = if total == 1 {
            intent.idempotency_key.clone()
        } else {
            format!("{}:p{}", intent.idempotency_key, idx + 1)
        };

        let req = SendMessageReq {
            idempotency_key: IdempotencyKey::from(key_str),
            expected_sender: hello.self_principal.id.clone(),
            expected_mode: hello.account_mode,
            target: target.clone(),
            content: content.clone(),
            silent: intent.silent,
            suppress_link_previews: intent.suppress_link_previews,
        };

        let receipt = match bound.driver().send_message(req).await {
            Ok(r) => r,
            Err(err) => {
                metrics::counter!(
                    "steve_channel_v2_outbound_total",
                    "mode" => mode_label,
                    "tier" => tier_label,
                    "result" => "error"
                )
                .increment(1);
                return Err(SendIntentError::Driver(err));
            }
        };

        if locked_thread.is_none()
            && let Some(tid) = receipt.thread_id.clone()
        {
            locked_thread = Some(tid);
        }

        let persisted_id = if let (Some(st), Some(pcx)) = (store, persist) {
            let cm_id = steve_store::uid("cm");
            let thread_key = locked_thread.as_ref().map(|t| t.as_str());
            let reply_ext = target
                .reply_to
                .as_ref()
                .and_then(|l| l.platform_id.as_ref().map(|p| p.as_str()));
            let platform_id = receipt.locator.platform_id.as_ref().map(|p| p.as_str());
            let source_id = receipt.locator.source_id.as_ref().map(|s| s.as_str());
            let reply_msg_id = if idx == 0 {
                pcx.reply_to_message_id.as_deref()
            } else {
                None
            };
            if let Err(e) = st.write(|w| {
                record_sent_v2(
                    w,
                    &SentOutboundV2 {
                        id: &cm_id,
                        ws: &pcx.ws,
                        connection_id: &pcx.connection_id,
                        space_id: &pcx.space_id,
                        thread_key,
                        reply_to_external: reply_ext,
                        reply_to_message_id: reply_msg_id,
                        sender_account_id: pcx.sender_account_id.as_deref(),
                        on_behalf: &pcx.on_behalf,
                        content,
                        platform_id,
                        source_id,
                        sent_at: receipt.sent_at.0,
                    },
                )
            }) {
                tracing::warn!(
                    connection = %pcx.connection_id,
                    space = %pcx.space_id,
                    "channel.v2 outbound message persisted failed: {e}"
                );
                None
            } else {
                Some(cm_id)
            }
        } else {
            None
        };

        chunks_out.push(SentChunk {
            message_id: persisted_id,
            receipt,
            content: content.clone(),
        });
    }

    metrics::counter!(
        "steve_channel_v2_outbound_total",
        "mode" => mode_label,
        "tier" => tier_label,
        "result" => "ok"
    )
    .increment(1);
    metrics::counter!(
        "steve_channel_v2_outbound_chunks_total",
        "mode" => mode_label
    )
    .increment(chunks_out.len() as u64);

    Ok(OutboundDelivery {
        plan,
        chunks: chunks_out,
        thread_id: locked_thread,
    })
}

/// Outcome of an in-place `messages.edit` over `channel.v2`.
#[derive(Debug, Clone)]
pub struct EditDelivery {
    pub tier: RenderTier,
    pub receipt: EditReceipt,
    pub content: MessageContent,
    /// Additional chunks that overflowed single-message limits and were appended into the thread.
    pub overflow_chunks: Vec<SentChunk>,
}

/// Edits an existing outbound message/card in place via `ChannelDriver::edit_message`.
///
/// If the degraded content exceeds single-message limits (`plan.chunks.len() > 1`), chunk 1 edits
/// the anchored message in place and chunks `2..=N` are appended sequentially inside `overflow_thread`
/// so zero content is lost.
pub async fn edit_intent(
    bound: &BoundDriver,
    store: Option<&Store>,
    persist: Option<&PersistOutboundCx>,
    status_message_id: Option<&str>,
    target_locator: &MessageLocator,
    intent: &OutboundIntent,
) -> Result<EditDelivery, ChannelError> {
    let hello = bound.effective_hello();
    let plan = plan_outbound(intent, &hello);
    let combined_text: String = plan
        .chunks
        .iter()
        .map(|c| c.plain_fallback.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    if let (Some(st), Some(pcx)) = (store, persist) {
        let req_mode = pcx.requirement.unwrap_or_else(|| {
            if pcx.on_behalf == "proxy" {
                WriteGateRequirement::DelegatedUserProxy
            } else {
                WriteGateRequirement::MatchingHubMode
            }
        });
        enforce_write_gate(
            WriteGatePath::EditIntent,
            st,
            bound,
            &WriteGateCx {
                ws: &pcx.ws,
                connection_id: &pcx.connection_id,
                hub_space_id: &pcx.space_id,
                now_ms: steve_store::now(),
                requirement: req_mode,
                text: Some(&combined_text),
            },
        )?;
    } else {
        check_driver_writable(WriteGatePath::EditIntent, &hello)?;
    }
    let mode_label = hello.account_mode.as_label();
    let tier_label = plan.tier.as_label();

    let first_content = plan
        .chunks
        .first()
        .cloned()
        .unwrap_or_else(|| MessageContent::plain(""));

    let edit_key = if plan.chunks.len() == 1 {
        intent.idempotency_key.clone()
    } else {
        format!("{}:e1", intent.idempotency_key)
    };

    let receipt = match bound
        .driver()
        .edit_message(EditMessageReq {
            idempotency_key: IdempotencyKey::from(edit_key),
            expected_sender: hello.self_principal.id.clone(),
            expected_mode: hello.account_mode,
            target: target_locator.clone(),
            content: first_content.clone(),
        })
        .await
    {
        Ok(r) => r,
        Err(err) => {
            metrics::counter!(
                "steve_channel_v2_outbound_total",
                "mode" => mode_label,
                "tier" => tier_label,
                "result" => "edit_error"
            )
            .increment(1);
            return Err(err);
        }
    };

    if let (Some(st), Some(pcx), Some(cm_id)) = (store, persist, status_message_id)
        && let Err(e) = st.write(|w| {
            apply_sent_edit(
                w,
                &pcx.ws,
                &pcx.space_id,
                cm_id,
                &first_content,
                receipt.edited_at.0,
            )
        })
    {
        tracing::warn!(
            message = cm_id,
            "channel.v2 outbound edit persist failed: {e}"
        );
    }

    // Append any overflow chunks (`2..=N`) into the same thread so long final results never truncate.
    let mut overflow_chunks = Vec::new();
    if plan.chunks.len() > 1 {
        let thread_target = match &plan.first_target.thread {
            ThreadTarget::Existing { thread_id } => {
                OutboundTarget::in_thread(plan.first_target.space_id.clone(), thread_id.clone())
            }
            _ => OutboundTarget::main_timeline(plan.first_target.space_id.clone()),
        };
        for (idx, chunk) in plan.chunks.iter().enumerate().skip(1) {
            let chunk_req = SendMessageReq {
                idempotency_key: IdempotencyKey::from(format!(
                    "{}:p{}",
                    intent.idempotency_key,
                    idx + 1
                )),
                expected_sender: hello.self_principal.id.clone(),
                expected_mode: hello.account_mode,
                target: thread_target.clone(),
                content: chunk.clone(),
                silent: intent.silent,
                suppress_link_previews: intent.suppress_link_previews,
            };
            let chunk_receipt = bound.driver().send_message(chunk_req).await?;
            let persisted_id = if let (Some(st), Some(pcx)) = (store, persist) {
                let cm_id = steve_store::uid("cm");
                let tk = match &thread_target.thread {
                    ThreadTarget::Existing { thread_id } => Some(thread_id.as_str()),
                    _ => None,
                };
                if st
                    .write(|w| {
                        record_sent_v2(
                            w,
                            &SentOutboundV2 {
                                id: &cm_id,
                                ws: &pcx.ws,
                                connection_id: &pcx.connection_id,
                                space_id: &pcx.space_id,
                                thread_key: tk,
                                reply_to_external: None,
                                reply_to_message_id: None,
                                sender_account_id: pcx.sender_account_id.as_deref(),
                                on_behalf: &pcx.on_behalf,
                                content: chunk,
                                platform_id: chunk_receipt
                                    .locator
                                    .platform_id
                                    .as_ref()
                                    .map(|p| p.as_str()),
                                source_id: chunk_receipt
                                    .locator
                                    .source_id
                                    .as_ref()
                                    .map(|s| s.as_str()),
                                sent_at: chunk_receipt.sent_at.0,
                            },
                        )
                    })
                    .is_ok()
                {
                    Some(cm_id)
                } else {
                    None
                }
            } else {
                None
            };
            overflow_chunks.push(SentChunk {
                message_id: persisted_id,
                receipt: chunk_receipt,
                content: chunk.clone(),
            });
        }
    }

    metrics::counter!(
        "steve_channel_v2_outbound_total",
        "mode" => mode_label,
        "tier" => tier_label,
        "result" => "edited"
    )
    .increment(1);

    Ok(EditDelivery {
        tier: plan.tier,
        receipt,
        content: first_content,
        overflow_chunks,
    })
}

/// Best-effort semantic reaction update (`Ack` / `Done` / `Failed`) via `channel.v2`.
/// Silently skips when the driver does not advertise outbound reaction support or writes are
/// disallowed by `AuthState`/`WritePolicy`.
pub async fn react_semantic(
    bound: &BoundDriver,
    target: &MessageLocator,
    semantic: SemanticReaction,
    idempotency_key: impl Into<String>,
) -> bool {
    mutate_semantic_reaction(bound, target, ReactionOp::Add, semantic, idempotency_key).await
}

/// Replaces an earlier semantic reaction (e.g. removing `Ack` before adding `Done` / `Failed`)
/// so completed or failed trigger messages do not retain stale `Ack` reactions.
pub async fn replace_semantic_reaction(
    bound: &BoundDriver,
    target: &MessageLocator,
    remove: Option<SemanticReaction>,
    add: SemanticReaction,
    idempotency_key: impl Into<String>,
) -> bool {
    let key = idempotency_key.into();
    if let Some(prev) = remove {
        let _ =
            mutate_semantic_reaction(bound, target, ReactionOp::Remove, prev, format!("{key}:rm"))
                .await;
    }
    mutate_semantic_reaction(bound, target, ReactionOp::Add, add, key).await
}

async fn mutate_semantic_reaction(
    bound: &BoundDriver,
    target: &MessageLocator,
    op: ReactionOp,
    semantic: SemanticReaction,
    idempotency_key: impl Into<String>,
) -> bool {
    let hello = bound.effective_hello();
    if check_driver_writable(WriteGatePath::Reaction, &hello).is_err() {
        return false;
    }
    let Some(spec) = hello.capabilities.reactions.spec() else {
        return false;
    };
    if !spec.can_add_remove_reactions {
        return false;
    }
    let op_label = match op {
        ReactionOp::Add => "add",
        ReactionOp::Remove => "remove",
    };
    let req = ReactionReq {
        idempotency_key: IdempotencyKey::from(idempotency_key.into()),
        expected_sender: hello.self_principal.id,
        expected_mode: hello.account_mode,
        target: target.clone(),
        op,
        reaction: ReactionValue::Semantic { semantic },
        reaction_id: None,
    };
    match bound.driver().mutate_reaction(req).await {
        Ok(_) => {
            metrics::counter!(
                "steve_channel_v2_reaction_total",
                "op" => op_label,
                "result" => "ok"
            )
            .increment(1);
            true
        }
        Err(e) => {
            metrics::counter!(
                "steve_channel_v2_reaction_total",
                "op" => op_label,
                "result" => "error"
            )
            .increment(1);
            tracing::debug!(error = %e, "channel.v2 semantic reaction skipped");
            false
        }
    }
}
