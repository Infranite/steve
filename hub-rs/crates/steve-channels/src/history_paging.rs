//! Bounded, single-flight, member-accessible backward remote paging for `GET /conversations/:space/record`.
//!
//! Used only after local SQLite records are exhausted (`has_more == false`) and the caller passes
//! `include_remote=true` (scrolling to the top of a conversation or clicking load-earlier). Unlike
//! owner-only manual backfill (`POST /channels/connections/{id}/backfill`, capped at 7 days), any
//! workspace member who can view the space via `shown_space` and has a visible reader via
//! `rows::history_readers` may page backward up to the driver's advertised retention floor.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::Serialize;
use serde_json::{Value, json};
use steve_channel_api::{
    AuthState, ChannelErrorCode, EventId, HistoryOrder, HistoryReq, InboundEnvelope, InboundEvent,
    RemoteSpaceId, TimestampMs,
};
use steve_modules::ApiError;
use steve_store::base::Viewer;
use steve_store::channel_spaces::rows;
use steve_store::connections::v2 as conn_v2;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use crate::drivers::BoundDriver;
use crate::history_sync::driver_supports_history;
use crate::inbound_v2::{self, InboundV2Outcome};
use crate::{ChannelResult, Channels};

/// Default record page size requested from `ChannelDriver::list_history` during scroll-up paging.
pub const OLDER_HISTORY_DEFAULT_LIMIT: usize = 50;

/// Maximum per-request message limit accepted for backward remote record paging.
pub const OLDER_HISTORY_MAX_LIMIT: usize = 100;

/// Maximum remote `list_history` pages fetched during a single interactive `record` request.
pub const OLDER_HISTORY_MAX_PAGES_PER_REQUEST: usize = 3;

/// Per-RPC timeout for remote `list_history` and alias `get_space` lookups while paging backward.
pub const OLDER_HISTORY_CALL_TIMEOUT: Duration = Duration::from_secs(15);

/// Maximum wait for coalesced followers joining an in-flight backward remote paging leader
/// (covers `OLDER_HISTORY_MAX_PAGES_PER_REQUEST` sequential calls plus ingest overhead).
pub const OLDER_HISTORY_COALESCE_WAIT_TIMEOUT: Duration = Duration::from_secs(50);

/// How long an exhausted backward-history boundary remains cached per `(workspace, space)`
/// before re-probing the provider (10 minutes).
pub const OLDER_HISTORY_EXHAUSTED_TTL: Duration = Duration::from_secs(600);

/// Maximum idle entries kept in [`OlderHistoryPager`] before expired or oldest idle entries are evicted.
pub const OLDER_HISTORY_TRACKER_MAX_ENTRIES: usize = 4096;

/// Maximum UTF-8 byte length accepted for `remote_page_token` query parameters.
pub const REMOTE_PAGE_TOKEN_MAX_BYTES: usize = 1024;

/// Timestamp precision (1 second) assigned to recovered remote history envelopes.
const BACKFILL_TIME_PRECISION_MS: u32 = 1000;

/// Continuation boundary for fetching older messages from the upstream channel driver.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RemoteBeforeCursor {
    pub before_ms: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub page_token: Option<String>,
}

/// Machine-readable status of remote backward paging attached to conversation record responses.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RemoteHistoryStatus {
    Idle,
    Fetched,
    Exhausted,
    Unsupported,
    Unavailable,
    Error,
}

/// Metadata attached to `GET /conversations/:space/record` responses describing whether older
/// provider history may exist or whether the beginning of accessible history has been reached.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RemoteHistoryMeta {
    pub remote_more: bool,
    pub remote_next: Option<RemoteBeforeCursor>,
    pub history_end: bool,
    pub remote_status: RemoteHistoryStatus,
}

impl RemoteHistoryMeta {
    pub const fn idle(next: Option<RemoteBeforeCursor>) -> Self {
        Self {
            remote_more: next.is_some(),
            remote_next: next,
            history_end: false,
            remote_status: RemoteHistoryStatus::Idle,
        }
    }

    pub const fn fetched(next: RemoteBeforeCursor) -> Self {
        Self {
            remote_more: true,
            remote_next: Some(next),
            history_end: false,
            remote_status: RemoteHistoryStatus::Fetched,
        }
    }

    pub const fn exhausted() -> Self {
        Self {
            remote_more: false,
            remote_next: None,
            history_end: true,
            remote_status: RemoteHistoryStatus::Exhausted,
        }
    }

    pub const fn unsupported() -> Self {
        Self {
            remote_more: false,
            remote_next: None,
            history_end: true,
            remote_status: RemoteHistoryStatus::Unsupported,
        }
    }

    pub const fn unavailable(next: Option<RemoteBeforeCursor>) -> Self {
        Self {
            remote_more: next.is_some(),
            remote_next: next,
            history_end: false,
            remote_status: RemoteHistoryStatus::Unavailable,
        }
    }

    pub const fn error(next: Option<RemoteBeforeCursor>) -> Self {
        Self {
            remote_more: next.is_some(),
            remote_next: next,
            history_end: false,
            remote_status: RemoteHistoryStatus::Error,
        }
    }
}

/// Inserts [`RemoteHistoryMeta`] fields directly onto a JSON conversation record page object.
pub fn attach_remote_meta(payload: &mut Value, meta: &RemoteHistoryMeta) {
    if let Some(obj) = payload.as_object_mut() {
        obj.insert("remote_more".to_owned(), json!(meta.remote_more));
        obj.insert("remote_next".to_owned(), json!(&meta.remote_next));
        obj.insert("history_end".to_owned(), json!(meta.history_end));
        obj.insert("remote_status".to_owned(), json!(meta.remote_status));
    }
}

#[derive(Clone)]
struct ExhaustedEntry {
    exhausted_before_ms: i64,
    until_ms: i64,
}

#[derive(Default)]
struct OlderSlot {
    in_flight: Option<(i64, watch::Receiver<Option<RemoteHistoryMeta>>)>,
    exhausted: Option<ExhaustedEntry>,
}

/// Per-`(workspace_id, space_id, conn_id)` single-flight coordinator and bounded exhaustion cache
/// for backward remote history paging.
#[derive(Default)]
pub struct OlderHistoryPager {
    slots: Mutex<HashMap<(String, String, String), OlderSlot>>,
}

impl OlderHistoryPager {
    pub fn new() -> Self {
        Self::default()
    }

    fn lock_slots(
        &self,
    ) -> std::sync::MutexGuard<'_, HashMap<(String, String, String), OlderSlot>> {
        self.slots.lock().unwrap_or_else(|e| e.into_inner())
    }
}

fn evict_older_slots_if_full(
    slots: &mut HashMap<(String, String, String), OlderSlot>,
    now_ms: i64,
) {
    if slots.len() < OLDER_HISTORY_TRACKER_MAX_ENTRIES {
        return;
    }
    slots.retain(|_, slot| {
        slot.in_flight.is_some() || slot.exhausted.as_ref().is_some_and(|e| e.until_ms > now_ms)
    });
    if slots.len() < OLDER_HISTORY_TRACKER_MAX_ENTRIES {
        return;
    }
    if let Some(victim) = slots
        .iter()
        .filter(|(_, s)| s.in_flight.is_none())
        .min_by_key(|(_, s)| s.exhausted.as_ref().map_or(0, |e| e.until_ms))
        .map(|(k, _)| k.clone())
    {
        slots.remove(&victim);
    }
}

enum SpaceReaderState {
    Ready {
        space_ext_id: RemoteSpaceId,
        conn_id: String,
        bound: Arc<BoundDriver>,
    },
    Unavailable,
    Unsupported,
}

async fn resolve_reader_state(
    ch: &Channels,
    viewer: &Viewer,
    space_id: &str,
) -> ChannelResult<SpaceReaderState> {
    let ws = viewer.ws.clone();
    let user = viewer.user.clone();
    let sid = space_id.to_owned();
    let ch_read = ch.clone();

    let (space_active, external_id, readers) = ch
        .modules()
        .blocking(move |_| {
            ch_read.store().read(|r| {
                if steve_store::Members::new(r).role(&ws, &user)?.is_none() {
                    return Err(ApiError::not_found("对话"));
                }
                let space = rows::get_in_workspace(r, &ws, &sid)?
                    .ok_or_else(|| ApiError::not_found("对话"))?;
                if space.status != "active" {
                    return Ok((false, space.external_id, Vec::new()));
                }
                let voice = (!space.connection_id.is_empty()).then(|| space.connection_id.clone());
                let mut visible_readers = rows::history_readers(r, &ws, &user, &space)?;
                if let Some(ref v) = voice
                    && let Some(pos) = visible_readers.iter().position(|(id, _)| id == v)
                {
                    let chosen = visible_readers.remove(pos);
                    visible_readers.insert(0, chosen);
                }
                let mut out = Vec::with_capacity(visible_readers.len());
                for (conn_id, adapter) in visible_readers {
                    let has_v2 = conn_v2::load_state(r, &ws, &conn_id)?.is_some();
                    out.push((conn_id, adapter, has_v2));
                }
                Ok((true, space.external_id, out))
            })
        })
        .await?;

    if !space_active {
        return Ok(SpaceReaderState::Unsupported);
    }

    let mut saw_unavailable = false;
    for (conn_id, _adapter, has_v2) in readers {
        match ch.drivers().get(&conn_id) {
            Some(bound) if driver_supports_history(&bound) => {
                return Ok(SpaceReaderState::Ready {
                    space_ext_id: RemoteSpaceId::new(external_id),
                    conn_id,
                    bound,
                });
            }
            Some(bound) if bound.hello().auth_state == AuthState::AuthRequired => {
                saw_unavailable = true;
            }
            None if has_v2 => {
                saw_unavailable = true;
            }
            _ => {}
        }
    }

    Ok(if saw_unavailable {
        SpaceReaderState::Unavailable
    } else {
        SpaceReaderState::Unsupported
    })
}

fn is_cached_exhausted(
    slot: &OlderSlot,
    query_before_ms: i64,
    has_page_token: bool,
    now_ms: i64,
) -> bool {
    if has_page_token {
        return false;
    }
    slot.exhausted
        .as_ref()
        .is_some_and(|e| now_ms < e.until_ms && query_before_ms <= e.exhausted_before_ms)
}

fn duration_to_ms(d: Duration) -> i64 {
    i64::try_from(d.as_millis()).unwrap_or(i64::MAX)
}

fn record_outcome_metric(outcome: &'static str, started: Option<Instant>) {
    metrics::counter!(
        "steve_channel_record_older_remote_total",
        "outcome" => outcome,
    )
    .increment(1);
    if let Some(t0) = started {
        metrics::histogram!("steve_channel_record_older_remote_duration_seconds")
            .record(t0.elapsed().as_secs_f64());
    }
}

enum AliasLookup {
    Resolved,
    Cancelled,
}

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
        }
        Ok(Err(_)) | Err(_) => {}
    }
    *cache = Some(aliases);
    AliasLookup::Resolved
}

/// Zero-RPC probe answering whether older remote provider history may be requested for `space_id`
/// at `anchor_before_ms` once local SQLite records are exhausted.
pub async fn older_history_probe(
    ch: &Channels,
    viewer: &Viewer,
    space_id: &str,
    anchor_before_ms: Option<i64>,
) -> ChannelResult<RemoteHistoryMeta> {
    let reader = resolve_reader_state(ch, viewer, space_id).await?;
    let probe_ms = anchor_before_ms.unwrap_or_else(|| ch.now());
    let next_cursor = RemoteBeforeCursor {
        before_ms: probe_ms,
        page_token: None,
    };
    match reader {
        SpaceReaderState::Unsupported => Ok(RemoteHistoryMeta::unsupported()),
        SpaceReaderState::Unavailable => Ok(RemoteHistoryMeta::unavailable(Some(next_cursor))),
        SpaceReaderState::Ready { conn_id, .. } => {
            let now_ms = ch.now();
            let key = (viewer.ws.clone(), space_id.to_owned(), conn_id);
            let mut slots = ch.older_pager().lock_slots();
            let exhausted = slots
                .get(&key)
                .is_some_and(|slot| is_cached_exhausted(slot, probe_ms, false, now_ms));
            if !exhausted
                && let Some(slot) = slots.get_mut(&key)
                && slot
                    .exhausted
                    .as_ref()
                    .is_some_and(|e| now_ms >= e.until_ms)
            {
                slot.exhausted = None;
            }
            Ok(if exhausted {
                RemoteHistoryMeta::exhausted()
            } else {
                RemoteHistoryMeta::idle(Some(next_cursor))
            })
        }
    }
}

struct OlderSlotGuard {
    ch: Channels,
    key: (String, String, String),
    committed: bool,
}

impl Drop for OlderSlotGuard {
    fn drop(&mut self) {
        if self.committed {
            return;
        }
        let mut slots = self.ch.older_pager().lock_slots();
        if let Some(slot) = slots.get_mut(&self.key) {
            slot.in_flight = None;
        }
    }
}

/// Fetches bounded older messages from the upstream channel driver before `start_cursor`,
/// coalescing concurrent callers for the same `(workspace_id, space_id)` under a single-flight lock.
pub async fn older_history_fetch(
    ch: &Channels,
    viewer: &Viewer,
    space_id: &str,
    start_cursor: RemoteBeforeCursor,
    requested_limit: usize,
) -> ChannelResult<RemoteHistoryMeta> {
    let started = Instant::now();
    let reader = resolve_reader_state(ch, viewer, space_id).await?;
    let (space_ext_id, conn_id, bound) = match reader {
        SpaceReaderState::Unsupported => {
            record_outcome_metric("unsupported", Some(started));
            return Ok(RemoteHistoryMeta::unsupported());
        }
        SpaceReaderState::Unavailable => {
            record_outcome_metric("unavailable", Some(started));
            return Ok(RemoteHistoryMeta::unavailable(Some(start_cursor)));
        }
        SpaceReaderState::Ready {
            space_ext_id,
            conn_id,
            bound,
        } => (space_ext_id, conn_id, bound),
    };

    let now_ms = ch.now();
    let key = (viewer.ws.clone(), space_id.to_owned(), conn_id.clone());
    let (tx, mut guard, join_rx) = {
        let mut slots = ch.older_pager().lock_slots();
        if let Some(slot) = slots.get(&key)
            && let Some((leader_before_ms, rx)) = slot.in_flight.clone()
        {
            (None, None, Some((leader_before_ms, rx)))
        } else {
            if let Some(slot) = slots.get(&key)
                && is_cached_exhausted(
                    slot,
                    start_cursor.before_ms,
                    start_cursor.page_token.is_some(),
                    now_ms,
                )
            {
                record_outcome_metric("exhausted", Some(started));
                return Ok(RemoteHistoryMeta::exhausted());
            }
            evict_older_slots_if_full(&mut slots, now_ms);
            let slot = slots.entry(key.clone()).or_default();
            if slot
                .exhausted
                .as_ref()
                .is_some_and(|e| now_ms >= e.until_ms)
            {
                slot.exhausted = None;
            }
            let (tx, rx) = watch::channel(None);
            slot.in_flight = Some((start_cursor.before_ms, rx));
            (
                Some(tx),
                Some(OlderSlotGuard {
                    ch: ch.clone(),
                    key: key.clone(),
                    committed: false,
                }),
                None,
            )
        }
    };

    if let Some((leader_before_ms, mut rx)) = join_rx {
        record_outcome_metric("coalesced", None);
        let cancel = ch.closed_token();
        let joined = tokio::select! {
            _ = cancel.cancelled() => return Ok(RemoteHistoryMeta::error(Some(start_cursor))),
            res = tokio::time::timeout(OLDER_HISTORY_COALESCE_WAIT_TIMEOUT, async {
                loop {
                    if let Some(meta) = rx.borrow().clone() {
                        return Some(meta);
                    }
                    if rx.changed().await.is_err() {
                        return None;
                    }
                }
            }) => res,
        };
        return match joined {
            Ok(Some(meta)) => {
                if meta.remote_status == RemoteHistoryStatus::Exhausted
                    && start_cursor.before_ms > leader_before_ms
                {
                    Ok(RemoteHistoryMeta::idle(Some(start_cursor)))
                } else {
                    Ok(meta)
                }
            }
            _ => Ok(RemoteHistoryMeta::error(Some(start_cursor))),
        };
    }

    let tx = tx.expect("leader sender");
    let mut guard = guard.take().expect("leader guard");
    let ws = viewer.ws.clone();
    let cancel = ch.closed_token();

    let retention_floor_ms = bound
        .effective_capabilities()
        .history
        .spec()
        .and_then(|spec| spec.retention_window_secs)
        .and_then(|secs| i64::try_from(secs.saturating_mul(1000)).ok())
        .map(|window| now_ms.saturating_sub(window).max(0));
    let from_ms = retention_floor_ms.unwrap_or(0);

    let driver_max_limit = bound
        .hello()
        .limits
        .clamped_to_ceiling()
        .history_max_limit
        .max(1);
    let effective_limit = requested_limit
        .clamp(1, OLDER_HISTORY_MAX_LIMIT)
        .min(driver_max_limit)
        .max(1);

    let mut cur = start_cursor.clone();
    let mut seen_tokens: HashSet<String> = HashSet::new();
    if let Some(ref initial_tok) = cur.page_token {
        let trimmed = initial_tok.trim();
        if !trimmed.is_empty() {
            seen_tokens.insert(trimmed.to_owned());
        }
    }
    let mut canonical_aliases: Option<HashSet<RemoteSpaceId>> = None;
    let mut stored_strictly_older = 0usize;
    let outcome_label: &'static str;
    let meta: RemoteHistoryMeta = 'paging: {
        if cur.page_token.is_none() && from_ms >= cur.before_ms.saturating_add(1) {
            outcome_label = "exhausted";
            break 'paging RemoteHistoryMeta::exhausted();
        }

        for _ in 0..OLDER_HISTORY_MAX_PAGES_PER_REQUEST {
            if cancel.is_cancelled() {
                outcome_label = "error";
                break 'paging RemoteHistoryMeta::error(Some(cur));
            }
            let req = HistoryReq {
                space_id: space_ext_id.clone(),
                from_ms: TimestampMs::new(from_ms),
                to_ms: TimestampMs::new(cur.before_ms.saturating_add(1)),
                limit: effective_limit as u32,
                order: HistoryOrder::Desc,
                page_token: cur.page_token.clone(),
            };
            let page_res = tokio::select! {
                _ = cancel.cancelled() => {
                    outcome_label = "error";
                    break 'paging RemoteHistoryMeta::error(Some(cur));
                }
                res = tokio::time::timeout(OLDER_HISTORY_CALL_TIMEOUT, bound.driver().list_history(req)) => res,
            };
            let page = match page_res {
                Ok(Ok(p)) => p,
                Ok(Err(err)) if err.code == ChannelErrorCode::CapabilityUnsupported => {
                    outcome_label = "unsupported";
                    break 'paging RemoteHistoryMeta::unsupported();
                }
                Ok(Err(err)) => {
                    tracing::warn!(
                        connection = conn_id,
                        space = %space_ext_id,
                        code = err.code.as_code(),
                        "older record remote list_history failed: {err}"
                    );
                    outcome_label = "error";
                    break 'paging RemoteHistoryMeta::error(Some(cur));
                }
                Err(_) => {
                    tracing::warn!(
                        connection = conn_id,
                        space = %space_ext_id,
                        "older record remote list_history timed out"
                    );
                    outcome_label = "timeout";
                    break 'paging RemoteHistoryMeta::error(Some(cur));
                }
            };

            let raw_count = page.messages.len();
            let mut accepted_count = 0usize;
            let mut page_oldest_ms: Option<i64> = None;
            let mut ingest_errors = 0usize;
            let received_at = TimestampMs::new(ch.now());

            for (idx, mut msg) in page.messages.into_iter().enumerate() {
                if msg.locator.space_id != space_ext_id {
                    match resolve_canonical_space_aliases(
                        &bound,
                        &space_ext_id,
                        OLDER_HISTORY_CALL_TIMEOUT,
                        &cancel,
                        &mut canonical_aliases,
                    )
                    .await
                    {
                        AliasLookup::Cancelled => {
                            outcome_label = "error";
                            break 'paging RemoteHistoryMeta::error(Some(cur));
                        }
                        AliasLookup::Resolved => {}
                    }
                    let matched = canonical_aliases
                        .as_ref()
                        .is_some_and(|set| set.contains(&msg.locator.space_id));
                    if !matched {
                        tracing::warn!(
                            connection = conn_id,
                            expected_space = %space_ext_id,
                            got_space = %msg.locator.space_id,
                            "older record paging dropped message for unexpected space"
                        );
                        continue;
                    }
                }
                accepted_count = accepted_count.saturating_add(1);
                let occurred_at = msg.created_at;
                let occurred_ms = occurred_at.as_i64();
                page_oldest_ms =
                    Some(page_oldest_ms.map_or(occurred_ms, |prev| prev.min(occurred_ms)));
                msg.is_backfill = true;

                let eid_space = msg.locator.space_id.as_str();
                let eid = msg
                    .locator
                    .platform_id
                    .as_ref()
                    .map(|p| format!("older:{eid_space}:{}", p.as_str()))
                    .or_else(|| {
                        msg.locator
                            .source_id
                            .as_ref()
                            .map(|s| format!("older:{eid_space}:{}", s.as_str()))
                    })
                    .unwrap_or_else(|| format!("older:{eid_space}:{}:{idx}", occurred_ms));
                let env = InboundEnvelope {
                    event_id: EventId::new(eid),
                    cursor: None,
                    occurred_at,
                    time_precision_ms: BACKFILL_TIME_PRECISION_MS,
                    received_at,
                    payload: InboundEvent::MessageCreated(msg),
                };
                match Box::pin(inbound_v2::handle_envelope_with_timeout(
                    ch,
                    &ws,
                    &bound,
                    env,
                    OLDER_HISTORY_CALL_TIMEOUT,
                ))
                .await
                {
                    Ok(InboundV2Outcome::StoredMessage {
                        duplicate: false, ..
                    }) if occurred_ms < start_cursor.before_ms => {
                        stored_strictly_older = stored_strictly_older.saturating_add(1);
                    }
                    Ok(_) => {}
                    Err(err) => {
                        ingest_errors = ingest_errors.saturating_add(1);
                        tracing::warn!(
                            connection = conn_id,
                            space = %space_ext_id,
                            "older record remote ingest failed: {err}"
                        );
                    }
                }
            }

            if raw_count > 0 && (accepted_count == 0 || ingest_errors == accepted_count) {
                outcome_label = "error";
                break 'paging RemoteHistoryMeta::error(Some(cur));
            }

            let next_token = page
                .next_page_token
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned);

            let next_cur_opt = match next_token {
                Some(tok) => {
                    if !seen_tokens.insert(tok.clone()) {
                        None
                    } else {
                        Some(RemoteBeforeCursor {
                            before_ms: cur.before_ms,
                            page_token: Some(tok),
                        })
                    }
                }
                None => {
                    if !page.complete || raw_count < effective_limit {
                        None
                    } else {
                        match page_oldest_ms {
                            Some(oldest) if oldest < cur.before_ms && oldest > from_ms => {
                                Some(RemoteBeforeCursor {
                                    before_ms: oldest,
                                    page_token: None,
                                })
                            }
                            _ => None,
                        }
                    }
                }
            };

            let Some(next_cur) = next_cur_opt else {
                outcome_label = "exhausted";
                break 'paging RemoteHistoryMeta::exhausted();
            };

            cur = next_cur;
            if stored_strictly_older > 0 {
                outcome_label = "fetched";
                break 'paging RemoteHistoryMeta::fetched(cur);
            }
        }

        outcome_label = "fetched";
        RemoteHistoryMeta::fetched(cur)
    };

    let done_ms = ch.now();
    {
        let mut slots = ch.older_pager().lock_slots();
        let slot = slots.entry(key).or_default();
        slot.in_flight = None;
        if meta.remote_status == RemoteHistoryStatus::Exhausted
            && start_cursor.page_token.is_none()
            && start_cursor.before_ms <= done_ms
        {
            let exhausted_before_ms = start_cursor.before_ms;
            let keep_existing = slot.exhausted.as_ref().is_some_and(|e| {
                done_ms < e.until_ms && e.exhausted_before_ms > exhausted_before_ms
            });
            if !keep_existing {
                slot.exhausted = Some(ExhaustedEntry {
                    exhausted_before_ms,
                    until_ms: done_ms.saturating_add(duration_to_ms(OLDER_HISTORY_EXHAUSTED_TTL)),
                });
            }
        }
    }
    guard.committed = true;
    let _ = tx.send(Some(meta.clone()));
    record_outcome_metric(outcome_label, Some(started));
    Ok(meta)
}
