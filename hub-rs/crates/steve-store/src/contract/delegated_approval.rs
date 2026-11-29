//! Workspace-scoped「替我审批」policy, consecutive-error circuit breaker, and single-attempt ledger.

use sea_query::{Cond, Expr, ExprTrait, Func, JoinType, OnConflict, Order, Query};
use steve_types::{
    AutonomyEvent, DEFAULT_DELEGATED_CONSECUTIVE_ERRORS_LIMIT, DELEGATED_APPROVAL_ACTOR,
    DelegatedApprovalBreaker, DelegatedApprovalCategories, DelegatedApprovalCategory,
    DelegatedApprovalOutcome, DelegatedApprovalPolicy, DelegatedApprovalRecord,
    DelegatedApprovalStats, MAX_DELEGATED_CONFIDENCE_PCT, MIN_DELEGATED_CONFIDENCE_PCT,
};

use super::decisions;
use super::{Json, approval};
use crate::{Decision, Read, Result, StoreError, W};

const MAX_ERROR_CHARS: usize = 500;

fn truncate_chars(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_owned();
    }
    text.chars().take(max).collect()
}

pub fn policy(r: &mut impl Read, ws: &str) -> Result<DelegatedApprovalPolicy> {
    Ok(r.one(
        Query::select()
            .columns([
                "enabled",
                "min_confidence_pct",
                "categories",
                "revision",
                "actor",
            ])
            .from("delegated_approval_policies")
            .and_where(Expr::col("workspace_id").eq(ws)),
        |r| {
            let enabled = r.get::<i64>(0)? != 0;
            let raw_pct = r.get::<i64>(1)?;
            let min_confidence_pct = u8::try_from(raw_pct).map_err(|_| {
                StoreError::Conflict("invalid stored delegated confidence threshold".into())
            })?;
            let categories = r.get::<Json<DelegatedApprovalCategories>>(2)?.0;
            Ok(DelegatedApprovalPolicy {
                enabled,
                min_confidence_pct,
                categories,
                revision: r.get(3)?,
                actor: Some(r.get::<String>(4)?.into()),
            })
        },
    )?
    .unwrap_or_default())
}

#[allow(clippy::too_many_arguments)]
pub fn set_policy(
    w: &mut W<'_>,
    ws: &str,
    actor: &str,
    expected: i64,
    enabled: bool,
    min_confidence_pct: u8,
    categories: DelegatedApprovalCategories,
    now: i64,
) -> Result<DelegatedApprovalPolicy> {
    if !(MIN_DELEGATED_CONFIDENCE_PCT..=MAX_DELEGATED_CONFIDENCE_PCT).contains(&min_confidence_pct)
    {
        return Err(StoreError::Rejected(format!(
            "confidence threshold must be between {MIN_DELEGATED_CONFIDENCE_PCT} and {MAX_DELEGATED_CONFIDENCE_PCT}"
        )));
    }
    if !approval::owner(w, ws, actor)? {
        return Err(StoreError::Rejected(
            "only the workspace owner may change delegated approval policy".into(),
        ));
    }
    let before = policy(w, ws)?;
    if before.revision != expected {
        return Err(StoreError::Conflict(
            "delegated approval policy changed; reload before updating".into(),
        ));
    }
    if before.enabled == enabled
        && before.min_confidence_pct == min_confidence_pct
        && before.categories == categories
        && before.actor.is_some()
    {
        return Ok(before);
    }
    let next = DelegatedApprovalPolicy {
        enabled,
        min_confidence_pct,
        categories: categories.clone(),
        revision: expected + 1,
        actor: Some(actor.into()),
    };
    let categories_json = serde_json::to_string(&categories)?;
    w.exec(
        Query::insert()
            .into_table("delegated_approval_policies")
            .columns([
                "workspace_id",
                "enabled",
                "min_confidence_pct",
                "categories",
                "revision",
                "actor",
                "updated",
            ])
            .values_panic([
                ws.into(),
                i64::from(enabled).into(),
                i64::from(min_confidence_pct).into(),
                categories_json.into(),
                next.revision.into(),
                actor.into(),
                now.into(),
            ])
            .on_conflict(
                OnConflict::column("workspace_id")
                    .update_columns([
                        "enabled",
                        "min_confidence_pct",
                        "categories",
                        "revision",
                        "actor",
                        "updated",
                    ])
                    .to_owned(),
            ),
    )?;
    w.emit(AutonomyEvent::DelegatedApprovalPolicy {
        ws: ws.into(),
        policy: next.clone(),
    });
    w.audit(
        ws,
        actor,
        "delegated_approval_policy.set",
        ws,
        &serde_json::json!({"before": before, "after": next}),
    )?;
    Ok(next)
}

pub fn breaker(r: &mut impl Read, ws: &str) -> Result<DelegatedApprovalBreaker> {
    Ok(r.one(
        Query::select()
            .columns(["consecutive_errors", "tripped", "last_error", "tripped_at"])
            .from("delegated_approval_breaker")
            .and_where(Expr::col("workspace_id").eq(ws)),
        |r| {
            let consecutive_errors = u32::try_from(r.get::<i64>(0)?).unwrap_or(0);
            Ok(DelegatedApprovalBreaker {
                tripped: r.get::<i64>(1)? != 0,
                consecutive_errors,
                limit: DEFAULT_DELEGATED_CONSECUTIVE_ERRORS_LIMIT,
                last_error: r.get(2)?,
                tripped_at: r.get(3)?,
            })
        },
    )?
    .unwrap_or_default())
}

pub fn record_error(
    w: &mut W<'_>,
    ws: &str,
    err: &str,
    now: i64,
) -> Result<DelegatedApprovalBreaker> {
    let before = breaker(w, ws)?;
    let consecutive_errors = before.consecutive_errors.saturating_add(1);
    let tripped =
        before.tripped || consecutive_errors >= DEFAULT_DELEGATED_CONSECUTIVE_ERRORS_LIMIT;
    let tripped_at = if before.tripped {
        before.tripped_at
    } else if tripped {
        Some(now)
    } else {
        None
    };
    let last_error = Some(truncate_chars(err, MAX_ERROR_CHARS));
    w.exec(
        Query::insert()
            .into_table("delegated_approval_breaker")
            .columns([
                "workspace_id",
                "consecutive_errors",
                "tripped",
                "last_error",
                "tripped_at",
                "updated",
            ])
            .values_panic([
                ws.into(),
                i64::from(consecutive_errors).into(),
                i64::from(tripped).into(),
                last_error.clone().into(),
                tripped_at.into(),
                now.into(),
            ])
            .on_conflict(
                OnConflict::column("workspace_id")
                    .update_columns([
                        "consecutive_errors",
                        "tripped",
                        "last_error",
                        "tripped_at",
                        "updated",
                    ])
                    .to_owned(),
            ),
    )?;
    if !before.tripped && tripped {
        let current_policy = policy(w, ws)?;
        w.emit(AutonomyEvent::DelegatedApprovalPolicy {
            ws: ws.into(),
            policy: current_policy,
        });
        w.audit(
            ws,
            DELEGATED_APPROVAL_ACTOR,
            "delegated_approval.breaker_tripped",
            ws,
            &serde_json::json!({
                "consecutive_errors": consecutive_errors,
                "last_error": last_error,
            }),
        )?;
    }
    Ok(DelegatedApprovalBreaker {
        tripped,
        consecutive_errors,
        limit: DEFAULT_DELEGATED_CONSECUTIVE_ERRORS_LIMIT,
        last_error,
        tripped_at,
    })
}

/// Resets consecutive evaluator error count after a successful evaluation, never clearing a tripped breaker.
pub fn clear_errors(w: &mut W<'_>, ws: &str, now: i64) -> Result<()> {
    let before = breaker(w, ws)?;
    if before.tripped || (before.consecutive_errors == 0 && before.last_error.is_none()) {
        return Ok(());
    }
    w.exec(
        Query::update()
            .table("delegated_approval_breaker")
            .value("consecutive_errors", 0_i64)
            .value("last_error", Option::<String>::None)
            .value("updated", now)
            .and_where(Expr::col("workspace_id").eq(ws))
            .and_where(Expr::col("tripped").eq(0_i64)),
    )?;
    Ok(())
}

pub fn reset_breaker(
    w: &mut W<'_>,
    ws: &str,
    actor: &str,
    now: i64,
) -> Result<DelegatedApprovalBreaker> {
    if !approval::owner(w, ws, actor)? {
        return Err(StoreError::Rejected(
            "only the workspace owner may reset the delegated approval breaker".into(),
        ));
    }
    let before = breaker(w, ws)?;
    if !before.tripped && before.consecutive_errors == 0 && before.last_error.is_none() {
        return Ok(before);
    }
    w.exec(
        Query::insert()
            .into_table("delegated_approval_breaker")
            .columns([
                "workspace_id",
                "consecutive_errors",
                "tripped",
                "last_error",
                "tripped_at",
                "updated",
            ])
            .values_panic([
                ws.into(),
                0_i64.into(),
                0_i64.into(),
                Option::<String>::None.into(),
                Option::<i64>::None.into(),
                now.into(),
            ])
            .on_conflict(
                OnConflict::column("workspace_id")
                    .update_columns([
                        "consecutive_errors",
                        "tripped",
                        "last_error",
                        "tripped_at",
                        "updated",
                    ])
                    .to_owned(),
            ),
    )?;
    w.audit(
        ws,
        actor,
        "delegated_approval.breaker_reset",
        ws,
        &serde_json::json!({"before": before}),
    )?;
    let current_policy = policy(w, ws)?;
    w.emit(AutonomyEvent::DelegatedApprovalPolicy {
        ws: ws.into(),
        policy: current_policy,
    });
    Ok(DelegatedApprovalBreaker::default())
}

pub fn record_attempt(w: &mut W<'_>, ws: &str, record: &DelegatedApprovalRecord) -> Result<bool> {
    let confidence_pct = record.confidence_pct.map(i64::from);
    Ok(w.exec(
        Query::insert()
            .into_table("delegated_approval_ledger")
            .columns([
                "decision_id",
                "workspace_id",
                "item_id",
                "category",
                "outcome",
                "choice",
                "confidence_pct",
                "reason",
                "rule_code",
                "model",
                "created_at",
            ])
            .values_panic([
                record.decision_id.as_str().into(),
                ws.into(),
                record.item_id.as_deref().into(),
                record.category.as_str().into(),
                record.outcome.as_str().into(),
                record.choice.as_deref().into(),
                confidence_pct.into(),
                record.reason.as_str().into(),
                record.rule_code.as_deref().into(),
                record.model.as_deref().into(),
                record.created_at.into(),
            ])
            .on_conflict(OnConflict::column("decision_id").do_nothing().to_owned()),
    )? == 1)
}

pub fn stats(r: &mut impl Read, ws: &str) -> Result<DelegatedApprovalStats> {
    let rows = r.all(
        Query::select()
            .column("outcome")
            .expr(Func::count(Expr::col("decision_id")))
            .from("delegated_approval_ledger")
            .and_where(Expr::col("workspace_id").eq(ws))
            .group_by_col("outcome"),
        |r| Ok((r.get::<String>(0)?, r.get::<i64>(1)?)),
    )?;
    let mut out = DelegatedApprovalStats::default();
    for (outcome, count) in rows {
        let count = u64::try_from(count).unwrap_or(0);
        match DelegatedApprovalOutcome::parse(&outcome) {
            Some(DelegatedApprovalOutcome::Approved) => out.approved += count,
            Some(DelegatedApprovalOutcome::Rejected) => out.rejected += count,
            Some(DelegatedApprovalOutcome::Escalated) => out.escalated += count,
            Some(DelegatedApprovalOutcome::BlockedRedLine) => out.blocked_red_line += count,
            Some(DelegatedApprovalOutcome::Error) => out.errors += count,
            None => {}
        }
    }
    Ok(out)
}

pub fn recent(r: &mut impl Read, ws: &str, limit: u64) -> Result<Vec<DelegatedApprovalRecord>> {
    r.all(
        Query::select()
            .columns([
                "decision_id",
                "item_id",
                "category",
                "outcome",
                "choice",
                "confidence_pct",
                "reason",
                "rule_code",
                "model",
                "created_at",
            ])
            .from("delegated_approval_ledger")
            .and_where(Expr::col("workspace_id").eq(ws))
            .order_by("created_at", Order::Desc)
            .order_by("decision_id", Order::Asc)
            .limit(limit),
        |r| {
            let cat_raw: String = r.get(2)?;
            let out_raw: String = r.get(3)?;
            let category = DelegatedApprovalCategory::parse(&cat_raw).ok_or_else(|| {
                StoreError::Conflict(format!("invalid delegated category {cat_raw}"))
            })?;
            let outcome = DelegatedApprovalOutcome::parse(&out_raw).ok_or_else(|| {
                StoreError::Conflict(format!("invalid delegated outcome {out_raw}"))
            })?;
            let confidence_pct = r
                .get::<Option<i64>>(5)?
                .map(|v| {
                    u8::try_from(v).map_err(|_| {
                        StoreError::Conflict("invalid delegated confidence_pct".into())
                    })
                })
                .transpose()?;
            Ok(DelegatedApprovalRecord {
                decision_id: r.get(0)?,
                item_id: r.get(1)?,
                category,
                outcome,
                choice: r.get(4)?,
                confidence_pct,
                reason: r.get(6)?,
                rule_code: r.get(7)?,
                model: r.get(8)?,
                created_at: r.get(9)?,
            })
        },
    )
}

pub fn enabled_workspaces(r: &mut impl Read) -> Result<Vec<String>> {
    r.all(
        Query::select()
            .column("workspace_id")
            .from("delegated_approval_policies")
            .and_where(Expr::col("enabled").eq(1_i64)),
        |r| r.get(0),
    )
}

/// Verifies that delegated approval is currently enabled, not breaker-tripped, allows `category`,
/// and (when settling) meets the current minimum confidence threshold.
pub fn is_active_for(
    r: &mut impl Read,
    ws: &str,
    category: DelegatedApprovalCategory,
    confidence_pct: Option<u8>,
) -> Result<bool> {
    let p = policy(r, ws)?;
    if !p.enabled || !p.categories.allows(category) {
        return Ok(false);
    }
    if confidence_pct.is_some_and(|pct| pct < p.min_confidence_pct) {
        return Ok(false);
    }
    let b = breaker(r, ws)?;
    Ok(!b.tripped)
}

/// Atomically verifies the live policy/breaker state, records a single-attempt ledger entry,
/// and clears transient error counters inside the caller's settlement transaction.
pub fn commit_settlement_in(
    w: &mut W<'_>,
    ws: &str,
    category: DelegatedApprovalCategory,
    record: &DelegatedApprovalRecord,
) -> Result<()> {
    if !is_active_for(w, ws, category, record.confidence_pct)? {
        return Err(StoreError::Conflict(
            "delegated approval policy changed or breaker tripped".into(),
        ));
    }
    if !record_attempt(w, ws, record)? {
        return Err(StoreError::Conflict(
            "delegated approval ledger already recorded".into(),
        ));
    }
    clear_errors(w, ws, record.created_at)?;
    Ok(())
}

pub fn waiting_permission_request(
    r: &mut impl Read,
    decision_id: &str,
    now: i64,
) -> Result<Option<serde_json::Value>> {
    let row = r.one(
        Query::select()
            .columns(["state", "expires_at", "request"])
            .from("runtime_permissions")
            .and_where(Expr::col("decision_id").eq(decision_id)),
        |r| {
            Ok((
                r.get::<String>(0)?,
                r.get::<i64>(1)?,
                r.get::<Json<serde_json::Value>>(2)?.0,
            ))
        },
    )?;
    Ok(row.and_then(|(state, expires_at, request)| {
        (state == "waiting" && (expires_at == 0 || expires_at > now)).then_some(request)
    }))
}

pub fn permission_request(
    r: &mut impl Read,
    decision_id: &str,
) -> Result<Option<serde_json::Value>> {
    Ok(r.one(
        Query::select()
            .column("request")
            .from("runtime_permissions")
            .and_where(Expr::col("decision_id").eq(decision_id)),
        |r| Ok(r.get::<Json<serde_json::Value>>(0)?.0),
    )?)
}

pub fn candidates(
    r: &mut impl Read,
    ws: &str,
    categories: &DelegatedApprovalCategories,
    now: i64,
    limit: u64,
) -> Result<Vec<Decision>> {
    let mut eligible = Cond::any();
    let mut any_enabled = false;

    if categories.tool_call {
        any_enabled = true;
        let ready_perm = Query::select()
            .column(("rp", "decision_id"))
            .from_as("runtime_permissions", "rp")
            .and_where(Expr::col(("rp", "decision_id")).equals(("d", "id")))
            .and_where(Expr::col(("rp", "state")).eq("waiting"))
            .and_where(
                Expr::col(("rp", "expires_at"))
                    .eq(0_i64)
                    .or(Expr::col(("rp", "expires_at")).gt(now)),
            )
            .take();
        eligible = eligible.add(
            Cond::all()
                .add(Expr::col(("d", "kind")).eq("approve"))
                .add(Expr::col(("d", "subject_type")).eq("tool_call"))
                .add(Expr::exists(ready_perm)),
        );
    }
    if categories.question {
        any_enabled = true;
        eligible = eligible.add(
            Cond::all()
                .add(Expr::col(("d", "kind")).eq("ask"))
                .add(Expr::col(("d", "subject_type")).eq("question")),
        );
    }
    if categories.action {
        any_enabled = true;
        eligible = eligible.add(
            Cond::all()
                .add(Expr::col(("d", "kind")).eq("approve"))
                .add(Expr::col(("d", "subject_type")).eq("action")),
        );
    }
    if categories.stall {
        any_enabled = true;
        let ready_stall = Query::select()
            .column(("p", "turn_id"))
            .from_as("runtime_turn_progress", "p")
            .join_as(
                JoinType::InnerJoin,
                "runtime_attempts",
                "a",
                Expr::col(("a", "attempt_id")).eq(Expr::col(("p", "stalled_attempt"))),
            )
            .and_where(Expr::col(("p", "decision_id")).equals(("d", "id")))
            .and_where(Expr::col(("a", "state")).eq("finished"))
            .take();
        eligible = eligible.add(
            Cond::all()
                .add(Expr::col(("d", "subject_type")).eq(steve_types::orchestration::TURN_STALL))
                .add(Expr::exists(ready_stall)),
        );
    }
    if categories.acceptance {
        any_enabled = true;
        eligible = eligible.add(
            Cond::all()
                .add(Expr::col(("d", "kind")).eq("accept"))
                .add(Expr::col(("d", "subject_type")).eq("item")),
        );
    }
    if !any_enabled {
        return Ok(Vec::new());
    }

    let seen_in_ledger = Query::select()
        .column(("l", "decision_id"))
        .from_as("delegated_approval_ledger", "l")
        .and_where(Expr::col(("l", "decision_id")).equals(("d", "id")))
        .take();

    r.all(
        Query::select()
            .columns(decisions::COLUMNS.map(|c| ("d", c)))
            .from_as("decisions", "d")
            .and_where(Expr::col(("d", "workspace_id")).eq(ws))
            .and_where(Expr::col(("d", "status")).eq("open"))
            .and_where(Expr::exists(seen_in_ledger).not())
            .cond_where(eligible)
            .order_by(("d", "created"), Order::Asc)
            .order_by(("d", "id"), Order::Asc)
            .limit(limit),
        decisions::decode,
    )
}
