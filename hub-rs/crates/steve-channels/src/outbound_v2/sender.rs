//! Executes planned `channel.v2` outbound sends, edits, and semantic reactions over a
//! [`BoundDriver`], chaining multi-chunk replies onto chunk 1's thread and persisting Layer 1
//! `content_json` + `reply_to_message_id` + `source_id` into `steve-store`.

use steve_channel_api::{
    ChannelError, ChannelErrorCode, EditMessageReq, EditReceipt, EmojiRef, ErrorDetail, ErrorScope,
    IdempotencyKey, MessageContent, MessageLocator, MessageReceipt, OutboundTarget, ReactionOp,
    ReactionReceipt, ReactionReq, ReactionValue, RetryDirective, SemanticReaction, SendMessageReq,
    ThreadId, ThreadTarget,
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

/// Outcome of attempting to add an explicit Unicode emoji reaction with fallback to
/// [`SemanticReaction::Ack`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EmojiReactionOutcome {
    /// Driver accepted the explicit Unicode emoji reaction.
    EmojiSent {
        emoji: String,
        reaction_id: Option<String>,
    },
    /// Driver rejected `ReactionValue::Emoji`; [`SemanticReaction::Ack`] succeeded instead.
    FallbackAck {
        emoji: String,
        reaction_id: Option<String>,
    },
    /// Reaction could not be sent (write gate refusal, missing capability, or failed provider call).
    Skipped { reason: String },
}

/// Outcome of appending a terminal semantic reaction (`Done` / `Failed`) without removing any
/// earlier reaction on the trigger message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AppendReactionOutcome {
    /// Terminal reaction was appended via `ReactionOp::Add`.
    Appended {
        emoji: String,
        reaction_id: Option<String>,
    },
    /// Terminal reaction could not be appended.
    Skipped { reason: String },
}

/// Attempts to attach explicit Unicode emoji `glyph` to `target` over `channel.v2`.
/// When the driver rejects `ReactionValue::Emoji` (and the error is not a terminal write/auth/
/// target/rate-limit failure), retries once with [`SemanticReaction::Ack`] under a distinct
/// idempotency key and reports [`EmojiReactionOutcome::FallbackAck`].
pub async fn react_emoji_or_ack(
    bound: &BoundDriver,
    target: &MessageLocator,
    glyph: &str,
    idempotency_key: impl Into<String>,
) -> EmojiReactionOutcome {
    let base_key = idempotency_key.into();
    let emoji_val = ReactionValue::Emoji {
        emoji: EmojiRef::unicode(glyph),
    };
    match mutate_reaction_value(
        bound,
        target,
        ReactionOp::Add,
        emoji_val,
        format!("{base_key}:emoji"),
    )
    .await
    {
        Ok(receipt) => EmojiReactionOutcome::EmojiSent {
            emoji: glyph.to_owned(),
            reaction_id: receipt.map(|r| r.reaction_id.as_str().to_owned()),
        },
        Err(MutationFailure::Precondition(reason)) => EmojiReactionOutcome::Skipped { reason },
        Err(MutationFailure::Driver(err)) if !should_fallback_to_ack(&err) => {
            EmojiReactionOutcome::Skipped {
                reason: err.to_string(),
            }
        }
        Err(MutationFailure::Driver(err)) => {
            tracing::debug!(
                error = %err,
                glyph,
                "channel.v2 unicode emoji reaction rejected; falling back to semantic ack"
            );
            let ack_val = ReactionValue::Semantic {
                semantic: SemanticReaction::Ack,
            };
            match mutate_reaction_value(
                bound,
                target,
                ReactionOp::Add,
                ack_val,
                format!("{base_key}:ack"),
            )
            .await
            {
                Ok(receipt) => EmojiReactionOutcome::FallbackAck {
                    emoji: SemanticReaction::Ack.default_unicode().to_owned(),
                    reaction_id: receipt.map(|r| r.reaction_id.as_str().to_owned()),
                },
                Err(ack_err) => EmojiReactionOutcome::Skipped {
                    reason: ack_err.into_reason(),
                },
            }
        }
    }
}

/// Appends a semantic reaction (typically `Done` or `Failed`) strictly via `ReactionOp::Add`
/// without calling `ReactionOp::Remove`, keeping any initial acknowledgment reaction attached.
pub async fn append_semantic_reaction(
    bound: &BoundDriver,
    target: &MessageLocator,
    semantic: SemanticReaction,
    idempotency_key: impl Into<String>,
) -> AppendReactionOutcome {
    let val = ReactionValue::Semantic { semantic };
    match mutate_reaction_value(bound, target, ReactionOp::Add, val, idempotency_key).await {
        Ok(receipt) => AppendReactionOutcome::Appended {
            emoji: semantic.default_unicode().to_owned(),
            reaction_id: receipt.map(|r| r.reaction_id.as_str().to_owned()),
        },
        Err(err) => AppendReactionOutcome::Skipped {
            reason: err.into_reason(),
        },
    }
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

enum MutationFailure {
    Precondition(String),
    Driver(ChannelError),
}

impl MutationFailure {
    fn into_reason(self) -> String {
        match self {
            Self::Precondition(reason) => reason,
            Self::Driver(err) => err.to_string(),
        }
    }
}

fn should_fallback_to_ack(err: &ChannelError) -> bool {
    if err.retry != RetryDirective::Never || err.scope != ErrorScope::Operation {
        return false;
    }
    match err.code {
        ChannelErrorCode::UnsupportedContent | ChannelErrorCode::CapabilityUnsupported => true,
        ChannelErrorCode::InvalidRequest => !matches!(
            &err.detail,
            ErrorDetail::InvalidField { field, .. }
                if field == "idempotency_key" || field == "space_id"
        ),
        _ => false,
    }
}

async fn mutate_semantic_reaction(
    bound: &BoundDriver,
    target: &MessageLocator,
    op: ReactionOp,
    semantic: SemanticReaction,
    idempotency_key: impl Into<String>,
) -> bool {
    mutate_reaction_value(
        bound,
        target,
        op,
        ReactionValue::Semantic { semantic },
        idempotency_key,
    )
    .await
    .is_ok()
}

async fn mutate_reaction_value(
    bound: &BoundDriver,
    target: &MessageLocator,
    op: ReactionOp,
    reaction: ReactionValue,
    idempotency_key: impl Into<String>,
) -> Result<Option<ReactionReceipt>, MutationFailure> {
    let hello = bound.effective_hello();
    if let Err(denial) = check_driver_writable(WriteGatePath::Reaction, &hello) {
        return Err(MutationFailure::Precondition(denial.to_string()));
    }
    let Some(spec) = hello.capabilities.reactions.spec() else {
        return Err(MutationFailure::Precondition(
            "reactions capability unavailable".into(),
        ));
    };
    if !spec.can_add_remove_reactions {
        return Err(MutationFailure::Precondition(
            "driver cannot add or remove reactions".into(),
        ));
    }
    let op_label = match op {
        ReactionOp::Add => "add",
        ReactionOp::Remove => "remove",
    };
    let raw_key = idempotency_key.into();
    let normalized_key = crate::adapters::ext_ws::wire::idempotency_key(&raw_key);
    let req = ReactionReq {
        idempotency_key: IdempotencyKey::from(normalized_key),
        expected_sender: hello.self_principal.id,
        expected_mode: hello.account_mode,
        target: target.clone(),
        op,
        reaction,
        reaction_id: None,
    };
    match bound.driver().mutate_reaction(req).await {
        Ok(receipt) => {
            metrics::counter!(
                "steve_channel_v2_reaction_total",
                "op" => op_label,
                "result" => "ok"
            )
            .increment(1);
            Ok(receipt)
        }
        Err(e) => {
            metrics::counter!(
                "steve_channel_v2_reaction_total",
                "op" => op_label,
                "result" => "error"
            )
            .increment(1);
            tracing::debug!(error = %e, "channel.v2 reaction skipped");
            Err(MutationFailure::Driver(e))
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Arc, Mutex};

    use async_trait::async_trait;
    use steve_channel_api::{
        AckBatchReq, ChannelCapabilities, ChannelDriver, ChannelError, ChannelErrorCode,
        ChannelHello, CloseTurnReq, ConfigureCapabilitiesReq, DeleteMessageReq, DepartmentListPage,
        DepartmentListReq, DepartmentMembersReq, DirectoryLookupReq, DirectoryLookupRes,
        DirectorySearchReq, DirectorySelfContext, DisconnectReq, DisconnectRes, DriverHealth,
        EditMessageReq, EditReceipt, EmojiRef, ErrorDetail, ErrorScope, ExpandForwardReq,
        ForwardedBundle, GetMessagesReq, HistoryPage, HistoryReq, InboundBatch, InteractionAck,
        InteractionId, MarkReadReq, MediaDownloadReq, MediaPayload, MediaUploadReq, MediaUploadRes,
        MemberListPage, MemberListReq, MessageCreatedEvent, MessageLocator, MessageReceipt,
        OpenDirectSpaceReq, OpenTurnReq, OrgPersonPage, PlatformMessageId, ProactiveNotifyReq,
        ProfileCallReq, ProfileCallRes, ProfileLookupReq, ProfileLookupRes, PromptApprovalReq,
        PromptHumanInputReq, ReactionId, ReactionOp, ReactionReceipt, ReactionReq, ReactionValue,
        RemoteSpaceId, RetryDirective, SearchReq, SemanticReaction, SendMessageReq,
        SettleApprovalReq, SettleHumanInputReq, SpaceListPage, SpaceListReq, SpaceMetadata,
        SubscribeReq, SubscribeRes, ThreadHistoryReq, TimestampMs, TurnEventReq, TurnHandle,
        TurnReceipt, TypingReq,
    };
    use tokio::sync::oneshot;

    use crate::drivers::BoundDriver;
    use crate::fake::v2::{CapabilityProfile, FakeChannelDriver};

    use super::{
        AppendReactionOutcome, EmojiReactionOutcome, append_semantic_reaction, react_emoji_or_ack,
    };

    type ReactionGate = (oneshot::Sender<()>, oneshot::Receiver<()>);

    /// Wraps [`FakeChannelDriver`] to record raw `mutate_reaction` requests, inject rejections on
    /// `ReactionValue::Emoji`, and optionally pause the next reaction RPC for ordering assertions.
    pub(crate) struct RecordingReactionDriver {
        inner: FakeChannelDriver,
        calls: Mutex<Vec<ReactionReq>>,
        reject_emoji: Mutex<Option<ChannelError>>,
        next_gate: Mutex<Option<ReactionGate>>,
        next_id: AtomicU64,
    }

    impl RecordingReactionDriver {
        pub(crate) fn new(profile: CapabilityProfile) -> Self {
            Self {
                inner: FakeChannelDriver::new(profile),
                calls: Mutex::new(Vec::new()),
                reject_emoji: Mutex::new(None),
                next_gate: Mutex::new(None),
                next_id: AtomicU64::new(1),
            }
        }

        pub(crate) fn set_reject_emoji(&self, code: Option<ChannelErrorCode>) {
            *self.reject_emoji.lock().unwrap() =
                code.map(|c| ChannelError::simple(c, RetryDirective::Never, ErrorScope::Operation));
        }

        pub(crate) fn set_reject_emoji_error(&self, err: Option<ChannelError>) {
            *self.reject_emoji.lock().unwrap() = err;
        }

        pub(crate) fn gate_next_reaction(&self) -> (oneshot::Receiver<()>, oneshot::Sender<()>) {
            let (started_tx, started_rx) = oneshot::channel();
            let (release_tx, release_rx) = oneshot::channel();
            *self.next_gate.lock().unwrap() = Some((started_tx, release_rx));
            (started_rx, release_tx)
        }

        pub(crate) fn recorded(&self) -> Vec<ReactionReq> {
            self.calls.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl ChannelDriver for RecordingReactionDriver {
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
        ) -> Result<(SubscribeRes, tokio::sync::mpsc::Receiver<InboundBatch>), ChannelError>
        {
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
        async fn expand_forward(
            &self,
            req: ExpandForwardReq,
        ) -> Result<ForwardedBundle, ChannelError> {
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
            self.calls.lock().unwrap().push(req.clone());
            let gate = self.next_gate.lock().unwrap().take();
            if let Some((started_tx, release_rx)) = gate {
                let _ = started_tx.send(());
                let _ = release_rx.await;
            }
            if matches!(req.reaction, ReactionValue::Emoji { .. })
                && let Some(err) = self.reject_emoji.lock().unwrap().clone()
            {
                return Err(err);
            }
            let seq = self.next_id.fetch_add(1, Ordering::Relaxed);
            Ok(Some(ReactionReceipt {
                reaction_id: ReactionId::from(format!("rx_{seq}")),
            }))
        }
        async fn mark_read(&self, req: MarkReadReq) -> Result<(), ChannelError> {
            self.inner.mark_read(req).await
        }
        async fn send_typing(&self, req: TypingReq) -> Result<(), ChannelError> {
            self.inner.send_typing(req).await
        }
        async fn ack_interaction(
            &self,
            interaction_id: &InteractionId,
            ack: InteractionAck,
        ) -> Result<(), ChannelError> {
            self.inner.ack_interaction(interaction_id, ack).await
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
            self.inner.prompt_approval(req).await
        }
        async fn settle_approval(
            &self,
            req: SettleApprovalReq,
        ) -> Result<EditReceipt, ChannelError> {
            self.inner.settle_approval(req).await
        }
        async fn prompt_human_input(
            &self,
            req: PromptHumanInputReq,
        ) -> Result<MessageReceipt, ChannelError> {
            self.inner.prompt_human_input(req).await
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
        async fn download_media(
            &self,
            req: MediaDownloadReq,
        ) -> Result<MediaPayload, ChannelError> {
            self.inner.download_media(req).await
        }
        async fn upload_media(&self, req: MediaUploadReq) -> Result<MediaUploadRes, ChannelError> {
            self.inner.upload_media(req).await
        }
        async fn profile_call(&self, req: ProfileCallReq) -> Result<ProfileCallRes, ChannelError> {
            self.inner.profile_call(req).await
        }
    }

    async fn bound_driver(
        profile: CapabilityProfile,
    ) -> (Arc<RecordingReactionDriver>, BoundDriver) {
        let driver = Arc::new(RecordingReactionDriver::new(profile));
        let hello = driver.hello().await.expect("driver hello");
        let bound = BoundDriver::new("con_rx", driver.clone(), hello);
        (driver, bound)
    }

    fn locator() -> MessageLocator {
        MessageLocator::from_platform(RemoteSpaceId::new("C_OPS"), PlatformMessageId::from("m_1"))
    }

    #[tokio::test]
    async fn react_emoji_or_ack_sends_unicode_emoji_when_supported() {
        let (driver, bound) = bound_driver(CapabilityProfile::FullBot).await;
        let outcome = react_emoji_or_ack(&bound, &locator(), "👌", "scope-rx:m_1").await;
        assert_eq!(
            outcome,
            EmojiReactionOutcome::EmojiSent {
                emoji: "👌".into(),
                reaction_id: Some("rx_1".into()),
            }
        );
        let calls = driver.recorded();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].op, ReactionOp::Add);
        assert_eq!(
            calls[0].reaction,
            ReactionValue::Emoji {
                emoji: EmojiRef::unicode("👌"),
            }
        );
        assert_eq!(calls[0].idempotency_key.as_str(), "scope-rx:m_1:emoji");
    }

    #[tokio::test]
    async fn react_emoji_or_ack_falls_back_to_semantic_ack_on_emoji_rejection() {
        let (driver, bound) = bound_driver(CapabilityProfile::FullBot).await;
        driver.set_reject_emoji(Some(ChannelErrorCode::UnsupportedContent));
        let outcome = react_emoji_or_ack(&bound, &locator(), "🤔", "scope-rx:m_2").await;
        assert_eq!(
            outcome,
            EmojiReactionOutcome::FallbackAck {
                emoji: SemanticReaction::Ack.default_unicode().into(),
                reaction_id: Some("rx_1".into()),
            }
        );
        let calls = driver.recorded();
        assert_eq!(calls.len(), 2);
        assert!(calls.iter().all(|c| c.op == ReactionOp::Add));
        assert_ne!(calls[0].idempotency_key, calls[1].idempotency_key);
        assert_eq!(calls[0].idempotency_key.as_str(), "scope-rx:m_2:emoji");
        assert_eq!(calls[1].idempotency_key.as_str(), "scope-rx:m_2:ack");
        assert_eq!(
            calls[1].reaction,
            ReactionValue::Semantic {
                semantic: SemanticReaction::Ack,
            }
        );
    }

    #[tokio::test]
    async fn react_emoji_or_ack_skips_without_fallback_when_unavailable_or_forbidden() {
        let (disabled_driver, disabled_bound) =
            bound_driver(CapabilityProfile::NoThreadNoEdit).await;
        let disabled = react_emoji_or_ack(&disabled_bound, &locator(), "👀", "scope-rx:m_3").await;
        assert!(matches!(disabled, EmojiReactionOutcome::Skipped { .. }));
        assert!(disabled_driver.recorded().is_empty());

        let (forbidden_driver, forbidden_bound) = bound_driver(CapabilityProfile::FullBot).await;
        forbidden_driver.set_reject_emoji(Some(ChannelErrorCode::PermissionDenied));
        let forbidden =
            react_emoji_or_ack(&forbidden_bound, &locator(), "👀", "scope-rx:m_4").await;
        assert!(matches!(forbidden, EmojiReactionOutcome::Skipped { .. }));
        assert_eq!(forbidden_driver.recorded().len(), 1);
    }

    #[tokio::test]
    async fn append_semantic_reaction_adds_done_and_failed_without_remove() {
        let (driver, bound) = bound_driver(CapabilityProfile::FullBot).await;
        let done =
            append_semantic_reaction(&bound, &locator(), SemanticReaction::Done, "scope-done:m_1")
                .await;
        let failed = append_semantic_reaction(
            &bound,
            &locator(),
            SemanticReaction::Failed,
            "scope-fail:m_1",
        )
        .await;
        assert!(matches!(done, AppendReactionOutcome::Appended { .. }));
        assert!(matches!(failed, AppendReactionOutcome::Appended { .. }));
        let calls = driver.recorded();
        assert_eq!(calls.len(), 2);
        assert!(calls.iter().all(|c| c.op == ReactionOp::Add));
        assert_eq!(
            calls[0].reaction,
            ReactionValue::Semantic {
                semantic: SemanticReaction::Done,
            }
        );
        assert_eq!(
            calls[1].reaction,
            ReactionValue::Semantic {
                semantic: SemanticReaction::Failed,
            }
        );
    }

    #[tokio::test]
    async fn should_fallback_to_ack_strict_whitelist_skips_transient_and_key_errors() {
        let non_fallback_errors = [
            ChannelError::simple(
                ChannelErrorCode::NetworkTimeout,
                RetryDirective::Backoff,
                ErrorScope::Operation,
            ),
            ChannelError::simple(
                ChannelErrorCode::NetworkTimeout,
                RetryDirective::Never,
                ErrorScope::Operation,
            ),
            ChannelError::simple(
                ChannelErrorCode::UpstreamUnavailable,
                RetryDirective::Backoff,
                ErrorScope::Operation,
            ),
            ChannelError::simple(
                ChannelErrorCode::InternalError,
                RetryDirective::Never,
                ErrorScope::Operation,
            ),
            ChannelError::simple(
                ChannelErrorCode::IdempotencyConflict,
                RetryDirective::Never,
                ErrorScope::Operation,
            ),
            ChannelError::simple(
                ChannelErrorCode::UnsupportedContent,
                RetryDirective::Backoff,
                ErrorScope::Operation,
            ),
            ChannelError::simple(
                ChannelErrorCode::UnsupportedContent,
                RetryDirective::Never,
                ErrorScope::Connection,
            ),
            ChannelError {
                code: ChannelErrorCode::InvalidRequest,
                retry: RetryDirective::Never,
                scope: ErrorScope::Operation,
                detail: ErrorDetail::InvalidField {
                    field: "idempotency_key".into(),
                    reason_code: "too_long".into(),
                },
                platform_raw_code: None,
            },
            ChannelError {
                code: ChannelErrorCode::InvalidRequest,
                retry: RetryDirective::Never,
                scope: ErrorScope::Operation,
                detail: ErrorDetail::InvalidField {
                    field: "space_id".into(),
                    reason_code: "invalid".into(),
                },
                platform_raw_code: None,
            },
        ];
        for (idx, err) in non_fallback_errors.into_iter().enumerate() {
            let (driver, bound) = bound_driver(CapabilityProfile::FullBot).await;
            driver.set_reject_emoji_error(Some(err.clone()));
            let outcome =
                react_emoji_or_ack(&bound, &locator(), "🤔", format!("scope-rx:nf-{idx}")).await;
            assert!(
                matches!(outcome, EmojiReactionOutcome::Skipped { .. }),
                "case {idx} ({err:?}) must not fall back to semantic ack"
            );
            assert_eq!(driver.recorded().len(), 1, "case {idx} must issue 1 RPC");
        }

        for err in [
            ChannelError::simple(
                ChannelErrorCode::CapabilityUnsupported,
                RetryDirective::Never,
                ErrorScope::Operation,
            ),
            ChannelError {
                code: ChannelErrorCode::InvalidRequest,
                retry: RetryDirective::Never,
                scope: ErrorScope::Operation,
                detail: ErrorDetail::InvalidField {
                    field: "reaction".into(),
                    reason_code: "unknown_emoji".into(),
                },
                platform_raw_code: None,
            },
        ] {
            let (driver, bound) = bound_driver(CapabilityProfile::FullBot).await;
            driver.set_reject_emoji_error(Some(err.clone()));
            let outcome = react_emoji_or_ack(&bound, &locator(), "🤔", "scope-rx:ok-fb").await;
            assert!(
                matches!(outcome, EmojiReactionOutcome::FallbackAck { .. }),
                "{err:?} must fall back to semantic ack"
            );
            assert_eq!(driver.recorded().len(), 2);
        }
    }

    #[tokio::test]
    async fn mutate_reaction_value_normalizes_overlong_idempotency_keys() {
        let (driver, bound) = bound_driver(CapabilityProfile::FullBot).await;
        driver.set_reject_emoji(Some(ChannelErrorCode::UnsupportedContent));
        let long_base = format!("scope-rx:{}", "a".repeat(126));
        let outcome = react_emoji_or_ack(&bound, &locator(), "👌", &long_base).await;
        assert!(matches!(outcome, EmojiReactionOutcome::FallbackAck { .. }));
        let calls = driver.recorded();
        assert_eq!(calls.len(), 2);
        assert!(calls[0].idempotency_key.as_str().len() <= 128);
        assert!(calls[1].idempotency_key.as_str().len() <= 128);
        assert_ne!(calls[0].idempotency_key, calls[1].idempotency_key);
        assert_eq!(
            calls[0].idempotency_key.as_str(),
            crate::adapters::ext_ws::wire::idempotency_key(&format!("{long_base}:emoji"))
        );
        assert_eq!(
            calls[1].idempotency_key.as_str(),
            crate::adapters::ext_ws::wire::idempotency_key(&format!("{long_base}:ack"))
        );
    }
}
