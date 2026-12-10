//! Typed store contract for automated producer outputs (`AutoOutput{audience, ask}`).
//!
//! Automated producers (scheduled digests, event flows, alerts, modules) declare who reads
//! an output (`audience`) and what the reader should do (`ask`) so storage rejects untyped or
//! silent noise before it enters the UI.

use sea_query::{Expr, ExprTrait, OnConflict, Order, Query};
use steve_types::{AskKind, AudienceKind, AutoOutput, AutoOutputSeverity, ProducerKind};
use thiserror::Error;

use crate::contract::Row;
use crate::contract::sealed::Q;
use crate::{Read, StoreError, W};

#[derive(Debug, Error)]
pub enum AutoOutputError {
    #[error("auto output headline cannot be blank")]
    EmptyHeadline,
    #[error("owner-addressed auto output requires an owner user id in audience_ref")]
    MissingOwnerRef,
    #[error("invalid stored auto output {field}: {value}")]
    InvalidStored { field: &'static str, value: String },
    #[error(transparent)]
    Store(#[from] StoreError),
}

pub type ContractResult<T> = std::result::Result<T, AutoOutputError>;

pub struct NewAutoOutput<'a> {
    pub ws: &'a str,
    pub producer_kind: ProducerKind,
    pub producer_id: &'a str,
    pub audience_kind: AudienceKind,
    pub audience_ref: Option<&'a str>,
    pub ask_kind: AskKind,
    pub due: Option<i64>,
    pub severity: AutoOutputSeverity,
    pub headline: &'a str,
    pub source_conv: Option<&'a str>,
    pub source_message_id: Option<&'a str>,
    pub source_label: Option<&'a str>,
    pub source_href: Option<&'a str>,
    pub target_kind: Option<&'a str>,
    pub target_id: Option<&'a str>,
    pub parent_item_id: Option<&'a str>,
    pub child_item_id: Option<&'a str>,
    pub dedupe_key: Option<&'a str>,
    pub now: i64,
}

const COLUMNS: [&str; 19] = [
    "id",
    "producer_kind",
    "producer_id",
    "audience_kind",
    "audience_ref",
    "ask_kind",
    "due",
    "severity",
    "headline",
    "source_conv",
    "source_message_id",
    "source_label",
    "source_href",
    "target_kind",
    "target_id",
    "parent_item_id",
    "child_item_id",
    "acted_at",
    "created",
];

fn row(r: &Row<'_>) -> std::result::Result<AutoOutput, StoreError> {
    let raw_producer: String = r.get(1)?;
    let producer_kind = ProducerKind::parse(&raw_producer).ok_or_else(|| {
        StoreError::Conflict(format!(
            "invalid auto_outputs.producer_kind: {raw_producer}"
        ))
    })?;
    let raw_audience: String = r.get(3)?;
    let audience_kind = AudienceKind::parse(&raw_audience).ok_or_else(|| {
        StoreError::Conflict(format!(
            "invalid auto_outputs.audience_kind: {raw_audience}"
        ))
    })?;
    let raw_ask: String = r.get(5)?;
    let ask_kind = AskKind::parse(&raw_ask)
        .ok_or_else(|| StoreError::Conflict(format!("invalid auto_outputs.ask_kind: {raw_ask}")))?;
    let raw_severity: String = r.get(7)?;
    let severity = AutoOutputSeverity::parse(&raw_severity).ok_or_else(|| {
        StoreError::Conflict(format!("invalid auto_outputs.severity: {raw_severity}"))
    })?;
    Ok(AutoOutput {
        id: r.get(0)?,
        producer_kind,
        producer_id: r.get(2)?,
        audience_kind,
        audience_ref: r.get(4)?,
        ask_kind,
        due: r.get(6)?,
        severity,
        headline: r.get(8)?,
        source_conv: r.get(9)?,
        source_message_id: r.get(10)?,
        source_label: r.get(11)?,
        source_href: r.get(12)?,
        target_kind: r.get(13)?,
        target_id: r.get(14)?,
        parent_item_id: r.get(15)?,
        child_item_id: r.get(16)?,
        acted_at: r.get(17)?,
        created: r.get(18)?,
    })
}

pub fn insert(w: &mut W<'_>, out: &NewAutoOutput<'_>) -> ContractResult<String> {
    let headline = out.headline.trim();
    if headline.is_empty() {
        return Err(AutoOutputError::EmptyHeadline);
    }
    if out.audience_kind == AudienceKind::Owner
        && out.audience_ref.is_none_or(|s| s.trim().is_empty())
    {
        return Err(AutoOutputError::MissingOwnerRef);
    }
    let id = crate::uid("ao");
    let inserted = w.exec(&build_insert_query(&id, headline, out))?;
    if inserted == 0
        && let Some(dedupe) = out.dedupe_key
        && let Some(existing) = w.one(
            Query::select()
                .column("id")
                .from("auto_outputs")
                .and_where(Expr::col("workspace_id").eq(out.ws))
                .and_where(Expr::col("dedupe_key").eq(dedupe)),
            |r| r.get::<String>(0),
        )?
    {
        return Ok(existing);
    }
    if inserted > 0 {
        metrics::counter!(
            "steve_auto_output_total",
            "producer" => out.producer_kind.as_str(),
            "audience" => out.audience_kind.as_str(),
            "ask" => out.ask_kind.as_str(),
            "severity" => out.severity.as_str(),
        )
        .increment(1);
    }
    Ok(id)
}

fn build_insert_query(
    id: &str,
    headline: &str,
    out: &NewAutoOutput<'_>,
) -> sea_query::InsertStatement {
    let conflict = match out.dedupe_key {
        Some(_) => OnConflict::columns(["workspace_id", "dedupe_key"])
            .target_and_where(Expr::col("dedupe_key").is_not_null())
            .do_nothing()
            .to_owned(),
        None => OnConflict::column("id").do_nothing().to_owned(),
    };
    let mut stmt = Query::insert();
    stmt.into_table("auto_outputs")
        .columns(COLUMNS.into_iter().chain(["workspace_id", "dedupe_key"]))
        .values_panic([
            id.into(),
            out.producer_kind.as_str().into(),
            out.producer_id.into(),
            out.audience_kind.as_str().into(),
            out.audience_ref.into(),
            out.ask_kind.as_str().into(),
            out.due.into(),
            out.severity.as_str().into(),
            headline.into(),
            out.source_conv.into(),
            out.source_message_id.into(),
            out.source_label.into(),
            out.source_href.into(),
            out.target_kind.into(),
            out.target_id.into(),
            out.parent_item_id.into(),
            out.child_item_id.into(),
            Option::<i64>::None.into(),
            out.now.into(),
            out.ws.into(),
            out.dedupe_key.into(),
        ])
        .on_conflict(conflict);
    stmt
}

pub fn list_for_parent(
    r: &mut impl Read,
    ws: &str,
    parent_item_id: &str,
) -> std::result::Result<Vec<AutoOutput>, StoreError> {
    r.all(
        Query::select()
            .columns(COLUMNS)
            .from("auto_outputs")
            .and_where(Expr::col("workspace_id").eq(ws))
            .and_where(Expr::col("parent_item_id").eq(parent_item_id))
            .order_by("created", Order::Asc),
        row,
    )
}

pub fn list_for_child(
    r: &mut impl Read,
    ws: &str,
    child_item_id: &str,
) -> std::result::Result<Vec<AutoOutput>, StoreError> {
    r.all(
        Query::select()
            .columns(COLUMNS)
            .from("auto_outputs")
            .and_where(Expr::col("workspace_id").eq(ws))
            .and_where(Expr::col("child_item_id").eq(child_item_id))
            .order_by("created", Order::Asc),
        row,
    )
}

pub fn mark_acted_for_target(
    w: &mut W<'_>,
    ws: &str,
    target_kind: &str,
    target_id: &str,
    now: i64,
) -> std::result::Result<u64, StoreError> {
    let producers: Vec<String> = w.all(
        Query::select()
            .column("producer_kind")
            .from("auto_outputs")
            .and_where(Expr::col("workspace_id").eq(ws))
            .and_where(Expr::col("target_kind").eq(target_kind))
            .and_where(Expr::col("target_id").eq(target_id))
            .and_where(Expr::col("acted_at").is_null()),
        |r| r.get(0),
    )?;
    if producers.is_empty() {
        return Ok(0);
    }
    let updated = w.exec(
        Query::update()
            .table("auto_outputs")
            .value("acted_at", now)
            .and_where(Expr::col("workspace_id").eq(ws))
            .and_where(Expr::col("target_kind").eq(target_kind))
            .and_where(Expr::col("target_id").eq(target_id))
            .and_where(Expr::col("acted_at").is_null()),
    )?;
    if updated > 0 {
        for producer in producers {
            let label = ProducerKind::parse(&producer)
                .map(ProducerKind::as_str)
                .unwrap_or("module");
            metrics::counter!("steve_auto_output_acted_total", "producer" => label).increment(1);
        }
    }
    Ok(updated)
}

pub fn delete_for_target(
    w: &mut W<'_>,
    ws: &str,
    target_kind: &str,
    target_id: &str,
) -> std::result::Result<u64, StoreError> {
    w.exec(
        Query::delete()
            .from_table("auto_outputs")
            .and_where(Expr::col("workspace_id").eq(ws))
            .and_where(Expr::col("target_kind").eq(target_kind))
            .and_where(Expr::col("target_id").eq(target_id)),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use sea_query::{PostgresQueryBuilder, SqliteQueryBuilder};

    #[test]
    fn deduped_insert_targets_partial_unique_index_for_both_dialects() {
        let out = NewAutoOutput {
            ws: "default",
            producer_kind: ProducerKind::Digest,
            producer_id: "flw_1",
            audience_kind: AudienceKind::Record,
            audience_ref: None,
            ask_kind: AskKind::None,
            due: None,
            severity: AutoOutputSeverity::Normal,
            headline: "Saved item",
            source_conv: None,
            source_message_id: None,
            source_label: None,
            source_href: None,
            target_kind: None,
            target_id: None,
            parent_item_id: None,
            child_item_id: None,
            dedupe_key: Some("k_1"),
            now: 1,
        };
        let q = build_insert_query("ao_1", "Saved item", &out);
        let (sqlite_sql, _) = q.build(SqliteQueryBuilder);
        let (pg_sql, _) = q.build(PostgresQueryBuilder);
        for sql in [sqlite_sql, pg_sql] {
            assert!(
                sql.contains(
                    r#"ON CONFLICT ("workspace_id", "dedupe_key") WHERE "dedupe_key" IS NOT NULL DO NOTHING"#
                ),
                "unexpected SQL: {sql}"
            );
        }
    }
}
