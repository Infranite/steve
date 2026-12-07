use std::collections::BTreeMap;

use sea_query::{Expr, ExprTrait, Func, JoinType, Order, Query, SelectStatement};

use crate::contract::Json;
use crate::{Read, Result};

use super::items::decision_row;
use super::{
    DailyFilter, DecisionReads, DecisionRow, ItemHistory, ItemStats, TurnReads, UsageReads,
};

#[derive(Clone, Copy)]
pub struct ReportScope<'a> {
    pub ws: &'a str,
    pub lo: i64,
    pub hi: i64,
    pub project: Option<&'a str>,
    pub bot: Option<&'a str>,
}

impl ReportScope<'_> {
    pub fn has_item_filters(&self) -> bool {
        self.project.is_some() || self.bot.is_some()
    }
}

pub struct MarkReads<'a, C>(pub &'a mut C);
pub struct TimelineReads<'a, C>(pub &'a mut C);
pub struct SessionReads<'a, C>(pub &'a mut C);

pub struct CompletedItem {
    pub id: String,
    pub lead: Option<i64>,
    pub cycle: Option<i64>,
    pub first: Option<i64>,
    pub wait: Option<i64>,
    pub agent: Option<i64>,
    pub accepted: Option<i64>,
    pub tokens: i64,
    pub models: BTreeMap<String, [i64; 4]>,
    pub done_at: i64,
}

pub type MarkChange = (String, i64, Option<String>, Option<String>);

pub struct TurnMeasure {
    pub started: i64,
    pub ended: i64,
    pub reason: Option<String>,
    pub attempt: i64,
    pub transient: bool,
    pub permissions: i64,
}

pub(super) fn range(column: Expr, scope: ReportScope<'_>) -> Expr {
    column.clone().gte(scope.lo).and(column.lt(scope.hi))
}

pub(super) fn dimensions(q: &mut SelectStatement, table: &'static str, scope: ReportScope<'_>) {
    for (field, val) in [("project_id", scope.project), ("bot_id", scope.bot)] {
        if let Some(val) = val {
            q.and_where(Expr::col((table, field)).eq(val));
        }
    }
}

pub(super) fn join_items(q: &mut SelectStatement, table: &'static str, scope: ReportScope<'_>) {
    q.join_as(
        JoinType::InnerJoin,
        "items",
        "i",
        Expr::col(("i", "id")).equals((table, "item_id")),
    );
    dimensions(q, "i", scope);
}

/// Excludes rows whose joined `items` table (`item_alias`) carries a structured
/// `github_analysis` link. Callers must join `items` as `item_alias` beforehand.
pub(super) fn exclude_analysis_reports(q: &mut SelectStatement, item_alias: &'static str) {
    q.and_where(crate::github::has_analysis_report_link(item_alias).not());
}

/// Excludes rows whose joined `items` table (`item_alias`) is a `digest_batch_runs` child item.
pub(super) fn exclude_digest_batches(q: &mut SelectStatement, item_alias: &'static str) {
    q.and_where(
        Expr::exists(
            Query::select()
                .expr(Expr::cust("1"))
                .from("digest_batch_runs")
                .and_where(Expr::col("child_item_id").equals((item_alias, "id")))
                .take(),
        )
        .not(),
    );
}

pub(super) fn token_sum(table: &'static str) -> Expr {
    Expr::col((table, "input"))
        .add(Expr::col((table, "output")))
        .add(Expr::col((table, "cache_read")))
        .add(Expr::col((table, "cache_write")))
}

impl<C: Read> ItemHistory<'_, C> {
    pub fn created_sources(&mut self, scope: ReportScope<'_>) -> Result<Vec<Vec<String>>> {
        let mut q = Query::select();
        q.column(("i", "source"))
            .from_as("items", "i")
            .and_where(Expr::col(("i", "workspace_id")).eq(scope.ws))
            .and_where(Expr::col(("i", "kind")).eq("task"))
            .and_where(range(Expr::col(("i", "created")), scope));
        dimensions(&mut q, "i", scope);
        exclude_digest_batches(&mut q, "i");
        self.0.all(&q, |r| Ok(r.get::<Json<_>>(0)?.0))
    }

    pub fn open_tasks(&mut self, scope: ReportScope<'_>, states: &[&str]) -> Result<i64> {
        let mut q = Query::select();
        q.expr(Func::count(Expr::col(("i", "id"))))
            .from_as("items", "i")
            .and_where(Expr::col(("i", "workspace_id")).eq(scope.ws))
            .and_where(Expr::col(("i", "kind")).eq("task"))
            .and_where(Expr::col(("i", "archived")).eq(0_i64))
            .and_where(Expr::col(("i", "phase")).is_in(states.iter().copied()));
        dimensions(&mut q, "i", scope);
        exclude_digest_batches(&mut q, "i");
        Ok(self.0.one(&q, |r| r.get(0))?.unwrap_or_default())
    }
}

impl<C: Read> MarkReads<'_, C> {
    fn changes_query(scope: ReportScope<'_>, kind: &str) -> SelectStatement {
        let mut q = Query::select();
        q.columns([
            ("m", "item_id"),
            ("m", "ts"),
            ("m", "from_v"),
            ("m", "to_v"),
        ])
        .from_as("item_marks", "m")
        .and_where(Expr::col(("m", "workspace_id")).eq(scope.ws))
        .and_where(Expr::col(("m", "kind")).eq(kind))
        .and_where(range(Expr::col(("m", "ts")), scope))
        .order_by(("m", "ts"), Order::Asc)
        .order_by(("m", "id"), Order::Asc);
        join_items(&mut q, "m", scope);
        q
    }

    pub fn changes(&mut self, scope: ReportScope<'_>, kind: &str) -> Result<Vec<MarkChange>> {
        let q = Self::changes_query(scope, kind);
        self.0
            .all(&q, |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
    }

    /// Like [`Self::changes`], excluding items carrying a structured `github_analysis` link.
    pub fn work_changes(&mut self, scope: ReportScope<'_>, kind: &str) -> Result<Vec<MarkChange>> {
        let mut q = Self::changes_query(scope, kind);
        exclude_analysis_reports(&mut q, "i");
        exclude_digest_batches(&mut q, "i");
        self.0
            .all(&q, |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
    }
}

impl<C: Read> ItemStats<'_, C> {
    pub fn completed(&mut self, scope: ReportScope<'_>) -> Result<Vec<CompletedItem>> {
        let mut q = Query::select();
        q.columns([("s", "item_id"), ("s", "lead_ms"), ("s", "cycle_ms")])
            .expr(Expr::col(("s", "first_deliver")).sub(Expr::col(("s", "first_turn"))))
            .columns([("s", "wait_ms"), ("s", "agent_ms"), ("s", "accepted")])
            .expr(token_sum("s"))
            .columns([("s", "models"), ("s", "done_at")])
            .from_as("item_stats", "s")
            .and_where(Expr::col(("s", "workspace_id")).eq(scope.ws))
            .and_where(range(Expr::col(("s", "done_at")), scope));
        join_items(&mut q, "s", scope);
        exclude_analysis_reports(&mut q, "i");
        exclude_digest_batches(&mut q, "i");
        self.0.all(&q, |r| {
            Ok(CompletedItem {
                id: r.get(0)?,
                lead: r.get(1)?,
                cycle: r.get(2)?,
                first: r.get(3)?,
                wait: r.get(4)?,
                agent: r.get(5)?,
                accepted: r.get(6)?,
                tokens: r.get(7)?,
                models: r.get::<Json<_>>(8)?.0,
                done_at: r.get(9)?,
            })
        })
    }

    pub fn first_passes(&mut self, scope: ReportScope<'_>) -> Result<Vec<bool>> {
        let mut q = Query::select();
        q.column(("s", "first_pass"))
            .from_as("item_stats", "s")
            .and_where(Expr::col(("s", "workspace_id")).eq(scope.ws))
            .and_where(range(Expr::col(("s", "first_deliver")), scope))
            .and_where(Expr::col(("s", "first_pass")).is_not_null());
        join_items(&mut q, "s", scope);
        exclude_digest_batches(&mut q, "i");
        self.0.all(&q, |r| r.get(0))
    }
}

impl<C: Read> DecisionReads<'_, C> {
    pub fn created(&mut self, scope: ReportScope<'_>) -> Result<Vec<(DecisionRow, String, bool)>> {
        let mut q = Query::select();
        q.columns(
            [
                "id",
                "kind",
                "status",
                "created",
                "resolved",
                "result",
                "subject_type",
            ]
            .map(|c| ("d", c)),
        )
        .from_as("decisions", "d")
        .and_where(Expr::col(("d", "workspace_id")).eq(scope.ws))
        .and_where(range(Expr::col(("d", "created")), scope));
        if scope.has_item_filters() {
            join_items(&mut q, "d", scope);
            q.expr(crate::github::has_analysis_report_link("i"));
        } else {
            q.join_as(
                JoinType::LeftJoin,
                "items",
                "ri",
                Expr::col(("ri", "id"))
                    .equals(("d", "item_id"))
                    .and(Expr::col(("ri", "workspace_id")).equals(("d", "workspace_id"))),
            )
            .expr(crate::github::has_analysis_report_link("ri"));
        }
        self.0
            .all(&q, |r| Ok((decision_row(r)?, r.get(6)?, r.get(7)?)))
    }

    fn reworks_query(&mut self, scope: ReportScope<'_>) -> SelectStatement {
        let choice = self
            .0
            .db()
            .dialect()
            .json_field(Expr::col(("d", "result")), "choice");
        let mut q = Query::select();
        q.expr(Func::count(Expr::col(("d", "id"))))
            .from_as("decisions", "d")
            .and_where(Expr::col(("d", "workspace_id")).eq(scope.ws))
            .and_where(Expr::col(("d", "kind")).eq("accept"))
            .and_where(range(Expr::col(("d", "resolved")), scope))
            .and_where(choice.eq("rework"));
        join_items(&mut q, "d", scope);
        q
    }

    pub fn reworks(&mut self, scope: ReportScope<'_>) -> Result<i64> {
        let q = self.reworks_query(scope);
        Ok(self.0.one(&q, |r| r.get(0))?.unwrap_or_default())
    }

    /// Like [`Self::reworks`], excluding items carrying a structured `github_analysis` link.
    pub fn work_reworks(&mut self, scope: ReportScope<'_>) -> Result<i64> {
        let mut q = self.reworks_query(scope);
        exclude_analysis_reports(&mut q, "i");
        exclude_digest_batches(&mut q, "i");
        Ok(self.0.one(&q, |r| r.get(0))?.unwrap_or_default())
    }
}

impl<C: Read> TimelineReads<'_, C> {
    fn owner_messages_query(scope: ReportScope<'_>) -> SelectStatement {
        let mut q = Query::select();
        q.expr(Func::count(Expr::col(("t", "item_id"))))
            .from_as("timeline", "t")
            .and_where(Expr::col(("i", "workspace_id")).eq(scope.ws))
            .and_where(Expr::col(("t", "kind")).eq("me"))
            .and_where(Expr::col(("t", "actor")).eq("me"))
            .and_where(range(Expr::col(("t", "ts")), scope));
        join_items(&mut q, "t", scope);
        q
    }

    pub fn owner_messages(&mut self, scope: ReportScope<'_>) -> Result<i64> {
        let q = Self::owner_messages_query(scope);
        Ok(self.0.one(&q, |r| r.get(0))?.unwrap_or_default())
    }

    /// Like [`Self::owner_messages`], excluding messages on GitHub analysis report items.
    pub fn work_owner_messages(&mut self, scope: ReportScope<'_>) -> Result<i64> {
        let mut q = Self::owner_messages_query(scope);
        exclude_analysis_reports(&mut q, "i");
        exclude_digest_batches(&mut q, "i");
        Ok(self.0.one(&q, |r| r.get(0))?.unwrap_or_default())
    }
}

impl<C: Read> TurnReads<'_, C> {
    pub fn completed_in(&mut self, scope: ReportScope<'_>) -> Result<Vec<TurnMeasure>> {
        let mut q = Query::select();
        q.columns(
            [
                "started",
                "ended",
                "stop_reason",
                "attempt",
                "transient",
                "permissions",
            ]
            .map(|c| ("t", c)),
        )
        .from_as("agent_turns", "t")
        .and_where(Expr::col(("t", "workspace_id")).eq(scope.ws))
        .and_where(range(Expr::col(("t", "started")), scope))
        .and_where(Expr::col(("t", "ended")).is_not_null());
        dimensions(&mut q, "t", scope);
        self.0.all(&q, |r| {
            Ok(TurnMeasure {
                started: r.get(0)?,
                ended: r.get(1)?,
                reason: r.get(2)?,
                attempt: r.get(3)?,
                transient: r.get(4)?,
                permissions: r.get(5)?,
            })
        })
    }
}

impl<C: Read> UsageReads<'_, C> {
    pub fn gateway_outcomes(&mut self, f: DailyFilter<'_>) -> Result<(i64, i64)> {
        let mut q = Query::select();
        q.expr(Func::sum(
            Expr::col("attempts").gt(Expr::Constant(1_i64.into())),
        ))
        .expr(Func::sum(Expr::col("ok").eq(Expr::Constant(0_i64.into()))))
        .from_as("usage_records", "u")
        .and_where(Expr::col("workspace_id").eq(f.ws))
        .and_where(Expr::col("source").eq("gateway"))
        .and_where(Expr::col("day").between(f.from, f.to));
        for (field, value) in [("project_id", f.project), ("bot_id", f.bot)] {
            if let Some(value) = value {
                q.and_where(Expr::col(field).eq(value));
            }
        }
        Ok(self
            .0
            .one(&q, |r| {
                Ok((
                    r.get::<Option<i64>>(0)?.unwrap_or_default(),
                    r.get::<Option<i64>>(1)?.unwrap_or_default(),
                ))
            })?
            .unwrap_or_default())
    }

    pub fn earliest(&mut self, ws: &str, sources: &[&str]) -> Result<Option<String>> {
        Ok(self
            .0
            .one(
                Query::select()
                    .expr(Func::min(Expr::col("day")))
                    .from("usage_records")
                    .and_where(Expr::col("workspace_id").eq(ws))
                    .and_where(Expr::col("source").is_in(sources.iter().copied())),
                |r| r.get::<Option<String>>(0),
            )?
            .flatten())
    }
}

impl<C: Read> SessionReads<'_, C> {
    pub fn close_to_limit(&mut self, ws: &str) -> Result<i64> {
        Ok(self
            .0
            .one(
                Query::select()
                    .expr(Func::count(Expr::col("id")))
                    .from("sessions")
                    .and_where(Expr::col("workspace_id").eq(ws))
                    .and_where(Expr::col("source").eq("Steve"))
                    .and_where(Expr::col("size").gt(0_i64))
                    .and_where(
                        Expr::col("used")
                            .mul(5_i64)
                            .gt(Expr::col("size").mul(4_i64)),
                    )
                    .and_where(Expr::col("status").is_in(["running", "starting", "idle"])),
                |r| r.get(0),
            )?
            .unwrap_or_default())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{NoPublisher, Store, WS};
    use sea_query::{PostgresQueryBuilder, SqliteQueryBuilder};

    #[test]
    fn analysis_report_exclusion_uses_links_covering_index_and_avoids_pg_param() {
        let scope = ReportScope {
            ws: WS,
            lo: 1_793_491_200_000,
            hi: 1_793_577_600_000,
            project: None,
            bot: None,
        };
        let q = super::super::views::completed_at_query(scope);
        let (sqlite_sql, sqlite_vals) = q.build(SqliteQueryBuilder);
        let (_pg_sql, pg_vals) = q.build(PostgresQueryBuilder);
        assert!(
            pg_vals
                .0
                .iter()
                .all(|v| *v != sea_query::Value::BigInt(Some(1))),
            "SELECT 1 inside EXISTS must not become a bound Postgres parameter: {:?}",
            pg_vals.0
        );

        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("plan.sqlite3"), NoPublisher).unwrap();
        let plan: Vec<String> = store
            .sqlite_read::<_, crate::StoreError>(|conn| {
                let mut explain = conn.prepare(&format!("EXPLAIN QUERY PLAN {sqlite_sql}"))?;
                let mut params: Vec<rusqlite::types::Value> =
                    Vec::with_capacity(sqlite_vals.0.len());
                for v in &sqlite_vals.0 {
                    let sql_val = match v {
                        sea_query::Value::String(Some(s)) => {
                            rusqlite::types::Value::Text(s.clone())
                        }
                        sea_query::Value::BigInt(Some(n)) => rusqlite::types::Value::Integer(*n),
                        other => panic!("unexpected sea_query param: {other:?}"),
                    };
                    params.push(sql_val);
                }
                let rows = explain.query_map(rusqlite::params_from_iter(params), |r| {
                    r.get::<_, String>(3)
                })?;
                Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
            })
            .unwrap();
        let joined = plan.join("\n");
        assert!(
            joined.contains("SEARCH al USING COVERING INDEX sqlite_autoindex_links_1"),
            "expected covering index lookup on links, got:\n{joined}"
        );
        assert!(
            !joined.contains("SCAN al"),
            "unexpected table scan on links:\n{joined}"
        );
    }

    #[test]
    fn digest_batches_are_excluded_from_reports_and_views_while_parent_stays_included() {
        use crate::digest::{NewBatchRun, NewDailyParent, batches_on};
        use crate::statistics::ItemFacts;
        use crate::{FlowRows, NewFlowRow, NewMark};
        use steve_types::{ItemPhase, ItemSourceKind};

        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("stats.sqlite3"), NoPublisher).unwrap();
        store.ensure_workspace().unwrap();
        store
            .bots()
            .seed(
                "steve",
                true,
                &crate::NewBot {
                    name: "Steve".into(),
                    harness: "claude-code".into(),
                    ..Default::default()
                },
                WS,
            )
            .unwrap();
        let lo = 1_793_491_200_000_i64;
        let hi = lo + 86_400_000;
        let parent = store
            .items()
            .create(
                WS,
                &crate::NewItem {
                    title: "整理 · 12-07".into(),
                    goal: "每日汇总".into(),
                    bot_id: "steve".into(),
                    phase: Some(ItemPhase::Active),
                    source: Some(("定时整理".into(), ItemSourceKind::DigestParent)),
                    ..Default::default()
                },
            )
            .unwrap()
            .unwrap();
        let child = store
            .items()
            .create(
                WS,
                &crate::NewItem {
                    title: "整理 · 12-07 · 第 1 批".into(),
                    goal: "第 1 批".into(),
                    bot_id: "steve".into(),
                    phase: Some(ItemPhase::Active),
                    source: Some(("整理批次".into(), ItemSourceKind::DigestBatch)),
                    parent: Some(crate::Parent {
                        item: Some(Some(parent.id.clone())),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            )
            .unwrap()
            .unwrap();

        let parent_created = parent.created;
        let child_created = child.created;
        let created_lo = std::cmp::min(std::cmp::min(parent_created, child_created), lo) - 10;
        let created_hi = std::cmp::max(std::cmp::max(parent_created, child_created), hi) + 10_000;
        let scope = ReportScope {
            ws: WS,
            lo: created_lo,
            hi: created_hi,
            project: None,
            bot: None,
        };

        store
            .write(|w| -> crate::Result<()> {
                FlowRows(w).create(&NewFlowRow {
                    id: "flw_digest",
                    ws: WS,
                    actor: "steve",
                    kind: "schedule",
                    name: "对话整理",
                    description: "",
                    enabled: true,
                    graph: &serde_json::json!({}),
                    origin: "sched",
                    origin_label: "sched",
                    schedule: None,
                    now: lo + 10,
                })?;
                let _ = batches_on(w).insert_daily_parent(&NewDailyParent {
                    ws: WS,
                    flow_id: "flw_digest",
                    local_day: "2026-12-07",
                    parent_item_id: &parent.id,
                    schedule_name: "对话整理",
                    backlog_initial: 5,
                    now: lo + 20,
                })?;
                batches_on(w).insert_batch_run(&NewBatchRun {
                    child_item_id: &child.id,
                    parent_item_id: &parent.id,
                    ws: WS,
                    flow_id: "flw_digest",
                    flow_run_id: "run_1",
                    batch_no: 1,
                    backlog_at_start: 5,
                    now: lo + 30,
                })?;
                Ok(())
            })
            .unwrap();

        assert_eq!(
            store
                .read(|r| ItemHistory(r).open_tasks(scope, &["active"]))
                .unwrap(),
            1
        );

        store
            .write(|w| -> crate::Result<()> {
                crate::lifecycle_write_in(
                    w,
                    &parent.id,
                    &crate::LifecycleWrite {
                        phase: ItemPhase::Closed,
                        outcome: Some("completed".into()),
                        closed_at: Some(lo + 5_000),
                        ..Default::default()
                    },
                )?;
                crate::lifecycle_write_in(
                    w,
                    &child.id,
                    &crate::LifecycleWrite {
                        phase: ItemPhase::Closed,
                        outcome: Some("completed".into()),
                        closed_at: Some(lo + 4_000),
                        ..Default::default()
                    },
                )?;
                for (id, created, done_at, lead) in [
                    (&parent.id, parent_created, lo + 5_000, 5_000_i64),
                    (&child.id, child_created, lo + 4_000, 4_000_i64),
                ] {
                    ItemStats(w).put(
                        WS,
                        id,
                        &ItemFacts {
                            created,
                            done_at: Some(done_at),
                            lead_ms: Some(lead),
                            ..Default::default()
                        },
                        done_at,
                    )?;
                }
                Ok(())
            })
            .unwrap();

        for (id, done_at) in [(&parent.id, lo + 5_000), (&child.id, lo + 4_000)] {
            store
                .stats()
                .mark_add(&NewMark {
                    workspace_id: WS.into(),
                    item_id: id.clone(),
                    ts: done_at,
                    kind: "status".into(),
                    from_v: Some("active".into()),
                    to_v: Some("completed".into()),
                    actor: "steve".into(),
                    r#ref: None,
                    detail: serde_json::json!({}),
                })
                .unwrap();
        }

        store
            .read(|r| -> crate::Result<()> {
                let sources = ItemHistory(r).created_sources(scope)?;
                assert_eq!(sources.len(), 1);
                assert_eq!(sources[0][1], "digest_parent");

                let completed = ItemStats(r).completed(scope)?;
                assert_eq!(completed.len(), 1);
                assert_eq!(completed[0].id, parent.id);

                let created_at = ItemHistory(r).created_at(scope)?;
                assert_eq!(created_at.len(), 1);

                let leads = ItemStats(r).completed_leads(scope)?;
                assert_eq!(leads, vec![(lo + 5_000, 5_000)]);

                let views = ItemStats(r).item_views(scope, None)?;
                assert_eq!(views.len(), 1);
                assert_eq!(views[0].id, parent.id);
                Ok(())
            })
            .unwrap();
    }
}
