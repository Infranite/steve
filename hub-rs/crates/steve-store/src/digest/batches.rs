//! Storage for daily digest parent items and their per-batch child item runs (#1202).

use sea_query::{Expr, ExprTrait, Func, JoinType, OnConflict, Order, Query};
use steve_types::DigestInputConv;

use crate::contract::{Json, Row};
use crate::{R, Read, Result, StoreError, W};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DailyParent {
    pub workspace_id: String,
    pub flow_id: String,
    pub local_day: String,
    pub parent_item_id: String,
    pub schedule_name: String,
    pub backlog_initial: i64,
    pub created: i64,
    pub updated: i64,
}

pub struct NewDailyParent<'a> {
    pub ws: &'a str,
    pub flow_id: &'a str,
    pub local_day: &'a str,
    pub parent_item_id: &'a str,
    pub schedule_name: &'a str,
    pub backlog_initial: i64,
    pub now: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BatchRun {
    pub child_item_id: String,
    pub parent_item_id: String,
    pub workspace_id: String,
    pub flow_id: String,
    pub flow_run_id: String,
    pub batch_no: i64,
    pub packets_leased: i64,
    pub packets_done: i64,
    pub packets_failed: i64,
    pub backlog_at_start: i64,
    pub inputs: Vec<DigestInputConv>,
    pub created: i64,
    pub updated: i64,
}

pub struct NewBatchRun<'a> {
    pub child_item_id: &'a str,
    pub parent_item_id: &'a str,
    pub ws: &'a str,
    pub flow_id: &'a str,
    pub flow_run_id: &'a str,
    pub batch_no: i64,
    pub backlog_at_start: i64,
    pub now: i64,
}

pub struct Batches<'a, C>(pub &'a mut C);

fn parent_row(r: &Row<'_>) -> Result<DailyParent> {
    Ok(DailyParent {
        workspace_id: r.get(0)?,
        flow_id: r.get(1)?,
        local_day: r.get(2)?,
        parent_item_id: r.get(3)?,
        schedule_name: r.get(4)?,
        backlog_initial: r.get(5)?,
        created: r.get(6)?,
        updated: r.get(7)?,
    })
}

fn batch_row(r: &Row<'_>) -> Result<BatchRun> {
    let inputs: Json<Vec<DigestInputConv>> = r.get(10)?;
    Ok(BatchRun {
        child_item_id: r.get(0)?,
        parent_item_id: r.get(1)?,
        workspace_id: r.get(2)?,
        flow_id: r.get(3)?,
        flow_run_id: r.get(4)?,
        batch_no: r.get(5)?,
        packets_leased: r.get(6)?,
        packets_done: r.get(7)?,
        packets_failed: r.get(8)?,
        backlog_at_start: r.get(9)?,
        inputs: inputs.0,
        created: r.get(11)?,
        updated: r.get(12)?,
    })
}

const PARENT_COLS: [&str; 8] = [
    "workspace_id",
    "flow_id",
    "local_day",
    "parent_item_id",
    "schedule_name",
    "backlog_initial",
    "created",
    "updated",
];

const BATCH_COLS: [&str; 13] = [
    "child_item_id",
    "parent_item_id",
    "workspace_id",
    "flow_id",
    "flow_run_id",
    "batch_no",
    "packets_leased",
    "packets_done",
    "packets_failed",
    "backlog_at_start",
    "inputs_json",
    "created",
    "updated",
];

impl<C: Read> Batches<'_, C> {
    pub fn daily_parent(
        &mut self,
        ws: &str,
        flow_id: &str,
        local_day: &str,
    ) -> Result<Option<DailyParent>> {
        self.0.one(
            Query::select()
                .columns(PARENT_COLS)
                .from("digest_daily_parents")
                .and_where(Expr::col("workspace_id").eq(ws))
                .and_where(Expr::col("flow_id").eq(flow_id))
                .and_where(Expr::col("local_day").eq(local_day)),
            parent_row,
        )
    }

    pub fn parent_by_item(
        &mut self,
        ws: &str,
        parent_item_id: &str,
    ) -> Result<Option<DailyParent>> {
        self.0.one(
            Query::select()
                .columns(PARENT_COLS)
                .from("digest_daily_parents")
                .and_where(Expr::col("workspace_id").eq(ws))
                .and_where(Expr::col("parent_item_id").eq(parent_item_id)),
            parent_row,
        )
    }

    pub fn batches_for_parent(&mut self, ws: &str, parent_item_id: &str) -> Result<Vec<BatchRun>> {
        self.0.all(
            Query::select()
                .columns(BATCH_COLS)
                .from("digest_batch_runs")
                .and_where(Expr::col("workspace_id").eq(ws))
                .and_where(Expr::col("parent_item_id").eq(parent_item_id))
                .order_by("batch_no", Order::Asc),
            batch_row,
        )
    }

    pub fn batch_by_child(&mut self, ws: &str, child_item_id: &str) -> Result<Option<BatchRun>> {
        self.0.one(
            Query::select()
                .columns(BATCH_COLS)
                .from("digest_batch_runs")
                .and_where(Expr::col("workspace_id").eq(ws))
                .and_where(Expr::col("child_item_id").eq(child_item_id)),
            batch_row,
        )
    }

    pub fn next_batch_no(&mut self, ws: &str, parent_item_id: &str) -> Result<i64> {
        let max_no: Option<i64> = self
            .0
            .one(
                Query::select()
                    .expr(Func::max(Expr::col("batch_no")))
                    .from("digest_batch_runs")
                    .and_where(Expr::col("workspace_id").eq(ws))
                    .and_where(Expr::col("parent_item_id").eq(parent_item_id)),
                |r| r.get::<Option<i64>>(0),
            )?
            .flatten();
        Ok(max_no.unwrap_or(0) + 1)
    }

    pub fn has_open_batches(&mut self, ws: &str, parent_item_id: &str) -> Result<bool> {
        Ok(self
            .0
            .one(
                Query::select()
                    .column(("b", "child_item_id"))
                    .from_as("digest_batch_runs", "b")
                    .inner_join(
                        "items",
                        Expr::col(("items", "id")).equals(("b", "child_item_id")),
                    )
                    .and_where(Expr::col(("b", "workspace_id")).eq(ws))
                    .and_where(Expr::col(("b", "parent_item_id")).eq(parent_item_id))
                    .and_where(Expr::col(("items", "phase")).ne("closed"))
                    .limit(1),
                |_| Ok(()),
            )?
            .is_some())
    }

    pub fn active_stale_parents(
        &mut self,
        ws: &str,
        flow_id: &str,
        exclude_local_day: &str,
    ) -> Result<Vec<DailyParent>> {
        self.0.all(
            Query::select()
                .columns(PARENT_COLS.map(|c| ("p", c)))
                .from_as("digest_daily_parents", "p")
                .join_as(
                    JoinType::InnerJoin,
                    "items",
                    "i",
                    Expr::col(("i", "id")).equals(("p", "parent_item_id")),
                )
                .and_where(Expr::col(("p", "workspace_id")).eq(ws))
                .and_where(Expr::col(("p", "flow_id")).eq(flow_id))
                .and_where(Expr::col(("p", "local_day")).ne(exclude_local_day))
                .and_where(Expr::col(("i", "phase")).ne("closed"))
                .order_by(("p", "local_day"), Order::Asc),
            parent_row,
        )
    }

    pub fn active_parents_for_flow(&mut self, ws: &str, flow_id: &str) -> Result<Vec<DailyParent>> {
        self.0.all(
            Query::select()
                .columns(PARENT_COLS.map(|c| ("p", c)))
                .from_as("digest_daily_parents", "p")
                .join_as(
                    JoinType::InnerJoin,
                    "items",
                    "i",
                    Expr::col(("i", "id")).equals(("p", "parent_item_id")),
                )
                .and_where(Expr::col(("p", "workspace_id")).eq(ws))
                .and_where(Expr::col(("p", "flow_id")).eq(flow_id))
                .and_where(Expr::col(("i", "phase")).ne("closed"))
                .order_by(("p", "local_day"), Order::Asc),
            parent_row,
        )
    }

    pub fn child_item_heads(
        &mut self,
        ws: &str,
        parent_item_id: &str,
    ) -> Result<std::collections::HashMap<String, (String, String, Option<String>)>> {
        let rows = self.0.all(
            Query::select()
                .columns([
                    ("items", "id"),
                    ("items", "title"),
                    ("items", "phase"),
                    ("items", "outcome"),
                ])
                .from_as("digest_batch_runs", "b")
                .inner_join(
                    "items",
                    Expr::col(("items", "id")).equals(("b", "child_item_id")),
                )
                .and_where(Expr::col(("b", "workspace_id")).eq(ws))
                .and_where(Expr::col(("b", "parent_item_id")).eq(parent_item_id)),
            |r| {
                Ok((
                    r.get::<String>(0)?,
                    r.get::<String>(1)?,
                    r.get::<String>(2)?,
                    r.get::<Option<String>>(3)?,
                ))
            },
        )?;
        Ok(rows
            .into_iter()
            .map(|(id, title, phase, outcome)| (id, (title, phase, outcome)))
            .collect())
    }
}

impl Batches<'_, W<'_>> {
    /// Insert the daily parent row idempotently and return the winning `parent_item_id`.
    pub fn insert_daily_parent(&mut self, p: &NewDailyParent<'_>) -> Result<String> {
        let inserted = self.0.exec(
            Query::insert()
                .into_table("digest_daily_parents")
                .columns(PARENT_COLS)
                .values_panic([
                    p.ws.into(),
                    p.flow_id.into(),
                    p.local_day.into(),
                    p.parent_item_id.into(),
                    p.schedule_name.into(),
                    p.backlog_initial.into(),
                    p.now.into(),
                    p.now.into(),
                ])
                .on_conflict(
                    OnConflict::columns(["workspace_id", "flow_id", "local_day"])
                        .do_nothing()
                        .to_owned(),
                ),
        )?;
        if inserted == 0
            && let Some(existing) = self.daily_parent(p.ws, p.flow_id, p.local_day)?
        {
            return Ok(existing.parent_item_id);
        }
        Ok(p.parent_item_id.to_owned())
    }

    pub fn touch_parent(&mut self, ws: &str, parent_item_id: &str, now: i64) -> Result<()> {
        self.0.exec(
            Query::update()
                .table("digest_daily_parents")
                .value("updated", now)
                .and_where(Expr::col("workspace_id").eq(ws))
                .and_where(Expr::col("parent_item_id").eq(parent_item_id)),
        )?;
        Ok(())
    }

    pub fn insert_batch_run(&mut self, b: &NewBatchRun<'_>) -> Result<()> {
        self.0.exec(
            Query::insert()
                .into_table("digest_batch_runs")
                .columns([
                    "child_item_id",
                    "parent_item_id",
                    "workspace_id",
                    "flow_id",
                    "flow_run_id",
                    "batch_no",
                    "packets_leased",
                    "packets_done",
                    "packets_failed",
                    "backlog_at_start",
                    "inputs_json",
                    "created",
                    "updated",
                ])
                .values_panic([
                    b.child_item_id.into(),
                    b.parent_item_id.into(),
                    b.ws.into(),
                    b.flow_id.into(),
                    b.flow_run_id.into(),
                    b.batch_no.into(),
                    0_i64.into(),
                    0_i64.into(),
                    0_i64.into(),
                    b.backlog_at_start.into(),
                    "[]".into(),
                    b.now.into(),
                    b.now.into(),
                ]),
        )?;
        Ok(())
    }

    pub fn record_leased(
        &mut self,
        ws: &str,
        child_item_id: &str,
        packets_leased: i64,
        inputs: &[DigestInputConv],
        now: i64,
    ) -> Result<()> {
        let Some(existing) = self.batch_by_child(ws, child_item_id)? else {
            return Ok(());
        };
        let mut merged: std::collections::BTreeMap<String, DigestInputConv> = existing
            .inputs
            .into_iter()
            .map(|c| (c.conv.clone(), c))
            .collect();
        for inp in inputs {
            merged
                .entry(inp.conv.clone())
                .and_modify(|e| e.packets += inp.packets)
                .or_insert_with(|| inp.clone());
        }
        let inputs_json = serde_json::to_string(&merged.into_values().collect::<Vec<_>>())
            .map_err(|e| StoreError::Conflict(e.to_string()))?;
        self.0.exec(
            Query::update()
                .table("digest_batch_runs")
                .value("packets_leased", existing.packets_leased + packets_leased)
                .value("inputs_json", inputs_json)
                .value("updated", now)
                .and_where(Expr::col("workspace_id").eq(ws))
                .and_where(Expr::col("child_item_id").eq(child_item_id)),
        )?;
        self.touch_parent(ws, &existing.parent_item_id, now)?;
        Ok(())
    }

    pub fn record_packet_done(&mut self, ws: &str, child_item_id: &str, now: i64) -> Result<()> {
        let Some(existing) = self.batch_by_child(ws, child_item_id)? else {
            return Ok(());
        };
        self.0.exec(
            Query::update()
                .table("digest_batch_runs")
                .value("packets_done", existing.packets_done + 1)
                .value("updated", now)
                .and_where(Expr::col("workspace_id").eq(ws))
                .and_where(Expr::col("child_item_id").eq(child_item_id)),
        )?;
        self.touch_parent(ws, &existing.parent_item_id, now)?;
        Ok(())
    }

    pub fn record_packet_failed(&mut self, ws: &str, child_item_id: &str, now: i64) -> Result<()> {
        let Some(existing) = self.batch_by_child(ws, child_item_id)? else {
            return Ok(());
        };
        self.0.exec(
            Query::update()
                .table("digest_batch_runs")
                .value("packets_failed", existing.packets_failed + 1)
                .value("updated", now)
                .and_where(Expr::col("workspace_id").eq(ws))
                .and_where(Expr::col("child_item_id").eq(child_item_id)),
        )?;
        self.touch_parent(ws, &existing.parent_item_id, now)?;
        Ok(())
    }
}

impl R<'_> {
    pub fn digest_batches(&mut self) -> Batches<'_, Self> {
        Batches(self)
    }
}

impl W<'_> {
    pub fn digest_batches(&mut self) -> Batches<'_, Self> {
        Batches(self)
    }
}

pub fn batches_on<C: Read>(c: &mut C) -> Batches<'_, C> {
    Batches(c)
}
