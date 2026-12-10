//! Incremental channel history recovery:
//! - [`backfill_single_space`]: shared bounded `list_history` -> [`inbound_v2::handle_envelope`]
//!   ingestion loop (marks every message `is_backfill = true` so automation/rules never re-fire).
//! - **B1** ([`SpaceHistorySyncTracker`] + [`sync_space_if_stale`]): single-flight, cooldown-gated
//!   on-demand catch-up when opening a conversation whose local messages are missing or stale.
//! - **B2** ([`backfill_connection`] / `POST /api/channels/connections/{id}/backfill`): owner-only,
//!   bounded manual backfill across explicit `space_ids` and `[from_ms, to_ms)` with durable audit.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use steve_channel_api::{
    AuthState, ChannelErrorCode, EventId, HistoryOrder, HistoryReq, InboundEnvelope, InboundEvent,
    RemoteSpaceId, TimestampMs,
};
use steve_modules::{ApiError, ApiResult, Caller};
use steve_store::base::Viewer;
use steve_store::channel_positions;
use steve_store::channel_spaces::rows;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use crate::Channels;
use crate::channel::SpaceKind;
use crate::drivers::BoundDriver;
use crate::inbound_v2::{self, InboundV2Outcome};

/// How old a space's durable per-space reconciliation marker (`chan_cursors` `kind = 'sync'`)
/// must be before opening a conversation triggers an on-demand incremental `list_history` fetch
/// (5 minutes). Measured against reconciliation time—never `spaces.last_message`—so live messages
/// arriving after a reconnect never mask an unbackfilled middle gap.
pub const SPACE_HISTORY_STALE_TTL: Duration = Duration::from_secs(5 * 60);

/// Cooldown after a failed or cancelled on-demand history fetch before retrying the same space
/// (60 seconds), preventing repeated error storms on flaky networks.
pub const SPACE_HISTORY_ERROR_COOLDOWN: Duration = Duration::from_secs(60);

/// Boundary overlap subtracted from the previous timestamp anchor when querying `list_history`
/// (60 seconds) to absorb provider timestamp skew and boundary equality.
pub const SPACE_HISTORY_OVERLAP_MS: i64 = 60_000;

/// Maximum lookback horizon for an on-demand sync when a space has no recent local anchor (24 hours).
pub const SPACE_HISTORY_MAX_LOOKBACK_MS: i64 = 24 * 60 * 60_000;

/// Maximum time an interactive conversation-open request waits when a space has no local message
/// rows yet before continuing in the background and emitting `ChannelsEvent::Space` upon
/// completion (2 seconds). Spaces that already have local records start or coalesce in the
/// background immediately without waiting.
pub const SPACE_HISTORY_OPEN_WAIT: Duration = Duration::from_secs(2);

/// Page size requested from `ChannelDriver::list_history` during on-demand sync.
pub const SPACE_HISTORY_PAGE_LIMIT: u32 = 50;

/// Maximum pages fetched per space during a single on-demand sync (up to 500 messages).
pub const SPACE_HISTORY_MAX_PAGES: usize = 10;

/// Per-RPC deadline for on-demand `list_history` calls.
pub const SPACE_HISTORY_CALL_TIMEOUT: Duration = Duration::from_secs(15);

/// Maximum idle entries retained in the in-memory on-demand sync tracker before oldest idle
/// entries are evicted.
pub const SPACE_HISTORY_TRACKER_MAX_ENTRIES: usize = 4096;

/// Maximum `space_ids` accepted in a single manual `POST /channels/connections/{id}/backfill` call.
pub const BACKFILL_MAX_SPACES: usize = 100;

/// Default page cap per space for manual connection backfill when `max_pages` is omitted.
pub const BACKFILL_DEFAULT_MAX_PAGES: usize = 5;

/// Hard upper bound on `max_pages` per space in manual connection backfill (up to 1,000 msgs/space).
pub const BACKFILL_MAX_PAGES: usize = 20;

/// Page size requested per `list_history` call in manual connection backfill.
pub const BACKFILL_PAGE_LIMIT: u32 = 50;

/// Maximum `[from_ms, to_ms)` window permitted for one manual connection backfill request (7 days).
pub const BACKFILL_MAX_RANGE_MS: i64 = 7 * 24 * 60 * 60_000;

/// Per-RPC deadline for manual connection backfill `list_history` calls.
pub const BACKFILL_CALL_TIMEOUT: Duration = Duration::from_secs(15);

/// Timestamp precision (1 second) assigned to synthetic envelopes recovered via history backfill.
const BACKFILL_TIME_PRECISION_MS: u32 = 1000;

const STATE_RUNNING: u8 = 0;
const STATE_CALLER_TIMED_OUT: u8 = 1;
const STATE_DONE_NO_EVENT: u8 = 2;
const STATE_DONE_EMITTED: u8 = 3;

/// Per-space execution status reported by [`backfill_single_space`] and manual backfill.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SpaceBackfillStatus {
    Ok,
    Truncated,
    Failed,
    Cancelled,
}

impl SpaceBackfillStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Truncated => "truncated",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TruncationReason {
    /// Stopped cleanly at `max_pages` while `next_page_token` remained non-empty.
    PageCap,
    /// Stopped defensively because the provider repeated a `next_page_token`.
    DuplicatePageToken,
}

/// Result of running [`backfill_single_space`] for one remote space.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SingleSpaceBackfill {
    pub status: SpaceBackfillStatus,
    pub pages_fetched: usize,
    pub rpc_attempts: usize,
    pub fetched: usize,
    pub recovered: usize,
    pub duplicates: usize,
    pub alias_resolved: usize,
    pub dropped_unexpected_space: usize,
    pub error: Option<String>,
    pub error_code: Option<ChannelErrorCode>,
    pub(crate) space_id: Option<String>,
    pub(crate) oldest_seen_ms: Option<i64>,
    pub(crate) truncation_reason: Option<TruncationReason>,
    pub(crate) duration_ms: u64,
}

impl SingleSpaceBackfill {
    fn early(
        status: SpaceBackfillStatus,
        error: impl Into<String>,
        error_code: Option<ChannelErrorCode>,
        duration_ms: u64,
    ) -> Self {
        Self {
            status,
            pages_fetched: 0,
            rpc_attempts: 0,
            fetched: 0,
            recovered: 0,
            duplicates: 0,
            alias_resolved: 0,
            dropped_unexpected_space: 0,
            error: Some(error.into()),
            error_code,
            space_id: None,
            oldest_seen_ms: None,
            truncation_reason: None,
            duration_ms,
        }
    }
}

/// Configurable bounds for [`sync_space_if_stale_with_config`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SpaceHistorySyncConfig {
    pub stale_ttl: Duration,
    pub error_cooldown: Duration,
    pub overlap_ms: i64,
    pub max_lookback_ms: i64,
    pub open_wait: Duration,
    pub page_limit: u32,
    pub max_pages: usize,
    pub call_timeout: Duration,
}

impl Default for SpaceHistorySyncConfig {
    fn default() -> Self {
        Self {
            stale_ttl: SPACE_HISTORY_STALE_TTL,
            error_cooldown: SPACE_HISTORY_ERROR_COOLDOWN,
            overlap_ms: SPACE_HISTORY_OVERLAP_MS,
            max_lookback_ms: SPACE_HISTORY_MAX_LOOKBACK_MS,
            open_wait: SPACE_HISTORY_OPEN_WAIT,
            page_limit: SPACE_HISTORY_PAGE_LIMIT,
            max_pages: SPACE_HISTORY_MAX_PAGES,
            call_timeout: SPACE_HISTORY_CALL_TIMEOUT,
        }
    }
}

/// Outcome returned by [`Channels::sync_space_if_stale`] and
/// [`Channels::sync_space_if_stale_with_config`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SpaceSyncOutcome {
    Synced {
        recovered: usize,
        duplicates: usize,
        status: SpaceBackfillStatus,
    },
    Coalesced {
        recovered: usize,
        duplicates: usize,
        status: SpaceBackfillStatus,
    },
    /// Space already had local message rows; incremental sync continues in the background without
    /// blocking the open request and emits `ChannelsEvent::Space` if new messages are recovered.
    StartedInBackground,
    TimedOutInBackground,
    Cooldown,
    Fresh,
    Unavailable,
}

struct InFlightSync {
    rx: watch::Receiver<Option<SingleSpaceBackfill>>,
    notify_state: Arc<AtomicU8>,
}

#[derive(Default)]
struct SyncSlot {
    generation: u64,
    in_flight: Option<InFlightSync>,
    last_completed: Option<(String, i64)>,
    last_tail: Option<(String, channel_positions::SpaceSyncTail)>,
    cooldown_until_ms: i64,
}

/// Connection/space scoped single-flight and cooldown coordinator for on-demand history sync.
#[derive(Default)]
pub struct SpaceHistorySyncTracker {
    slots: Mutex<HashMap<(String, String), SyncSlot>>,
}

impl SpaceHistorySyncTracker {
    pub fn new() -> Self {
        Self::default()
    }

    fn lock_slots(&self) -> std::sync::MutexGuard<'_, HashMap<(String, String), SyncSlot>> {
        self.slots.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Bumps the space's monotonic generation and resets cached sync anchors/cooldowns so any
    /// concurrently running out-of-lock fetch discards its tracker writeback on completion.
    pub fn invalidate(&self, ws: &str, space_id: &str) {
        let mut slots = self.lock_slots();
        let slot = slots
            .entry((ws.to_owned(), space_id.to_owned()))
            .or_default();
        slot.generation = slot.generation.saturating_add(1);
        slot.in_flight = None;
        slot.last_completed = None;
        slot.last_tail = None;
        slot.cooldown_until_ms = 0;
    }

    /// Records completion of an explicit manual backfill so an immediately following conversation
    /// open enters cooldown without issuing a redundant RPC. Only advances `last_completed` when
    /// `reconciled_to_ms` is `Some(to_ms)` so narrow historical backfills do not mask older
    /// unreconciled gaps.
    pub fn record_manual_backfill(
        &self,
        ws: &str,
        space_id: &str,
        connection_id: &str,
        now_ms: i64,
        stale_ttl_ms: i64,
        reconciled_to_ms: Option<i64>,
    ) {
        let mut slots = self.lock_slots();
        let key = (ws.to_owned(), space_id.to_owned());
        if !slots.contains_key(&key) {
            evict_oldest_idle_if_full(&mut slots);
        }
        let slot = slots.entry(key).or_default();
        if slot.in_flight.is_some() {
            return;
        }
        if let Some(to_ms) = reconciled_to_ms {
            slot.last_completed = Some(match slot.last_completed.take() {
                Some((prev_conn, prev_ts)) if prev_conn == connection_id => {
                    (connection_id.to_owned(), prev_ts.max(to_ms))
                }
                _ => (connection_id.to_owned(), to_ms),
            });
            if matches!(
                slot.last_tail.as_ref(),
                Some((c, t)) if c == connection_id && to_ms >= t.to_ms
            ) {
                slot.last_tail = None;
            }
        }
        let until = now_ms.saturating_add(stale_ttl_ms);
        slot.cooldown_until_ms = slot.cooldown_until_ms.max(until);
    }
}

fn evict_oldest_idle_if_full(slots: &mut HashMap<(String, String), SyncSlot>) {
    if slots.len() < SPACE_HISTORY_TRACKER_MAX_ENTRIES {
        return;
    }
    if let Some(victim) = slots
        .iter()
        .filter(|(_, s)| s.in_flight.is_none())
        .min_by_key(|(_, s)| {
            let last_anchor = s
                .last_completed
                .as_ref()
                .map_or(0, |(_, ts)| *ts)
                .max(s.last_tail.as_ref().map_or(0, |(_, t)| t.to_ms));
            (s.cooldown_until_ms, last_anchor)
        })
        .map(|(k, _)| k.clone())
    {
        slots.remove(&victim);
    }
}

fn duration_to_ms(d: Duration) -> i64 {
    i64::try_from(d.as_millis()).unwrap_or(i64::MAX)
}

fn duration_ms_u64(d: Duration) -> u64 {
    u64::try_from(d.as_millis()).unwrap_or(u64::MAX)
}

enum AliasLookup {
    Resolved,
    Cancelled,
}

/// Resolves canonical identifiers for `space_ext_id` at most once per backfill call when a
/// provider answers under a canonical alias. Fails closed on errors, timeouts, or unsupported.
async fn resolve_canonical_space_aliases(
    bound: &BoundDriver,
    space_ext_id: &RemoteSpaceId,
    call_timeout: Duration,
    cancel: &CancellationToken,
    cache: &mut Option<HashSet<RemoteSpaceId>>,
) -> AliasLookup {
    if cache.is_some() {
        return AliasLookup::Resolved;
    }
    let mut aliases = HashSet::new();
    if bound.is_get_space_unsupported() {
        tracing::debug!(
            connection = bound.connection_id(),
            space = %space_ext_id,
            "channel.v2 history sync alias lookup skipped: get_space unsupported circuit open"
        );
        *cache = Some(aliases);
        return AliasLookup::Resolved;
    }
    let res = tokio::select! {
        _ = cancel.cancelled() => return AliasLookup::Cancelled,
        res = tokio::time::timeout(call_timeout, bound.driver().get_space(space_ext_id)) => res,
    };
    match res {
        Ok(Ok(meta)) => {
            let primary = meta.space_id.as_str().trim();
            if !primary.is_empty() {
                aliases.insert(RemoteSpaceId::new(primary));
            }
            if let Some(shared) = meta
                .shared_space_key
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                aliases.insert(RemoteSpaceId::new(shared));
            }
        }
        Ok(Err(err)) if err.code == ChannelErrorCode::CapabilityUnsupported => {
            bound.mark_get_space_unsupported();
            tracing::debug!(
                connection = bound.connection_id(),
                space = %space_ext_id,
                code = err.code.as_code(),
                "channel.v2 history sync alias lookup unsupported: {err}"
            );
        }
        Ok(Err(err)) => {
            tracing::debug!(
                connection = bound.connection_id(),
                space = %space_ext_id,
                code = err.code.as_code(),
                "channel.v2 history sync alias lookup failed: {err}"
            );
        }
        Err(_) => {
            tracing::debug!(
                connection = bound.connection_id(),
                space = %space_ext_id,
                "channel.v2 history sync alias lookup timed out"
            );
        }
    }
    *cache = Some(aliases);
    AliasLookup::Resolved
}

/// Fetches bounded history pages for one `space_ext_id` in `[from_ms, to_ms)` using `order`
/// (`Asc` or `Desc`) and ingests every message via [`inbound_v2::handle_envelope`] with
/// `is_backfill = true`. Existing local messages are skipped idempotently via `external_id` and
/// never terminate pagination early; when `order == HistoryOrder::Desc`, pagination stops once a
/// page's oldest message timestamp is strictly earlier than `from_ms` (i.e. older than
/// `max(last_reconciled_at - OVERLAP, now - LOOKBACK)`), when `next_page_token` is exhausted, or
/// when `max_pages` is reached.
#[allow(clippy::too_many_arguments)]
pub async fn backfill_single_space(
    ch: &Channels,
    ws: &str,
    connection_id: &str,
    bound: &BoundDriver,
    space_ext_id: &RemoteSpaceId,
    from_ms: i64,
    to_ms: i64,
    order: HistoryOrder,
    page_limit: u32,
    max_pages: usize,
    call_timeout: Duration,
    cancel: &CancellationToken,
    source: &'static str,
) -> SingleSpaceBackfill {
    let started = Instant::now();
    if cancel.is_cancelled() {
        return SingleSpaceBackfill::early(
            SpaceBackfillStatus::Cancelled,
            "cancelled",
            None,
            duration_ms_u64(started.elapsed()),
        );
    }
    if bound.hello().auth_state == AuthState::AuthRequired {
        return SingleSpaceBackfill::early(
            SpaceBackfillStatus::Failed,
            "driver auth required",
            Some(ChannelErrorCode::AuthRevoked),
            duration_ms_u64(started.elapsed()),
        );
    }
    if !driver_supports_history(bound) {
        return SingleSpaceBackfill::early(
            SpaceBackfillStatus::Failed,
            "driver does not support space history",
            Some(ChannelErrorCode::CapabilityUnsupported),
            duration_ms_u64(started.elapsed()),
        );
    }

    let mut page_token: Option<String> = None;
    let mut seen_tokens: HashSet<String> = HashSet::new();
    let mut pages_fetched = 0usize;
    let mut rpc_attempts = 0usize;
    let mut fetched = 0usize;
    let mut recovered = 0usize;
    let mut duplicates = 0usize;
    let mut alias_resolved = 0usize;
    let mut dropped_unexpected_space = 0usize;
    let mut canonical_aliases: Option<HashSet<RemoteSpaceId>> = None;
    let mut canonical_alias_logged = false;
    let mut ingest_errors = 0usize;
    let mut status = SpaceBackfillStatus::Ok;
    let mut truncation_reason: Option<TruncationReason> = None;
    let mut error: Option<String> = None;
    let mut error_code: Option<ChannelErrorCode> = None;
    let mut recovered_space_id: Option<String> = None;
    let mut oldest_seen_ms: Option<i64> = None;

    for page_idx in 0..max_pages {
        if cancel.is_cancelled() {
            status = SpaceBackfillStatus::Cancelled;
            error = Some("cancelled".to_owned());
            break;
        }
        let req = HistoryReq {
            space_id: space_ext_id.clone(),
            from_ms: TimestampMs::new(from_ms),
            to_ms: TimestampMs::new(to_ms),
            limit: page_limit,
            order,
            page_token: page_token.clone(),
        };
        rpc_attempts = rpc_attempts.saturating_add(1);
        let page_res = tokio::select! {
            _ = cancel.cancelled() => {
                status = SpaceBackfillStatus::Cancelled;
                error = Some("cancelled".to_owned());
                break;
            }
            res = tokio::time::timeout(call_timeout, bound.driver().list_history(req)) => res,
        };
        let page = match page_res {
            Ok(Ok(p)) => p,
            Ok(Err(err)) => {
                tracing::warn!(
                    connection = connection_id,
                    space = %space_ext_id,
                    source,
                    page = page_idx,
                    "channel.v2 history sync list_history failed: {err}"
                );
                status = SpaceBackfillStatus::Failed;
                error_code = Some(err.code);
                error = Some(err.to_string());
                break;
            }
            Err(_) => {
                tracing::warn!(
                    connection = connection_id,
                    space = %space_ext_id,
                    source,
                    page = page_idx,
                    "channel.v2 history sync list_history timed out"
                );
                status = SpaceBackfillStatus::Failed;
                error_code = Some(ChannelErrorCode::NetworkTimeout);
                error = Some("timed out".to_owned());
                break;
            }
        };
        pages_fetched = pages_fetched.saturating_add(1);
        fetched = fetched.saturating_add(page.messages.len());

        let mut page_oldest_ms: Option<i64> = None;
        let received_at = TimestampMs::new(ch.now());
        for (idx, mut msg) in page.messages.into_iter().enumerate() {
            if cancel.is_cancelled() {
                status = SpaceBackfillStatus::Cancelled;
                error = Some("cancelled".to_owned());
                break;
            }
            if msg.locator.space_id != *space_ext_id {
                match resolve_canonical_space_aliases(
                    bound,
                    space_ext_id,
                    call_timeout,
                    cancel,
                    &mut canonical_aliases,
                )
                .await
                {
                    AliasLookup::Cancelled => {
                        status = SpaceBackfillStatus::Cancelled;
                        error = Some("cancelled".to_owned());
                        break;
                    }
                    AliasLookup::Resolved => {}
                }
                let matched = canonical_aliases
                    .as_ref()
                    .is_some_and(|set| set.contains(&msg.locator.space_id));
                if !matched {
                    dropped_unexpected_space = dropped_unexpected_space.saturating_add(1);
                    tracing::warn!(
                        connection = connection_id,
                        expected_space = %space_ext_id,
                        got_space = %msg.locator.space_id,
                        source,
                        "channel.v2 history sync dropped message for unexpected space"
                    );
                    continue;
                }
                alias_resolved = alias_resolved.saturating_add(1);
                if !canonical_alias_logged {
                    canonical_alias_logged = true;
                    tracing::info!(
                        connection = connection_id,
                        requested_space = %space_ext_id,
                        canonical_space = %msg.locator.space_id,
                        source,
                        "channel.v2 history sync resolved canonical space alias"
                    );
                }
            }
            let occurred_at = msg.created_at;
            let occurred_ms = occurred_at.as_i64();
            page_oldest_ms = Some(page_oldest_ms.map_or(occurred_ms, |prev| prev.min(occurred_ms)));
            if occurred_ms >= from_ms && occurred_ms <= to_ms {
                oldest_seen_ms =
                    Some(oldest_seen_ms.map_or(occurred_ms, |prev| prev.min(occurred_ms)));
            }
            if order == HistoryOrder::Desc && occurred_ms < from_ms {
                continue;
            }
            // Mark every recovered message as backfill so inbound_v2/inbound never re-triggers
            // automation, rules, starred alerts, or LLM triage.
            msg.is_backfill = true;
            let eid_space = msg.locator.space_id.as_str();
            let eid = msg
                .locator
                .platform_id
                .as_ref()
                .map(|p| format!("gap:{eid_space}:{}", p.as_str()))
                .or_else(|| {
                    msg.locator
                        .source_id
                        .as_ref()
                        .map(|s| format!("gap:{eid_space}:{}", s.as_str()))
                })
                .unwrap_or_else(|| format!("gap:{eid_space}:{page_idx}:{idx}"));
            let env = InboundEnvelope {
                event_id: EventId::new(eid),
                cursor: None,
                occurred_at,
                time_precision_ms: BACKFILL_TIME_PRECISION_MS,
                received_at,
                payload: InboundEvent::MessageCreated(msg),
            };
            match inbound_v2::handle_envelope_with_timeout(ch, ws, bound, env, call_timeout).await {
                Ok(InboundV2Outcome::StoredMessage {
                    space_id,
                    duplicate: false,
                    ..
                }) => {
                    if recovered_space_id.is_none() && !space_id.is_empty() {
                        recovered_space_id = Some(space_id);
                    }
                    recovered = recovered.saturating_add(1);
                }
                Ok(InboundV2Outcome::StoredMessage {
                    duplicate: true, ..
                }) => {
                    // Existing messages skip idempotently and never stop descending pagination.
                    duplicates = duplicates.saturating_add(1);
                }
                Ok(_) => {}
                Err(err) => {
                    ingest_errors = ingest_errors.saturating_add(1);
                    tracing::warn!(
                        connection = connection_id,
                        space = %space_ext_id,
                        source,
                        "channel.v2 history sync inbound ingest error: {err}"
                    );
                    metrics::counter!(
                        "steve_channel_history_sync_errors_total",
                        "source" => source,
                    )
                    .increment(1);
                }
            }
        }
        let passed_floor =
            order == HistoryOrder::Desc && page_oldest_ms.is_some_and(|oldest| oldest < from_ms);
        if status == SpaceBackfillStatus::Cancelled || passed_floor {
            break;
        }

        match page.next_page_token {
            Some(tok) if !tok.trim().is_empty() => {
                if !seen_tokens.insert(tok.clone()) {
                    tracing::warn!(
                        connection = connection_id,
                        space = %space_ext_id,
                        source,
                        page = page_idx,
                        "channel.v2 history sync stopped on duplicate next_page_token"
                    );
                    if status == SpaceBackfillStatus::Ok {
                        status = SpaceBackfillStatus::Truncated;
                        truncation_reason = Some(TruncationReason::DuplicatePageToken);
                        error = Some("duplicate next_page_token".to_owned());
                    }
                    break;
                }
                if page_idx + 1 >= max_pages {
                    status = SpaceBackfillStatus::Truncated;
                    truncation_reason = Some(TruncationReason::PageCap);
                    break;
                }
                page_token = Some(tok);
            }
            _ => break,
        }
    }

    if ingest_errors > 0
        && matches!(
            status,
            SpaceBackfillStatus::Ok | SpaceBackfillStatus::Truncated
        )
    {
        status = SpaceBackfillStatus::Failed;
        truncation_reason = None;
        error = Some(format!("{ingest_errors} message ingest failure(s)"));
    }

    let elapsed = started.elapsed();
    let duration_ms = duration_ms_u64(elapsed);
    metrics::histogram!(
        "steve_channel_history_sync_duration_seconds",
        "source" => source,
    )
    .record(elapsed.as_secs_f64());
    if recovered > 0 {
        metrics::counter!(
            "steve_channel_history_sync_messages_total",
            "source" => source,
            "kind" => "recovered",
        )
        .increment(recovered as u64);
    }
    if duplicates > 0 {
        metrics::counter!(
            "steve_channel_history_sync_messages_total",
            "source" => source,
            "kind" => "duplicate",
        )
        .increment(duplicates as u64);
    }
    if alias_resolved > 0 {
        metrics::counter!(
            "steve_channel_history_sync_messages_total",
            "source" => source,
            "kind" => "canonical_alias",
        )
        .increment(alias_resolved as u64);
    }
    if dropped_unexpected_space > 0 {
        metrics::counter!(
            "steve_channel_history_sync_messages_total",
            "source" => source,
            "kind" => "dropped_unexpected_space",
        )
        .increment(dropped_unexpected_space as u64);
    }
    if alias_resolved > 0 || dropped_unexpected_space > 0 {
        tracing::debug!(
            connection = connection_id,
            space = %space_ext_id,
            source,
            recovered,
            duplicates,
            alias_resolved,
            dropped_unexpected_space,
            "channel.v2 history sync alias/drop summary"
        );
    }
    metrics::counter!(
        "steve_channel_history_sync_total",
        "source" => source,
        "outcome" => status.as_str(),
    )
    .increment(1);

    SingleSpaceBackfill {
        status,
        pages_fetched,
        rpc_attempts,
        fetched,
        recovered,
        duplicates,
        alias_resolved,
        dropped_unexpected_space,
        error,
        error_code,
        space_id: recovered_space_id,
        oldest_seen_ms,
        truncation_reason,
        duration_ms,
    }
}

pub(crate) fn driver_supports_history(bound: &BoundDriver) -> bool {
    bound.hello().auth_state != AuthState::AuthRequired
        && bound
            .effective_capabilities()
            .history
            .spec()
            .is_some_and(|h| h.supports_space_history)
}

async fn wait_watch(rx: &mut watch::Receiver<Option<SingleSpaceBackfill>>) -> SingleSpaceBackfill {
    loop {
        if let Some(res) = rx.borrow().clone() {
            return res;
        }
        if rx.changed().await.is_err() {
            return SingleSpaceBackfill::early(
                SpaceBackfillStatus::Cancelled,
                "history sync worker dropped",
                None,
                0,
            );
        }
    }
}

pub(crate) fn publish_space_event(ch: &Channels, ws: &str, space_id: &str) {
    ch.store().publish(steve_types::ChannelsEvent::Space {
        ws: ws.into(),
        id: space_id.into(),
        kind: steve_types::SpaceEventKind::Data,
    });
}

fn handle_caller_timeout(ch: &Channels, notify_state: &AtomicU8, ws: &str, space_id: &str) {
    match notify_state.compare_exchange(
        STATE_RUNNING,
        STATE_CALLER_TIMED_OUT,
        Ordering::AcqRel,
        Ordering::Acquire,
    ) {
        Ok(_) | Err(STATE_CALLER_TIMED_OUT) | Err(STATE_DONE_EMITTED) => {}
        Err(STATE_DONE_NO_EVENT) => {
            if notify_state
                .compare_exchange(
                    STATE_DONE_NO_EVENT,
                    STATE_DONE_EMITTED,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                )
                .is_ok()
            {
                publish_space_event(ch, ws, space_id);
            }
        }
        Err(_) => {}
    }
}

async fn wait_for_sync_completion(
    ch: &Channels,
    rx: &mut watch::Receiver<Option<SingleSpaceBackfill>>,
    notify_state: &AtomicU8,
    ws: &str,
    space_id: &str,
    open_wait: Duration,
    coalesced: bool,
) -> SpaceSyncOutcome {
    match tokio::time::timeout(open_wait, wait_watch(rx)).await {
        Ok(res) => {
            if coalesced {
                SpaceSyncOutcome::Coalesced {
                    recovered: res.recovered,
                    duplicates: res.duplicates,
                    status: res.status,
                }
            } else {
                SpaceSyncOutcome::Synced {
                    recovered: res.recovered,
                    duplicates: res.duplicates,
                    status: res.status,
                }
            }
        }
        Err(_) => {
            metrics::counter!(
                "steve_channel_history_sync_total",
                "source" => "on_demand",
                "outcome" => "timeout_background",
            )
            .increment(1);
            handle_caller_timeout(ch, notify_state, ws, space_id);
            SpaceSyncOutcome::TimedOutInBackground
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SyncWriteback {
    PromoteReconciled(i64),
    SaveTail(channel_positions::SpaceSyncTail),
    None,
}

fn compute_sync_writeback(
    res: &SingleSpaceBackfill,
    from_ms: i64,
    to_ms: i64,
    floor: i64,
    prior_reconciled_at: Option<i64>,
    prior_tail: Option<channel_positions::SpaceSyncTail>,
) -> SyncWriteback {
    let boundary = prior_reconciled_at
        .filter(|&r| r <= to_ms)
        .map_or(floor, |r| r.max(floor));
    let usable_prior_tail = prior_tail.filter(|t| t.from_ms <= t.to_ms && t.to_ms <= to_ms);
    match res.status {
        SpaceBackfillStatus::Ok => {
            let covered_from = match usable_prior_tail {
                Some(prev) if from_ms <= prev.to_ms => prev.from_ms.min(from_ms),
                _ => from_ms,
            };
            if covered_from <= boundary {
                SyncWriteback::PromoteReconciled(to_ms)
            } else {
                SyncWriteback::SaveTail(channel_positions::SpaceSyncTail {
                    from_ms: covered_from,
                    to_ms,
                })
            }
        }
        SpaceBackfillStatus::Truncated
            if res.truncation_reason == Some(TruncationReason::PageCap) =>
        {
            // Only timestamps strictly after `oldest_seen_ms` are guaranteed free of
            // same-millisecond page-split omissions at the truncation edge.
            let Some(oldest) = res.oldest_seen_ms.filter(|&ms| ms <= to_ms) else {
                return SyncWriteback::None;
            };
            let seg_from = oldest.saturating_add(1).min(to_ms);
            let covered_from = match usable_prior_tail {
                Some(prev) if seg_from <= prev.to_ms => prev.from_ms.min(seg_from),
                _ => seg_from,
            };
            if covered_from <= boundary {
                SyncWriteback::PromoteReconciled(to_ms)
            } else {
                SyncWriteback::SaveTail(channel_positions::SpaceSyncTail {
                    from_ms: covered_from,
                    to_ms,
                })
            }
        }
        _ => SyncWriteback::None,
    }
}

/// Checks if `space_id` is empty or stale locally and, when a visible `channel.v2` driver
/// supports space history, pulls an incremental slice from the provider under a single-flight lock
/// and cooldown. Callers with no local history wait up to `cfg.open_wait` (emitting
/// `ChannelsEvent::Space` if backgrounded); callers that already have local records return
/// `StartedInBackground` immediately and rely on `ChannelsEvent::Space` when messages are recovered.
pub async fn sync_space_if_stale_with_config(
    ch: &Channels,
    viewer: &Viewer,
    space_id: &str,
    cfg: SpaceHistorySyncConfig,
) -> SpaceSyncOutcome {
    let ws = viewer.ws.clone();
    let sid = space_id.to_owned();
    let v_owned = viewer.clone();
    let ch_read = ch.clone();
    let lookup = ch
        .modules()
        .blocking(move |_| {
            ch_read.store().read(|r| {
                if steve_store::Members::new(r)
                    .role(&ws, &v_owned.user)?
                    .is_none()
                {
                    return Ok(None);
                }
                let Some(mut space) = rows::get_in_workspace(r, &ws, &sid)? else {
                    return Ok(None);
                };
                if space.status != "active" {
                    return Ok(None);
                }
                let has_local_records =
                    steve_store::channel_message_repo::projection::has_any_in_space(r, &space.id)?;
                let voice = (!space.connection_id.is_empty()).then(|| space.connection_id.clone());
                let mut readers = rows::history_readers(r, &ws, &v_owned.user, &space)?;
                if let Some(ref v) = voice
                    && let Some(pos) = readers.iter().position(|(id, _)| id == v)
                {
                    let chosen = readers.remove(pos);
                    readers.insert(0, chosen);
                }
                space.connection_id = voice.unwrap_or_default();
                let mut out = Vec::with_capacity(readers.len());
                for (conn_id, adapter) in readers {
                    let state = channel_positions::space_sync_state(r, &conn_id, &space.id)?;
                    out.push((conn_id, adapter, state));
                }
                Ok(Some((space, has_local_records, out)))
            })
        })
        .await;

    let Ok(Some((space, has_local_records, readers))) = lookup else {
        metrics::counter!(
            "steve_channel_history_sync_total",
            "source" => "on_demand",
            "outcome" => "unavailable",
        )
        .increment(1);
        return SpaceSyncOutcome::Unavailable;
    };

    let selected = readers.into_iter().find_map(|(conn_id, _adapter, state)| {
        let bound = ch.drivers().get(&conn_id)?;
        driver_supports_history(&bound).then_some((conn_id, bound, state))
    });
    let Some((conn_id, bound, prior_state)) = selected else {
        metrics::counter!(
            "steve_channel_history_sync_total",
            "source" => "on_demand",
            "outcome" => "unavailable",
        )
        .increment(1);
        return SpaceSyncOutcome::Unavailable;
    };

    let stale_ttl_ms = duration_to_ms(cfg.stale_ttl).max(0);
    let error_cooldown_ms = duration_to_ms(cfg.error_cooldown).max(0);
    let now_ms = ch.now();

    enum LaunchPlan {
        Join {
            rx: watch::Receiver<Option<SingleSpaceBackfill>>,
            notify_state: Arc<AtomicU8>,
        },
        Early(SpaceSyncOutcome, &'static str),
        Spawn {
            generation: u64,
            from_ms: i64,
            to_ms: i64,
            floor: i64,
            prior_reconciled_at: Option<i64>,
            prior_tail: Option<channel_positions::SpaceSyncTail>,
            tx: watch::Sender<Option<SingleSpaceBackfill>>,
            rx: watch::Receiver<Option<SingleSpaceBackfill>>,
            notify_state: Arc<AtomicU8>,
        },
    }

    let plan = {
        let mut slots = ch.history_sync().lock_slots();
        let key = (viewer.ws.clone(), space.id.clone());
        if !slots.contains_key(&key) {
            evict_oldest_idle_if_full(&mut slots);
        }
        let slot = slots.entry(key).or_default();
        let slot_reconciled = slot
            .last_completed
            .as_ref()
            .and_then(|(c, ts)| (c == &conn_id).then_some(*ts));
        let effective_reconciled_at = match (prior_state.reconciled_at, slot_reconciled) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (a, b) => a.or(b),
        };
        let slot_tail = slot
            .last_tail
            .as_ref()
            .and_then(|(c, t)| (c == &conn_id).then_some(*t));
        let effective_tail = match (prior_state.tail, slot_tail) {
            (Some(a), Some(b)) => {
                if a.to_ms > b.to_ms || (a.to_ms == b.to_ms && a.from_ms <= b.from_ms) {
                    Some(a)
                } else {
                    Some(b)
                }
            }
            (a, b) => a.or(b),
        }
        .filter(|t| {
            t.from_ms <= t.to_ms && effective_reconciled_at.is_none_or(|rec| t.to_ms > rec)
        });
        let effective_anchor = match (effective_reconciled_at, effective_tail.map(|t| t.to_ms)) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (a, b) => a.or(b),
        };
        if let Some(ref active) = slot.in_flight {
            LaunchPlan::Join {
                rx: active.rx.clone(),
                notify_state: Arc::clone(&active.notify_state),
            }
        } else if now_ms < slot.cooldown_until_ms {
            LaunchPlan::Early(SpaceSyncOutcome::Cooldown, "cooldown")
        } else if let Some(anchor_ms) = effective_anchor
            && anchor_ms <= now_ms
            && now_ms.saturating_sub(anchor_ms) < stale_ttl_ms
        {
            LaunchPlan::Early(SpaceSyncOutcome::Fresh, "fresh")
        } else {
            let floor = now_ms.saturating_sub(cfg.max_lookback_ms).max(0);
            let from_ms = match effective_anchor {
                Some(a) if a <= now_ms => a.saturating_sub(cfg.overlap_ms).max(floor),
                // Unreconciled space (or backward clock skew): walk back to the full LOOKBACK
                // ceiling without letting recent live duplicates mask older gaps.
                _ => floor,
            };
            let to_ms = now_ms;
            if to_ms <= from_ms {
                LaunchPlan::Early(SpaceSyncOutcome::Fresh, "fresh")
            } else {
                slot.generation = slot.generation.saturating_add(1);
                let generation = slot.generation;
                let (tx, rx) = watch::channel(None);
                let notify_state = Arc::new(AtomicU8::new(STATE_RUNNING));
                slot.in_flight = Some(InFlightSync {
                    rx: rx.clone(),
                    notify_state: Arc::clone(&notify_state),
                });
                LaunchPlan::Spawn {
                    generation,
                    from_ms,
                    to_ms,
                    floor,
                    prior_reconciled_at: effective_reconciled_at,
                    prior_tail: effective_tail,
                    tx,
                    rx,
                    notify_state,
                }
            }
        }
    };

    match plan {
        LaunchPlan::Early(outcome, label) => {
            metrics::counter!(
                "steve_channel_history_sync_total",
                "source" => "on_demand",
                "outcome" => label,
            )
            .increment(1);
            if SpaceKind::parse(&space.kind).is_some_and(SpaceKind::is_group)
                && !ch.closed_token().is_cancelled()
                && bound.effective_hello().capabilities.audience.is_usable()
                && !bound.is_get_space_unsupported()
                && !ch
                    .group_avatar_backfill()
                    .is_suppressed(&conn_id, &space.external_id)
            {
                let space_id_bg = space.id.clone();
                let missing_avatar = ch
                    .store()
                    .read(|r| {
                        Ok::<_, steve_store::StoreError>(
                            steve_store::channel_spaces::v2::get_meta(r, &space_id_bg)?
                                .and_then(|m| m.avatar_asset_id)
                                .as_deref()
                                .is_none_or(|id| !crate::avatars::is_valid_avatar_asset_id(id)),
                        )
                    })
                    .unwrap_or(false);
                if missing_avatar {
                    let remote_id = RemoteSpaceId::new(space.external_id.clone());
                    let _ = crate::inbound_v2::spawn_group_avatar_backfill(
                        ch,
                        &viewer.ws,
                        &conn_id,
                        Arc::clone(&bound),
                        &remote_id,
                        "on_demand",
                        cfg.call_timeout,
                    );
                }
            }
            outcome
        }
        LaunchPlan::Join {
            mut rx,
            notify_state,
        } => {
            metrics::counter!(
                "steve_channel_history_sync_total",
                "source" => "on_demand",
                "outcome" => "coalesced",
            )
            .increment(1);
            if has_local_records {
                SpaceSyncOutcome::StartedInBackground
            } else {
                wait_for_sync_completion(
                    ch,
                    &mut rx,
                    &notify_state,
                    &viewer.ws,
                    &space.id,
                    cfg.open_wait,
                    true,
                )
                .await
            }
        }
        LaunchPlan::Spawn {
            generation,
            from_ms,
            to_ms,
            floor,
            prior_reconciled_at,
            prior_tail,
            tx,
            mut rx,
            notify_state,
        } => {
            let ch_bg = ch.clone();
            let ws_bg = viewer.ws.clone();
            let space_id_bg = space.id.clone();
            let is_group_bg = SpaceKind::parse(&space.kind).is_some_and(SpaceKind::is_group);
            let expected_ext = space.external_id.clone();
            let conn_bg = conn_id.clone();
            let bound_bg = Arc::clone(&bound);
            let notify_bg = Arc::clone(&notify_state);
            let cancel = ch.closed_token();

            struct OnDemandSlotGuard {
                ch: Channels,
                ws: String,
                space_id: String,
                generation: u64,
                committed: bool,
            }

            impl Drop for OnDemandSlotGuard {
                fn drop(&mut self) {
                    if self.committed {
                        return;
                    }
                    let mut slots = self.ch.history_sync().lock_slots();
                    if let Some(slot) = slots.get_mut(&(self.ws.clone(), self.space_id.clone()))
                        && slot.generation == self.generation
                    {
                        slot.in_flight = None;
                    }
                }
            }

            tokio::spawn(async move {
                let mut slot_guard = OnDemandSlotGuard {
                    ch: ch_bg.clone(),
                    ws: ws_bg.clone(),
                    space_id: space_id_bg.clone(),
                    generation,
                    committed: false,
                };
                // Re-verify space identity, status, active binding, and driver before RPC.
                let still_valid = ch_bg
                    .store()
                    .read(|r| {
                        Ok::<_, steve_store::StoreError>(
                            rows::get_in_workspace(r, &ws_bg, &space_id_bg)?.is_some_and(|s| {
                                s.status == "active" && s.external_id == expected_ext
                            }) && steve_store::channel_spaces::active_connections(r, &space_id_bg)?
                                .iter()
                                .any(|c| c == &conn_bg),
                        )
                    })
                    .unwrap_or(false)
                    && ch_bg.drivers().get(&conn_bg).is_some_and(|cur| {
                        Arc::ptr_eq(&cur, &bound_bg) && driver_supports_history(&cur)
                    });

                let res = if !still_valid {
                    SingleSpaceBackfill::early(
                        SpaceBackfillStatus::Cancelled,
                        "space or driver changed before backfill",
                        None,
                        0,
                    )
                } else {
                    let remote_id = RemoteSpaceId::new(expected_ext);
                    let hist_res = backfill_single_space(
                        &ch_bg,
                        &ws_bg,
                        &conn_bg,
                        &bound_bg,
                        &remote_id,
                        from_ms,
                        to_ms,
                        HistoryOrder::Desc,
                        cfg.page_limit,
                        cfg.max_pages,
                        cfg.call_timeout,
                        &cancel,
                        "on_demand",
                    )
                    .await;
                    if is_group_bg
                        && hist_res.status != SpaceBackfillStatus::Cancelled
                        && !cancel.is_cancelled()
                    {
                        tokio::select! {
                            _ = cancel.cancelled() => {}
                            res_ava = crate::inbound_v2::backfill_space_avatar_if_missing(
                                &ch_bg,
                                &ws_bg,
                                &conn_bg,
                                &bound_bg,
                                &remote_id,
                                "on_demand",
                                cfg.call_timeout,
                            ) => {
                                if let Err(err) = res_ava {
                                    tracing::debug!(
                                        space = %remote_id,
                                        conn = conn_bg,
                                        "on-demand group avatar backfill failed: {err}"
                                    );
                                }
                            }
                        }
                    }
                    hist_res
                };

                let writeback = compute_sync_writeback(
                    &res,
                    from_ms,
                    to_ms,
                    floor,
                    prior_reconciled_at,
                    prior_tail,
                );

                // Re-acquire lock and verify monotonic generation before writing tracker state.
                let committed_done_ms = {
                    let mut slots = ch_bg.history_sync().lock_slots();
                    if let Some(slot) = slots.get_mut(&(ws_bg.clone(), space_id_bg.clone())) {
                        if slot.generation != generation {
                            metrics::counter!(
                                "steve_channel_history_sync_total",
                                "source" => "on_demand",
                                "outcome" => "stale_generation",
                            )
                            .increment(1);
                            None
                        } else {
                            slot.in_flight = None;
                            let done_ms = ch_bg.now();
                            match writeback {
                                SyncWriteback::PromoteReconciled(ts) => {
                                    slot.last_completed = Some(match slot.last_completed.take() {
                                        Some((prev_conn, prev_ts)) if prev_conn == conn_bg => {
                                            (conn_bg.clone(), prev_ts.max(ts))
                                        }
                                        _ => (conn_bg.clone(), ts),
                                    });
                                    if matches!(
                                        slot.last_tail.as_ref(),
                                        Some((c, t)) if c == &conn_bg && ts >= t.to_ms
                                    ) {
                                        slot.last_tail = None;
                                    }
                                    slot.cooldown_until_ms = done_ms.saturating_add(stale_ttl_ms);
                                }
                                SyncWriteback::SaveTail(tail) => {
                                    let already_reconciled = slot
                                        .last_completed
                                        .as_ref()
                                        .is_some_and(|(c, ts)| c == &conn_bg && *ts >= tail.to_ms);
                                    if !already_reconciled
                                        && slot.last_tail.as_ref().is_none_or(|(c, prev)| {
                                            c != &conn_bg || tail.to_ms > prev.to_ms
                                        })
                                    {
                                        slot.last_tail = Some((conn_bg.clone(), tail));
                                    }
                                    slot.cooldown_until_ms = done_ms.saturating_add(stale_ttl_ms);
                                }
                                SyncWriteback::None => {
                                    let cooldown = match res.status {
                                        SpaceBackfillStatus::Ok
                                        | SpaceBackfillStatus::Truncated => stale_ttl_ms,
                                        SpaceBackfillStatus::Failed
                                        | SpaceBackfillStatus::Cancelled => error_cooldown_ms,
                                    };
                                    slot.cooldown_until_ms = done_ms.saturating_add(cooldown);
                                }
                            }
                            Some(done_ms)
                        }
                    } else {
                        None
                    }
                };
                slot_guard.committed = true;

                if let Some(done_ms) = committed_done_ms
                    && !matches!(writeback, SyncWriteback::None)
                {
                    let ch_persist = ch_bg.clone();
                    let ws_persist = ws_bg.clone();
                    let conn_persist = conn_bg.clone();
                    let space_persist = space_id_bg.clone();
                    if let Err(err) = ch_bg
                        .modules()
                        .blocking(move |_| {
                            let still_current = {
                                let slots = ch_persist.history_sync().lock_slots();
                                slots
                                    .get(&(ws_persist.clone(), space_persist.clone()))
                                    .is_some_and(|s| s.generation == generation)
                            };
                            if !still_current {
                                return Ok::<_, ApiError>(());
                            }
                            ch_persist.store().write(|w| match writeback {
                                SyncWriteback::PromoteReconciled(ts) => {
                                    channel_positions::save_space_reconciled_at(
                                        w,
                                        &ws_persist,
                                        &conn_persist,
                                        &space_persist,
                                        ts,
                                        done_ms,
                                    )
                                }
                                SyncWriteback::SaveTail(tail) => {
                                    channel_positions::save_space_sync_tail(
                                        w,
                                        &ws_persist,
                                        &conn_persist,
                                        &space_persist,
                                        tail,
                                        done_ms,
                                    )
                                }
                                SyncWriteback::None => Ok(false),
                            })?;
                            Ok::<_, ApiError>(())
                        })
                        .await
                    {
                        tracing::warn!(
                            connection = conn_bg,
                            space = space_id_bg,
                            "failed to persist space reconciliation timestamp: {err}"
                        );
                    }
                }

                tracing::info!(
                    space = %space_id_bg,
                    status = res.status.as_str(),
                    pages = res.pages_fetched,
                    fetched = res.fetched,
                    recovered = res.recovered,
                    duration_ms = res.duration_ms,
                    has_gap = matches!(writeback, SyncWriteback::SaveTail(_)),
                    stale_generation = committed_done_ms.is_none(),
                    "on-demand history sync completed"
                );

                // Publish completion event and finalize `notify_bg` before waking `rx` so a
                // foreground caller observing `Synced` / `Coalesced` cannot drain events and start
                // a follow-up sync before this sync's `ChannelsEvent::Space` has been emitted.
                if committed_done_ms.is_some() {
                    if res.recovered > 0 {
                        notify_bg.store(STATE_DONE_EMITTED, Ordering::Release);
                        publish_space_event(&ch_bg, &ws_bg, &space_id_bg);
                    } else if matches!(
                        res.status,
                        SpaceBackfillStatus::Ok | SpaceBackfillStatus::Truncated
                    ) && notify_bg
                        .compare_exchange(
                            STATE_RUNNING,
                            STATE_DONE_NO_EVENT,
                            Ordering::AcqRel,
                            Ordering::Acquire,
                        )
                        .is_err()
                        && notify_bg
                            .compare_exchange(
                                STATE_CALLER_TIMED_OUT,
                                STATE_DONE_EMITTED,
                                Ordering::AcqRel,
                                Ordering::Acquire,
                            )
                            .is_ok()
                    {
                        publish_space_event(&ch_bg, &ws_bg, &space_id_bg);
                    } else if matches!(
                        res.status,
                        SpaceBackfillStatus::Failed | SpaceBackfillStatus::Cancelled
                    ) {
                        notify_bg.store(STATE_DONE_EMITTED, Ordering::Release);
                    }
                }

                let _ = tx.send(Some(res.clone()));
            });

            if has_local_records {
                metrics::counter!(
                    "steve_channel_history_sync_total",
                    "source" => "on_demand",
                    "outcome" => "background",
                )
                .increment(1);
                SpaceSyncOutcome::StartedInBackground
            } else {
                wait_for_sync_completion(
                    ch,
                    &mut rx,
                    &notify_state,
                    &viewer.ws,
                    &space.id,
                    cfg.open_wait,
                    false,
                )
                .await
            }
        }
    }
}

/// Structured request body for `POST /api/channels/connections/{id}/backfill`.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConnectionBackfillRequest {
    pub space_ids: Vec<String>,
    pub from_ms: i64,
    pub to_ms: i64,
    #[serde(default)]
    pub max_pages: Option<usize>,
}

/// Per-space result returned inside [`ConnectionBackfillResult`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SpaceBackfillOutcome {
    pub space_id: String,
    pub external_id: String,
    pub status: SpaceBackfillStatus,
    pub pages: usize,
    pub recovered: usize,
    pub duplicates: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Aggregate result returned by [`backfill_connection`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ConnectionBackfillResult {
    pub connection_id: String,
    pub from_ms: i64,
    pub to_ms: i64,
    pub max_pages: usize,
    pub total_spaces: usize,
    pub succeeded_spaces: usize,
    pub truncated_spaces: usize,
    pub failed_spaces: usize,
    pub recovered: usize,
    pub duplicates: usize,
    pub spaces: Vec<SpaceBackfillOutcome>,
}

/// Owner-only, bounded manual history backfill over explicit Hub `space_ids` bound to
/// `connection_id` over `[from_ms, to_ms)`. Always writes a `channel.backfill` audit entry
/// (including partial/incomplete space lists) and emits `ChannelsEvent::Space` for spaces with
/// recovered messages.
pub async fn backfill_connection(
    ch: &Channels,
    who: &Caller,
    connection_id: &str,
    req: ConnectionBackfillRequest,
) -> ApiResult<ConnectionBackfillResult> {
    let viewer = ch.modules().viewer(who)?;
    if viewer.is_service() {
        return Err(ApiError::Forbidden(steve_i18n::t!(
            "channels.error.backfill_owner_only"
        )));
    }
    let ch_auth = ch.clone();
    let ws_auth = who.ws.clone();
    let me_auth = who.me.clone();
    let is_owner = ch
        .modules()
        .blocking(move |_| {
            Ok::<_, ApiError>(
                ch_auth
                    .store()
                    .read(|r| steve_store::approval::owner(r, &ws_auth, &me_auth))?,
            )
        })
        .await?;
    if !is_owner {
        return Err(ApiError::Forbidden(steve_i18n::t!(
            "channels.error.backfill_owner_only"
        )));
    }

    // Also verifies connection belongs to `who.ws` and honors personal-connection isolation.
    let _conn = ch
        .connections()
        .get(who, connection_id)
        .map_err(|_| ApiError::not_found("连接"))?;

    if req.space_ids.is_empty() {
        return Err(ApiError::invalid("space_ids"));
    }
    if req.space_ids.len() > BACKFILL_MAX_SPACES {
        return Err(ApiError::rule(steve_i18n::t!(
            "channels.error.backfill_too_many_spaces",
            max = BACKFILL_MAX_SPACES
        )));
    }
    let mut dedup_spaces = Vec::with_capacity(req.space_ids.len());
    let mut seen_spaces = HashSet::with_capacity(req.space_ids.len());
    for raw in &req.space_ids {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(ApiError::invalid("space_ids"));
        }
        if seen_spaces.insert(trimmed.to_owned()) {
            dedup_spaces.push(trimmed.to_owned());
        }
    }

    if req.from_ms < 0 || req.to_ms <= req.from_ms {
        return Err(ApiError::rule(steve_i18n::t!(
            "channels.error.backfill_range"
        )));
    }
    if req.to_ms.saturating_sub(req.from_ms) > BACKFILL_MAX_RANGE_MS {
        return Err(ApiError::rule(steve_i18n::t!(
            "channels.error.backfill_range_long",
            days = BACKFILL_MAX_RANGE_MS / 86_400_000
        )));
    }

    let max_pages = req.max_pages.unwrap_or(BACKFILL_DEFAULT_MAX_PAGES);
    if !(1..=BACKFILL_MAX_PAGES).contains(&max_pages) {
        return Err(ApiError::invalid("max_pages"));
    }

    let ch_resolve = ch.clone();
    let ws_resolve = who.ws.clone();
    let conn_resolve = connection_id.to_owned();
    let resolved_spaces: Vec<(String, String)> = ch
        .modules()
        .blocking(move |_| {
            ch_resolve.store().read(|r| {
                let mut out = Vec::with_capacity(dedup_spaces.len());
                for sid in &dedup_spaces {
                    let row = rows::get_in_workspace(r, &ws_resolve, sid)?
                        .ok_or_else(|| ApiError::not_found("空间"))?;
                    if row.status != "active"
                        || !steve_store::channel_spaces::active_connections(r, &row.id)?
                            .iter()
                            .any(|c| c == &conn_resolve)
                    {
                        return Err(ApiError::rule(steve_i18n::t!(
                            "channels.error.backfill_space_not_on_connection",
                            space = sid
                        )));
                    }
                    out.push((row.id, row.external_id));
                }
                Ok(out)
            })
        })
        .await?;

    let Some(bound) = ch.drivers().get(connection_id) else {
        return Err(ApiError::conflict(steve_i18n::t!(
            "channels.error.backfill_offline"
        )));
    };
    if bound.hello().auth_state == AuthState::AuthRequired {
        return Err(ApiError::conflict(steve_i18n::t!(
            "channels.error.backfill_offline"
        )));
    }
    if !bound
        .effective_capabilities()
        .history
        .spec()
        .is_some_and(|h| h.supports_space_history)
    {
        return Err(ApiError::rule(steve_i18n::t!(
            "channels.error.backfill_unsupported"
        )));
    }

    let cancel = ch.closed_token();
    let stale_ttl_ms = duration_to_ms(SPACE_HISTORY_STALE_TTL).max(0);
    let mut outcomes = Vec::with_capacity(resolved_spaces.len());
    let mut succeeded_spaces = 0usize;
    let mut truncated_spaces = 0usize;
    let mut failed_spaces = 0usize;
    let mut recovered_total = 0usize;
    let mut duplicates_total = 0usize;
    let mut incomplete_spaces: Vec<Value> = Vec::new();

    for (space_id, external_id) in &resolved_spaces {
        let driver_bound = ch
            .drivers()
            .get(connection_id)
            .is_some_and(|cur| Arc::ptr_eq(&cur, &bound) && driver_supports_history(&cur));
        let single = if !driver_bound {
            SingleSpaceBackfill::early(
                SpaceBackfillStatus::Failed,
                "connection session changed during backfill",
                None,
                0,
            )
        } else {
            let space_still_active = ch
                .store()
                .read(|r| {
                    Ok::<_, steve_store::StoreError>(
                        rows::get_in_workspace(r, &who.ws, space_id)?
                            .is_some_and(|s| s.status == "active" && s.external_id == *external_id)
                            && steve_store::channel_spaces::active_connections(r, space_id)?
                                .iter()
                                .any(|c| c == connection_id),
                    )
                })
                .unwrap_or(false);
            if !space_still_active {
                SingleSpaceBackfill::early(
                    SpaceBackfillStatus::Failed,
                    "space status or binding changed during backfill",
                    None,
                    0,
                )
            } else {
                let remote = RemoteSpaceId::new(external_id.clone());
                backfill_single_space(
                    ch,
                    &who.ws,
                    connection_id,
                    &bound,
                    &remote,
                    req.from_ms,
                    req.to_ms,
                    HistoryOrder::Asc,
                    BACKFILL_PAGE_LIMIT,
                    max_pages,
                    BACKFILL_CALL_TIMEOUT,
                    &cancel,
                    "manual_backfill",
                )
                .await
            }
        };

        recovered_total = recovered_total.saturating_add(single.recovered);
        duplicates_total = duplicates_total.saturating_add(single.duplicates);
        match single.status {
            SpaceBackfillStatus::Ok => {
                succeeded_spaces = succeeded_spaces.saturating_add(1);
                let done_now = ch.now();
                let reconciled_to_ms = req.to_ms.min(done_now);
                let ch_rec = ch.clone();
                let ws_check = who.ws.clone();
                let conn_check = connection_id.to_owned();
                let sid_check = space_id.clone();
                let from_ms = req.from_ms;
                let promoted_to_ms = ch
                    .modules()
                    .blocking(move |_| {
                        let existing = ch_rec.store().read(|r| {
                            channel_positions::space_sync_state(r, &conn_check, &sid_check)
                        })?;
                        let full = reconciled_to_ms > from_ms
                            && (from_ms <= done_now.saturating_sub(SPACE_HISTORY_MAX_LOOKBACK_MS)
                                || existing.reconciled_at.is_some_and(|r| from_ms <= r));
                        let target_to_ms = if full {
                            match existing.tail {
                                Some(t) if t.from_ms <= reconciled_to_ms => {
                                    reconciled_to_ms.max(t.to_ms).min(done_now)
                                }
                                _ => reconciled_to_ms,
                            }
                        } else {
                            return Ok::<_, ApiError>(None);
                        };
                        ch_rec.store().write(|w| {
                            channel_positions::save_space_reconciled_at(
                                w,
                                &ws_check,
                                &conn_check,
                                &sid_check,
                                target_to_ms,
                                done_now,
                            )
                        })?;
                        Ok::<_, ApiError>(Some(target_to_ms))
                    })
                    .await
                    .unwrap_or_else(|err| {
                        tracing::warn!(
                            connection = connection_id,
                            space = space_id,
                            "failed to persist space reconciliation after manual backfill: {err}"
                        );
                        None
                    });
                if reconciled_to_ms >= done_now.saturating_sub(stale_ttl_ms) {
                    let recorded_to =
                        promoted_to_ms.filter(|&p| p >= done_now.saturating_sub(stale_ttl_ms));
                    ch.history_sync().record_manual_backfill(
                        &who.ws,
                        space_id,
                        connection_id,
                        done_now,
                        stale_ttl_ms,
                        recorded_to,
                    );
                }
            }
            SpaceBackfillStatus::Truncated => {
                truncated_spaces = truncated_spaces.saturating_add(1);
                incomplete_spaces.push(json!({
                    "space_id": space_id,
                    "status": single.status.as_str(),
                }));
            }
            SpaceBackfillStatus::Failed | SpaceBackfillStatus::Cancelled => {
                failed_spaces = failed_spaces.saturating_add(1);
                incomplete_spaces.push(json!({
                    "space_id": space_id,
                    "status": single.status.as_str(),
                }));
            }
        }
        if single.recovered > 0 {
            publish_space_event(ch, &who.ws, space_id);
        }
        outcomes.push(SpaceBackfillOutcome {
            space_id: space_id.clone(),
            external_id: external_id.clone(),
            status: single.status,
            pages: single.pages_fetched,
            recovered: single.recovered,
            duplicates: single.duplicates,
            error: single.error,
        });
    }

    if !incomplete_spaces.is_empty() {
        tracing::warn!(
            connection = connection_id,
            succeeded = succeeded_spaces,
            truncated = truncated_spaces,
            failed = failed_spaces,
            "channel.backfill completed with incomplete spaces"
        );
    }

    let audited_space_ids: Vec<String> = outcomes.iter().map(|s| s.space_id.clone()).collect();
    let audit_detail = json!({
        "from_ms": req.from_ms,
        "to_ms": req.to_ms,
        "max_pages": max_pages,
        "total_spaces": outcomes.len(),
        "succeeded_spaces": succeeded_spaces,
        "truncated_spaces": truncated_spaces,
        "failed_spaces": failed_spaces,
        "recovered": recovered_total,
        "duplicates": duplicates_total,
        "space_ids": audited_space_ids,
        "incomplete_spaces": incomplete_spaces,
    });
    let ch_audit = ch.clone();
    let ws_audit = who.ws.clone();
    let actor_audit = who.me.clone();
    let conn_audit = connection_id.to_owned();
    ch.modules()
        .blocking(move |_| {
            ch_audit.store().write(|tx| {
                steve_store::audit_repo::record(
                    tx,
                    &ws_audit,
                    &actor_audit,
                    "channel.backfill",
                    &conn_audit,
                    &audit_detail,
                )
            })?;
            Ok(())
        })
        .await?;

    metrics::counter!("steve_channel_manual_backfill_runs_total").increment(1);

    Ok(ConnectionBackfillResult {
        connection_id: connection_id.to_owned(),
        from_ms: req.from_ms,
        to_ms: req.to_ms,
        max_pages,
        total_spaces: outcomes.len(),
        succeeded_spaces,
        truncated_spaces,
        failed_spaces,
        recovered: recovered_total,
        duplicates: duplicates_total,
        spaces: outcomes,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn backfill_res(
        status: SpaceBackfillStatus,
        oldest_seen_ms: Option<i64>,
        truncation_reason: Option<TruncationReason>,
    ) -> SingleSpaceBackfill {
        SingleSpaceBackfill {
            status,
            pages_fetched: 1,
            rpc_attempts: 1,
            fetched: 50,
            recovered: 50,
            duplicates: 0,
            alias_resolved: 0,
            dropped_unexpected_space: 0,
            error: None,
            error_code: None,
            space_id: None,
            oldest_seen_ms,
            truncation_reason,
            duration_ms: 12,
        }
    }

    #[test]
    fn compute_sync_writeback_covers_ok_page_cap_duplicate_token_burst_and_promotion() {
        let floor = 1_000_000;
        let to_1 = 2_000_000;

        // 1. Normal full Ok reaching boundary -> PromoteReconciled(to_ms).
        assert_eq!(
            compute_sync_writeback(
                &backfill_res(SpaceBackfillStatus::Ok, Some(1_100_000), None),
                floor,
                to_1,
                floor,
                None,
                None,
            ),
            SyncWriteback::PromoteReconciled(to_1)
        );

        // 2. PageCap truncated above boundary -> SaveTail(oldest + 1, to_ms).
        assert_eq!(
            compute_sync_writeback(
                &backfill_res(
                    SpaceBackfillStatus::Truncated,
                    Some(1_600_000),
                    Some(TruncationReason::PageCap),
                ),
                floor,
                to_1,
                floor,
                None,
                None,
            ),
            SyncWriteback::SaveTail(channel_positions::SpaceSyncTail {
                from_ms: 1_600_001,
                to_ms: to_1,
            })
        );

        // 2b. PageCap truncated with oldest == boundary -> cannot prove same-ms split didn't omit
        //     events at `boundary`, so saves tail starting at `boundary + 1` rather than promoting.
        assert_eq!(
            compute_sync_writeback(
                &backfill_res(
                    SpaceBackfillStatus::Truncated,
                    Some(floor),
                    Some(TruncationReason::PageCap),
                ),
                floor,
                to_1,
                floor,
                None,
                None,
            ),
            SyncWriteback::SaveTail(channel_positions::SpaceSyncTail {
                from_ms: floor + 1,
                to_ms: to_1,
            })
        );

        // 3. Incremental Ok after PageCap keeps prior gap open (`SaveTail` extending `to_ms`).
        let tail_1 = channel_positions::SpaceSyncTail {
            from_ms: 1_600_001,
            to_ms: to_1,
        };
        let to_2 = 2_300_000;
        assert_eq!(
            compute_sync_writeback(
                &backfill_res(SpaceBackfillStatus::Ok, Some(1_950_000), None),
                to_1 - 60_000,
                to_2,
                floor,
                None,
                Some(tail_1),
            ),
            SyncWriteback::SaveTail(channel_positions::SpaceSyncTail {
                from_ms: 1_600_001,
                to_ms: to_2,
            })
        );

        // 4. Tail gap ages out past new 24h lookback floor -> promotes reconciled_at cleanly.
        let aged_floor = 1_700_000;
        let to_3 = 2_700_000;
        assert_eq!(
            compute_sync_writeback(
                &backfill_res(SpaceBackfillStatus::Ok, Some(2_250_000), None),
                to_2 - 60_000,
                to_3,
                aged_floor,
                None,
                Some(channel_positions::SpaceSyncTail {
                    from_ms: 1_600_001,
                    to_ms: to_2,
                }),
            ),
            SyncWriteback::PromoteReconciled(to_3)
        );

        // 5. Burst PageCap disjoint from prior tail (oldest + 1 > prior.to_ms) replaces tail
        //    with the newest contiguous segment instead of bridging a second middle hole.
        assert_eq!(
            compute_sync_writeback(
                &backfill_res(
                    SpaceBackfillStatus::Truncated,
                    Some(2_100_000),
                    Some(TruncationReason::PageCap),
                ),
                to_1 - 60_000,
                to_2,
                floor,
                Some(900_000),
                Some(tail_1),
            ),
            SyncWriteback::SaveTail(channel_positions::SpaceSyncTail {
                from_ms: 2_100_001,
                to_ms: to_2,
            })
        );

        // 6. DuplicatePageToken, empty PageCap, Failed, and Cancelled never write anchors.
        for res in [
            backfill_res(
                SpaceBackfillStatus::Truncated,
                Some(1_900_000),
                Some(TruncationReason::DuplicatePageToken),
            ),
            backfill_res(
                SpaceBackfillStatus::Truncated,
                None,
                Some(TruncationReason::PageCap),
            ),
            backfill_res(SpaceBackfillStatus::Failed, Some(1_900_000), None),
            backfill_res(SpaceBackfillStatus::Cancelled, Some(1_900_000), None),
        ] {
            assert_eq!(
                compute_sync_writeback(&res, floor, to_1, floor, None, Some(tail_1)),
                SyncWriteback::None,
                "unexpected writeback for {res:?}"
            );
        }
    }
}
