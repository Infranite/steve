//! Hub-owned durable proactive notification outbox & Bot long-task event hook.
//!
//! Security & reliability guarantees:
//! - Target isolation: callers/models pass ONLY `{ workspace_id, task_id, kind, summary (<= 500
//!   chars), mention_requester, idempotency_key }` — NEVER chat, user, or message IDs. The
//!   destination `(connection_id, space_id, thread_key, reply_to_message_id, requester)` is
//!   resolved strictly from `task_channel_bindings`.
//! - Bounded durable outbox: capacity 64, 15-minute TTL, 3/10-minute per-space rate limit, max 5
//!   attempts with `[1, 2, 4, 8, 16]s` exponential backoff, and lease-guarded crash recovery of
//!   stalled `inflight` rows.
//! - Event-driven `WorkEvent::Item` integration for `TaskReportingMode::LiveTurn` bindings
//!   with atomic single-delivery completion/attention notifications.

use std::time::Duration;

use sha2::{Digest, Sha256};
use steve_channel_api::{
    AccountMode, ApprovalOutcome, ContentProvenance, HumanInputOption, HumanInputOutcome,
    HumanInputQuestion, IdempotencyKey, MAX_PROACTIVE_SUMMARY_CHARS, MessageContent,
    MessageLocator, MessageSourceId, OutboundTarget, PlatformMessageId, PrincipalRef,
    ProactiveNotifyKind, ProactiveNotifyReq, PromptRequestId, RemoteSpaceId, SpaceKind, ThreadId,
    ThreadTarget, TurnId, TurnTerminalStatus,
};
use steve_store::channel_message_repo::v2::{SentOutboundV2, record_sent_v2};
use steve_store::channel_proactive_outbox::{
    self as outbox_repo, AdmitOutcome, AdmitProactiveNotify, ProactiveOutboxPolicy,
    ProactiveOutboxRecord, RetryOutcome,
};
use steve_store::channel_task_bindings::{
    self as bindings_repo, RecordTaskReport, TaskChannelBinding, TaskReportingMode, TaskStage,
};
use steve_store::{Item, Read, Store};
use steve_types::{DecisionStatus, DomainEvent, Notification, WorkEvent};
use tokio::sync::{Notify, mpsc};

use crate::drivers::{BoundDriver, DriverRegistry};
use crate::live_turn::{
    CloseBotTurnParams, LiveTurnBridge, SendApprovalParams, SendHumanInputParams,
};
use crate::outbound_v2::{
    OutboundAttribution, OutboundBody, OutboundIntent, PersistOutboundCx, WriteGateCx,
    WriteGatePath, WriteGateRequirement, enforce_write_gate, parse_markdown_blocks, send_intent,
};
use crate::{ChannelResult, Channels};

/// Minimum cooldown before repeating an identical blocked/error attention notification (5 min).
pub const BOT_ERROR_REPEAT_COOLDOWN_MS: i64 = 5 * 60_000;

/// Maximum due rows claimed per drain pass.
pub const PROACTIVE_DRAIN_BATCH_LIMIT: u64 = 16;

/// Upper bound on drain worker idle sleep when a retry timer is pending (60 s).
pub const PROACTIVE_DRAIN_MAX_SLEEP: Duration = Duration::from_secs(60);

/// Maximum active task bindings scanned per cycle to retry deferred terminal deliveries (e.g.
/// after temporary rate limiting or outbox capacity saturation).
pub const PROACTIVE_PENDING_TERMINAL_SCAN_LIMIT: u64 = 64;

/// Minimum choice count required to render structured radio/button options on an IM human-input form;
/// fewer options collapse to free-text input.
const MIN_STRUCTURED_INPUT_OPTIONS: usize = 2;

/// Model/tool-facing input for admitting a proactive completion/attention notification.
///
/// Deliberately contains ZERO remote chat, user, or message identifiers — destination is resolved
/// exclusively from the durable `task_channel_bindings` row for `task_id`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdmitTaskNotify {
    pub workspace_id: String,
    pub task_id: String,
    pub kind: ProactiveNotifyKind,
    pub summary: String,
    pub mention_requester: bool,
    pub idempotency_key: String,
    pub locale: Option<String>,
}

/// Deterministic admission outcome for [`admit_for_bound_task`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProactiveAdmitResult {
    Admitted { id: String },
    Duplicate { id: String },
    NotBound,
    Inactive,
    InvalidSummary,
    RateLimited,
    CapacityFull,
}

/// Summary counters returned by [`drain_due_once`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DrainStats {
    pub claimed: usize,
    pub delivered: usize,
    pub retried: usize,
    pub failed: usize,
    pub expired: usize,
}

/// Admits one proactive completion/attention notification strictly bound to `req.task_id`.
pub fn admit_for_bound_task(
    store: &Store,
    req: &AdmitTaskNotify,
    policy: ProactiveOutboxPolicy,
    now_ms: i64,
) -> ChannelResult<ProactiveAdmitResult> {
    let summary = req.summary.trim();
    if summary.is_empty() || summary.chars().count() > MAX_PROACTIVE_SUMMARY_CHARS {
        metrics::counter!(
            "steve_channel_proactive_notify_total",
            "stage" => "admit",
            "outcome" => "invalid_summary"
        )
        .increment(1);
        return Ok(ProactiveAdmitResult::InvalidSummary);
    }

    let outcome = store.write(|w| -> ChannelResult<ProactiveAdmitResult> {
        let Some(binding) = bindings_repo::get(w, &req.workspace_id, &req.task_id)? else {
            return Ok(ProactiveAdmitResult::NotBound);
        };
        if !binding.active {
            return Ok(ProactiveAdmitResult::Inactive);
        }
        let requester_is_bot = match binding.root_message_id.as_deref() {
            Some(mid) => crate::membership::is_bot_message_sender(w, &binding.workspace_id, mid)?,
            None => false,
        };
        let (req_principal_id, req_name, mention_requester) = if requester_is_bot {
            (None, None, false)
        } else {
            (
                binding.requester_principal_id.as_deref(),
                binding.requester_name.as_deref(),
                req.mention_requester,
            )
        };
        let id = steve_store::uid("po");
        let admitted = outbox_repo::admit(
            w,
            &AdmitProactiveNotify {
                id: &id,
                workspace_id: &binding.workspace_id,
                connection_id: &binding.connection_id,
                space_id: &binding.space_id,
                task_id: Some(&binding.task_id),
                thread_key: binding.thread_key.as_deref(),
                reply_to_message_id: binding.root_message_id.as_deref(),
                requester_principal_id: req_principal_id,
                requester_name: req_name,
                kind: req.kind,
                summary,
                mention_requester,
                idempotency_key: &req.idempotency_key,
                now_ms,
            },
            policy,
        )?;
        Ok(match admitted {
            AdmitOutcome::Admitted(rec) => ProactiveAdmitResult::Admitted { id: rec.id },
            AdmitOutcome::Duplicate(rec) => ProactiveAdmitResult::Duplicate { id: rec.id },
            AdmitOutcome::RateLimited => ProactiveAdmitResult::RateLimited,
            AdmitOutcome::CapacityFull => ProactiveAdmitResult::CapacityFull,
        })
    })?;

    let outcome_label = match &outcome {
        ProactiveAdmitResult::Admitted { .. } => "admitted",
        ProactiveAdmitResult::Duplicate { .. } => "duplicate",
        ProactiveAdmitResult::NotBound => "not_bound",
        ProactiveAdmitResult::Inactive => "inactive",
        ProactiveAdmitResult::InvalidSummary => "invalid_summary",
        ProactiveAdmitResult::RateLimited => "rate_limited",
        ProactiveAdmitResult::CapacityFull => "capacity_full",
    };
    metrics::counter!(
        "steve_channel_proactive_notify_total",
        "stage" => "admit",
        "outcome" => outcome_label
    )
    .increment(1);

    Ok(outcome)
}

/// Startup recovery reclaiming any orphaned `inflight` proactive outbox rows left by a prior crash.
pub fn recover_on_startup(store: &Store, now_ms: i64) -> ChannelResult<(u64, u64)> {
    let res = store.write(|w| outbox_repo::recover_inflight(w, now_ms))?;
    if res.0 > 0 {
        metrics::counter!(
            "steve_channel_proactive_notify_total",
            "stage" => "recover",
            "outcome" => "requeued"
        )
        .increment(res.0);
    }
    if res.1 > 0 {
        metrics::counter!(
            "steve_channel_proactive_notify_total",
            "stage" => "recover",
            "outcome" => "expired"
        )
        .increment(res.1);
    }
    Ok(res)
}

/// Claims due records from `channel_proactive_outbox` and attempts delivery via registered
/// `channel.v2` drivers, recording receipts or scheduling exponential retries.
pub async fn drain_due_once(
    store: &Store,
    drivers: &DriverRegistry,
    policy: ProactiveOutboxPolicy,
    now_ms: i64,
) -> ChannelResult<DrainStats> {
    let due = store.write(|w| outbox_repo::claim_due(w, now_ms, PROACTIVE_DRAIN_BATCH_LIMIT))?;
    let mut stats = DrainStats {
        claimed: due.len(),
        ..DrainStats::default()
    };

    for record in due {
        let Some(bound) = drivers.get(&record.connection_id) else {
            record_attempt_failure(
                store,
                &record.id,
                "driver_unavailable",
                now_ms,
                policy,
                &mut stats,
            )?;
            continue;
        };

        match deliver_one_record(store, &bound, &record, now_ms).await {
            Ok(persisted_cm_id) => {
                let _ = store.write(|w| {
                    outbox_repo::mark_delivered(w, &record.id, persisted_cm_id.as_deref(), now_ms)
                })?;
                stats.delivered += 1;
                metrics::counter!(
                    "steve_channel_proactive_notify_total",
                    "stage" => "deliver",
                    "outcome" => "delivered"
                )
                .increment(1);
            }
            Err(DeliverError::Permanent(reason)) => {
                let fail_once = ProactiveOutboxPolicy {
                    max_attempts: 1,
                    ..policy
                };
                record_attempt_failure(store, &record.id, &reason, now_ms, fail_once, &mut stats)?;
            }
            Err(DeliverError::Retryable(err)) => {
                record_attempt_failure(store, &record.id, &err, now_ms, policy, &mut stats)?;
            }
        }
    }

    Ok(stats)
}

fn record_attempt_failure(
    store: &Store,
    id: &str,
    error: &str,
    now_ms: i64,
    policy: ProactiveOutboxPolicy,
    stats: &mut DrainStats,
) -> ChannelResult<()> {
    let outcome =
        store.write(|w| outbox_repo::schedule_retry_or_fail(w, id, error, now_ms, policy))?;
    match outcome {
        RetryOutcome::Scheduled { .. } => {
            stats.retried += 1;
            metrics::counter!(
                "steve_channel_proactive_notify_total",
                "stage" => "deliver",
                "outcome" => "retried"
            )
            .increment(1);
        }
        RetryOutcome::Expired => {
            stats.expired += 1;
            metrics::counter!(
                "steve_channel_proactive_notify_total",
                "stage" => "deliver",
                "outcome" => "expired"
            )
            .increment(1);
        }
        RetryOutcome::Failed { .. } => {
            stats.failed += 1;
            metrics::counter!(
                "steve_channel_proactive_notify_total",
                "stage" => "deliver",
                "outcome" => "failed"
            )
            .increment(1);
        }
    }
    Ok(())
}

enum DeliverError {
    Permanent(String),
    Retryable(String),
}

/// Canonical namespace prefix for terminal item outbox idempotency keys (`item-term:<task>:<stage>`).
const TERMINAL_IDEMPOTENCY_PREFIX: &str = "item-term:";

fn terminal_idempotency_key(task_id: &str, stage: TaskStage) -> String {
    format!("{TERMINAL_IDEMPOTENCY_PREFIX}{task_id}:{}", stage.as_str())
}

fn is_terminal_idempotency_key(key: &str, task_id: &str) -> bool {
    let Some(rest) = key.strip_prefix(TERMINAL_IDEMPOTENCY_PREFIX) else {
        return false;
    };
    let Some(stage_str) = rest.strip_prefix(task_id).and_then(|s| s.strip_prefix(':')) else {
        return false;
    };
    matches!(stage_str, "completed" | "failed" | "cancelled")
}

async fn deliver_one_record(
    store: &Store,
    bound: &BoundDriver,
    record: &ProactiveOutboxRecord,
    now_ms: i64,
) -> Result<Option<String>, DeliverError> {
    // Re-verify task binding before delivery: binding must still exist, belong to the same
    // (connection_id, space_id), be Bot LiveTurn mode, and be active (or be the single claimed
    // terminal notification while draining).
    if let Some(task_id) = record.task_id.as_deref() {
        let binding = store
            .read(|r| bindings_repo::get(r, &record.workspace_id, task_id))
            .map_err(|e| DeliverError::Retryable(format!("binding_read_error: {e}")))?;
        let Some(binding) = binding else {
            return Err(DeliverError::Permanent("binding_missing".into()));
        };
        if binding.reporting_mode != TaskReportingMode::LiveTurn
            || binding.connection_id != record.connection_id
            || binding.space_id != record.space_id
        {
            return Err(DeliverError::Permanent("binding_target_mismatch".into()));
        }
        let is_claimed_terminal = binding.terminal_delivered
            && is_terminal_idempotency_key(&record.idempotency_key, task_id);
        if !binding.active && !is_claimed_terminal {
            return Err(DeliverError::Permanent("binding_inactive".into()));
        }
    }

    // Enforce unified Bot write gate: AuthState::Ready, WritePolicy != Forbidden, AccountMode::Bot,
    // Hub `msg.send` cap, `write_blocks`, space policy, and audience-aware Disclosure.
    let hello = enforce_write_gate(
        WriteGatePath::ProactiveOutbox,
        store,
        bound,
        &WriteGateCx {
            ws: &record.workspace_id,
            connection_id: &record.connection_id,
            hub_space_id: &record.space_id,
            now_ms,
            requirement: WriteGateRequirement::BotOnly,
            text: Some(&record.summary),
        },
    )
    .map_err(|err| match err.code {
        steve_channel_api::ChannelErrorCode::WriteForbidden
        | steve_channel_api::ChannelErrorCode::AccountChanged => {
            DeliverError::Permanent(format!("write_gate_refused: {err}"))
        }
        _ => DeliverError::Retryable(format!("write_gate_blocked: {err}")),
    })?;

    let (remote_space_id, space_kind, reply_locator, sender_account_id, requester_is_bot) = store
        .read(|r| -> ChannelResult<Option<_>> {
            let Some((rs, sk, rl, sa)) = resolve_record_target(r, record)? else {
                return Ok(None);
            };
            let is_bot = match record.reply_to_message_id.as_deref() {
                Some(mid) => {
                    crate::membership::is_bot_message_sender(r, &record.workspace_id, mid)?
                }
                None => false,
            };
            Ok(Some((rs, sk, rl, sa, is_bot)))
        })
        .map_err(|e| DeliverError::Retryable(format!("resolve_target_store_error: {e}")))?
        .ok_or_else(|| DeliverError::Permanent("bound_space_missing".to_owned()))?;

    let thread = match &record.thread_key {
        Some(tk) if !tk.trim().is_empty() => ThreadTarget::Existing {
            thread_id: ThreadId::new(tk.clone()),
        },
        _ => ThreadTarget::MainTimeline,
    };
    let target = OutboundTarget {
        space_id: remote_space_id.clone(),
        thread: thread.clone(),
        reply_to: reply_locator.clone(),
        broadcast_to_space: false,
    };
    let mention = if record.mention_requester && !requester_is_bot {
        record
            .requester_principal_id
            .as_deref()
            .filter(|id| !id.trim().is_empty())
            .map(|id| {
                PrincipalRef::human(
                    id.to_owned(),
                    record.requester_name.clone().unwrap_or_default(),
                )
            })
    } else {
        None
    };

    let supports_proactive = hello
        .capabilities
        .live_turn
        .spec()
        .is_some_and(|lt| lt.supports_proactive_notify);

    if supports_proactive {
        let receipt = bound
            .driver()
            .send_proactive_notify(ProactiveNotifyReq {
                idempotency_key: IdempotencyKey::new(record.idempotency_key.clone()),
                expected_sender: hello.self_principal.id.clone(),
                expected_mode: hello.account_mode,
                target: target.clone(),
                kind: record.kind,
                summary: record.summary.clone(),
                mention,
                locale: None,
            })
            .await
            .map_err(|e| match e.code {
                steve_channel_api::ChannelErrorCode::WriteForbidden
                | steve_channel_api::ChannelErrorCode::AccountChanged => {
                    DeliverError::Permanent(format!("turns.notify: {e}"))
                }
                _ => DeliverError::Retryable(format!("turns.notify: {e}")),
            })?;

        let cm_id = steve_store::uid("cm");
        let content = MessageContent::from_blocks(
            parse_markdown_blocks(&record.summary),
            ContentProvenance::default(),
        );
        let thread_key = receipt
            .thread_id
            .as_ref()
            .map(|t| t.as_str())
            .or(record.thread_key.as_deref());
        let reply_ext = reply_locator
            .as_ref()
            .and_then(|l| l.platform_id.as_ref().map(|p| p.as_str()));
        let persisted_id = match store.write(|w| {
            record_sent_v2(
                w,
                &SentOutboundV2 {
                    id: &cm_id,
                    ws: &record.workspace_id,
                    connection_id: &record.connection_id,
                    space_id: &record.space_id,
                    thread_key,
                    reply_to_external: reply_ext,
                    reply_to_message_id: record.reply_to_message_id.as_deref(),
                    sender_account_id: sender_account_id.as_deref(),
                    on_behalf: "none",
                    content: &content,
                    platform_id: receipt.locator.platform_id.as_ref().map(|p| p.as_str()),
                    source_id: receipt.locator.source_id.as_ref().map(|s| s.as_str()),
                    sent_at: receipt.sent_at.0,
                },
            )
        }) {
            Ok(()) => Some(cm_id),
            Err(err) => {
                tracing::warn!(
                    outbox_id = %record.id,
                    space_id = %record.space_id,
                    "failed to persist delivered proactive notify message: {err}"
                );
                None
            }
        };
        return Ok(persisted_id);
    }

    // Fallback for Bot drivers without `proactive_notify`: deliver via `outbound_v2::send_intent`.
    let persist = PersistOutboundCx {
        ws: record.workspace_id.clone(),
        connection_id: record.connection_id.clone(),
        space_id: record.space_id.clone(),
        reply_to_message_id: record.reply_to_message_id.clone(),
        sender_account_id,
        on_behalf: "none".to_owned(),
        requirement: None,
    };
    let intent = OutboundIntent {
        idempotency_key: record.idempotency_key.clone(),
        space_id: remote_space_id,
        space_kind,
        thread,
        reply_to: reply_locator,
        broadcast_to_space: false,
        requester: mention,
        body: OutboundBody::Blocks(parse_markdown_blocks(&record.summary)),
        attribution: OutboundAttribution::default(),
        silent: false,
        suppress_link_previews: false,
    };
    let delivery = send_intent(bound, Some(store), Some(&persist), &intent)
        .await
        .map_err(|e| match e.code {
            steve_channel_api::ChannelErrorCode::WriteForbidden
            | steve_channel_api::ChannelErrorCode::AccountChanged => {
                DeliverError::Permanent(format!("fallback_send_intent: {e}"))
            }
            _ => DeliverError::Retryable(format!("fallback_send_intent: {e}")),
        })?;
    Ok(delivery.chunks.first().and_then(|c| c.message_id.clone()))
}

fn resolve_record_target(
    r: &mut impl Read,
    record: &ProactiveOutboxRecord,
) -> steve_store::Result<
    Option<(
        RemoteSpaceId,
        SpaceKind,
        Option<MessageLocator>,
        Option<String>,
    )>,
> {
    let Some(space) = steve_store::channel_spaces::rows::get_in_workspace(
        r,
        &record.workspace_id,
        &record.space_id,
    )?
    else {
        return Ok(None);
    };
    let remote_space = RemoteSpaceId::new(space.external_id.clone());
    let space_kind = match space.kind.as_str() {
        "dm" => SpaceKind::Direct,
        "self_note" => SpaceKind::SelfNote,
        "channel" | "topic" | "topic_channel" => SpaceKind::Channel,
        "forum" => SpaceKind::Forum,
        _ => SpaceKind::Group,
    };
    let reply_locator = if let Some(mid) = record.reply_to_message_id.as_deref() {
        let ext = steve_store::channel_message_repo::ingress::external_id_in_space(
            r,
            &record.workspace_id,
            &record.space_id,
            mid,
        )?;
        let seen_source =
            steve_store::channel_message_repo::provider::source_id(r, mid, &record.connection_id)?;
        match (
            ext.filter(|s| !s.trim().is_empty()),
            seen_source.filter(|s| !s.trim().is_empty()),
        ) {
            (Some(pid), Some(sid)) => Some(MessageLocator::both(
                remote_space.clone(),
                MessageSourceId::from(sid),
                PlatformMessageId::from(pid),
            )),
            (Some(pid), None) => Some(MessageLocator::from_platform(
                remote_space.clone(),
                PlatformMessageId::from(pid),
            )),
            (None, Some(sid)) => Some(MessageLocator::from_source(
                remote_space.clone(),
                MessageSourceId::from(sid),
            )),
            (None, None) => None,
        }
    } else {
        None
    };
    let sender_account =
        crate::bindings::connection_account(r, &record.workspace_id, &record.connection_id)
            .ok()
            .map(|(account_id, _mode)| account_id);
    Ok(Some((
        remote_space,
        space_kind,
        reply_locator,
        sender_account,
    )))
}

/// Event-driven `WorkEvent::Item` handler for `TaskReportingMode::LiveTurn` bindings (Bot mode).
///
/// Unifies single-turn live cards and multi-turn background tasks:
/// - If an active Bot live turn is open when the task finishes/cancels/fails, closes it cleanly;
/// - Otherwise admits a single-delivery Completion/Attention proactive notification into the
///   durable Outbox and drains immediately;
/// - On `Blocked` or a new failure diagnostic, admits an Attention notification (5m same-error
///   dedup).
pub async fn handle_bot_item_event(
    store: &Store,
    drivers: &DriverRegistry,
    live_turns: &LiveTurnBridge,
    ws: &str,
    item_id: &str,
    policy: ProactiveOutboxPolicy,
    now_ms: i64,
) -> ChannelResult<bool> {
    let Some(item) = store.items().get(item_id)? else {
        return Ok(false);
    };
    if item.workspace_id != ws {
        return Ok(false);
    }
    let Some((binding, diag_failure)) = store.read(
        |r| -> steve_store::Result<Option<(TaskChannelBinding, Option<(i64, String)>)>> {
            if steve_store::conversation_scopes::get_task_by_item(r, ws, item_id)?.is_some() {
                return Ok(None);
            }
            let Some(binding) = bindings_repo::get(r, ws, item_id)? else {
                return Ok(None);
            };
            if !binding.active || binding.reporting_mode != TaskReportingMode::LiveTurn {
                return Ok(None);
            }
            let fail = latest_failure_summary(r, item_id, binding.last_diag_seq)?;
            Ok(Some((binding, fail)))
        },
    )?
    else {
        return Ok(false);
    };

    let stage = item_stage(&item);
    if stage.is_terminal() {
        return handle_bot_terminal(
            store,
            drivers,
            live_turns,
            &binding,
            &item,
            stage,
            diag_failure,
            policy,
            now_ms,
        )
        .await;
    }

    if let Some((seq, reason)) = diag_failure {
        let err_hash = sha256_hex(&reason);
        let repeat = binding.last_error_hash.as_deref() == Some(err_hash.as_str())
            && binding
                .last_error_at
                .is_some_and(|at| now_ms.saturating_sub(at) < BOT_ERROR_REPEAT_COOLDOWN_MS);
        if repeat {
            return Ok(false);
        }
        let summary = bounded_summary(&format!("{}：{}", item.title.trim(), reason));
        let idem = format!("item-attn:{item_id}:diag:{seq}");
        let res = admit_for_bound_task(
            store,
            &AdmitTaskNotify {
                workspace_id: ws.to_owned(),
                task_id: item_id.to_owned(),
                kind: ProactiveNotifyKind::Attention,
                summary: summary.clone(),
                mention_requester: true,
                idempotency_key: idem,
                locale: None,
            },
            policy,
            now_ms,
        )?;
        if matches!(res, ProactiveAdmitResult::Admitted { .. }) {
            let sum_hash = sha256_hex(&summary);
            let _ = store.write(|w| {
                bindings_repo::record_report(
                    w,
                    ws,
                    item_id,
                    &RecordTaskReport {
                        thread_key: None,
                        status_message_id: None,
                        stage: TaskStage::Blocked,
                        summary_hash: &sum_hash,
                        error_hash: Some(&err_hash),
                        diag_seq: Some(seq),
                        terminal_delivered: false,
                        now_ms,
                    },
                )
            });
            let _ = drain_due_once(store, drivers, policy, now_ms).await;
            return Ok(true);
        }
    }

    Ok(false)
}

#[allow(clippy::too_many_arguments)]
async fn handle_bot_terminal(
    store: &Store,
    drivers: &DriverRegistry,
    live_turns: &LiveTurnBridge,
    binding: &TaskChannelBinding,
    item: &Item,
    stage: TaskStage,
    diag_failure: Option<(i64, String)>,
    policy: ProactiveOutboxPolicy,
    now_ms: i64,
) -> ChannelResult<bool> {
    if binding.terminal_delivered {
        return Ok(false);
    }

    // Cancelled items (e.g. owner answered "不需要" or dropped the item) never admit an outbox
    // chat message or relay internal `closed_reason`; only an active streaming turn is closed cleanly.
    if stage == TaskStage::Cancelled {
        let mut closed_live_turn = false;
        if let Some(turn_id_str) = binding.active_turn_id.as_deref()
            && let Some(bound) = drivers.get(&binding.connection_id)
        {
            let turn_id = TurnId::new(turn_id_str);
            if live_turns.cancel_token(&turn_id).is_some() {
                closed_live_turn = live_turns
                    .close_bot_turn(
                        &bound,
                        Some(store),
                        &turn_id,
                        CloseBotTurnParams {
                            idempotency_key: IdempotencyKey::new(format!(
                                "item-term-turn:{}:{}",
                                binding.task_id,
                                stage.as_str()
                            )),
                            status: TurnTerminalStatus::Cancelled,
                            final_markdown: None,
                            error: None,
                            usage: None,
                            footer: None,
                        },
                        now_ms,
                    )
                    .await
                    .is_ok();
            }
        }
        let _ = store.write(|w| {
            bindings_repo::deactivate(w, &binding.workspace_id, &binding.task_id, now_ms)
        });
        metrics::counter!(
            "steve_channel_proactive_notify_total",
            "stage" => "terminal",
            "outcome" => "cancelled_suppressed"
        )
        .increment(1);
        return Ok(closed_live_turn);
    }

    let resolved =
        crate::thread_append::resolve_terminal_body(store, item, stage, diag_failure.as_ref());
    let summary_raw = if resolved.trim().is_empty() {
        if stage == TaskStage::Completed {
            "处理已完成。".to_owned()
        } else {
            "处理失败。".to_owned()
        }
    } else {
        resolved
    };

    let sum_hash = sha256_hex(&summary_raw);
    let diag_seq = diag_failure.map(|(s, _)| s);
    let claimed = store.write(|w| {
        bindings_repo::claim_terminal_delivery(
            w,
            &binding.workspace_id,
            &binding.task_id,
            stage,
            &sum_hash,
            diag_seq,
            now_ms,
        )
    })?;
    if !claimed {
        return Ok(false);
    }

    // If a live Bot turn is currently open for this task, close it directly with the final result.
    // On failure, do NOT swallow the error — fall through to durable outbox admission so the
    // terminal summary is never lost.
    if let Some(turn_id_str) = binding.active_turn_id.as_deref()
        && let Some(bound) = drivers.get(&binding.connection_id)
    {
        let turn_id = TurnId::new(turn_id_str);
        if live_turns.cancel_token(&turn_id).is_some() {
            let status = match stage {
                TaskStage::Completed => TurnTerminalStatus::Completed,
                TaskStage::Cancelled => TurnTerminalStatus::Cancelled,
                _ => TurnTerminalStatus::Failed,
            };
            match live_turns
                .close_bot_turn(
                    &bound,
                    Some(store),
                    &turn_id,
                    CloseBotTurnParams {
                        idempotency_key: IdempotencyKey::new(format!(
                            "item-term-turn:{}:{}",
                            binding.task_id,
                            stage.as_str()
                        )),
                        status,
                        final_markdown: Some(summary_raw.clone()),
                        error: (stage == TaskStage::Failed).then(|| summary_raw.clone()),
                        usage: None,
                        footer: None,
                    },
                    now_ms,
                )
                .await
            {
                Ok(_) => return Ok(true),
                Err(err) => {
                    tracing::warn!(
                        task_id = %binding.task_id,
                        turn_id = %turn_id,
                        "live-turn terminal close failed; falling back to durable proactive outbox: {err}"
                    );
                }
            }
        }
    }

    // No open live turn (or live-turn close failed): admit terminal Completion/Attention into the
    // durable outbox. If temporarily rate-limited or capacity-full, release the terminal claim so
    // the worker retries on the next cycle instead of dropping the final summary.
    let kind = match stage {
        TaskStage::Completed => ProactiveNotifyKind::Completion,
        _ => ProactiveNotifyKind::Attention,
    };
    let summary = bounded_summary(&summary_raw);
    let idem = terminal_idempotency_key(&binding.task_id, stage);
    let admitted = store.write(|w| -> ChannelResult<_> {
        let requester_is_bot = match binding.root_message_id.as_deref() {
            Some(mid) => crate::membership::is_bot_message_sender(w, &binding.workspace_id, mid)?,
            None => false,
        };
        let (req_principal_id, req_name, mention_requester) = if requester_is_bot {
            (None, None, false)
        } else {
            (
                binding.requester_principal_id.as_deref(),
                binding.requester_name.as_deref(),
                true,
            )
        };
        let id = steve_store::uid("po");
        Ok(outbox_repo::admit(
            w,
            &AdmitProactiveNotify {
                id: &id,
                workspace_id: &binding.workspace_id,
                connection_id: &binding.connection_id,
                space_id: &binding.space_id,
                task_id: Some(&binding.task_id),
                thread_key: binding.thread_key.as_deref(),
                reply_to_message_id: binding.root_message_id.as_deref(),
                requester_principal_id: req_principal_id,
                requester_name: req_name,
                kind,
                summary: &summary,
                mention_requester,
                idempotency_key: &idem,
                now_ms,
            },
            policy,
        )?)
    })?;

    match admitted {
        AdmitOutcome::Admitted(_) | AdmitOutcome::Duplicate(_) => {
            metrics::counter!(
                "steve_channel_proactive_notify_total",
                "stage" => "admit",
                "outcome" => "admitted"
            )
            .increment(1);
            let _ = drain_due_once(store, drivers, policy, now_ms).await;
            Ok(true)
        }
        AdmitOutcome::RateLimited | AdmitOutcome::CapacityFull => {
            let outcome_label = if matches!(admitted, AdmitOutcome::RateLimited) {
                "rate_limited"
            } else {
                "capacity_full"
            };
            metrics::counter!(
                "steve_channel_proactive_notify_total",
                "stage" => "admit",
                "outcome" => outcome_label
            )
            .increment(1);
            let _ = store.write(|w| {
                bindings_repo::release_terminal_claim(
                    w,
                    &binding.workspace_id,
                    &binding.task_id,
                    now_ms,
                )
            });
            Ok(false)
        }
    }
}

/// Retries any active task bindings whose backing Hub `Item` has already reached a terminal state
/// without yet delivering its terminal summary (e.g. deferred by rate limit or capacity full).
pub async fn retry_pending_terminal_bindings(
    ch: &Channels,
    policy: ProactiveOutboxPolicy,
    now_ms: i64,
) -> usize {
    let bindings = match ch.store().read(|r| {
        bindings_repo::list_active_pending_terminal(r, PROACTIVE_PENDING_TERMINAL_SCAN_LIMIT)
    }) {
        Ok(list) => list,
        Err(err) => {
            tracing::warn!("proactive_outbox: scan pending terminal bindings failed: {err}");
            return 0;
        }
    };
    let mut handled = 0usize;
    for b in bindings {
        let Some(item) = ch.store().items().get(&b.task_id).ok().flatten() else {
            continue;
        };
        if !item_stage(&item).is_terminal() {
            continue;
        }
        match b.reporting_mode {
            TaskReportingMode::LiveTurn => {
                if handle_bot_item_event(
                    ch.store(),
                    ch.drivers(),
                    ch.live_turns(),
                    &b.workspace_id,
                    &b.task_id,
                    policy,
                    now_ms,
                )
                .await
                .unwrap_or(false)
                {
                    handled += 1;
                }
            }
            TaskReportingMode::ThreadAppend => {
                if ch
                    .thread_appends()
                    .handle_item_event(
                        ch.store(),
                        ch.drivers(),
                        &b.workspace_id,
                        &b.task_id,
                        crate::thread_append::ThreadAppendPolicy::default(),
                        now_ms,
                    )
                    .await
                    .ok()
                    .flatten()
                    .is_some()
                {
                    handled += 1;
                }
            }
        }
    }
    handled
}

/// Default timeout in seconds for interactive Bot human-input form cards (15 minutes).
pub const DEFAULT_HUMAN_INPUT_TIMEOUT_SECS: u32 = 900;

/// Maximum selectable options forwarded into one IM human-input form question.
const MAX_HUMAN_INPUT_PROMPT_OPTIONS: usize = 8;

/// Parses structured `tool_call` option strings (`"<code>|<label>|<kind>"`, `"<code>|<label>"`, or
/// `"<code>"`) into `(code, kind)` pairs without keyword or label heuristics.
pub(crate) fn parse_tool_call_options(options: &[String]) -> Vec<(&str, &str)> {
    options
        .iter()
        .filter_map(|o| {
            let mut parts = o.split('|');
            let code = parts.next()?.trim();
            if code.is_empty() {
                return None;
            }
            let kind = parts
                .nth(1)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(code);
            Some((code, kind))
        })
        .collect()
}

/// Resolves the typed IM [`ApprovalOutcome`] from a settled Hub [`Decision`] using `steve-core`'s
/// exact structured result contracts (never guessing untyped strings and never defaulting unknown
/// results to `Approved`).
pub(crate) fn resolve_hub_approval_outcome(decision: &steve_store::Decision) -> ApprovalOutcome {
    match decision.status {
        DecisionStatus::Dismissed | DecisionStatus::Expired | DecisionStatus::Superseded => {
            return ApprovalOutcome::Cancelled;
        }
        DecisionStatus::Open => return ApprovalOutcome::Cancelled,
        DecisionStatus::Resolved => {}
    }
    if decision
        .result
        .get("dismissed")
        .and_then(serde_json::Value::as_bool)
        == Some(true)
    {
        return ApprovalOutcome::Cancelled;
    }
    match decision.subject_type.as_str() {
        "action" => match decision
            .result
            .get("approved")
            .and_then(serde_json::Value::as_bool)
        {
            Some(true) => ApprovalOutcome::Approved,
            Some(false) => ApprovalOutcome::Denied,
            None => ApprovalOutcome::Cancelled,
        },
        "tool_call" => match decision.result.get("optionId") {
            Some(serde_json::Value::Null) => ApprovalOutcome::Denied,
            Some(serde_json::Value::String(opt_id)) => {
                let parsed = parse_tool_call_options(&decision.options);
                let opt_kind = parsed
                    .into_iter()
                    .find(|(code, _)| *code == opt_id.as_str())
                    .map(|(_, kind)| kind);
                match opt_kind {
                    Some("allow_once" | "allow_always") => ApprovalOutcome::Approved,
                    Some("reject_once" | "reject_always" | "reject") => ApprovalOutcome::Denied,
                    _ => ApprovalOutcome::Cancelled,
                }
            }
            _ => ApprovalOutcome::Cancelled,
        },
        _ => match decision
            .result
            .get("approved")
            .and_then(serde_json::Value::as_bool)
        {
            Some(true) => ApprovalOutcome::Approved,
            Some(false) => ApprovalOutcome::Denied,
            None => match decision
                .result
                .get("choice")
                .and_then(serde_json::Value::as_str)
            {
                Some("yes") => ApprovalOutcome::Approved,
                Some("no") => ApprovalOutcome::Denied,
                _ => ApprovalOutcome::Cancelled,
            },
        },
    }
}

/// Handles a Hub [`WorkEvent::Decision`] for `channel.v2` Bot turns and bound tasks:
/// - When a `Decision` settles (`Resolved` / `Dismissed` / `Expired`) from Web/API/timeout,
///   patches any pending IM approval or human-input card in place;
/// - When a `tool_call`/`action` approval or `question` human-input `Decision` opens on a Bot
///   `LiveTurn`-bound task, posts a fail-closed interactive IM card (`turns.prompt_approval` /
///   `turns.prompt_input`).
pub async fn handle_decision_event(
    ch: &Channels,
    ws: &str,
    decision_id: &str,
    now_ms: i64,
) -> ChannelResult<bool> {
    let Some(decision) = ch.store().decisions().get(decision_id)? else {
        return Ok(false);
    };
    if decision.workspace_id != ws {
        return Ok(false);
    }

    // Hub -> IM settlement when resolved/dismissed/expired outside the IM callback path.
    if decision.status != DecisionStatus::Open {
        let Some((kind, conn_id)) = ch.live_turns().pending_decision_target(&decision.id) else {
            return Ok(false);
        };
        let Some(bound) = ch.drivers().get(&conn_id) else {
            return Ok(false);
        };
        let settled = match kind {
            crate::live_turn::PendingDecisionKind::Approval => {
                let outcome = resolve_hub_approval_outcome(&decision);
                ch.live_turns()
                    .settle_approval_from_hub(&bound, &decision.id, outcome)
                    .await
                    .is_ok()
            }
            crate::live_turn::PendingDecisionKind::HumanInput => {
                let outcome = match decision.status {
                    DecisionStatus::Resolved => HumanInputOutcome::Submitted,
                    DecisionStatus::Dismissed | DecisionStatus::Superseded => {
                        HumanInputOutcome::Cancelled
                    }
                    DecisionStatus::Expired => HumanInputOutcome::TimedOut,
                    DecisionStatus::Open => unreachable!(),
                };
                ch.live_turns()
                    .settle_human_input_from_hub(&bound, &decision.id, outcome)
                    .await
                    .is_ok()
            }
        };
        metrics::counter!(
            "steve_channel_v2_decision_sync_total",
            "direction" => "hub_to_im",
            "kind" => kind.as_label(),
            "result" => if settled { "ok" } else { "error" }
        )
        .increment(1);
        return Ok(settled);
    }

    // Already prompted on IM — never emit duplicate approval/input cards on decision updates.
    if ch.live_turns().has_pending_decision(&decision.id) {
        return Ok(false);
    }
    // Never surface outbound draft approvals (`chan_message`) to the IM space itself.
    if decision.subject_type == crate::respond::SUBJECT_MESSAGE {
        return Ok(false);
    }
    let is_approval = decision.kind == "approve"
        && matches!(decision.subject_type.as_str(), "tool_call" | "action");
    let is_human_input = decision.kind == "ask" && decision.subject_type == "question";
    if !is_approval && !is_human_input {
        return Ok(false);
    }

    let Some(item_id) = decision.item_id.as_deref() else {
        return Ok(false);
    };
    let Some(binding) = ch
        .store()
        .read(|r| bindings_repo::get(r, ws, item_id))?
        .filter(|b| b.active && b.reporting_mode == TaskReportingMode::LiveTurn)
    else {
        return Ok(false);
    };
    let Some(bound) = ch.drivers().get(&binding.connection_id) else {
        return Ok(false);
    };
    let hello = bound.effective_hello();
    if hello.account_mode != AccountMode::Bot {
        return Ok(false);
    }

    // Prefer the active in-memory live turn context when open; otherwise build target from the
    // durable `task_channel_bindings` row.
    let active_ctx = binding.active_turn_id.as_deref().and_then(|tid| {
        ch.live_turns()
            .active_turn_context(Some(&TurnId::new(tid)), None)
    });
    let (turn_id, target, requester, owner_principal_ids, locale) = if let Some(ctx) = active_ctx {
        (
            Some(ctx.turn_id),
            ctx.target,
            ctx.requester,
            ctx.owner_principal_ids,
            ctx.locale,
        )
    } else {
        let realm = hello.realm.clone();
        let Some((target, requester, owners)) =
            ch.store().read(|r| -> steve_store::Result<Option<_>> {
                let Some(space) = steve_store::channel_spaces::rows::get_in_workspace(
                    r,
                    &binding.workspace_id,
                    &binding.space_id,
                )?
                else {
                    return Ok(None);
                };
                let remote_space = RemoteSpaceId::new(space.external_id.clone());
                let reply_locator = if let Some(mid) = binding.root_message_id.as_deref() {
                    let ext = steve_store::channel_message_repo::ingress::external_id_in_space(
                        r,
                        &binding.workspace_id,
                        &binding.space_id,
                        mid,
                    )?;
                    let src = steve_store::channel_message_repo::provider::source_id(
                        r,
                        mid,
                        &binding.connection_id,
                    )?;
                    match (
                        ext.filter(|s| !s.trim().is_empty()),
                        src.filter(|s| !s.trim().is_empty()),
                    ) {
                        (Some(pid), Some(sid)) => Some(MessageLocator::both(
                            remote_space.clone(),
                            MessageSourceId::from(sid),
                            PlatformMessageId::from(pid),
                        )),
                        (Some(pid), None) => Some(MessageLocator::from_platform(
                            remote_space.clone(),
                            PlatformMessageId::from(pid),
                        )),
                        (None, Some(sid)) => Some(MessageLocator::from_source(
                            remote_space.clone(),
                            MessageSourceId::from(sid),
                        )),
                        (None, None) => None,
                    }
                } else {
                    None
                };
                let thread = match binding
                    .thread_key
                    .as_deref()
                    .filter(|s| !s.trim().is_empty())
                {
                    Some(tk) => ThreadTarget::Existing {
                        thread_id: ThreadId::new(tk.to_owned()),
                    },
                    None => ThreadTarget::MainTimeline,
                };
                let target = OutboundTarget {
                    space_id: remote_space,
                    thread,
                    reply_to: reply_locator,
                    broadcast_to_space: false,
                };
                let req_id = binding
                    .requester_principal_id
                    .clone()
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| "requester".to_owned());
                let requester_is_bot = binding
                    .root_message_id
                    .as_deref()
                    .and_then(|mid| {
                        crate::membership::is_bot_message_sender(r, &binding.workspace_id, mid).ok()
                    })
                    .unwrap_or(false);
                let requester_name = binding.requester_name.clone().unwrap_or_default();
                let requester = if requester_is_bot {
                    PrincipalRef::bot(req_id, requester_name)
                } else {
                    PrincipalRef::human(req_id, requester_name)
                };
                let owners = crate::conversations::owner_principal_ids_for_connection(
                    r,
                    &binding.workspace_id,
                    &binding.connection_id,
                    &space.system_id,
                    realm.as_str(),
                );
                Ok(Some((target, requester, owners)))
            })?
        else {
            return Ok(false);
        };
        (None, target, requester, owners, None)
    };

    if is_approval {
        if !hello
            .capabilities
            .live_turn
            .spec()
            .is_some_and(|lt| lt.supports_approval_prompt)
        {
            return Ok(false);
        }
        let tool_name = if decision.subject_id.trim().is_empty() {
            "tool_call".to_owned()
        } else {
            decision.subject_id.trim().to_owned()
        };
        let reason = if decision.question.trim().is_empty() {
            tool_name.clone()
        } else {
            decision.question.trim().to_owned()
        };
        let res = ch
            .live_turns()
            .send_approval_prompt(
                &bound,
                Some(ch.store()),
                SendApprovalParams {
                    request_id: PromptRequestId::new(format!("apr_{}", decision.id)),
                    idempotency_key: IdempotencyKey::new(format!("prompt-apr:{}", decision.id)),
                    decision_id: Some(decision.id.clone()),
                    turn_id,
                    workspace_id: binding.workspace_id,
                    connection_id: binding.connection_id,
                    hub_space_id: binding.space_id,
                    target,
                    requester,
                    owner_principal_ids,
                    tool_name,
                    reason,
                    rule_note: None,
                    locale,
                },
                now_ms,
            )
            .await;
        let ok = res.is_ok();
        if let Err(err) = res {
            tracing::warn!(
                decision_id = %decision.id,
                "failed to post Bot IM approval card: {err}"
            );
        }
        metrics::counter!(
            "steve_channel_v2_decision_sync_total",
            "direction" => "hub_to_im_prompt",
            "kind" => "approval",
            "result" => if ok { "ok" } else { "error" }
        )
        .increment(1);
        return Ok(ok);
    }

    if !hello
        .capabilities
        .live_turn
        .spec()
        .is_some_and(|lt| lt.supports_human_input_form)
    {
        return Ok(false);
    }
    let mut options: Vec<HumanInputOption> = decision
        .options
        .iter()
        .filter(|o| !o.trim().is_empty())
        .take(MAX_HUMAN_INPUT_PROMPT_OPTIONS)
        .map(|o| HumanInputOption {
            value: o.trim().to_owned(),
            label: o.trim().to_owned(),
            description: None,
        })
        .collect();
    if options.len() < MIN_STRUCTURED_INPUT_OPTIONS {
        options.clear();
    }
    let prompt_text = if decision.question.trim().is_empty() {
        "请补充信息".to_owned()
    } else {
        decision.question.trim().to_owned()
    };
    let res = ch
        .live_turns()
        .send_human_input_prompt(
            &bound,
            Some(ch.store()),
            SendHumanInputParams {
                request_id: PromptRequestId::new(format!("ask_{}", decision.id)),
                idempotency_key: IdempotencyKey::new(format!("prompt-ask:{}", decision.id)),
                decision_id: Some(decision.id.clone()),
                turn_id,
                workspace_id: binding.workspace_id,
                connection_id: binding.connection_id,
                hub_space_id: binding.space_id,
                target,
                requester,
                owner_principal_ids,
                title: None,
                questions: vec![HumanInputQuestion {
                    id: "q1".to_owned(),
                    prompt: prompt_text,
                    options,
                    multi_select: false,
                    allow_free_text: true,
                    required: true,
                }],
                timeout_secs: DEFAULT_HUMAN_INPUT_TIMEOUT_SECS,
                locale,
            },
            now_ms,
        )
        .await;
    let ok = res.is_ok();
    if let Err(err) = res {
        tracing::warn!(
            decision_id = %decision.id,
            "failed to post Bot IM human-input card: {err}"
        );
    }
    metrics::counter!(
        "steve_channel_v2_decision_sync_total",
        "direction" => "hub_to_im_prompt",
        "kind" => "human_input",
        "result" => if ok { "ok" } else { "error" }
    )
    .increment(1);
    Ok(ok)
}

/// Runs the single supervised event-driven Bot proactive outbox & `WorkEvent::Item` /
/// `WorkEvent::Decision` watcher loop.
pub async fn run_proactive_outbox_loop(
    ch: Channels,
    mut events: mpsc::Receiver<Notification>,
    wake: std::sync::Arc<Notify>,
) {
    let policy = ProactiveOutboxPolicy::default();
    let start_now = ch.now();
    let _ = recover_on_startup(ch.store(), start_now);
    let _ = ch
        .live_turns()
        .recover_orphaned_turns(ch.store(), ch.drivers(), start_now)
        .await;
    loop {
        let now = ch.now();
        let _ = drain_due_once(ch.store(), ch.drivers(), policy, now).await;
        let _ = retry_pending_terminal_bindings(&ch, policy, now).await;
        let _ = ch
            .live_turns()
            .sweep_expired_prompts(ch.drivers(), now)
            .await;
        let next_at = ch
            .store()
            .read(|r| outbox_repo::earliest_pending_at(r))
            .ok()
            .flatten();
        let sleep_dur = match next_at {
            Some(at) => {
                let delta = at.saturating_sub(ch.now()).max(0) as u64;
                Duration::from_millis(delta).min(PROACTIVE_DRAIN_MAX_SLEEP)
            }
            None => PROACTIVE_DRAIN_MAX_SLEEP,
        };
        tokio::select! {
            _ = wake.notified() => {}
            _ = tokio::time::sleep(sleep_dur) => {}
            maybe_ev = events.recv() => {
                let Some(notif) = maybe_ev else { break };
                match notif.event.as_domain() {
                    Some(DomainEvent::Work(WorkEvent::Item { id, ws })) => {
                        let now_ev = ch.now();
                        let _ = handle_bot_item_event(
                            ch.store(),
                            ch.drivers(),
                            ch.live_turns(),
                            ws.as_str(),
                            id.as_str(),
                            policy,
                            now_ev,
                        ).await;
                        let _ = ch
                            .thread_appends()
                            .handle_item_event(
                                ch.store(),
                                ch.drivers(),
                                ws.as_str(),
                                id.as_str(),
                                crate::thread_append::ThreadAppendPolicy::default(),
                                now_ev,
                            )
                            .await;
                    }
                    Some(DomainEvent::Work(WorkEvent::Decision { id, ws, .. })) => {
                        let _ = handle_decision_event(&ch, ws.as_str(), id.as_str(), ch.now()).await;
                    }
                    _ => {}
                }
            }
        }
    }
}

fn item_stage(item: &Item) -> TaskStage {
    if item.is_completed() {
        return TaskStage::Completed;
    }
    if item.is_closed() {
        return if item.outcome.as_deref() == Some("failed") {
            TaskStage::Failed
        } else {
            TaskStage::Cancelled
        };
    }
    if item.is_paused() {
        return TaskStage::Blocked;
    }
    TaskStage::Progress
}

fn latest_failure_summary(
    r: &mut impl Read,
    item_id: &str,
    after_seq: i64,
) -> steve_store::Result<Option<(i64, String)>> {
    let Some(failure) = steve_store::diagnostics::latest_item_failure(r, item_id, after_seq)?
    else {
        return Ok(None);
    };
    let text = match failure.session {
        Some(session) => steve_store::session_repo::latest_system_text(r, &session)?,
        None => None,
    };
    let reason = text
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| failure.kind.clone());
    Ok(Some((failure.seq, reason)))
}

fn bounded_summary(s: &str) -> String {
    let trimmed = s.trim();
    if trimmed.chars().count() <= MAX_PROACTIVE_SUMMARY_CHARS {
        return trimmed.to_owned();
    }
    let mut out: String = trimmed
        .chars()
        .take(MAX_PROACTIVE_SUMMARY_CHARS.saturating_sub(1))
        .collect();
    out.push('…');
    out
}

fn sha256_hex(input: &str) -> String {
    hex::encode(Sha256::digest(input.as_bytes()))
}
