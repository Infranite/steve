//! Workspace permission policy is a workspace-scoped CAS, independent of Bot and item settings.

use sea_query::{Expr, ExprTrait, OnConflict, Query};
use steve_types::{ApprovalMode, ApprovalPolicy, AutonomyEvent, RoutinePreauthorizations};

use crate::{Members, Read, Result, StoreError, W};

pub fn policy(r: &mut impl Read, ws: &str) -> Result<ApprovalPolicy> {
    Ok(r.one(
        Query::select()
            .columns([
                "mode",
                "revision",
                "actor",
                "preauth_public_repo_push",
                "preauth_plugin_repo_merge",
                "preauth_plugin_install",
            ])
            .from("approval_policies")
            .and_where(Expr::col("workspace_id").eq(ws)),
        |r| {
            let raw = r.get::<String>(0)?;
            let mode = ApprovalMode::parse(&raw)
                .ok_or_else(|| StoreError::Conflict("invalid stored permission mode".into()))?;
            Ok(ApprovalPolicy {
                mode,
                preauthorized: RoutinePreauthorizations {
                    public_repo_push: r.get::<i64>(3)? != 0,
                    plugin_repo_merge: r.get::<i64>(4)? != 0,
                    plugin_install: r.get::<i64>(5)? != 0,
                },
                revision: r.get(1)?,
                actor: Some(r.get::<String>(2)?.into()),
            })
        },
    )?
    .unwrap_or_default())
}

pub fn owner(r: &mut impl Read, ws: &str, actor: &str) -> Result<bool> {
    Ok(Members::new(r).role(ws, actor)?.as_deref() == Some("owner"))
}

/// Whether `actor` is both an instance owner (`users.role = 'owner'`) and an owner of workspace
/// `ws` (`workspace_members.role = 'owner'`), excluding service principals (`svc:*`).
/// Enforced identically for editing `projects.release` and approving `release` decisions (#682).
pub fn release_owner(r: &mut impl Read, ws: &str, actor: &str) -> Result<bool> {
    if crate::base::Viewer::bare(ws, actor).is_service() {
        return Ok(false);
    }
    if !owner(r, ws, actor)? {
        return Ok(false);
    }
    let user_role: Option<String> = r.one(
        Query::select()
            .column("role")
            .from("users")
            .and_where(Expr::col("id").eq(actor)),
        |row| row.get(0),
    )?;
    Ok(user_role.as_deref() == Some("owner"))
}

pub fn set(
    w: &mut W<'_>,
    ws: &str,
    actor: &str,
    expected: i64,
    mode: ApprovalMode,
    preauthorized: RoutinePreauthorizations,
) -> Result<ApprovalPolicy> {
    if !owner(w, ws, actor)? {
        return Err(StoreError::Rejected(
            "only the workspace owner may change permission policy".into(),
        ));
    }
    let before = policy(w, ws)?;
    if before.revision != expected {
        return Err(StoreError::Conflict(
            "permission policy changed; reload before updating".into(),
        ));
    }
    if before.mode == mode && before.preauthorized == preauthorized {
        return Ok(before);
    }
    let next = ApprovalPolicy {
        mode,
        preauthorized: preauthorized.clone(),
        revision: expected + 1,
        actor: Some(actor.into()),
    };
    w.exec(
        Query::insert()
            .into_table("approval_policies")
            .columns([
                "workspace_id",
                "mode",
                "revision",
                "actor",
                "preauth_public_repo_push",
                "preauth_plugin_repo_merge",
                "preauth_plugin_install",
            ])
            .values_panic([
                ws.into(),
                mode.as_str().into(),
                next.revision.into(),
                actor.into(),
                i64::from(preauthorized.public_repo_push).into(),
                i64::from(preauthorized.plugin_repo_merge).into(),
                i64::from(preauthorized.plugin_install).into(),
            ])
            .on_conflict(
                OnConflict::column("workspace_id")
                    .update_columns([
                        "mode",
                        "revision",
                        "actor",
                        "preauth_public_repo_push",
                        "preauth_plugin_repo_merge",
                        "preauth_plugin_install",
                    ])
                    .to_owned(),
            ),
    )?;
    w.emit(AutonomyEvent::ApprovalPolicy {
        ws: ws.into(),
        policy: next.clone(),
    });
    w.audit(
        ws,
        actor,
        "permission_policy.set",
        ws,
        &serde_json::json!({"before": before, "after": next}),
    )?;
    Ok(next)
}

/// The same logical turn may have several attempts; count it once with its applied permission mode.
pub fn record_turn(
    w: &mut W<'_>,
    session: &str,
    turn: &str,
    mode: ApprovalMode,
    at: i64,
) -> Result<bool> {
    Ok(w.exec(
        Query::insert()
            .into_table("approval_turns")
            .columns(["session_id", "turn_id", "mode", "created"])
            .values_panic([session.into(), turn.into(), mode.as_str().into(), at.into()])
            .on_conflict(
                OnConflict::columns(["session_id", "turn_id"])
                    .do_nothing()
                    .to_owned(),
            ),
    )? == 1)
}
