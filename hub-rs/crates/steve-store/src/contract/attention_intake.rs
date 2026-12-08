//! Dual-dialect (`sea_query`, SQLite + PostgreSQL) storage contract for attention P3 (`#1207`):
//! per-candidate-type owner switches (`attention_type_settings`), "Not mine" tombstones
//! (`attention_tombstones`), incoming candidate ledger (`attention_candidates_log`), and low
//! act-rate review decision tracking (`attention_type_reviews`).

use std::collections::BTreeMap;

use sea_query::{Expr, ExprTrait, Func, OnConflict, Order, Query};
use steve_types::{AttentionNotedBucket, AttentionNotedEntry};

use crate::contract::Row;
use crate::{Read, Result, W, uid};

/// Persisted per-owner setting row for one declared `(source_id, candidate_type)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TypeSettingRow {
    pub source_id: String,
    pub candidate_type: String,
    pub enabled: bool,
    pub complete_upstream: bool,
    pub updated_at: i64,
}

/// Parameters for appending a record to `attention_candidates_log`.
pub struct NewCandidateLog<'a> {
    pub ws: &'a str,
    pub owner: &'a str,
    pub source_id: &'a str,
    pub source_connection: &'a str,
    pub source_kind: &'a str,
    pub source_label: &'a str,
    pub scope_key: &'a str,
    pub candidate_type: &'a str,
    pub kind: &'a str,
    pub dedupe_key: &'a str,
    pub title: &'a str,
    pub link: Option<&'a str>,
    pub outcome: &'a str,
    pub reason: Option<&'a str>,
    pub todo_id: Option<&'a str>,
    pub now: i64,
}

/// Persisted `attention_type_reviews` row linked to one `attention_type_review` decision card.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TypeReviewRow {
    pub id: String,
    pub workspace_id: String,
    pub owner: String,
    pub source_id: String,
    pub candidate_type: String,
    pub decision_id: Option<String>,
    pub state: String,
    pub acted_count: u64,
    pub total_count: u64,
    pub window_start: i64,
    pub created_at: i64,
    pub updated_at: i64,
}

/// Parameters for inserting a new `attention_type_reviews` row.
pub struct NewTypeReview<'a> {
    pub id: &'a str,
    pub ws: &'a str,
    pub owner: &'a str,
    pub source_id: &'a str,
    pub candidate_type: &'a str,
    pub decision_id: Option<&'a str>,
    pub acted_count: u64,
    pub total_count: u64,
    pub window_start: i64,
    pub now: i64,
}

/// 14-day act-rate counts for one `(source_id, candidate_type)`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ActRateStats {
    pub acted: u64,
    pub total: u64,
}

const MAX_NOTED_ROWS_SCAN: u64 = 200;
const MAX_NOTED_ENTRIES_PER_BUCKET: usize = 20;

fn type_setting_row(r: &Row<'_>) -> Result<TypeSettingRow> {
    let enabled: i64 = r.get(2)?;
    let complete_upstream: i64 = r.get(3)?;
    Ok(TypeSettingRow {
        source_id: r.get(0)?,
        candidate_type: r.get(1)?,
        enabled: enabled != 0,
        complete_upstream: complete_upstream != 0,
        updated_at: r.get(4)?,
    })
}

fn type_review_row(r: &Row<'_>) -> Result<TypeReviewRow> {
    let acted: i64 = r.get(7)?;
    let total: i64 = r.get(8)?;
    Ok(TypeReviewRow {
        id: r.get(0)?,
        workspace_id: r.get(1)?,
        owner: r.get(2)?,
        source_id: r.get(3)?,
        candidate_type: r.get(4)?,
        decision_id: r.get(5)?,
        state: r.get(6)?,
        acted_count: u64::try_from(acted).unwrap_or(0),
        total_count: u64::try_from(total).unwrap_or(0),
        window_start: r.get(9)?,
        created_at: r.get(10)?,
        updated_at: r.get(11)?,
    })
}

pub fn get_type_setting(
    r: &mut impl Read,
    ws: &str,
    owner: &str,
    source_id: &str,
    candidate_type: &str,
) -> Result<Option<TypeSettingRow>> {
    r.one(
        Query::select()
            .columns([
                "source_id",
                "candidate_type",
                "enabled",
                "complete_upstream",
                "updated_at",
            ])
            .from("attention_type_settings")
            .and_where(Expr::col("workspace_id").eq(ws))
            .and_where(Expr::col("owner").eq(owner))
            .and_where(Expr::col("source_id").eq(source_id))
            .and_where(Expr::col("candidate_type").eq(candidate_type)),
        type_setting_row,
    )
}

pub fn list_type_settings(r: &mut impl Read, ws: &str, owner: &str) -> Result<Vec<TypeSettingRow>> {
    r.all(
        Query::select()
            .columns([
                "source_id",
                "candidate_type",
                "enabled",
                "complete_upstream",
                "updated_at",
            ])
            .from("attention_type_settings")
            .and_where(Expr::col("workspace_id").eq(ws))
            .and_where(Expr::col("owner").eq(owner))
            .order_by("source_id", Order::Asc)
            .order_by("candidate_type", Order::Asc),
        type_setting_row,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn upsert_type_setting(
    w: &mut W<'_>,
    ws: &str,
    owner: &str,
    source_id: &str,
    candidate_type: &str,
    enabled: bool,
    complete_upstream: bool,
    now: i64,
) -> Result<()> {
    w.exec(
        Query::insert()
            .into_table("attention_type_settings")
            .columns([
                "workspace_id",
                "owner",
                "source_id",
                "candidate_type",
                "enabled",
                "complete_upstream",
                "updated_at",
            ])
            .values_panic([
                ws.into(),
                owner.into(),
                source_id.into(),
                candidate_type.into(),
                i64::from(enabled).into(),
                i64::from(complete_upstream).into(),
                now.into(),
            ])
            .on_conflict(
                OnConflict::columns(["workspace_id", "owner", "source_id", "candidate_type"])
                    .update_columns(["enabled", "complete_upstream", "updated_at"])
                    .to_owned(),
            ),
    )?;
    Ok(())
}

pub fn is_tombstoned(
    r: &mut impl Read,
    ws: &str,
    owner: &str,
    scope_key: &str,
    candidate_type: &str,
) -> Result<bool> {
    Ok(r.one(
        Query::select()
            .column("scope_key")
            .from("attention_tombstones")
            .and_where(Expr::col("workspace_id").eq(ws))
            .and_where(Expr::col("owner").eq(owner))
            .and_where(Expr::col("scope_key").eq(scope_key))
            .and_where(Expr::col("candidate_type").eq(candidate_type))
            .limit(1),
        |row| row.get::<String>(0),
    )?
    .is_some())
}

pub fn insert_tombstone(
    w: &mut W<'_>,
    ws: &str,
    owner: &str,
    scope_key: &str,
    candidate_type: &str,
    now: i64,
) -> Result<()> {
    w.exec(
        Query::insert()
            .into_table("attention_tombstones")
            .columns([
                "workspace_id",
                "owner",
                "scope_key",
                "candidate_type",
                "created_at",
            ])
            .values_panic([
                ws.into(),
                owner.into(),
                scope_key.into(),
                candidate_type.into(),
                now.into(),
            ])
            .on_conflict(
                OnConflict::columns(["workspace_id", "owner", "scope_key", "candidate_type"])
                    .update_column("created_at")
                    .to_owned(),
            ),
    )?;
    Ok(())
}

pub fn remove_tombstone(
    w: &mut W<'_>,
    ws: &str,
    owner: &str,
    scope_key: &str,
    candidate_type: &str,
) -> Result<bool> {
    Ok(w.exec(
        Query::delete()
            .from_table("attention_tombstones")
            .and_where(Expr::col("workspace_id").eq(ws))
            .and_where(Expr::col("owner").eq(owner))
            .and_where(Expr::col("scope_key").eq(scope_key))
            .and_where(Expr::col("candidate_type").eq(candidate_type)),
    )? != 0)
}

pub fn record_candidate(w: &mut W<'_>, entry: &NewCandidateLog<'_>) -> Result<String> {
    let id = uid("ac");
    w.exec(
        Query::insert()
            .into_table("attention_candidates_log")
            .columns([
                "id",
                "workspace_id",
                "owner",
                "source_id",
                "source_connection",
                "source_kind",
                "source_label",
                "scope_key",
                "candidate_type",
                "kind",
                "dedupe_key",
                "title",
                "link",
                "outcome",
                "reason",
                "todo_id",
                "created_at",
            ])
            .values_panic([
                id.as_str().into(),
                entry.ws.into(),
                entry.owner.into(),
                entry.source_id.into(),
                entry.source_connection.into(),
                entry.source_kind.into(),
                entry.source_label.into(),
                entry.scope_key.into(),
                entry.candidate_type.into(),
                entry.kind.into(),
                entry.dedupe_key.into(),
                entry.title.into(),
                entry.link.into(),
                entry.outcome.into(),
                entry.reason.into(),
                entry.todo_id.into(),
                entry.now.into(),
            ]),
    )?;
    Ok(id)
}

pub fn count_recent_created_for_connection(
    r: &mut impl Read,
    ws: &str,
    owner: &str,
    source_connection: &str,
    since: i64,
) -> Result<usize> {
    let n: i64 = r
        .one(
            Query::select()
                .expr(Func::count(Expr::col("id")))
                .from("attention_candidates_log")
                .and_where(Expr::col("workspace_id").eq(ws))
                .and_where(Expr::col("owner").eq(owner))
                .and_where(Expr::col("source_connection").eq(source_connection))
                .and_where(Expr::col("outcome").eq("created"))
                .and_where(Expr::col("created_at").gt(since)),
            |row| row.get(0),
        )?
        .unwrap_or(0);
    Ok(usize::try_from(n).unwrap_or(0))
}

pub fn count_active_noted_for_connection(
    r: &mut impl Read,
    ws: &str,
    owner: &str,
    source_connection: &str,
) -> Result<u64> {
    let n: i64 = r
        .one(
            Query::select()
                .expr(Func::count(Expr::col("id")))
                .from("attention_candidates_log")
                .and_where(Expr::col("workspace_id").eq(ws))
                .and_where(Expr::col("owner").eq(owner))
                .and_where(Expr::col("source_connection").eq(source_connection))
                .and_where(Expr::col("outcome").eq("capped"))
                .and_where(Expr::col("dismissed_at").is_null()),
            |row| row.get(0),
        )?
        .unwrap_or(0);
    Ok(u64::try_from(n).unwrap_or(0))
}

pub fn list_noted_buckets(
    r: &mut impl Read,
    ws: &str,
    owner: &str,
) -> Result<Vec<AttentionNotedBucket>> {
    struct RawNoted {
        id: String,
        source_connection: String,
        source_kind: String,
        source_label: String,
        candidate_type: String,
        title: String,
        link: Option<String>,
        outcome: String,
        reason: Option<String>,
        created_at: i64,
    }
    let rows = r.all(
        Query::select()
            .columns([
                "id",
                "source_connection",
                "source_kind",
                "source_label",
                "candidate_type",
                "title",
                "link",
                "outcome",
                "reason",
                "created_at",
            ])
            .from("attention_candidates_log")
            .and_where(Expr::col("workspace_id").eq(ws))
            .and_where(Expr::col("owner").eq(owner))
            .and_where(Expr::col("outcome").eq("capped"))
            .and_where(Expr::col("dismissed_at").is_null())
            .order_by("created_at", Order::Desc)
            .limit(MAX_NOTED_ROWS_SCAN),
        |row| {
            Ok(RawNoted {
                id: row.get(0)?,
                source_connection: row.get(1)?,
                source_kind: row.get(2)?,
                source_label: row.get(3)?,
                candidate_type: row.get(4)?,
                title: row.get(5)?,
                link: row.get(6)?,
                outcome: row.get(7)?,
                reason: row.get(8)?,
                created_at: row.get(9)?,
            })
        },
    )?;

    let mut map: BTreeMap<String, AttentionNotedBucket> = BTreeMap::new();
    for item in rows {
        let bucket = map
            .entry(item.source_connection.clone())
            .or_insert_with(|| AttentionNotedBucket {
                source_key: item.source_connection.clone(),
                source_kind: item.source_kind.clone(),
                source_label: item.source_label.clone(),
                count: 0,
                latest_at: item.created_at,
                entries: Vec::new(),
            });
        bucket.count += 1;
        if item.created_at > bucket.latest_at {
            bucket.latest_at = item.created_at;
        }
        if bucket.entries.len() < MAX_NOTED_ENTRIES_PER_BUCKET {
            bucket.entries.push(AttentionNotedEntry {
                id: item.id,
                candidate_type: item.candidate_type,
                title: item.title,
                link: item.link,
                created_at: item.created_at,
                outcome: item.outcome,
                reason: item.reason,
            });
        }
    }
    let mut out: Vec<AttentionNotedBucket> = map.into_values().collect();
    out.sort_by(|a, b| {
        b.latest_at
            .cmp(&a.latest_at)
            .then_with(|| a.source_key.cmp(&b.source_key))
    });
    Ok(out)
}

pub fn dismiss_noted_bucket(
    w: &mut W<'_>,
    ws: &str,
    owner: &str,
    source_connection: &str,
    now: i64,
) -> Result<u64> {
    w.exec(
        Query::update()
            .table("attention_candidates_log")
            .value("dismissed_at", now)
            .and_where(Expr::col("workspace_id").eq(ws))
            .and_where(Expr::col("owner").eq(owner))
            .and_where(Expr::col("source_connection").eq(source_connection))
            .and_where(Expr::col("outcome").eq("capped"))
            .and_where(Expr::col("dismissed_at").is_null()),
    )
}

/// Counts rows logged in `attention_candidates_log` with `outcome = 'recorded'` matching `reason`.
pub fn count_recorded_by_reason(
    r: &mut impl Read,
    ws: &str,
    owner: &str,
    reason: &str,
) -> Result<u64> {
    let n: i64 = r
        .one(
            Query::select()
                .expr(Func::count(Expr::col("id")))
                .from("attention_candidates_log")
                .and_where(Expr::col("workspace_id").eq(ws))
                .and_where(Expr::col("owner").eq(owner))
                .and_where(Expr::col("outcome").eq("recorded"))
                .and_where(Expr::col("reason").eq(reason)),
            |row| row.get(0),
        )?
        .unwrap_or(0);
    Ok(u64::try_from(n).unwrap_or(0))
}

/// Marks the created candidate log row for `todo_id` as acted on (`done`, `handed`, edited, or
/// explicitly opened & kept). Returns number of newly marked rows.
pub fn mark_todo_acted(w: &mut W<'_>, ws: &str, todo_id: &str, now: i64) -> Result<u64> {
    w.exec(
        Query::update()
            .table("attention_candidates_log")
            .value("acted_at", now)
            .and_where(Expr::col("workspace_id").eq(ws))
            .and_where(Expr::col("todo_id").eq(todo_id))
            .and_where(Expr::col("outcome").eq("created"))
            .and_where(Expr::col("acted_at").is_null()),
    )
}

/// Computes `(acted, total)` created owner to-dos over `[since, +inf)` per `(source_id, candidate_type)`.
pub fn act_rate_stats_since(
    r: &mut impl Read,
    ws: &str,
    owner: &str,
    since: i64,
) -> Result<BTreeMap<(String, String), ActRateStats>> {
    let rows = r.all(
        Query::select()
            .columns(["source_id", "candidate_type", "acted_at"])
            .from("attention_candidates_log")
            .and_where(Expr::col("workspace_id").eq(ws))
            .and_where(Expr::col("owner").eq(owner))
            .and_where(Expr::col("kind").eq("owner_todo"))
            .and_where(Expr::col("outcome").eq("created"))
            .and_where(Expr::col("created_at").gte(since)),
        |row| {
            Ok((
                row.get::<String>(0)?,
                row.get::<String>(1)?,
                row.get::<Option<i64>>(2)?,
            ))
        },
    )?;
    let mut out: BTreeMap<(String, String), ActRateStats> = BTreeMap::new();
    for (source_id, candidate_type, acted_at) in rows {
        let entry = out.entry((source_id, candidate_type)).or_default();
        entry.total += 1;
        if acted_at.is_some() {
            entry.acted += 1;
        }
    }
    Ok(out)
}

pub fn has_recent_or_open_review(
    r: &mut impl Read,
    ws: &str,
    owner: &str,
    source_id: &str,
    candidate_type: &str,
    since: i64,
) -> Result<bool> {
    Ok(r.one(
        Query::select()
            .column("id")
            .from("attention_type_reviews")
            .and_where(Expr::col("workspace_id").eq(ws))
            .and_where(Expr::col("owner").eq(owner))
            .and_where(Expr::col("source_id").eq(source_id))
            .and_where(Expr::col("candidate_type").eq(candidate_type))
            .and_where(
                Expr::col("state")
                    .eq("open")
                    .or(Expr::col("created_at").gte(since)),
            )
            .limit(1),
        |row| row.get::<String>(0),
    )?
    .is_some())
}

pub fn insert_type_review(w: &mut W<'_>, row: &NewTypeReview<'_>) -> Result<()> {
    w.exec(
        Query::insert()
            .into_table("attention_type_reviews")
            .columns([
                "id",
                "workspace_id",
                "owner",
                "source_id",
                "candidate_type",
                "decision_id",
                "state",
                "acted_count",
                "total_count",
                "window_start",
                "created_at",
                "updated_at",
            ])
            .values_panic([
                row.id.into(),
                row.ws.into(),
                row.owner.into(),
                row.source_id.into(),
                row.candidate_type.into(),
                row.decision_id.into(),
                "open".into(),
                (row.acted_count as i64).into(),
                (row.total_count as i64).into(),
                row.window_start.into(),
                row.now.into(),
                row.now.into(),
            ]),
    )?;
    Ok(())
}

pub fn get_type_review(r: &mut impl Read, ws: &str, id: &str) -> Result<Option<TypeReviewRow>> {
    r.one(
        Query::select()
            .columns([
                "id",
                "workspace_id",
                "owner",
                "source_id",
                "candidate_type",
                "decision_id",
                "state",
                "acted_count",
                "total_count",
                "window_start",
                "created_at",
                "updated_at",
            ])
            .from("attention_type_reviews")
            .and_where(Expr::col("workspace_id").eq(ws))
            .and_where(Expr::col("id").eq(id)),
        type_review_row,
    )
}

pub fn get_type_review_by_decision(
    r: &mut impl Read,
    ws: &str,
    decision_id: &str,
) -> Result<Option<TypeReviewRow>> {
    r.one(
        Query::select()
            .columns([
                "id",
                "workspace_id",
                "owner",
                "source_id",
                "candidate_type",
                "decision_id",
                "state",
                "acted_count",
                "total_count",
                "window_start",
                "created_at",
                "updated_at",
            ])
            .from("attention_type_reviews")
            .and_where(Expr::col("workspace_id").eq(ws))
            .and_where(Expr::col("decision_id").eq(decision_id)),
        type_review_row,
    )
}

pub fn set_type_review_state(
    w: &mut W<'_>,
    ws: &str,
    id: &str,
    state: &str,
    now: i64,
) -> Result<bool> {
    Ok(w.exec(
        Query::update()
            .table("attention_type_reviews")
            .value("state", state)
            .value("updated_at", now)
            .and_where(Expr::col("workspace_id").eq(ws))
            .and_where(Expr::col("id").eq(id)),
    )? != 0)
}
