//! Durable send deadlines, retry observations and command dependencies.

use sea_query::{CaseStatement, Expr, ExprTrait, Func, JoinType, Order, Query};
use steve_node_api::Error;

use crate::{Read, Result, W};

const TABLE: &str = "node_commands";

pub fn next_retry(c: &mut impl Read, node: &str, now: i64) -> Result<Option<i64>> {
    Ok(c.one(
        Query::select()
            .expr(Func::min(Expr::col("retry_at")))
            .from(TABLE)
            .and_where(Expr::col("node_id").eq(node))
            .and_where(Expr::col("state").eq("pending"))
            .and_where(Expr::col("retry_at").gt(now)),
        |r| r.get::<Option<i64>>(0),
    )?
    .flatten())
}

pub fn method(c: &mut impl Read, operation: &str, node: &str) -> Result<Option<String>> {
    c.one(
        Query::select()
            .column("method")
            .from(TABLE)
            .and_where(Expr::col("operation_id").eq(operation))
            .and_where(Expr::col("node_id").eq(node)),
        |r| r.get(0),
    )
}

fn receipt() -> Expr {
    Func::coalesce([Expr::col("receipt"), Expr::Constant("{}".into())]).into()
}

pub fn record_retry_error(w: &mut W<'_>, operation: &str, error: &Error) -> Result<()> {
    let value = w.dialect().json_set_field(
        receipt(),
        "last_error",
        Expr::val(serde_json::to_string(error)?),
    );
    w.exec(
        Query::update()
            .table(TABLE)
            .value("receipt", value)
            .and_where(Expr::col("operation_id").eq(operation))
            .and_where(Expr::col("state").eq("pending")),
    )?;
    Ok(())
}

pub fn mark_waiting(w: &mut W<'_>, op: &str) -> Result<()> {
    let value = w
        .dialect()
        .json_set_field(receipt(), "waiting", Expr::val("1"));
    w.exec(
        Query::update()
            .table(TABLE)
            .value("receipt", value)
            .and_where(Expr::col("operation_id").eq(op)),
    )?;
    Ok(())
}

pub fn record_exhausted(w: &mut W<'_>, op: &str, error: &Error) -> Result<i64> {
    use crate::contract::Q;
    let dialect = w.dialect();
    let before = w
        .one(
            Query::select()
                .expr(dialect.json_field(Expr::col("receipt"), "exhausted"))
                .from(TABLE)
                .and_where(Expr::col("operation_id").eq(op))
                .and_where(Expr::col("state").eq("pending")),
            |r| r.get::<Option<i64>>(0),
        )?
        .flatten();
    let count = before.unwrap_or(0) + 1;
    let value = dialect.json_set_field(
        receipt(),
        "last_error",
        Expr::val(serde_json::to_string(error)?),
    );
    let value = dialect.json_set_field(value, "exhausted", Expr::val(count.to_string()));
    w.exec(
        Query::update()
            .table(TABLE)
            .value("receipt", value)
            .and_where(Expr::col("operation_id").eq(op))
            .and_where(Expr::col("state").eq("pending")),
    )?;
    Ok(count)
}

pub fn pending_dependents(c: &mut impl Read, operation: &str) -> Result<Vec<String>> {
    c.all(
        Query::select()
            .column("operation_id")
            .from(TABLE)
            .and_where(Expr::col("dependency_operation").eq(operation))
            .and_where(Expr::col("state").eq("pending")),
        |r| r.get(0),
    )
}

pub fn postpone(w: &mut W<'_>, op: &str, retry: i64, at: i64) -> Result<()> {
    w.exec(
        Query::update()
            .table(TABLE)
            .value("retry_at", retry)
            .value("updated", at)
            .and_where(Expr::col("operation_id").eq(op))
            .and_where(Expr::col("state").eq("pending")),
    )?;
    Ok(())
}

pub fn freeze_envelope(
    w: &mut W<'_>,
    op: &str,
    envelope: &impl serde::Serialize,
    digest: &str,
    at: i64,
) -> Result<()> {
    let updated = w.exec(
        Query::update()
            .table(TABLE)
            .value("request", serde_json::to_string(envelope)?)
            .value("digest", digest)
            .value("updated", at)
            .and_where(Expr::col("operation_id").eq(op))
            .and_where(Expr::col("lease_generation").eq(1_i64))
            .and_where(Expr::col("lease_owner").is_not_null())
            .and_where(Expr::col("state").eq("pending")),
    )?;
    if updated != 1 {
        return Err(crate::StoreError::Conflict(
            "command envelope already frozen".into(),
        ));
    }
    Ok(())
}

fn request_session(dialect: crate::contract::Dialect) -> Expr {
    CaseStatement::new()
        .case(
            Expr::col(("c", "method")).eq("release_session"),
            dialect.json_field(Expr::col(("c", "request")), "body"),
        )
        .finally(dialect.json_path(Expr::col(("c", "request")), "$.body.session"))
        .into()
}

pub fn session(c: &mut impl Read, op: &str) -> Result<String> {
    let session = request_session(c.db().dialect());
    c.one(
        Query::select()
            .expr(session)
            .from_as(TABLE, "c")
            .and_where(Expr::col(("c", "operation_id")).eq(op)),
        |r| r.get(0),
    )?
    .ok_or_else(|| crate::StoreError::Rejected(format!("missing command {op}")))
}

pub fn any_session(c: &mut impl Read, op: &str) -> Result<Option<String>> {
    let dialect = c.db().dialect();
    let target = Query::select()
        .column(("t", "session_id"))
        .from_as("runtime_attempts", "a")
        .join_as(
            JoinType::InnerJoin,
            "runtime_turns",
            "t",
            Expr::col(("t", "turn_id")).eq(Expr::col(("a", "turn_id"))),
        )
        .and_where(Expr::col(("a", "attempt_id")).eq(Expr::col(("c", "target_attempt"))))
        .take();
    let waiting = Query::select()
        .expr(dialect.json_path(Expr::col(("d", "request")), "$.body.session"))
        .from_as(TABLE, "d")
        .and_where(Expr::col(("d", "dependency_operation")).eq(Expr::col(("c", "operation_id"))))
        .order_by(("d", "created"), Order::Asc)
        .order_by_expr(dialect.insertion_order(Some("d")), Order::Asc)
        .limit(1)
        .take();
    Ok(c.one(
        Query::select()
            .expr(Func::coalesce([
                request_session(dialect),
                Expr::from(target),
                Expr::from(waiting),
            ]))
            .from_as(TABLE, "c")
            .and_where(Expr::col(("c", "operation_id")).eq(op)),
        |r| r.get::<Option<String>>(0),
    )?
    .flatten())
}

pub fn abandoned_turn(c: &mut impl Read, turn: &str) -> Result<bool> {
    Ok(c.one(
        Query::select()
            .column(("c", "operation_id"))
            .from_as(TABLE, "c")
            .join_as(
                JoinType::InnerJoin,
                "runtime_attempts",
                "a",
                Expr::col(("a", "attempt_id")).eq(Expr::col(("c", "target_attempt"))),
            )
            .and_where(Expr::col(("a", "turn_id")).eq(turn))
            .and_where(Expr::col(("c", "method")).eq("abandon"))
            .limit(1),
        |_| Ok(()),
    )?
    .is_some())
}

pub fn schedule_turn_retry(w: &mut W<'_>, turn: &str, at: i64) -> Result<()> {
    let target = Query::select()
        .column("active_attempt")
        .from("runtime_turns")
        .and_where(Expr::col("turn_id").eq(turn))
        .take();
    let mut q = Query::update();
    q.table(TABLE)
        .value("retry_at", at)
        .and_where(Expr::col("target_attempt").eq(Expr::from(target)))
        .and_where(Expr::col("method").eq("start_turn"));
    w.exec(&q)?;
    Ok(())
}

/// Pulls an unleased, waiting `start_turn` command's `retry_at` forward to `at` when its retry
/// backoff is still in the future (e.g., when an `AfterPrompt` interrupt arrives during gateway
/// backoff). Leaves commands already leased (`lease_generation > 0`) on their Node-requested backoff.
pub fn expedite_start_turn(w: &mut W<'_>, op: &str, at: i64) -> Result<()> {
    let mut q = Query::update();
    q.table(TABLE)
        .value("retry_at", at)
        .value("updated", at)
        .and_where(Expr::col("operation_id").eq(op))
        .and_where(Expr::col("method").eq("start_turn"))
        .and_where(Expr::col("state").eq("pending"))
        .and_where(Expr::col("lease_generation").eq(0_i64))
        .and_where(Expr::col("retry_at").gt(at));
    w.exec(&q)?;
    Ok(())
}

pub fn start_state(c: &mut impl Read, op: &str) -> Result<Option<(String, bool)>> {
    c.one(
        Query::select()
            .columns(["state", "maybe_sent"])
            .from(TABLE)
            .and_where(Expr::col("operation_id").eq(op))
            .and_where(Expr::col("method").eq("start_turn")),
        |r| Ok((r.get(0)?, r.get(1)?)),
    )
}

/// A successful recover retires a command even while its original outcome is unknown.
pub(crate) fn retired(dialect: crate::contract::Dialect) -> Expr {
    Expr::exists(
        Query::select()
            .column(("r", "operation_id"))
            .from_as(TABLE, "r")
            .and_where(Expr::col(("r", "method")).eq("recover"))
            .and_where(Expr::col(("r", "node_id")).eq(Expr::col(("c", "node_id"))))
            .and_where(
                dialect
                    .json_path(Expr::col(("r", "request")), "$.body.target")
                    .eq(Expr::col(("c", "operation_id"))),
            )
            .and_where(Expr::col(("r", "state")).eq("finished"))
            .and_where(
                dialect
                    .json_field(Expr::col(("r", "receipt")), "success")
                    .eq(true),
            )
            .take(),
    )
}

pub fn stop_commands(c: &mut impl Read, method: &str, attempt: &str) -> Result<(i64, bool)> {
    let d = c.db().dialect();
    let live = Expr::col(("c", "state"))
        .is_not_in(["finished", "rejected"])
        .or(d
            .json_field(Expr::col(("c", "receipt")), "success")
            .eq(true))
        .and(retired(d).not());
    Ok(c.one(
        Query::select()
            .expr(Func::count(Expr::col(("c", "operation_id"))))
            .expr(Func::coalesce([
                Func::max(live).into(),
                Expr::Constant(false.into()),
            ]))
            .from_as(TABLE, "c")
            .and_where(Expr::col(("c", "method")).eq(method))
            .and_where(Expr::col(("c", "target_attempt")).eq(attempt)),
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?
    .unwrap_or_default())
}

pub struct CancelCommandSummary {
    pub total: i64,
    pub immediate: bool,
}

pub fn cancel_command_summary(c: &mut impl Read, attempt: &str) -> Result<CancelCommandSummary> {
    let requests = c.all(
        Query::select()
            .column(("c", "request"))
            .from_as(TABLE, "c")
            .and_where(Expr::col(("c", "method")).eq("cancel"))
            .and_where(Expr::col(("c", "target_attempt")).eq(attempt)),
        |r| r.get::<String>(0),
    )?;
    let mut immediate = false;
    for raw in &requests {
        let cmd: steve_node_api::Command<steve_node_api::Cancel> = serde_json::from_str(raw)?;
        match cmd.body.mode {
            steve_node_api::CancelMode::Immediate => immediate = true,
            steve_node_api::CancelMode::AfterPrompt => {}
        }
    }
    Ok(CancelCommandSummary {
        total: requests.len() as i64,
        immediate,
    })
}

pub fn exists(c: &mut impl Read, op: &str) -> Result<bool> {
    Ok(c.one(
        Query::select()
            .column("operation_id")
            .from(TABLE)
            .and_where(Expr::col("operation_id").eq(op)),
        |_| Ok(()),
    )?
    .is_some())
}

const AFTER_TURN: i64 = i64::MAX;

pub fn release(r: &mut impl Read, session: &str, after_turn: bool) -> Result<Option<String>> {
    let d = r.db().dialect();
    let mut q = Query::select();
    q.column("operation_id")
        .from(TABLE)
        .and_where(Expr::col("method").eq("release_session"))
        .and_where(d.json_field(Expr::col("request"), "body").eq(session))
        .limit(1);
    if after_turn {
        q.and_where(Expr::col("state").eq("pending"))
            .and_where(Expr::col("retry_at").eq(AFTER_TURN));
    } else {
        q.order_by("created", Order::Desc)
            .order_by_expr(d.insertion_order(None), Order::Desc);
    }
    r.one(&q, |row| row.get(0))
}

pub fn defer_release(w: &mut W<'_>, op: &str) -> Result<()> {
    w.exec(
        Query::update()
            .table(TABLE)
            .value("retry_at", AFTER_TURN)
            .and_where(Expr::col("operation_id").eq(op)),
    )?;
    Ok(())
}

pub fn subject(r: &mut impl Read, op: &str) -> Result<Option<String>> {
    let d = r.db().dialect();
    Ok(r.one(
        Query::select()
            .expr(d.json_field(Expr::col("request"), "subject"))
            .from(TABLE)
            .and_where(Expr::col("operation_id").eq(op)),
        |row| row.get::<Option<String>>(0),
    )?
    .flatten())
}
