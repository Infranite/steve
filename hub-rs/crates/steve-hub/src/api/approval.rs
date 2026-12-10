//! Owner permission policy and the per-session effective/desired mode fact, scoped to the workspace.
use std::sync::Arc;

use axum::{
    Json, Router,
    extract::{Path, State},
    routing::{get, post},
};
use serde::{Deserialize, Serialize};
use steve_core::AgentRuntime;
use steve_modules::{ApiError, ApiResult, Caller};
use steve_store::{Store, StoreError, approval, delegated_approval};
use steve_types::{
    ApprovalMode, DelegatedApprovalCategories, DelegatedApprovalView, MAX_DELEGATED_CONFIDENCE_PCT,
    MIN_DELEGATED_CONFIDENCE_PCT, PermissionPolicyView, RoutinePreauthorizations,
    SessionPermissionStatus, SessionPermissionView,
};

const RECENT_LEDGER_LIMIT: u64 = 20;

use crate::harnesses::HubHarnesses;
use crate::wire::{approval::ApprovalModes, core::RoutedRuntime};

#[derive(Clone)]
struct Api {
    db: Store,
    runtime: Arc<RoutedRuntime>,
    modes: ApprovalModes,
    harnesses: Arc<HubHarnesses>,
    diagnostic: bool,
}

pub(crate) fn routes(
    db: Store,
    runtime: Arc<RoutedRuntime>,
    modes: ApprovalModes,
    harnesses: Arc<HubHarnesses>,
    diagnostic: bool,
) -> Router {
    Router::new()
        .route("/permission-policy", get(get_policy).put(set))
        .route(
            "/permission-policy/delegated",
            get(get_delegated).put(set_delegated),
        )
        .route(
            "/permission-policy/delegated/reset-breaker",
            post(reset_delegated_breaker),
        )
        .route("/permission-policy/sessions/{id}", get(session))
        .with_state(Api {
            db,
            runtime,
            modes,
            harnesses,
            diagnostic,
        })
}

fn error(e: StoreError) -> ApiError {
    match e {
        StoreError::Conflict(s) => ApiError::conflict(s),
        StoreError::Rejected(s) => ApiError::Forbidden(s),
        _ => ApiError::Internal(e.to_string()),
    }
}

async fn run<T: Serialize + Send + 'static>(
    f: impl FnOnce() -> ApiResult<T> + Send + 'static,
) -> ApiResult<Json<T>> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|e| ApiError::Internal(e.to_string()))?
        .map(Json)
}

async fn get_policy(State(api): State<Api>, who: Caller) -> ApiResult<Json<PermissionPolicyView>> {
    run(move || {
        let (policy, editable) = api
            .db
            .read(|r| {
                Ok((
                    approval::policy(r, &who.ws)?,
                    !api.diagnostic && approval::owner(r, &who.ws, &who.me)?,
                ))
            })
            .map_err(error)?;
        let discovered = api.harnesses.list();
        let (harnesses, unconfined_harnesses) = api.modes.harness_summary(&discovered);
        Ok(PermissionPolicyView {
            policy,
            editable,
            harnesses,
            unconfined_harnesses,
        })
    })
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Update {
    revision: i64,
    #[serde(default)]
    mode: Option<ApprovalMode>,
    #[serde(default)]
    preauthorized: Option<RoutinePreauthorizations>,
    #[serde(default)]
    confirmed: bool,
}

async fn set(
    State(api): State<Api>,
    who: Caller,
    Json(body): Json<Update>,
) -> ApiResult<Json<PermissionPolicyView>> {
    run(move || {
        if api.diagnostic {
            return Err(ApiError::Forbidden("diagnostic copy is read-only".into()));
        }
        if body.mode.is_none() && body.preauthorized.is_none() {
            return Err(ApiError::Invalid(vec!["mode".into()]));
        }
        if body.mode == Some(ApprovalMode::FullAccess) && !body.confirmed {
            return Err(ApiError::Invalid(vec!["confirmed".into()]));
        }
        // Transaction binds the requested revision and owner. Session config is durable, goes after
        // the active turn, and is also reconciled from policy at the next idle/open boundary.
        let (before, policy) = api
            .db
            .write(|w| {
                let before = approval::policy(w, &who.ws)?;
                let mode = body.mode.unwrap_or(before.mode);
                let preauthorized = body
                    .preauthorized
                    .clone()
                    .unwrap_or_else(|| before.preauthorized.clone());
                let next =
                    approval::set(w, &who.ws, &who.me, body.revision, mode, preauthorized)?;
                Ok::<_, StoreError>((before, next))
            })
            .map_err(error)?;
        if policy.mode == ApprovalMode::FullAccess && policy.revision != body.revision && before.mode != policy.mode {
            ::metrics::counter!("steve_permission_full_access_confirmations_total").increment(1);
        }
        if policy.preauthorized != before.preauthorized {
            ::metrics::counter!("steve_preauthorized_policy_updates_total").increment(1);
        }
        if policy.mode != before.mode {
            for s in api.db.sessions().list(Some(&who.ws)).map_err(error)? {
                if let Err(e) = api.runtime.sync_approval(&s.id) {
                    tracing::warn!(session = %s.id, %e, "permission policy will be reconciled before the next turn");
                }
            }
        }
        let discovered = api.harnesses.list();
        let (harnesses, unconfined_harnesses) = api.modes.harness_summary(&discovered);
        Ok(PermissionPolicyView {
            policy,
            editable: true,
            harnesses,
            unconfined_harnesses,
        })
    })
    .await
}

async fn get_delegated(
    State(api): State<Api>,
    who: Caller,
) -> ApiResult<Json<DelegatedApprovalView>> {
    run(move || {
        api.db
            .read(|r| {
                let policy = delegated_approval::policy(r, &who.ws)?;
                let editable = !api.diagnostic && approval::owner(r, &who.ws, &who.me)?;
                let breaker = delegated_approval::breaker(r, &who.ws)?;
                let stats = delegated_approval::stats(r, &who.ws)?;
                let recent = delegated_approval::recent(r, &who.ws, RECENT_LEDGER_LIMIT)?;
                Ok(DelegatedApprovalView {
                    policy,
                    editable,
                    breaker,
                    stats,
                    recent,
                })
            })
            .map_err(error)
    })
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DelegatedUpdate {
    revision: i64,
    enabled: bool,
    min_confidence_pct: u8,
    categories: DelegatedApprovalCategories,
}

async fn set_delegated(
    State(api): State<Api>,
    who: Caller,
    Json(body): Json<DelegatedUpdate>,
) -> ApiResult<Json<DelegatedApprovalView>> {
    run(move || {
        if api.diagnostic {
            return Err(ApiError::Forbidden("diagnostic copy is read-only".into()));
        }
        if !(MIN_DELEGATED_CONFIDENCE_PCT..=MAX_DELEGATED_CONFIDENCE_PCT)
            .contains(&body.min_confidence_pct)
        {
            return Err(ApiError::Invalid(vec!["min_confidence_pct".into()]));
        }
        let now = steve_store::now();
        let policy = api
            .db
            .write(|w| {
                delegated_approval::set_policy(
                    w,
                    &who.ws,
                    &who.me,
                    body.revision,
                    body.enabled,
                    body.min_confidence_pct,
                    body.categories,
                    now,
                )
            })
            .map_err(error)?;
        if policy.revision != body.revision {
            ::metrics::counter!(
                "steve_delegated_approval_policy_updates_total",
                "enabled" => if policy.enabled { "true" } else { "false" },
            )
            .increment(1);
        }
        api.db
            .read(|r| {
                Ok(DelegatedApprovalView {
                    policy,
                    editable: true,
                    breaker: delegated_approval::breaker(r, &who.ws)?,
                    stats: delegated_approval::stats(r, &who.ws)?,
                    recent: delegated_approval::recent(r, &who.ws, RECENT_LEDGER_LIMIT)?,
                })
            })
            .map_err(error)
    })
    .await
}

async fn reset_delegated_breaker(
    State(api): State<Api>,
    who: Caller,
) -> ApiResult<Json<DelegatedApprovalView>> {
    run(move || {
        if api.diagnostic {
            return Err(ApiError::Forbidden("diagnostic copy is read-only".into()));
        }
        let now = steve_store::now();
        let breaker = api
            .db
            .write(|w| delegated_approval::reset_breaker(w, &who.ws, &who.me, now))
            .map_err(error)?;
        api.db
            .read(|r| {
                Ok(DelegatedApprovalView {
                    policy: delegated_approval::policy(r, &who.ws)?,
                    editable: true,
                    breaker,
                    stats: delegated_approval::stats(r, &who.ws)?,
                    recent: delegated_approval::recent(r, &who.ws, RECENT_LEDGER_LIMIT)?,
                })
            })
            .map_err(error)
    })
    .await
}

async fn session(
    State(api): State<Api>,
    who: Caller,
    Path(id): Path<String>,
) -> ApiResult<Json<SessionPermissionView>> {
    run(move || {
        let row = api
            .db
            .sessions()
            .get(&id)
            .map_err(error)?
            .filter(|s| s.workspace_id == who.ws)
            .ok_or_else(|| ApiError::not_found("session"))?;
        let desired = api.modes.desired(&api.db, &id).map_err(error)?;
        // An ended or imported read-only session cannot apply a policy, but still reports
        // whether its harness supports the workspace's current permission level.
        let (policy, policy_supported, native_id) = match &desired {
            Some(d) => (d.policy, d.policy_supported, d.native_id.clone()),
            None => {
                let policy = api
                    .db
                    .read(|r| approval::policy(r, &who.ws))
                    .map_err(error)?
                    .mode;
                let (supported, id) = api.modes.policy_support(&row.harness, policy);
                (policy, supported, id)
            }
        };
        let actual = api.runtime.mode_state(&id);
        let target = desired.as_ref().map(|d| d.mode.as_str().to_owned());
        let unknown = actual.as_ref().is_some_and(|m| m.unknown);
        let released = actual.as_ref().is_some_and(|m| m.released);
        let applied = actual.as_ref().and_then(|m| m.applied.clone());
        let effective_applied = (!unknown && !released).then(|| applied.clone()).flatten();
        let desired_mode = actual.as_ref().and_then(|m| m.desired.clone());
        let refused = actual.as_ref().and_then(|m| m.refused.clone());
        let status = if !policy_supported {
            SessionPermissionStatus::Unsupported
        } else if refused.is_some() && (target.is_none() || effective_applied != target) {
            SessionPermissionStatus::Refused
        } else if target.is_none() || effective_applied == target {
            SessionPermissionStatus::Applied
        } else {
            SessionPermissionStatus::Pending
        };
        Ok(SessionPermissionView {
            policy,
            status,
            target,
            native_id,
            applied,
            desired: desired_mode,
            refused,
            unknown,
            released,
        })
    })
    .await
}
