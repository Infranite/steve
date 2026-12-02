//! Hub-owned durable proactive notification outbox & Bot long-task event hook
//! (`BOT-REPLY-EFFECTS-FROM-DSH.md` §2.8 & §4).
//!
//! Security & reliability guarantees:
//! - Target isolation: callers/models pass ONLY `{ workspace_id, task_id, kind, summary (<= 500
//!   chars), mention_requester, idempotency_key }` — NEVER chat, user, or message IDs. The
//!   destination `(connection_id, space_id, thread_key, reply_to_message_id, requester)` is
//!   resolved strictly from `task_channel_bindings`.
//! - Bounded durable outbox: capacity 64, 15-minute TTL, 3/10-minute per-space rate limit, max 5
//!   attempts with `[1, 2, 4, 8, 16]s` exponential backoff, and crash recovery of `inflight` rows.
//! - Event-driven `WorkEvent::Item` integration for `TaskReportingMode::LiveTurn` bindings
//!   (replaces legacy 30-minute polling with single-delivery completion/attention notifications).

use std::time::Duration;

use sha2::{Digest, Sha256};
use steve_channel_api::{
    ContentProvenance, IdempotencyKey, MAX_PROACTIVE_SUMMARY_CHARS, MessageContent, MessageLocator,
    MessageSourceId, OutboundTarget, PlatformMessageId, PrincipalRef, ProactiveNotifyKind,
    ProactiveNotifyReq, RemoteSpaceId, SpaceKind, ThreadId, ThreadTarget, TurnId,
    TurnTerminalStatus,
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
use steve_types::{DomainEvent, Notification, WorkEvent};
use tokio::sync::{Notify, mpsc};

use crate::drivers::{BoundDriver, DriverRegistry};
use crate::live_turn::{CloseBotTurnParams, LiveTurnBridge};
use crate::outbound_v2::{
    OutboundAttribution, OutboundBody, OutboundIntent, PersistOutboundCx, parse_markdown_blocks,
    send_intent,
};
use crate::{ChannelResult, Channels};

/// Minimum cooldown before repeating an identical blocked/error attention notification (5 min).
pub const BOT_ERROR_REPEAT_COOLDOWN_MS: i64 = 5 * 60_000;

/// Maximum due rows claimed per drain pass.
pub const PROACTIVE_DRAIN_BATCH_LIMIT: u64 = 16;

/// Upper bound on drain worker idle sleep when a retry timer is pending (60 s).
pub const PROACTIVE_DRAIN_MAX_SLEEP: Duration = Duration::from_secs(60);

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

    let outcome = store.write(|w| -> steve_store::Result<ProactiveAdmitResult> {
        let Some(binding) = bindings_repo::get(w, &req.workspace_id, &req.task_id)? else {
            return Ok(ProactiveAdmitResult::NotBound);
        };
        if !binding.active {
            return Ok(ProactiveAdmitResult::Inactive);
        }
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
                requester_principal_id: binding.requester_principal_id.as_deref(),
                requester_name: binding.requester_name.as_deref(),
                kind: req.kind,
                summary,
                mention_requester: req.mention_requester,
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

        match deliver_one_record(store, &bound, &record).await {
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
            Err(err) => {
                record_attempt_failure(
                    store,
                    &record.id,
                    &err.to_string(),
                    now_ms,
                    policy,
                    &mut stats,
                )?;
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

async fn deliver_one_record(
    store: &Store,
    bound: &BoundDriver,
    record: &ProactiveOutboxRecord,
) -> Result<Option<String>, String> {
    let hello = bound.effective_hello();
    let (remote_space_id, space_kind, reply_locator, sender_account_id) = store
        .read(|r| resolve_record_target(r, record))
        .map_err(|e| format!("resolve_target_store_error: {e}"))?
        .ok_or_else(|| "bound_space_missing".to_owned())?;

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
    let mention = if record.mention_requester {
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
            .map_err(|e| format!("turns.notify: {e}"))?;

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
        .map_err(|e| format!("fallback_send_intent: {e}"))?;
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
/// Unifies single-turn live cards and multi-turn background tasks (`BOT-REPLY-EFFECTS-FROM-DSH.md`
/// §4):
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

    let delivery_summary = store
        .read(|r| steve_store::decision_repo::delivery_summary(r, &item.id))
        .ok()
        .flatten()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());
    let summary_raw = delivery_summary
        .or_else(|| {
            item.closed_reason
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        })
        .or_else(|| diag_failure.as_ref().map(|(_, err)| err.clone()))
        .unwrap_or_else(|| item.title.trim().to_owned());

    // If a live Bot turn is currently open for this task, close it directly with the final result.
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
            let _ = live_turns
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
                .await;
            let sum_hash = sha256_hex(&summary_raw);
            let _ = store.write(|w| {
                bindings_repo::record_report(
                    w,
                    &binding.workspace_id,
                    &binding.task_id,
                    &RecordTaskReport {
                        thread_key: None,
                        status_message_id: None,
                        stage,
                        summary_hash: &sum_hash,
                        error_hash: None,
                        diag_seq: diag_failure.map(|(s, _)| s),
                        terminal_delivered: true,
                        now_ms,
                    },
                )
            });
            return Ok(true);
        }
    }

    // No open live turn: send proactive Completion/Attention notification via durable Outbox.
    let kind = match stage {
        TaskStage::Completed => ProactiveNotifyKind::Completion,
        _ => ProactiveNotifyKind::Attention,
    };
    let summary = bounded_summary(&summary_raw);
    let idem = format!("item-term:{}:{}", binding.task_id, stage.as_str());
    let admitted = admit_for_bound_task(
        store,
        &AdmitTaskNotify {
            workspace_id: binding.workspace_id.clone(),
            task_id: binding.task_id.clone(),
            kind,
            summary: summary.clone(),
            mention_requester: true,
            idempotency_key: idem,
            locale: None,
        },
        policy,
        now_ms,
    )?;

    if matches!(
        admitted,
        ProactiveAdmitResult::Admitted { .. } | ProactiveAdmitResult::Duplicate { .. }
    ) {
        let sum_hash = sha256_hex(&summary);
        let _ = store.write(|w| {
            bindings_repo::record_report(
                w,
                &binding.workspace_id,
                &binding.task_id,
                &RecordTaskReport {
                    thread_key: None,
                    status_message_id: None,
                    stage,
                    summary_hash: &sum_hash,
                    error_hash: None,
                    diag_seq: diag_failure.map(|(s, _)| s),
                    terminal_delivered: true,
                    now_ms,
                },
            )
        });
        let _ = drain_due_once(store, drivers, policy, now_ms).await;
        return Ok(true);
    }

    Ok(false)
}

/// Runs the event-driven Bot proactive outbox & `WorkEvent::Item` watcher loop.
pub async fn run_proactive_outbox_loop(
    ch: Channels,
    mut events: mpsc::Receiver<Notification>,
    wake: std::sync::Arc<Notify>,
) {
    let policy = ProactiveOutboxPolicy::default();
    let _ = recover_on_startup(ch.store(), ch.now());
    loop {
        let now = ch.now();
        let _ = drain_due_once(ch.store(), ch.drivers(), policy, now).await;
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
                if let Some(DomainEvent::Work(WorkEvent::Item { id, ws })) = notif.event.as_domain() {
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
            }
        }
    }
    let _ = ch
        .live_turns()
        .shutdown_terminalize_all(ch.drivers(), Some(ch.store()), ch.now())
        .await;
}

/// Spawns the event-driven Bot proactive outbox & `WorkEvent::Item` watcher as a managed task.
pub fn spawn_proactive_outbox_worker(
    ch: Channels,
    events: mpsc::Receiver<Notification>,
    wake: std::sync::Arc<Notify>,
) -> steve_runtime::Task {
    steve_runtime::spawn("channels.proactive_outbox", async move {
        run_proactive_outbox_loop(ch, events, wake).await;
    })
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
