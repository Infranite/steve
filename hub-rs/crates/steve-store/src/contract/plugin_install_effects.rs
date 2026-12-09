//! Durable execution ledger for owner-settled `plugin_install` decisions.
//!
//! Settling a `plugin_install` decision atomically inserts a `pending` row here in the same
//! database transaction. The background runner claims rows atomically (`pending -> running`) so
//! restarts never drop approved installs and duplicate wakeups never re-run an already-claimed
//! or completed install.

use sea_query::{Expr, ExprTrait, OnConflict, Order, Query};

use crate::contract::Q;
use crate::{Read, Result, W};

/// Durable state values persisted in `plugin_install_effects.state`.
pub const STATE_PENDING: &str = "pending";
pub const STATE_RUNNING: &str = "running";
pub const STATE_DONE: &str = "done";
pub const STATE_FAILED: &str = "failed";

/// Enqueues a settled `plugin_install` decision in the same transaction that resolves the card.
pub fn enqueue(
    w: &mut W<'_>,
    decision_id: &str,
    workspace_id: &str,
    choice: &str,
    now: i64,
) -> Result<()> {
    w.exec(
        Query::insert()
            .into_table("plugin_install_effects")
            .columns([
                "decision_id",
                "workspace_id",
                "choice",
                "state",
                "attempts",
                "error",
                "created",
                "updated",
            ])
            .values_panic([
                decision_id.into(),
                workspace_id.into(),
                choice.into(),
                STATE_PENDING.into(),
                0_i64.into(),
                Option::<String>::None.into(),
                now.into(),
                now.into(),
            ])
            .on_conflict(OnConflict::column("decision_id").do_nothing().to_owned()),
    )?;
    Ok(())
}

/// Lists pending `plugin_install` decision IDs in FIFO order, bounded by `limit`.
pub fn pending_ids(r: &mut impl Read, limit: u64) -> Result<Vec<String>> {
    r.all(
        Query::select()
            .column("decision_id")
            .from("plugin_install_effects")
            .and_where(Expr::col("state").eq(STATE_PENDING))
            .order_by("created", Order::Asc)
            .order_by("decision_id", Order::Asc)
            .limit(limit),
        |row| row.get(0),
    )
}

/// Resets any `running` rows (from an interrupted Hub process) back to `pending` so they are
/// drained on startup. Returns the number of recovered rows.
pub fn recover_interrupted_running(w: &mut W<'_>, now: i64) -> Result<u64> {
    w.exec(
        Query::update()
            .table("plugin_install_effects")
            .value("state", STATE_PENDING)
            .value("updated", now)
            .and_where(Expr::col("state").eq(STATE_RUNNING)),
    )
}

/// Atomically claims a `pending` row (`pending -> running`, incrementing `attempts`).
/// Returns `Some(attempts)` when this caller owns execution; `None` when already claimed or
/// finished.
pub fn claim(w: &mut W<'_>, decision_id: &str, now: i64) -> Result<Option<i64>> {
    let changed = w.exec(
        Query::update()
            .table("plugin_install_effects")
            .value("state", STATE_RUNNING)
            .value("attempts", Expr::col("attempts").add(1_i64))
            .value("updated", now)
            .and_where(Expr::col("decision_id").eq(decision_id))
            .and_where(Expr::col("state").eq(STATE_PENDING)),
    )?;
    if changed != 1 {
        return Ok(None);
    }
    w.one(
        Query::select()
            .column("attempts")
            .from("plugin_install_effects")
            .and_where(Expr::col("decision_id").eq(decision_id)),
        |row| row.get(0),
    )
}

/// Marks a claimed `plugin_install` effect as completed (`done`).
pub fn mark_done(w: &mut W<'_>, decision_id: &str, now: i64) -> Result<()> {
    w.exec(
        Query::update()
            .table("plugin_install_effects")
            .value("state", STATE_DONE)
            .value("error", Option::<String>::None)
            .value("updated", now)
            .and_where(Expr::col("decision_id").eq(decision_id)),
    )?;
    Ok(())
}

/// Marks a claimed `plugin_install` effect as permanently failed (`failed`) with `error`.
pub fn mark_failed(w: &mut W<'_>, decision_id: &str, error: &str, now: i64) -> Result<()> {
    w.exec(
        Query::update()
            .table("plugin_install_effects")
            .value("state", STATE_FAILED)
            .value("error", Some(error.to_owned()))
            .value("updated", now)
            .and_where(Expr::col("decision_id").eq(decision_id)),
    )?;
    Ok(())
}

/// Marks a still-`pending` `plugin_install` effect as permanently failed (`failed`) with `error`
/// without overwriting already `running`, `done`, or `failed` rows.
pub fn mark_failed_if_pending(
    w: &mut W<'_>,
    decision_id: &str,
    error: &str,
    now: i64,
) -> Result<u64> {
    w.exec(
        Query::update()
            .table("plugin_install_effects")
            .value("state", STATE_FAILED)
            .value("error", Some(error.to_owned()))
            .value("updated", now)
            .and_where(Expr::col("decision_id").eq(decision_id))
            .and_where(Expr::col("state").eq(STATE_PENDING)),
    )
}

/// Reads `(state, attempts, error)` for one decision, if enqueued.
pub fn get_status(
    r: &mut impl Read,
    decision_id: &str,
) -> Result<Option<(String, i64, Option<String>)>> {
    r.one(
        Query::select()
            .columns(["state", "attempts", "error"])
            .from("plugin_install_effects")
            .and_where(Expr::col("decision_id").eq(decision_id)),
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )
}
