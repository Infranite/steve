//! Durable repository for `channel_proactive_outbox`: bounded, TTL-guarded, per-space rate-limited
//! completion/attention notifications with exponential retry backoff and lease-guarded `inflight`
//! crash recovery.

use sea_query::{Expr, ExprTrait, Func, Order, Query};
use steve_channel_api::{
    DEFAULT_PROACTIVE_MAX_ATTEMPTS, DEFAULT_PROACTIVE_OUTBOX_CAPACITY,
    DEFAULT_PROACTIVE_RATE_LIMIT_COUNT, DEFAULT_PROACTIVE_RATE_LIMIT_WINDOW_SECS,
    DEFAULT_PROACTIVE_TTL_SECS, PROACTIVE_RETRY_BACKOFF_SECS, ProactiveNotifyKind,
};

use crate::contract::Q;
use crate::{Read, Result, W};

/// Lease duration (ms) for an `inflight` outbox claim before a stalled/crashed worker's row may be
/// reclaimed back to `pending`. Exceeds the driver RPC deadline so active sends are never stolen.
pub const PROACTIVE_INFLIGHT_LEASE_MS: i64 = 120_000;

/// Durable lifecycle state of one proactive notification record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProactiveOutboxStatus {
    Pending,
    Inflight,
    Delivered,
    Failed,
    Expired,
}

impl ProactiveOutboxStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Inflight => "inflight",
            Self::Delivered => "delivered",
            Self::Failed => "failed",
            Self::Expired => "expired",
        }
    }

    pub fn parse(raw: &str) -> Self {
        match raw {
            "pending" => Self::Pending,
            "inflight" => Self::Inflight,
            "delivered" => Self::Delivered,
            "failed" => Self::Failed,
            "expired" => Self::Expired,
            _ => Self::Failed,
        }
    }
}

/// One row stored in `channel_proactive_outbox`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProactiveOutboxRecord {
    pub id: String,
    pub workspace_id: String,
    pub connection_id: String,
    pub space_id: String,
    pub task_id: Option<String>,
    pub thread_key: Option<String>,
    pub reply_to_message_id: Option<String>,
    pub requester_principal_id: Option<String>,
    pub requester_name: Option<String>,
    pub kind: ProactiveNotifyKind,
    pub summary: String,
    pub mention_requester: bool,
    pub idempotency_key: String,
    pub status: ProactiveOutboxStatus,
    pub attempts: u32,
    pub next_attempt_at: i64,
    pub expires_at: i64,
    pub last_error: Option<String>,
    pub delivered_message_id: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
}

/// Tunable bounds for [`admit`] and retry scheduling (defaults match `steve-channel-api` constants).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProactiveOutboxPolicy {
    pub max_active_records: usize,
    pub ttl_ms: i64,
    pub rate_limit_count: u32,
    pub rate_limit_window_ms: i64,
    pub max_attempts: u32,
}

impl Default for ProactiveOutboxPolicy {
    fn default() -> Self {
        Self {
            max_active_records: DEFAULT_PROACTIVE_OUTBOX_CAPACITY,
            ttl_ms: (DEFAULT_PROACTIVE_TTL_SECS as i64) * 1_000,
            rate_limit_count: DEFAULT_PROACTIVE_RATE_LIMIT_COUNT,
            rate_limit_window_ms: (DEFAULT_PROACTIVE_RATE_LIMIT_WINDOW_SECS as i64) * 1_000,
            max_attempts: DEFAULT_PROACTIVE_MAX_ATTEMPTS,
        }
    }
}

/// Parameters for admitting one proactive notification into the durable outbox.
pub struct AdmitProactiveNotify<'a> {
    pub id: &'a str,
    pub workspace_id: &'a str,
    pub connection_id: &'a str,
    pub space_id: &'a str,
    pub task_id: Option<&'a str>,
    pub thread_key: Option<&'a str>,
    pub reply_to_message_id: Option<&'a str>,
    pub requester_principal_id: Option<&'a str>,
    pub requester_name: Option<&'a str>,
    pub kind: ProactiveNotifyKind,
    pub summary: &'a str,
    pub mention_requester: bool,
    pub idempotency_key: &'a str,
    pub now_ms: i64,
}

/// Deterministic outcome of [`admit`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AdmitOutcome {
    Admitted(ProactiveOutboxRecord),
    Duplicate(ProactiveOutboxRecord),
    RateLimited,
    CapacityFull,
}

/// Result of [`schedule_retry_or_fail`] after a failed delivery attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetryOutcome {
    Scheduled { next_attempt_at: i64, attempts: u32 },
    Expired,
    Failed { attempts: u32 },
}

const COLUMNS: [&str; 21] = [
    "id",
    "workspace_id",
    "connection_id",
    "space_id",
    "task_id",
    "thread_key",
    "reply_to_message_id",
    "requester_principal_id",
    "requester_name",
    "kind",
    "summary",
    "mention_requester",
    "idempotency_key",
    "status",
    "attempts",
    "next_attempt_at",
    "expires_at",
    "last_error",
    "delivered_message_id",
    "created_at",
    "updated_at",
];

fn kind_as_str(kind: ProactiveNotifyKind) -> &'static str {
    match kind {
        ProactiveNotifyKind::Completion => "completion",
        ProactiveNotifyKind::Attention => "attention",
    }
}

fn parse_kind(raw: &str) -> ProactiveNotifyKind {
    match raw {
        "attention" => ProactiveNotifyKind::Attention,
        _ => ProactiveNotifyKind::Completion,
    }
}

fn from_row(row: &crate::contract::Row<'_>) -> Result<ProactiveOutboxRecord> {
    let kind_raw: String = row.get(9)?;
    let status_raw: String = row.get(13)?;
    Ok(ProactiveOutboxRecord {
        id: row.get(0)?,
        workspace_id: row.get(1)?,
        connection_id: row.get(2)?,
        space_id: row.get(3)?,
        task_id: row.get(4)?,
        thread_key: row.get(5)?,
        reply_to_message_id: row.get(6)?,
        requester_principal_id: row.get(7)?,
        requester_name: row.get(8)?,
        kind: parse_kind(&kind_raw),
        summary: row.get(10)?,
        mention_requester: row.get::<i64>(11)? != 0,
        idempotency_key: row.get(12)?,
        status: ProactiveOutboxStatus::parse(&status_raw),
        attempts: std::cmp::max(row.get::<i64>(14)?, 0) as u32,
        next_attempt_at: row.get(15)?,
        expires_at: row.get(16)?,
        last_error: row.get(17)?,
        delivered_message_id: row.get(18)?,
        created_at: row.get(19)?,
        updated_at: row.get(20)?,
    })
}

/// Fetches a record by `id`.
pub fn get(r: &mut impl Read, id: &str) -> Result<Option<ProactiveOutboxRecord>> {
    r.one(
        Query::select()
            .columns(COLUMNS)
            .from("channel_proactive_outbox")
            .and_where(Expr::col("id").eq(id)),
        from_row,
    )
}

/// Fetches a record by unique `idempotency_key`.
pub fn get_by_idempotency_key(
    r: &mut impl Read,
    key: &str,
) -> Result<Option<ProactiveOutboxRecord>> {
    r.one(
        Query::select()
            .columns(COLUMNS)
            .from("channel_proactive_outbox")
            .and_where(Expr::col("idempotency_key").eq(key)),
        from_row,
    )
}

/// Admits one notification enforcing idempotency, per-space rate limit (`3 / 10 min`), and active
/// queue capacity (`64` records). Expired pending records are retired first.
pub fn admit(
    w: &mut W<'_>,
    req: &AdmitProactiveNotify<'_>,
    policy: ProactiveOutboxPolicy,
) -> Result<AdmitOutcome> {
    if let Some(existing) = get_by_idempotency_key(w, req.idempotency_key)? {
        return Ok(AdmitOutcome::Duplicate(existing));
    }
    let _ = reclaim_expired_inflight(w, req.now_ms, PROACTIVE_INFLIGHT_LEASE_MS)?;
    let _ = expire_stale(w, req.now_ms)?;

    // Enforce bounded active capacity (pending + inflight <= max_active_records).
    let active_count: i64 = w
        .one(
            Query::select()
                .expr(Func::count(Expr::col("id")))
                .from("channel_proactive_outbox")
                .and_where(Expr::col("status").is_in(["pending", "inflight"])),
            |row| row.get(0),
        )?
        .unwrap_or(0);
    if active_count as usize >= policy.max_active_records {
        return Ok(AdmitOutcome::CapacityFull);
    }

    // Enforce per-space rolling window rate limit (`3 / 10 min`).
    let window_start = req.now_ms.saturating_sub(policy.rate_limit_window_ms);
    let recent_count: i64 = w
        .one(
            Query::select()
                .expr(Func::count(Expr::col("id")))
                .from("channel_proactive_outbox")
                .and_where(Expr::col("workspace_id").eq(req.workspace_id))
                .and_where(Expr::col("space_id").eq(req.space_id))
                .and_where(Expr::col("created_at").gte(window_start))
                .and_where(Expr::col("status").is_in(["pending", "inflight", "delivered"])),
            |row| row.get(0),
        )?
        .unwrap_or(0);
    if recent_count as u32 >= policy.rate_limit_count {
        return Ok(AdmitOutcome::RateLimited);
    }

    let expires_at = req.now_ms.saturating_add(policy.ttl_ms);
    w.exec(
        Query::insert()
            .into_table("channel_proactive_outbox")
            .columns(COLUMNS)
            .values_panic([
                req.id.into(),
                req.workspace_id.into(),
                req.connection_id.into(),
                req.space_id.into(),
                req.task_id.into(),
                req.thread_key.into(),
                req.reply_to_message_id.into(),
                req.requester_principal_id.into(),
                req.requester_name.into(),
                kind_as_str(req.kind).into(),
                req.summary.into(),
                if req.mention_requester { 1i64 } else { 0i64 }.into(),
                req.idempotency_key.into(),
                ProactiveOutboxStatus::Pending.as_str().into(),
                0i64.into(),
                req.now_ms.into(),
                expires_at.into(),
                Option::<String>::None.into(),
                Option::<String>::None.into(),
                req.now_ms.into(),
                req.now_ms.into(),
            ]),
    )?;
    let inserted = get(w, req.id)?.expect("just inserted proactive outbox row");
    Ok(AdmitOutcome::Admitted(inserted))
}

/// Lease-guarded crash recovery: retires expired `inflight` rows (`expires_at <= now_ms`) to
/// `expired` and re-queues only `inflight` rows whose claim lease has elapsed
/// (`updated_at <= now_ms - lease_ms`), never stealing active rows owned by a live worker.
pub fn reclaim_expired_inflight(w: &mut W<'_>, now_ms: i64, lease_ms: i64) -> Result<(u64, u64)> {
    let expired = w.exec(
        Query::update()
            .table("channel_proactive_outbox")
            .value("status", ProactiveOutboxStatus::Expired.as_str())
            .value("updated_at", now_ms)
            .and_where(Expr::col("status").eq(ProactiveOutboxStatus::Inflight.as_str()))
            .and_where(Expr::col("expires_at").lte(now_ms)),
    )?;
    let lease_cutoff = now_ms.saturating_sub(std::cmp::Ord::max(lease_ms, 0));
    let requeued = w.exec(
        Query::update()
            .table("channel_proactive_outbox")
            .value("status", ProactiveOutboxStatus::Pending.as_str())
            .value("next_attempt_at", now_ms)
            .value("updated_at", now_ms)
            .and_where(Expr::col("status").eq(ProactiveOutboxStatus::Inflight.as_str()))
            .and_where(Expr::col("expires_at").gt(now_ms))
            .and_where(Expr::col("updated_at").lte(lease_cutoff)),
    )?;
    Ok((requeued, expired))
}

/// Startup recovery using [`PROACTIVE_INFLIGHT_LEASE_MS`]: reclaims only expired or lease-elapsed
/// `inflight` rows so concurrent/rolling workers can never steal an active delivery.
pub fn recover_inflight(w: &mut W<'_>, now_ms: i64) -> Result<(u64, u64)> {
    reclaim_expired_inflight(w, now_ms, PROACTIVE_INFLIGHT_LEASE_MS)
}

/// Expires all `pending` rows whose `expires_at <= now_ms`.
pub fn expire_stale(w: &mut W<'_>, now_ms: i64) -> Result<u64> {
    w.exec(
        Query::update()
            .table("channel_proactive_outbox")
            .value("status", ProactiveOutboxStatus::Expired.as_str())
            .value("updated_at", now_ms)
            .and_where(Expr::col("status").eq(ProactiveOutboxStatus::Pending.as_str()))
            .and_where(Expr::col("expires_at").lte(now_ms)),
    )
}

/// Atomically claims up to `limit` due `pending` rows (`next_attempt_at <= now_ms < expires_at`)
/// using conditional `UPDATE ... WHERE id = ? AND status = 'pending' ...` so concurrent readers
/// under `READ COMMITTED` can never double-claim the same row. Stalled `inflight` rows past
/// [`PROACTIVE_INFLIGHT_LEASE_MS`] are reclaimed before claiming.
pub fn claim_due(w: &mut W<'_>, now_ms: i64, limit: u64) -> Result<Vec<ProactiveOutboxRecord>> {
    let _ = reclaim_expired_inflight(w, now_ms, PROACTIVE_INFLIGHT_LEASE_MS)?;
    let _ = expire_stale(w, now_ms)?;
    let candidates = w.all(
        Query::select()
            .columns(COLUMNS)
            .from("channel_proactive_outbox")
            .and_where(Expr::col("status").eq(ProactiveOutboxStatus::Pending.as_str()))
            .and_where(Expr::col("next_attempt_at").lte(now_ms))
            .and_where(Expr::col("expires_at").gt(now_ms))
            .order_by("next_attempt_at", Order::Asc)
            .order_by("created_at", Order::Asc)
            .limit(limit),
        from_row,
    )?;
    let mut claimed = Vec::with_capacity(candidates.len());
    for mut row in candidates {
        let changed = w.exec(
            Query::update()
                .table("channel_proactive_outbox")
                .value("status", ProactiveOutboxStatus::Inflight.as_str())
                .value("updated_at", now_ms)
                .and_where(Expr::col("id").eq(row.id.as_str()))
                .and_where(Expr::col("status").eq(ProactiveOutboxStatus::Pending.as_str()))
                .and_where(Expr::col("next_attempt_at").lte(now_ms))
                .and_where(Expr::col("expires_at").gt(now_ms)),
        )?;
        if changed == 1 {
            row.status = ProactiveOutboxStatus::Inflight;
            row.updated_at = now_ms;
            claimed.push(row);
        }
    }
    Ok(claimed)
}

/// Marks a claimed `inflight` row successfully delivered.
pub fn mark_delivered(
    w: &mut W<'_>,
    id: &str,
    delivered_message_id: Option<&str>,
    now_ms: i64,
) -> Result<bool> {
    let changed = w.exec(
        Query::update()
            .table("channel_proactive_outbox")
            .value("status", ProactiveOutboxStatus::Delivered.as_str())
            .value("delivered_message_id", delivered_message_id)
            .value("last_error", Option::<String>::None)
            .value("updated_at", now_ms)
            .and_where(Expr::col("id").eq(id))
            .and_where(Expr::col("status").eq(ProactiveOutboxStatus::Inflight.as_str())),
    )?;
    Ok(changed > 0)
}

/// Records a failed attempt on a claimed `inflight` row and either schedules an exponential
/// backoff retry (`1s, 2s, 4s, 8s, 16s`), expires the record if past TTL, or marks it permanently
/// `failed` after `max_attempts`.
pub fn schedule_retry_or_fail(
    w: &mut W<'_>,
    id: &str,
    error: &str,
    now_ms: i64,
    policy: ProactiveOutboxPolicy,
) -> Result<RetryOutcome> {
    let Some(row) = get(w, id)? else {
        return Ok(RetryOutcome::Failed { attempts: 0 });
    };
    if row.status != ProactiveOutboxStatus::Inflight {
        return Ok(RetryOutcome::Failed {
            attempts: row.attempts,
        });
    }
    let next_attempts = row.attempts.saturating_add(1);
    if now_ms >= row.expires_at {
        w.exec(
            Query::update()
                .table("channel_proactive_outbox")
                .value("status", ProactiveOutboxStatus::Expired.as_str())
                .value("attempts", next_attempts as i64)
                .value("last_error", error)
                .value("updated_at", now_ms)
                .and_where(Expr::col("id").eq(id))
                .and_where(Expr::col("status").eq(ProactiveOutboxStatus::Inflight.as_str())),
        )?;
        return Ok(RetryOutcome::Expired);
    }
    if next_attempts >= policy.max_attempts {
        w.exec(
            Query::update()
                .table("channel_proactive_outbox")
                .value("status", ProactiveOutboxStatus::Failed.as_str())
                .value("attempts", next_attempts as i64)
                .value("last_error", error)
                .value("updated_at", now_ms)
                .and_where(Expr::col("id").eq(id))
                .and_where(Expr::col("status").eq(ProactiveOutboxStatus::Inflight.as_str())),
        )?;
        return Ok(RetryOutcome::Failed {
            attempts: next_attempts,
        });
    }
    let idx = ((next_attempts - 1) as usize).min(PROACTIVE_RETRY_BACKOFF_SECS.len() - 1);
    let backoff_ms = (PROACTIVE_RETRY_BACKOFF_SECS[idx] as i64) * 1_000;
    let next_attempt_at = now_ms.saturating_add(backoff_ms);
    if next_attempt_at >= row.expires_at {
        w.exec(
            Query::update()
                .table("channel_proactive_outbox")
                .value("status", ProactiveOutboxStatus::Expired.as_str())
                .value("attempts", next_attempts as i64)
                .value("last_error", error)
                .value("updated_at", now_ms)
                .and_where(Expr::col("id").eq(id))
                .and_where(Expr::col("status").eq(ProactiveOutboxStatus::Inflight.as_str())),
        )?;
        return Ok(RetryOutcome::Expired);
    }
    w.exec(
        Query::update()
            .table("channel_proactive_outbox")
            .value("status", ProactiveOutboxStatus::Pending.as_str())
            .value("attempts", next_attempts as i64)
            .value("next_attempt_at", next_attempt_at)
            .value("last_error", error)
            .value("updated_at", now_ms)
            .and_where(Expr::col("id").eq(id))
            .and_where(Expr::col("status").eq(ProactiveOutboxStatus::Inflight.as_str())),
    )?;
    Ok(RetryOutcome::Scheduled {
        next_attempt_at,
        attempts: next_attempts,
    })
}

/// Returns the earliest `next_attempt_at` among active `pending` rows.
pub fn earliest_pending_at(r: &mut impl Read) -> Result<Option<i64>> {
    r.one(
        Query::select()
            .expr(Func::min(Expr::col("next_attempt_at")))
            .from("channel_proactive_outbox")
            .and_where(Expr::col("status").eq(ProactiveOutboxStatus::Pending.as_str())),
        |row| row.get(0),
    )
    .map(Option::flatten)
}
