//! Per-Node repository/directory access verification, periodic background re-checks,
//! invalidation alert cards (auto-closed on recovery), and Steve binding proposals (`status=proposed`).

use std::path::Path as FsPath;
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures::StreamExt;
use serde_json::{Value, json};
use steve_node_api as na;
use steve_runtime::due::{DueError, DueSource, FALLBACK, due_loop};
use steve_runtime::policy::{Backoff, Jitter};
use steve_store::{
    Decision, DecisionRows, DecisionSource, Members, NewDecision, Store, StoreError, W,
    decision_repo::{self, DecisionChange},
    now, projects as store_projects,
};
use steve_types::{
    DecisionPrompt, DecisionStatus, PROJECT_NODE_ACCESS_ALERT_OPTIONS,
    PROJECT_NODE_ACCESS_ALERT_SUBJECT, PROJECT_NODE_BINDING_PROPOSAL_OPTIONS,
    PROJECT_NODE_BINDING_PROPOSAL_SUBJECT, ProjectNodeAccessReason, ProjectNodeAccessStatus,
    ProjectNodeBinding, ProjectNodeBindingMode, ProjectNodeBindingStatus,
    ProposeProjectNodeBindingRequest, UpsertProjectNodeBindingRequest,
};

use crate::api::{AppState, Ctx, Noun};
use crate::error::{ApiError, BackendError};
use crate::nodes::NodeFleet;
use crate::wire::store::Obj;
use crate::wire::workspaces::Workspaces;

/// Interval between periodic re-checks of a healthy (`verified`) binding (6 hours).
pub const VERIFIED_RECHECK_INTERVAL_MS: i64 = 6 * 3_600_000;
/// Interval between recovery re-checks of an `invalid` binding (15 minutes).
pub const INVALID_RECHECK_INTERVAL_MS: i64 = 15 * 60_000;
/// Retry interval when a binding's Node is temporarily offline during a background check (5 minutes).
pub const OFFLINE_RECHECK_INTERVAL_MS: i64 = 5 * 60_000;
/// Upper bound on one Node `workspace.check_repo_access` RPC (above Node's 15 s remote check).
pub const CHECK_RPC_TIMEOUT: Duration = Duration::from_secs(20);
/// Maximum bindings checked in one background due pass.
pub const CHECK_BATCH_LIMIT: u64 = 16;
/// Maximum concurrent Node access checks within one background due pass.
pub const CHECK_CONCURRENCY: usize = 4;
/// Maximum accepted length (bytes) for a bound project directory path.
pub const MAX_PROJECT_PATH_LEN: usize = 4096;
/// Maximum accepted length (bytes) for a binding proposal rationale.
pub const MAX_PROPOSAL_REASON_LEN: usize = 500;

/// What initiated one repository access verification probe.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckTrigger {
    Bind,
    Manual,
    Periodic,
    ProposalConfirm,
}

impl CheckTrigger {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Bind => "bind",
            Self::Manual => "manual",
            Self::Periodic => "periodic",
            Self::ProposalConfirm => "proposal_confirm",
        }
    }
}

/// Deterministic fact returned by one Node access verification probe.
#[derive(Debug, Clone)]
pub struct AccessProbeResult {
    pub access_status: ProjectNodeAccessStatus,
    pub access_reason: Option<ProjectNodeAccessReason>,
    pub access_detail: Option<String>,
    pub resolved_path: Option<String>,
    pub is_git: bool,
    pub default_branch: Option<String>,
    pub checked_at: i64,
}

impl AccessProbeResult {
    pub fn is_verified(&self) -> bool {
        self.access_status == ProjectNodeAccessStatus::Verified
    }

    pub fn is_offline(&self) -> bool {
        self.access_reason == Some(ProjectNodeAccessReason::NodeOffline)
    }

    pub fn reason_or_unknown(&self) -> ProjectNodeAccessReason {
        self.access_reason
            .unwrap_or(ProjectNodeAccessReason::Unknown)
    }

    pub fn into_api_error(self) -> ApiError {
        let reason = self.reason_or_unknown();
        let status = if reason == ProjectNodeAccessReason::NodeOffline {
            503
        } else {
            409
        };
        ApiError::ProjectAccess {
            status,
            message: localized_access_failure(reason),
            access_status: self.access_status,
            access_reason: reason,
            access_detail: self.access_detail,
        }
    }
}

/// Outcome of attempting to settle a decision via [`ProjectAccessService::try_settle_decision`].
pub enum SettleOutcome {
    /// Decision belonged to Project <-> Node access/proposal lifecycle and was settled.
    Handled(Obj),
    /// Decision belongs to another domain; caller should pass the command through unchanged.
    Unhandled(steve_core::DecisionCommand),
}

/// Shared coordinator for per-Node repository access verification, background re-checks,
/// alert card lifecycle, and Steve binding proposals.
#[derive(Clone)]
pub struct ProjectAccessService {
    store: Store,
    workspaces: Option<Arc<Workspaces>>,
    fleet: Option<Arc<NodeFleet>>,
}

impl ProjectAccessService {
    pub fn new(
        store: Store,
        workspaces: Option<Arc<Workspaces>>,
        fleet: Option<Arc<NodeFleet>>,
    ) -> Self {
        Self {
            store,
            workspaces,
            fleet,
        }
    }

    pub fn from_state(st: &AppState) -> Self {
        let fleet = st
            .workspaces
            .as_ref()
            .and_then(|w| w.fleet().cloned())
            .or_else(|| st.nodes.as_ref().map(|n| n.fleet.clone()));
        Self {
            store: st.backend.0.clone(),
            workspaces: st.workspaces.clone(),
            fleet,
        }
    }

    pub fn from_workspaces(workspaces: Arc<Workspaces>) -> Self {
        let store = workspaces.store().clone();
        let fleet = workspaces.fleet().cloned();
        Self {
            store,
            workspaces: Some(workspaces),
            fleet,
        }
    }

    async fn refresh_local_roots_if_needed(&self, node_id: &str) {
        if node_id == "local"
            && let Some(ws) = self.workspaces.clone()
        {
            match crate::api::blocking(move || Ok(ws.refresh_roots())).await {
                Ok(Ok(())) => {}
                Ok(Err(e)) => {
                    tracing::warn!("failed to refresh local workspace roots: {e}");
                }
                Err(e) => {
                    tracing::warn!("local workspace root refresh task failed: {e:?}");
                }
            }
        }
    }

    /// Deterministically probe whether `node_id` can access `(mode, path / remote_url)` of `proj`.
    pub async fn probe_access(
        &self,
        trigger: CheckTrigger,
        ws: &str,
        proj: &store_projects::ProjectBrief,
        node_id: &str,
        mode: ProjectNodeBindingMode,
        path: Option<&str>,
    ) -> AccessProbeResult {
        let started = Instant::now();
        let res = self.probe_access_inner(ws, proj, node_id, mode, path).await;
        let reason_label = res
            .access_reason
            .map_or("none", ProjectNodeAccessReason::as_str);
        metrics::counter!(
            "steve_project_access_check_total",
            "trigger" => trigger.as_str(),
            "mode" => mode.as_str(),
            "outcome" => res.access_status.as_str(),
            "reason" => reason_label
        )
        .increment(1);
        metrics::histogram!(
            "steve_project_access_check_seconds",
            "trigger" => trigger.as_str(),
            "mode" => mode.as_str()
        )
        .record(started.elapsed().as_secs_f64());
        res
    }

    async fn probe_access_inner(
        &self,
        ws: &str,
        proj: &store_projects::ProjectBrief,
        node_id: &str,
        mode: ProjectNodeBindingMode,
        path: Option<&str>,
    ) -> AccessProbeResult {
        let checked_at = now();
        let target = match mode {
            ProjectNodeBindingMode::Directory => {
                let Some(p) = path.map(str::trim).filter(|p| !p.is_empty()) else {
                    return AccessProbeResult {
                        access_status: ProjectNodeAccessStatus::Denied,
                        access_reason: Some(ProjectNodeAccessReason::DirMissing),
                        access_detail: Some("project directory path is missing".into()),
                        resolved_path: None,
                        is_git: false,
                        default_branch: None,
                        checked_at,
                    };
                };
                na::RepoAccessTarget::Directory {
                    path: p.to_owned(),
                    require_git: proj.kind == "git",
                }
            }
            ProjectNodeBindingMode::RemoteGit => {
                let Some(url) = proj
                    .remote_url
                    .as_deref()
                    .map(str::trim)
                    .filter(|u| !u.is_empty())
                else {
                    return AccessProbeResult {
                        access_status: ProjectNodeAccessStatus::Denied,
                        access_reason: Some(ProjectNodeAccessReason::RemoteMissing),
                        access_detail: Some("project has no configured git remote url".into()),
                        resolved_path: None,
                        is_git: false,
                        default_branch: None,
                        checked_at,
                    };
                };
                na::RepoAccessTarget::RemoteGit {
                    remote_url: url.to_owned(),
                    branch: proj.default_branch.clone(),
                }
            }
        };

        let node: Arc<dyn na::Node> = if node_id == "local" {
            match self.workspaces.as_ref().and_then(|w| w.local_node()) {
                Some(n) => n,
                None => {
                    return offline_probe(checked_at, "local node is offline");
                }
            }
        } else {
            let store = self.store.clone();
            let ws_owned = ws.to_owned();
            let nid_owned = node_id.to_owned();
            let refusal = tokio::task::spawn_blocking(move || {
                store.read(|r| crate::wire::node_binding::remote_refusal(r, &nid_owned, &ws_owned))
            })
            .await;
            match refusal {
                Ok(Ok(None)) => {}
                Ok(Ok(Some(_))) => {
                    return AccessProbeResult {
                        access_status: ProjectNodeAccessStatus::Denied,
                        access_reason: Some(ProjectNodeAccessReason::NodeUnauthorized),
                        access_detail: Some(
                            "node is paused, revoked, or not authorized for this workspace".into(),
                        ),
                        resolved_path: None,
                        is_git: false,
                        default_branch: None,
                        checked_at,
                    };
                }
                Ok(Err(_)) | Err(_) => {
                    return AccessProbeResult {
                        access_status: ProjectNodeAccessStatus::Error,
                        access_reason: Some(ProjectNodeAccessReason::Unknown),
                        access_detail: Some("failed reading node authorization state".into()),
                        resolved_path: None,
                        is_git: false,
                        default_branch: None,
                        checked_at,
                    };
                }
            }
            let Some(fleet) = self.fleet.as_ref() else {
                return offline_probe(checked_at, "remote node fleet is unavailable");
            };
            let Ok(nid) = na::NodeId::new(node_id) else {
                return AccessProbeResult {
                    access_status: ProjectNodeAccessStatus::Denied,
                    access_reason: Some(ProjectNodeAccessReason::NodeUnauthorized),
                    access_detail: Some("invalid node identifier".into()),
                    resolved_path: None,
                    is_git: false,
                    default_branch: None,
                    checked_at,
                };
            };
            let remote = fleet.remote(&nid);
            if remote.generation().is_none() {
                return offline_probe(checked_at, "remote node is offline");
            }
            remote as Arc<dyn na::Node>
        };

        if let Some(caps) = node.cached_capabilities()
            && !caps.supports_repo_access_check()
        {
            return unsupported_probe(checked_at);
        }

        let req = na::CheckRepoAccessRequest { target };
        match tokio::time::timeout(CHECK_RPC_TIMEOUT, node.check_repo_access(req)).await {
            Ok(Ok(resp)) => map_node_response(mode, resp, checked_at),
            Ok(Err(err)) => map_node_rpc_error(mode, err, checked_at),
            Err(_) => AccessProbeResult {
                access_status: ProjectNodeAccessStatus::Error,
                access_reason: Some(ProjectNodeAccessReason::Timeout),
                access_detail: Some("node repository access check timed out".into()),
                resolved_path: None,
                is_git: false,
                default_branch: None,
                checked_at,
            },
        }
    }

    /// `PUT /api/projects/{id}/nodes/{node_id}`: verify live repository access before activating.
    pub async fn bind_node(
        &self,
        c: &Ctx,
        project_id: &str,
        node_id: &str,
        req: UpsertProjectNodeBindingRequest,
    ) -> Result<ProjectNodeBinding, ApiError> {
        if na::NodeId::new(node_id).is_err() {
            return Err(ApiError::Invalid(vec!["node_id".into()]));
        }
        if node_id == "local" {
            require_fs_owner(c)?;
        }
        let validated_path = validate_binding_path(node_id, req.mode, req.path.as_deref())?;
        let mode = req.mode;

        // Pre-validate workspace authorization, project state, and Node ownership
        // BEFORE sending any probe RPC so non-owners never probe or observe another user's Node.
        let proj = self
            .authorize_owner_bind_target(&c.ws, &c.me, project_id, node_id, mode)
            .await?;

        let expected_remote_url = proj.remote_url.clone();
        let expected_default_branch = proj.default_branch.clone();
        let probe = self
            .probe_access(
                CheckTrigger::Bind,
                &c.ws,
                &proj,
                node_id,
                mode,
                validated_path.as_deref(),
            )
            .await;
        if !probe.is_verified() {
            return Err(probe.into_api_error());
        }

        let final_path = match mode {
            ProjectNodeBindingMode::Directory => {
                let raw = probe.resolved_path.or(validated_path);
                let cleaned = raw
                    .as_deref()
                    .map(|p| p.trim_end_matches('/').to_owned())
                    .filter(|p| !p.is_empty());
                if cleaned.is_none()
                    || (node_id == "local"
                        && cleaned.as_deref().is_some_and(|p| {
                            crate::wire::node_binding::root_id(FsPath::new(p)).is_none()
                        }))
                {
                    return Err(ApiError::bad_request(steve_i18n::t!(
                        "hub.project.binding_invalid_path"
                    )));
                }
                cleaned
            }
            ProjectNodeBindingMode::RemoteGit => None,
        };
        let verified_at = probe.checked_at;
        let next_check_at = verified_at.saturating_add(VERIFIED_RECHECK_INTERVAL_MS);

        let store = self.store.clone();
        let ws = c.ws.clone();
        let me = c.me.clone();
        let pid = project_id.to_owned();
        let nid = node_id.to_owned();
        let binding = crate::api::blocking(move || -> Result<_, ApiError> {
            let out: Result<_, BindingWriteError> = store.write(|tx| {
                let proj_now = check_owner_bind_preconditions(tx, &ws, &me, &pid, &nid, mode)?;
                if mode == ProjectNodeBindingMode::RemoteGit
                    && (proj_now.remote_url != expected_remote_url
                        || proj_now.default_branch != expected_default_branch)
                {
                    return Err(ApiError::Json(
                        409,
                        steve_i18n::t!("hub.project.binding_proposal_stale"),
                    )
                    .into());
                }
                if nid == "local"
                    && let Some(local_path) = final_path.as_deref()
                    && store_projects::local_path_owner(tx, &ws, local_path, Some(&pid))?.is_some()
                {
                    return Err(ApiError::bad_request(steve_i18n::t!(
                        "hub.project.already_project"
                    ))
                    .into());
                }
                let existing = store_projects::binding(tx, &ws, &pid, &nid)?;
                close_binding_decisions_tx(
                    tx,
                    &ws,
                    &pid,
                    &nid,
                    existing
                        .as_ref()
                        .and_then(|b| b.decision_id.as_ref().map(|d| d.as_str())),
                    "bound_verified",
                    Some(&me),
                )?;
                let saved = store_projects::upsert_binding(
                    tx,
                    &store_projects::UpsertProjectNodeBinding {
                        project_id: &pid,
                        workspace_id: &ws,
                        node_id: &nid,
                        status: ProjectNodeBindingStatus::Active,
                        mode,
                        path: final_path.as_deref(),
                        access_status: ProjectNodeAccessStatus::Verified,
                        access_reason: None,
                        access_detail: None,
                        verified_at: Some(verified_at),
                        next_check_at: Some(next_check_at),
                        proposed_by: None,
                        proposed_reason: None,
                        decision_id: None,
                    },
                )?;
                tx.audit(
                    &ws,
                    &me,
                    "project.node.bind",
                    &pid,
                    &json!({
                        "node_id": nid,
                        "mode": mode.as_str(),
                        "path": final_path,
                        "verified": true,
                    }),
                )?;
                Ok(saved)
            });
            out.map_err(Into::into)
        })
        .await?;

        self.refresh_local_roots_if_needed(node_id).await;
        Ok(binding)
    }

    /// `POST /api/projects/{id}/nodes/{node_id}/verify`: owner-triggered live access re-check.
    pub async fn verify_binding(
        &self,
        c: &Ctx,
        project_id: &str,
        node_id: &str,
    ) -> Result<ProjectNodeBinding, ApiError> {
        if na::NodeId::new(node_id).is_err() {
            return Err(ApiError::Invalid(vec!["node_id".into()]));
        }
        if node_id == "local" {
            require_fs_owner(c)?;
        }
        let store = self.store.clone();
        let ws = c.ws.clone();
        let me = c.me.clone();
        let pid = project_id.to_owned();
        let nid = node_id.to_owned();
        let (proj, binding) = tokio::task::spawn_blocking(move || -> Result<_, ApiError> {
            let out: Result<_, BindingWriteError> = store.read(|r| {
                if !Members::new(r).is_owner(&ws, &me)? {
                    return Err(ApiError::Json(
                        403,
                        steve_i18n::t!("hub.project.binding_owner_only"),
                    )
                    .into());
                }
                let Some(proj) = store_projects::project(r, &ws, &pid)? else {
                    return Err(ApiError::not_found(Noun::Project.missing()).into());
                };
                if proj.archived {
                    return Err(ApiError::Json(
                        409,
                        steve_i18n::t!("hub.project.binding_archived"),
                    )
                    .into());
                }
                let Some(binding) = store_projects::binding(r, &ws, &pid, &nid)? else {
                    return Err(ApiError::not_found(steve_i18n::t!(
                        "hub.project.binding_not_found"
                    ))
                    .into());
                };
                if binding.workspace_id.as_str() != ws {
                    return Err(ApiError::not_found(steve_i18n::t!(
                        "hub.project.binding_not_found"
                    ))
                    .into());
                }
                Ok((proj, binding))
            });
            out.map_err(Into::into)
        })
        .await
        .map_err(|e| ApiError::internal(e.to_string()))??;

        let probe = self
            .probe_access(
                CheckTrigger::Manual,
                &c.ws,
                &proj,
                node_id,
                binding.mode,
                binding.path.as_deref(),
            )
            .await;

        let due = store_projects::DueProjectBindingCheck {
            binding,
            project_name: proj.name,
            project_kind: proj.kind,
            remote_url: proj.remote_url,
            default_branch: proj.default_branch,
        };
        let updated = self
            .apply_check_outcome(CheckTrigger::Manual, &due, probe)
            .await?
            .ok_or_else(|| ApiError::not_found(steve_i18n::t!("hub.project.binding_not_found")))?;
        Ok(updated)
    }

    /// Propose a Project <-> Node binding (`status = proposed`) and open/update an owner
    /// confirmation decision card. Never activates without owner confirmation + live verification.
    #[allow(clippy::too_many_arguments)]
    pub async fn propose_binding(
        &self,
        ws: &str,
        actor: &str,
        proposed_by: &str,
        project_id: &str,
        node_id: &str,
        req: ProposeProjectNodeBindingRequest,
        enforce_actor_owns_remote: bool,
    ) -> Result<(ProjectNodeBinding, String), ApiError> {
        if na::NodeId::new(node_id).is_err() {
            return Err(ApiError::Invalid(vec!["node_id".into()]));
        }
        let validated_path = validate_binding_path(node_id, req.mode, req.path.as_deref())?;
        let reason = req
            .reason
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        if let Some(r) = &reason
            && r.len() > MAX_PROPOSAL_REASON_LEN
        {
            return Err(ApiError::Invalid(vec!["reason".into()]));
        }
        let mode = req.mode;
        let store = self.store.clone();
        let ws_owned = ws.to_owned();
        let actor_owned = actor.to_owned();
        let proposed_by_owned = proposed_by.to_owned();
        let pid = project_id.to_owned();
        let nid = node_id.to_owned();
        tokio::task::spawn_blocking(move || -> Result<_, ApiError> {
            let out: Result<_, BindingWriteError> = store.write(|tx| {
                let Some(proj) = store_projects::project(tx, &ws_owned, &pid)? else {
                    return Err(ApiError::not_found(Noun::Project.missing()).into());
                };
                if proj.archived {
                    return Err(ApiError::Json(
                        409,
                        steve_i18n::t!("hub.project.binding_archived"),
                    )
                    .into());
                }
                if mode == ProjectNodeBindingMode::RemoteGit
                    && proj.remote_url.as_deref().is_none_or(str::is_empty)
                {
                    return Err(ApiError::Json(
                        409,
                        steve_i18n::t!("hub.project.binding_remote_required"),
                    )
                    .into());
                }
                if nid != "local" {
                    if enforce_actor_owns_remote
                        && steve_store::node_directory::owner(tx, &nid)?.as_deref()
                            != Some(actor_owned.as_str())
                    {
                        return Err(ApiError::not_found(steve_i18n::t!(
                            "hub.project.binding_node_not_found"
                        ))
                        .into());
                    }
                    match crate::wire::node_binding::remote_refusal(tx, &nid, &ws_owned)? {
                        None => {}
                        Some(crate::wire::node_binding::RemoteRefusal::Shared) => {
                            return Err(ApiError::Json(
                                403,
                                steve_i18n::t!("hub.node.remote.shared"),
                            )
                            .into());
                        }
                        Some(crate::wire::node_binding::RemoteRefusal::Inactive) => {
                            return Err(ApiError::Json(
                                409,
                                steve_i18n::t!("hub.project.binding_node_inactive"),
                            )
                            .into());
                        }
                        Some(crate::wire::node_binding::RemoteRefusal::NotOwner) => {
                            return Err(ApiError::not_found(steve_i18n::t!(
                                "hub.project.binding_node_not_found"
                            ))
                            .into());
                        }
                    }
                }
                let existing = store_projects::binding(tx, &ws_owned, &pid, &nid)?;
                if let Some(cur) = &existing
                    && cur.status == ProjectNodeBindingStatus::Active
                {
                    return Err(ApiError::Json(
                        409,
                        steve_i18n::t!("hub.project.binding_already_active"),
                    )
                    .into());
                }
                let target_matches_existing = existing.as_ref().is_some_and(|b| {
                    b.status == ProjectNodeBindingStatus::Proposed
                        && b.mode == mode
                        && b.path == validated_path
                });
                let node_name = resolve_node_name_tx(tx, &nid)?;
                let prompt = DecisionPrompt::ProjectNodeBindingProposal {
                    project_id: pid.clone().into(),
                    project_name: proj.name.clone(),
                    node_id: nid.clone().into(),
                    node_name,
                    mode,
                    path: validated_path.clone(),
                    proposed_by: Some(proposed_by_owned.clone()),
                    reason: reason.clone(),
                    last_error: None,
                };
                let decision_id = upsert_proposal_card_tx(
                    tx,
                    &ws_owned,
                    &pid,
                    &nid,
                    existing
                        .as_ref()
                        .and_then(|b| b.decision_id.as_ref().map(|d| d.as_str())),
                    &proposed_by_owned,
                    mode,
                    validated_path.as_deref(),
                    target_matches_existing,
                    &prompt,
                )?;
                let saved = store_projects::upsert_binding(
                    tx,
                    &store_projects::UpsertProjectNodeBinding {
                        project_id: &pid,
                        workspace_id: &ws_owned,
                        node_id: &nid,
                        status: ProjectNodeBindingStatus::Proposed,
                        mode,
                        path: validated_path.as_deref(),
                        access_status: ProjectNodeAccessStatus::Unknown,
                        access_reason: None,
                        access_detail: None,
                        verified_at: None,
                        next_check_at: None,
                        proposed_by: Some(&proposed_by_owned),
                        proposed_reason: reason.as_deref(),
                        decision_id: Some(&decision_id),
                    },
                )?;
                tx.audit(
                    &ws_owned,
                    &actor_owned,
                    "project.node.propose",
                    &pid,
                    &json!({
                        "node_id": nid,
                        "mode": mode.as_str(),
                        "path": validated_path,
                        "proposed_by": proposed_by_owned,
                        "decision_id": decision_id,
                    }),
                )?;
                metrics::counter!(
                    "steve_project_binding_proposals_total",
                    "action" => "proposed"
                )
                .increment(1);
                Ok((saved, decision_id))
            });
            out.map_err(Into::into)
        })
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?
    }

    /// `DELETE /api/projects/{id}/nodes/{node_id}`: remove a binding and auto-close its open card.
    pub async fn unbind_node(
        &self,
        c: &Ctx,
        project_id: &str,
        node_id: &str,
    ) -> Result<(), ApiError> {
        if na::NodeId::new(node_id).is_err() {
            return Err(ApiError::Invalid(vec!["node_id".into()]));
        }
        if node_id == "local" {
            require_fs_owner(c)?;
        }
        let store = self.store.clone();
        let ws = c.ws.clone();
        let me = c.me.clone();
        let pid = project_id.to_owned();
        let nid = node_id.to_owned();
        crate::api::blocking(move || -> Result<(), ApiError> {
            let out: Result<(), BindingWriteError> = store.write(|tx| {
                if !Members::new(tx).is_owner(&ws, &me)? {
                    return Err(ApiError::Json(
                        403,
                        steve_i18n::t!("hub.project.binding_owner_only"),
                    )
                    .into());
                }
                let Some(proj) = store_projects::project(tx, &ws, &pid)? else {
                    return Err(ApiError::not_found(Noun::Project.missing()).into());
                };
                if proj.archived {
                    return Err(ApiError::Json(
                        409,
                        steve_i18n::t!("hub.project.binding_archived"),
                    )
                    .into());
                }
                let existing = store_projects::binding(tx, &ws, &pid, &nid)?;
                if !store_projects::remove_binding(tx, &ws, &pid, &nid)? {
                    return Err(ApiError::not_found(steve_i18n::t!(
                        "hub.project.binding_not_found"
                    ))
                    .into());
                }
                close_binding_decisions_tx(
                    tx,
                    &ws,
                    &pid,
                    &nid,
                    existing
                        .as_ref()
                        .and_then(|b| b.decision_id.as_ref().map(|d| d.as_str())),
                    "unbound",
                    Some(&me),
                )?;
                tx.audit(
                    &ws,
                    &me,
                    "project.node.unbind",
                    &pid,
                    &json!({ "node_id": nid }),
                )?;
                Ok(())
            });
            out.map_err(Into::into)
        })
        .await?;

        self.refresh_local_roots_if_needed(node_id).await;
        Ok(())
    }

    /// Intercept decision settlement for Project <-> Node alert and proposal cards so async Node
    /// verification runs before activating or recovering a binding.
    pub async fn try_settle_decision(
        &self,
        c: &Ctx,
        id: &str,
        revision: Option<i64>,
        command: steve_core::DecisionCommand,
    ) -> Result<SettleOutcome, ApiError> {
        let store = self.store.clone();
        let ws = c.ws.clone();
        let did = id.to_owned();
        let decision = tokio::task::spawn_blocking(move || {
            store.read(|r| {
                Ok::<_, StoreError>(decision_repo::get(r, &did)?.filter(|d| d.workspace_id == ws))
            })
        })
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?
        .map_err(|e| ApiError::internal(e.to_string()))?;

        let Some(decision) = decision else {
            return Ok(SettleOutcome::Unhandled(command));
        };
        match decision.subject_type.as_str() {
            PROJECT_NODE_BINDING_PROPOSAL_SUBJECT => {
                let settled = self
                    .settle_proposal_decision(c, decision, revision, command)
                    .await?;
                Ok(SettleOutcome::Handled(decision_to_obj(&settled)?))
            }
            PROJECT_NODE_ACCESS_ALERT_SUBJECT => {
                let settled = self
                    .settle_alert_decision(c, decision, revision, command)
                    .await?;
                Ok(SettleOutcome::Handled(decision_to_obj(&settled)?))
            }
            _ => Ok(SettleOutcome::Unhandled(command)),
        }
    }

    async fn settle_proposal_decision(
        &self,
        c: &Ctx,
        decision: Decision,
        revision: Option<i64>,
        command: steve_core::DecisionCommand,
    ) -> Result<Decision, ApiError> {
        let (project_id, node_id) = parse_subject_id(&decision.subject_id)
            .ok_or_else(|| ApiError::internal("malformed binding proposal subject_id"))?;
        self.ensure_workspace_owner(&c.ws, &c.me).await?;
        validate_open_revision(&decision, revision)?;

        match command {
            steve_core::DecisionCommand::Resolve { choice, .. } => match choice.as_str() {
                "confirm" => {
                    if node_id == "local" {
                        require_fs_owner(c)?;
                    }
                    let (proj, binding) = self
                        .load_decision_binding_target(&c.ws, &c.me, &project_id, &node_id, true)
                        .await?;
                    if binding.status != ProjectNodeBindingStatus::Proposed
                        || binding.decision_id.as_ref().map(|d| d.as_str())
                            != Some(decision.id.as_str())
                    {
                        return Err(ApiError::Json(
                            409,
                            steve_i18n::t!("hub.project.binding_proposal_stale"),
                        ));
                    }
                    let probe = self
                        .probe_access(
                            CheckTrigger::ProposalConfirm,
                            &c.ws,
                            &proj,
                            &node_id,
                            binding.mode,
                            binding.path.as_deref(),
                        )
                        .await;
                    if !probe.is_verified() {
                        self.record_failed_proposal_confirm(
                            &c.ws, &proj, &binding, &decision, &probe,
                        )
                        .await?;
                        metrics::counter!(
                            "steve_project_binding_proposals_total",
                            "action" => "confirm_failed"
                        )
                        .increment(1);
                        return Err(probe.into_api_error());
                    }

                    let final_path = match binding.mode {
                        ProjectNodeBindingMode::Directory => {
                            probe.resolved_path.clone().or(binding.path.clone())
                        }
                        ProjectNodeBindingMode::RemoteGit => None,
                    };
                    let verified_at = probe.checked_at;
                    let next_check_at = verified_at.saturating_add(VERIFIED_RECHECK_INTERVAL_MS);
                    let store = self.store.clone();
                    let ws = c.ws.clone();
                    let me = c.me.clone();
                    let pid = project_id.clone();
                    let nid = node_id.clone();
                    let expected_binding = binding.clone();
                    let expected_mode = binding.mode;
                    let expected_remote_url = proj.remote_url.clone();
                    let expected_default_branch = proj.default_branch.clone();
                    let settled = tokio::task::spawn_blocking(move || -> Result<_, ApiError> {
                        let out: Result<_, BindingWriteError> = store.write(|tx| {
                            let proj_now = check_owner_bind_preconditions(
                                tx,
                                &ws,
                                &me,
                                &pid,
                                &nid,
                                expected_mode,
                            )?;
                            if expected_mode == ProjectNodeBindingMode::RemoteGit
                                && (proj_now.remote_url != expected_remote_url
                                    || proj_now.default_branch != expected_default_branch)
                            {
                                return Err(ApiError::Json(
                                    409,
                                    steve_i18n::t!("hub.project.binding_proposal_stale"),
                                )
                                .into());
                            }
                            let current = store_projects::binding(tx, &ws, &pid, &nid)?;
                            let Some(cur) = current.filter(|b| {
                                b == &expected_binding
                                    && b.status == ProjectNodeBindingStatus::Proposed
                                    && b.decision_id.as_ref().map(|d| d.as_str())
                                        == Some(decision.id.as_str())
                            }) else {
                                return Err(ApiError::Json(
                                    409,
                                    steve_i18n::t!("hub.project.binding_proposal_stale"),
                                )
                                .into());
                            };
                            let _ = cur;
                            if nid == "local"
                                && let Some(local_path) = final_path.as_deref()
                                && store_projects::local_path_owner(
                                    tx,
                                    &ws,
                                    local_path,
                                    Some(&pid),
                                )?
                                .is_some()
                            {
                                return Err(ApiError::bad_request(steve_i18n::t!(
                                    "hub.project.already_project"
                                ))
                                .into());
                            }
                            let applied = DecisionRows(tx).resolve_choice(
                                &decision,
                                &me,
                                "confirm",
                                "confirm",
                                &json!({
                                    "choice": "confirm",
                                    "project_id": pid,
                                    "node_id": nid,
                                    "status": "active",
                                }),
                                None,
                            )?;
                            if !applied {
                                return Err(ApiError::Json(
                                    409,
                                    steve_i18n::t!("core.decision.handled"),
                                )
                                .into());
                            }
                            store_projects::update_binding_access(
                                tx,
                                &store_projects::UpdateProjectNodeBindingAccess {
                                    workspace_id: &ws,
                                    project_id: &pid,
                                    node_id: &nid,
                                    status: ProjectNodeBindingStatus::Active,
                                    path: final_path.as_deref(),
                                    access_status: ProjectNodeAccessStatus::Verified,
                                    access_reason: None,
                                    access_detail: None,
                                    verified_at: Some(verified_at),
                                    next_check_at: Some(next_check_at),
                                    decision_id: None,
                                },
                            )?;
                            tx.audit(
                                &ws,
                                &me,
                                "project.node.proposal_confirm",
                                &pid,
                                &json!({
                                    "node_id": nid,
                                    "mode": expected_mode.as_str(),
                                    "path": final_path,
                                    "decision_id": decision.id,
                                }),
                            )?;
                            metrics::counter!(
                                "steve_project_binding_proposals_total",
                                "action" => "confirmed"
                            )
                            .increment(1);
                            DecisionRows(tx).get(&decision.id)?.ok_or_else(|| {
                                StoreError::Storage("decision missing".into()).into()
                            })
                        });
                        out.map_err(Into::into)
                    })
                    .await
                    .map_err(|e| ApiError::internal(e.to_string()))??;

                    self.refresh_local_roots_if_needed(&node_id).await;
                    Ok(settled)
                }
                "reject" => {
                    self.reject_proposal_decision(c, decision, &project_id, &node_id, false)
                        .await
                }
                _ => Err(ApiError::Invalid(vec!["choice".into()])),
            },
            steve_core::DecisionCommand::Dismiss => {
                self.reject_proposal_decision(c, decision, &project_id, &node_id, true)
                    .await
            }
            steve_core::DecisionCommand::Undo => {
                Err(ApiError::Json(409, steve_i18n::t!("core.decision.handled")))
            }
        }
    }

    async fn reject_proposal_decision(
        &self,
        c: &Ctx,
        decision: Decision,
        project_id: &str,
        node_id: &str,
        dismiss: bool,
    ) -> Result<Decision, ApiError> {
        let store = self.store.clone();
        let ws = c.ws.clone();
        let me = c.me.clone();
        let pid = project_id.to_owned();
        let nid = node_id.to_owned();
        tokio::task::spawn_blocking(move || -> Result<_, ApiError> {
            let out: Result<_, BindingWriteError> = store.write(|tx| {
                let applied = if dismiss {
                    DecisionRows(tx).apply_by(
                        &decision,
                        DecisionChange::Dismiss,
                        &json!({ "choice": "dismiss" }),
                        None,
                        Some(&me),
                    )?
                } else {
                    DecisionRows(tx).resolve_choice(
                        &decision,
                        &me,
                        "reject",
                        "reject",
                        &json!({ "choice": "reject" }),
                        None,
                    )?
                };
                if !applied {
                    return Err(ApiError::Json(409, steve_i18n::t!("core.decision.handled")).into());
                }
                if let Some(cur) = store_projects::binding(tx, &ws, &pid, &nid)?
                    && cur.status == ProjectNodeBindingStatus::Proposed
                    && cur.decision_id.as_ref().map(|d| d.as_str()) == Some(decision.id.as_str())
                {
                    let _ = store_projects::remove_binding(tx, &ws, &pid, &nid)?;
                }
                tx.audit(
                    &ws,
                    &me,
                    "project.node.proposal_reject",
                    &pid,
                    &json!({
                        "node_id": nid,
                        "decision_id": decision.id,
                    }),
                )?;
                metrics::counter!(
                    "steve_project_binding_proposals_total",
                    "action" => "rejected"
                )
                .increment(1);
                DecisionRows(tx)
                    .get(&decision.id)?
                    .ok_or_else(|| StoreError::Storage("decision missing".into()).into())
            });
            out.map_err(Into::into)
        })
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?
    }

    async fn record_failed_proposal_confirm(
        &self,
        ws: &str,
        proj: &store_projects::ProjectBrief,
        binding: &ProjectNodeBinding,
        decision: &Decision,
        probe: &AccessProbeResult,
    ) -> Result<(), ApiError> {
        let store = self.store.clone();
        let ws = ws.to_owned();
        let project_name = proj.name.clone();
        let expected_remote_url = proj.remote_url.clone();
        let expected_default_branch = proj.default_branch.clone();
        let expected_binding = binding.clone();
        let expected_decision_id = decision.id.clone();
        let expected_decision_rev = decision.revision;
        let probe = probe.clone();
        tokio::task::spawn_blocking(move || -> Result<(), ApiError> {
            store
                .write::<_, StoreError>(|tx| {
                    let Some(proj_now) =
                        store_projects::project(tx, &ws, expected_binding.project_id.as_str())?
                    else {
                        return Ok(());
                    };
                    if proj_now.archived {
                        return Ok(());
                    }
                    if expected_binding.mode == ProjectNodeBindingMode::RemoteGit
                        && (proj_now.remote_url != expected_remote_url
                            || proj_now.default_branch != expected_default_branch)
                    {
                        return Ok(());
                    }
                    let Some(dec_now) = DecisionRows(tx).get(&expected_decision_id)? else {
                        return Ok(());
                    };
                    if dec_now.workspace_id != ws
                        || dec_now.status != DecisionStatus::Open
                        || dec_now.subject_type != PROJECT_NODE_BINDING_PROPOSAL_SUBJECT
                        || dec_now.revision != expected_decision_rev
                    {
                        return Ok(());
                    }
                    let Some(cur) = store_projects::binding(
                        tx,
                        &ws,
                        expected_binding.project_id.as_str(),
                        expected_binding.node_id.as_str(),
                    )?
                    else {
                        return Ok(());
                    };
                    if cur != expected_binding
                        || cur.status != ProjectNodeBindingStatus::Proposed
                        || cur.decision_id.as_ref().map(|d| d.as_str())
                            != Some(expected_decision_id.as_str())
                    {
                        tracing::debug!(
                            project = %expected_binding.project_id,
                            node = %expected_binding.node_id,
                            "discarding stale failed proposal confirm writeback"
                        );
                        return Ok(());
                    }
                    let node_name = resolve_node_name_tx(tx, cur.node_id.as_str())?;
                    let prompt = DecisionPrompt::ProjectNodeBindingProposal {
                        project_id: cur.project_id.clone(),
                        project_name,
                        node_id: cur.node_id.clone(),
                        node_name,
                        mode: cur.mode,
                        path: cur.path.clone(),
                        proposed_by: cur.proposed_by.clone(),
                        reason: cur.proposed_reason.clone(),
                        last_error: probe.access_reason,
                    };
                    let options: Vec<String> = PROJECT_NODE_BINDING_PROPOSAL_OPTIONS
                        .iter()
                        .map(|s| (*s).to_owned())
                        .collect();
                    if !DecisionRows(tx).update_template(
                        &expected_decision_id,
                        &prompt,
                        &options,
                    )? {
                        return Ok(());
                    }
                    let _ = store_projects::update_binding_access(
                        tx,
                        &store_projects::UpdateProjectNodeBindingAccess {
                            workspace_id: &ws,
                            project_id: cur.project_id.as_str(),
                            node_id: cur.node_id.as_str(),
                            status: ProjectNodeBindingStatus::Proposed,
                            path: None,
                            access_status: probe.access_status,
                            access_reason: probe.access_reason,
                            access_detail: probe.access_detail.as_deref(),
                            verified_at: None,
                            next_check_at: None,
                            decision_id: Some(&expected_decision_id),
                        },
                    )?;
                    Ok(())
                })
                .map_err(|e| ApiError::internal(e.to_string()))
        })
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?
    }

    async fn settle_alert_decision(
        &self,
        c: &Ctx,
        decision: Decision,
        revision: Option<i64>,
        command: steve_core::DecisionCommand,
    ) -> Result<Decision, ApiError> {
        let (project_id, node_id) = parse_subject_id(&decision.subject_id)
            .ok_or_else(|| ApiError::internal("malformed access alert subject_id"))?;
        self.ensure_workspace_owner(&c.ws, &c.me).await?;
        validate_open_revision(&decision, revision)?;

        match command {
            steve_core::DecisionCommand::Resolve { choice, .. } => match choice.as_str() {
                "recheck" => {
                    if node_id == "local" {
                        require_fs_owner(c)?;
                    }
                    let (proj, binding) = self
                        .load_decision_binding_target(&c.ws, &c.me, &project_id, &node_id, false)
                        .await?;
                    if binding.status == ProjectNodeBindingStatus::Proposed
                        || binding.decision_id.as_ref().map(|d| d.as_str())
                            != Some(decision.id.as_str())
                    {
                        return Err(ApiError::Json(409, steve_i18n::t!("core.decision.handled")));
                    }
                    let probe = self
                        .probe_access(
                            CheckTrigger::Manual,
                            &c.ws,
                            &proj,
                            &node_id,
                            binding.mode,
                            binding.path.as_deref(),
                        )
                        .await;
                    if !probe.is_verified() {
                        let due = store_projects::DueProjectBindingCheck {
                            binding,
                            project_name: proj.name,
                            project_kind: proj.kind,
                            remote_url: proj.remote_url,
                            default_branch: proj.default_branch,
                        };
                        let _ = self
                            .apply_check_outcome(CheckTrigger::Manual, &due, probe.clone())
                            .await?;
                        return Err(probe.into_api_error());
                    }

                    let final_path = match binding.mode {
                        ProjectNodeBindingMode::Directory => {
                            probe.resolved_path.clone().or(binding.path.clone())
                        }
                        ProjectNodeBindingMode::RemoteGit => None,
                    };
                    let verified_at = probe.checked_at;
                    let next_check_at = verified_at.saturating_add(VERIFIED_RECHECK_INTERVAL_MS);
                    let store = self.store.clone();
                    let ws = c.ws.clone();
                    let me = c.me.clone();
                    let pid = project_id.clone();
                    let nid = node_id.clone();
                    let expected_binding = binding.clone();
                    let expected_remote_url = proj.remote_url.clone();
                    let expected_default_branch = proj.default_branch.clone();
                    let settled = tokio::task::spawn_blocking(move || -> Result<_, ApiError> {
                        let out: Result<_, BindingWriteError> = store.write(|tx| {
                            if !Members::new(tx).is_owner(&ws, &me)? {
                                return Err(ApiError::Json(
                                    403,
                                    steve_i18n::t!("hub.project.binding_owner_only"),
                                )
                                .into());
                            }
                            let Some(proj_now) = store_projects::project(tx, &ws, &pid)? else {
                                return Err(ApiError::Json(
                                    409,
                                    steve_i18n::t!("core.decision.handled"),
                                )
                                .into());
                            };
                            if proj_now.archived
                                || (expected_binding.mode == ProjectNodeBindingMode::RemoteGit
                                    && (proj_now.remote_url != expected_remote_url
                                        || proj_now.default_branch != expected_default_branch))
                            {
                                return Err(ApiError::Json(
                                    409,
                                    steve_i18n::t!("core.decision.handled"),
                                )
                                .into());
                            }
                            let Some(cur) = store_projects::binding(tx, &ws, &pid, &nid)? else {
                                return Err(ApiError::Json(
                                    409,
                                    steve_i18n::t!("core.decision.handled"),
                                )
                                .into());
                            };
                            if cur != expected_binding
                                || cur.status == ProjectNodeBindingStatus::Proposed
                                || cur.decision_id.as_ref().map(|d| d.as_str())
                                    != Some(decision.id.as_str())
                            {
                                return Err(ApiError::Json(
                                    409,
                                    steve_i18n::t!("core.decision.handled"),
                                )
                                .into());
                            }
                            if nid == "local"
                                && let Some(local_path) = final_path.as_deref()
                                && store_projects::local_path_owner(
                                    tx,
                                    &ws,
                                    local_path,
                                    Some(&pid),
                                )?
                                .is_some()
                            {
                                return Err(ApiError::bad_request(steve_i18n::t!(
                                    "hub.project.already_project"
                                ))
                                .into());
                            }
                            let applied = DecisionRows(tx).resolve_choice(
                                &decision,
                                &me,
                                "recheck",
                                "verified",
                                &json!({
                                    "choice": "recheck",
                                    "access_status": "verified",
                                }),
                                None,
                            )?;
                            if !applied {
                                return Err(ApiError::Json(
                                    409,
                                    steve_i18n::t!("core.decision.handled"),
                                )
                                .into());
                            }
                            store_projects::update_binding_access(
                                tx,
                                &store_projects::UpdateProjectNodeBindingAccess {
                                    workspace_id: &ws,
                                    project_id: &pid,
                                    node_id: &nid,
                                    status: ProjectNodeBindingStatus::Active,
                                    path: final_path.as_deref(),
                                    access_status: ProjectNodeAccessStatus::Verified,
                                    access_reason: None,
                                    access_detail: None,
                                    verified_at: Some(verified_at),
                                    next_check_at: Some(next_check_at),
                                    decision_id: None,
                                },
                            )?;
                            metrics::counter!(
                                "steve_project_binding_alerts_total",
                                "action" => "recovered_manual"
                            )
                            .increment(1);
                            DecisionRows(tx).get(&decision.id)?.ok_or_else(|| {
                                StoreError::Storage("decision missing".into()).into()
                            })
                        });
                        out.map_err(Into::into)
                    })
                    .await
                    .map_err(|e| ApiError::internal(e.to_string()))??;

                    self.refresh_local_roots_if_needed(&node_id).await;
                    Ok(settled)
                }
                "unbind" => {
                    if node_id == "local" {
                        require_fs_owner(c)?;
                    }
                    let store = self.store.clone();
                    let ws = c.ws.clone();
                    let me = c.me.clone();
                    let pid = project_id.clone();
                    let nid = node_id.clone();
                    let settled = tokio::task::spawn_blocking(move || -> Result<_, ApiError> {
                        let out: Result<_, BindingWriteError> = store.write(|tx| {
                            if !Members::new(tx).is_owner(&ws, &me)? {
                                return Err(ApiError::Json(
                                    403,
                                    steve_i18n::t!("hub.project.binding_owner_only"),
                                )
                                .into());
                            }
                            let Some(proj_now) = store_projects::project(tx, &ws, &pid)? else {
                                return Err(ApiError::Json(
                                    409,
                                    steve_i18n::t!("core.decision.handled"),
                                )
                                .into());
                            };
                            if proj_now.archived {
                                return Err(ApiError::Json(
                                    409,
                                    steve_i18n::t!("core.decision.handled"),
                                )
                                .into());
                            }
                            let Some(cur) = store_projects::binding(tx, &ws, &pid, &nid)? else {
                                return Err(ApiError::Json(
                                    409,
                                    steve_i18n::t!("core.decision.handled"),
                                )
                                .into());
                            };
                            if cur.status == ProjectNodeBindingStatus::Proposed
                                || cur.decision_id.as_ref().map(|d| d.as_str())
                                    != Some(decision.id.as_str())
                            {
                                return Err(ApiError::Json(
                                    409,
                                    steve_i18n::t!("core.decision.handled"),
                                )
                                .into());
                            }
                            let applied = DecisionRows(tx).resolve_choice(
                                &decision,
                                &me,
                                "unbind",
                                "unbound",
                                &json!({ "choice": "unbind" }),
                                None,
                            )?;
                            if !applied {
                                return Err(ApiError::Json(
                                    409,
                                    steve_i18n::t!("core.decision.handled"),
                                )
                                .into());
                            }
                            let _ = store_projects::remove_binding(tx, &ws, &pid, &nid)?;
                            tx.audit(
                                &ws,
                                &me,
                                "project.node.unbind",
                                &pid,
                                &json!({
                                    "node_id": nid,
                                    "decision_id": decision.id,
                                }),
                            )?;
                            metrics::counter!(
                                "steve_project_binding_alerts_total",
                                "action" => "unbound"
                            )
                            .increment(1);
                            DecisionRows(tx).get(&decision.id)?.ok_or_else(|| {
                                StoreError::Storage("decision missing".into()).into()
                            })
                        });
                        out.map_err(Into::into)
                    })
                    .await
                    .map_err(|e| ApiError::internal(e.to_string()))??;

                    self.refresh_local_roots_if_needed(&node_id).await;
                    Ok(settled)
                }
                _ => Err(ApiError::Invalid(vec!["choice".into()])),
            },
            steve_core::DecisionCommand::Dismiss => {
                let store = self.store.clone();
                let ws = c.ws.clone();
                let me = c.me.clone();
                let pid = project_id.clone();
                let nid = node_id.clone();
                tokio::task::spawn_blocking(move || -> Result<_, ApiError> {
                    let out: Result<_, BindingWriteError> = store.write(|tx| {
                        let applied = DecisionRows(tx).apply_by(
                            &decision,
                            DecisionChange::Dismiss,
                            &json!({ "choice": "dismiss" }),
                            None,
                            Some(&me),
                        )?;
                        if !applied {
                            return Err(ApiError::Json(
                                409,
                                steve_i18n::t!("core.decision.handled"),
                            )
                            .into());
                        }
                        if let Some(cur) = store_projects::binding(tx, &ws, &pid, &nid)?
                            && cur.status != ProjectNodeBindingStatus::Proposed
                            && cur.decision_id.as_ref().map(|d| d.as_str())
                                == Some(decision.id.as_str())
                        {
                            let _ = store_projects::update_binding_access(
                                tx,
                                &store_projects::UpdateProjectNodeBindingAccess {
                                    workspace_id: &ws,
                                    project_id: &pid,
                                    node_id: &nid,
                                    status: cur.status,
                                    path: None,
                                    access_status: cur.access_status,
                                    access_reason: cur.access_reason,
                                    access_detail: cur.access_detail.as_deref(),
                                    verified_at: cur.verified_at.map(|m| m.0),
                                    next_check_at: cur.next_check_at.map(|m| m.0),
                                    decision_id: None,
                                },
                            )?;
                        }
                        DecisionRows(tx)
                            .get(&decision.id)?
                            .ok_or_else(|| StoreError::Storage("decision missing".into()).into())
                    });
                    out.map_err(Into::into)
                })
                .await
                .map_err(|e| ApiError::internal(e.to_string()))?
            }
            steve_core::DecisionCommand::Undo => {
                Err(ApiError::Json(409, steve_i18n::t!("core.decision.handled")))
            }
        }
    }

    /// Run one bounded pass of due periodic repository access checks (`active` + `invalid` bindings).
    /// Returns the number of bindings processed.
    pub async fn run_due_checks(&self, now_ms: i64) -> Result<usize, BackendError> {
        let store = self.store.clone();
        let due = tokio::task::spawn_blocking(move || {
            store.read(|r| store_projects::due_bindings_for_check(r, now_ms, CHECK_BATCH_LIMIT))
        })
        .await
        .map_err(|e| BackendError::msg(e.to_string()))?
        .map_err(|e| BackendError::msg(e.to_string()))?;

        if due.is_empty() {
            return Ok(0);
        }

        let results: Vec<(store_projects::DueProjectBindingCheck, AccessProbeResult)> =
            futures::stream::iter(due.into_iter().map(|item| {
                let svc = self.clone();
                async move {
                    let proj = store_projects::ProjectBrief {
                        name: item.project_name.clone(),
                        kind: item.project_kind.clone(),
                        path: item.binding.path.clone().unwrap_or_default(),
                        archived: false,
                        device_id: "hub".into(),
                        remote_url: item.remote_url.clone(),
                        default_branch: item.default_branch.clone(),
                    };
                    let probe = svc
                        .probe_access(
                            CheckTrigger::Periodic,
                            item.binding.workspace_id.as_str(),
                            &proj,
                            item.binding.node_id.as_str(),
                            item.binding.mode,
                            item.binding.path.as_deref(),
                        )
                        .await;
                    (item, probe)
                }
            }))
            .buffer_unordered(CHECK_CONCURRENCY)
            .collect()
            .await;

        persist_due_check_outcomes(results, |item, probe| {
            let svc = self.clone();
            async move {
                svc.apply_check_outcome(CheckTrigger::Periodic, &item, probe)
                    .await
                    .map(|_| ())
            }
        })
        .await
    }

    /// Apply one verification outcome to SQLite (`project_node_bindings` + alert decision card).
    pub async fn apply_check_outcome(
        &self,
        trigger: CheckTrigger,
        due: &store_projects::DueProjectBindingCheck,
        probe: AccessProbeResult,
    ) -> Result<Option<ProjectNodeBinding>, ApiError> {
        let store = self.store.clone();
        let ws = due.binding.workspace_id.as_str().to_owned();
        let pid = due.binding.project_id.as_str().to_owned();
        let nid = due.binding.node_id.as_str().to_owned();
        let project_name = due.project_name.clone();
        let expected_binding = due.binding.clone();
        let expected_remote_url = due.remote_url.clone();
        let expected_default_branch = due.default_branch.clone();

        let (updated, local_status_changed) =
            tokio::task::spawn_blocking(move || -> Result<_, ApiError> {
                store
                    .write::<_, StoreError>(|tx| {
                        let Some(proj) = store_projects::project(tx, &ws, &pid)? else {
                            return Ok((None, false));
                        };
                        if proj.archived {
                            tracing::debug!(
                                project = %pid,
                                node = %nid,
                                "discarding repo access check outcome for archived project"
                            );
                            return Ok((None, false));
                        }
                        let Some(cur) = store_projects::binding(tx, &ws, &pid, &nid)? else {
                            return Ok((None, false));
                        };
                        if cur != expected_binding
                            || (cur.mode == ProjectNodeBindingMode::RemoteGit
                                && (proj.remote_url != expected_remote_url
                                    || proj.default_branch != expected_default_branch))
                        {
                            tracing::debug!(
                                project = %pid,
                                node = %nid,
                                "discarding stale repo access check outcome"
                            );
                            return Ok((Some(cur), false));
                        }
                        // Never promote a Proposed binding via periodic or manual verify.
                        if cur.status == ProjectNodeBindingStatus::Proposed {
                            let saved = store_projects::update_binding_access(
                                tx,
                                &store_projects::UpdateProjectNodeBindingAccess {
                                    workspace_id: &ws,
                                    project_id: &pid,
                                    node_id: &nid,
                                    status: ProjectNodeBindingStatus::Proposed,
                                    path: None,
                                    access_status: probe.access_status,
                                    access_reason: probe.access_reason,
                                    access_detail: probe.access_detail.as_deref(),
                                    verified_at: probe.is_verified().then_some(probe.checked_at),
                                    next_check_at: None,
                                    decision_id: cur.decision_id.as_ref().map(|d| d.as_str()),
                                },
                            )?;
                            return Ok((saved, false));
                        }

                        if probe.is_verified() {
                            close_alert_card_tx(
                                tx,
                                &ws,
                                &pid,
                                &nid,
                                cur.decision_id.as_ref().map(|d| d.as_str()),
                                "access_recovered",
                            )?;
                            let canonical_path = match cur.mode {
                                ProjectNodeBindingMode::Directory => probe.resolved_path.as_deref(),
                                ProjectNodeBindingMode::RemoteGit => None,
                            };
                            let next_check_at = probe
                                .checked_at
                                .saturating_add(VERIFIED_RECHECK_INTERVAL_MS);
                            let saved = store_projects::update_binding_access(
                                tx,
                                &store_projects::UpdateProjectNodeBindingAccess {
                                    workspace_id: &ws,
                                    project_id: &pid,
                                    node_id: &nid,
                                    status: ProjectNodeBindingStatus::Active,
                                    path: canonical_path,
                                    access_status: ProjectNodeAccessStatus::Verified,
                                    access_reason: None,
                                    access_detail: None,
                                    verified_at: Some(probe.checked_at),
                                    next_check_at: Some(next_check_at),
                                    decision_id: None,
                                },
                            )?;
                            let changed = cur.status != ProjectNodeBindingStatus::Active;
                            return Ok((saved, changed));
                        }

                        // A sleeping/offline Node during periodic or manual re-check should not
                        // flap a previously verified binding to `invalid` or spam alert cards;
                        // dispatch already excludes offline Nodes and periodic re-check retries
                        // on a short backoff once it returns online.
                        if probe.is_offline()
                            && matches!(trigger, CheckTrigger::Periodic | CheckTrigger::Manual)
                        {
                            let next_check_at =
                                probe.checked_at.saturating_add(OFFLINE_RECHECK_INTERVAL_MS);
                            let saved = store_projects::update_binding_access(
                                tx,
                                &store_projects::UpdateProjectNodeBindingAccess {
                                    workspace_id: &ws,
                                    project_id: &pid,
                                    node_id: &nid,
                                    status: cur.status,
                                    path: None,
                                    access_status: ProjectNodeAccessStatus::Error,
                                    access_reason: Some(ProjectNodeAccessReason::NodeOffline),
                                    access_detail: probe.access_detail.as_deref(),
                                    verified_at: cur.verified_at.map(|m| m.0),
                                    next_check_at: Some(next_check_at),
                                    decision_id: cur.decision_id.as_ref().map(|d| d.as_str()),
                                },
                            )?;
                            return Ok((saved, false));
                        }

                        let reason = probe.reason_or_unknown();
                        let node_name = resolve_node_name_tx(tx, &nid)?;
                        let prompt = DecisionPrompt::ProjectNodeAccessAlert {
                            project_id: pid.clone().into(),
                            project_name,
                            node_id: nid.clone().into(),
                            node_name,
                            mode: cur.mode,
                            reason,
                            detail: probe.access_detail.clone(),
                        };
                        let decision_id = upsert_alert_card_tx(
                            tx,
                            &ws,
                            &pid,
                            &nid,
                            cur.decision_id.as_ref().map(|d| d.as_str()),
                            &prompt,
                        )?;
                        let next_check_at =
                            probe.checked_at.saturating_add(INVALID_RECHECK_INTERVAL_MS);
                        let saved = store_projects::update_binding_access(
                            tx,
                            &store_projects::UpdateProjectNodeBindingAccess {
                                workspace_id: &ws,
                                project_id: &pid,
                                node_id: &nid,
                                status: ProjectNodeBindingStatus::Invalid,
                                path: None,
                                access_status: probe.access_status,
                                access_reason: Some(reason),
                                access_detail: probe.access_detail.as_deref(),
                                verified_at: cur.verified_at.map(|m| m.0),
                                next_check_at: Some(next_check_at),
                                decision_id: Some(&decision_id),
                            },
                        )?;
                        let changed = cur.status != ProjectNodeBindingStatus::Invalid;
                        Ok((saved, changed))
                    })
                    .map_err(|e| ApiError::internal(e.to_string()))
            })
            .await
            .map_err(|e| ApiError::internal(e.to_string()))??;

        if local_status_changed {
            self.refresh_local_roots_if_needed(due.binding.node_id.as_str())
                .await;
        }
        Ok(updated)
    }

    async fn ensure_workspace_owner(&self, ws: &str, me: &str) -> Result<(), ApiError> {
        let store = self.store.clone();
        let ws = ws.to_owned();
        let me = me.to_owned();
        let is_owner = tokio::task::spawn_blocking(move || {
            store.read::<_, StoreError>(|r| Members::new(r).is_owner(&ws, &me))
        })
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?
        .map_err(|e| ApiError::internal(e.to_string()))?;
        if !is_owner {
            return Err(ApiError::Json(
                403,
                steve_i18n::t!("hub.project.binding_owner_only"),
            ));
        }
        Ok(())
    }

    async fn authorize_owner_bind_target(
        &self,
        ws: &str,
        me: &str,
        project_id: &str,
        node_id: &str,
        mode: ProjectNodeBindingMode,
    ) -> Result<store_projects::ProjectBrief, ApiError> {
        let store = self.store.clone();
        let ws = ws.to_owned();
        let me = me.to_owned();
        let pid = project_id.to_owned();
        let nid = node_id.to_owned();
        tokio::task::spawn_blocking(move || -> Result<_, ApiError> {
            let out: Result<_, BindingWriteError> =
                store.read(|r| check_owner_bind_preconditions(r, &ws, &me, &pid, &nid, mode));
            out.map_err(Into::into)
        })
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?
    }

    async fn load_decision_binding_target(
        &self,
        ws: &str,
        me: &str,
        project_id: &str,
        node_id: &str,
        enforce_bind_preconditions: bool,
    ) -> Result<(store_projects::ProjectBrief, ProjectNodeBinding), ApiError> {
        let store = self.store.clone();
        let ws = ws.to_owned();
        let me = me.to_owned();
        let pid = project_id.to_owned();
        let nid = node_id.to_owned();
        tokio::task::spawn_blocking(move || -> Result<_, ApiError> {
            let out: Result<_, BindingWriteError> = store.read(|r| {
                let Some(binding) = store_projects::binding(r, &ws, &pid, &nid)? else {
                    return Err(ApiError::not_found(steve_i18n::t!(
                        "hub.project.binding_not_found"
                    ))
                    .into());
                };
                if binding.workspace_id.as_str() != ws {
                    return Err(ApiError::not_found(steve_i18n::t!(
                        "hub.project.binding_not_found"
                    ))
                    .into());
                }
                let proj = if enforce_bind_preconditions {
                    check_owner_bind_preconditions(r, &ws, &me, &pid, &nid, binding.mode)?
                } else {
                    let Some(p) = store_projects::project(r, &ws, &pid)? else {
                        return Err(ApiError::not_found(Noun::Project.missing()).into());
                    };
                    if p.archived {
                        return Err(ApiError::Json(
                            409,
                            steve_i18n::t!("hub.project.binding_archived"),
                        )
                        .into());
                    }
                    p
                };
                Ok((proj, binding))
            });
            out.map_err(Into::into)
        })
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?
    }
}

/// Auto-close any open binding alert or proposal decision cards when a project is archived.
pub fn close_archived_project_decisions(
    tx: &mut W<'_>,
    ws: &str,
    project_id: &str,
    actor: Option<&str>,
) -> steve_store::Result<()> {
    let bindings = store_projects::bindings(tx, ws, project_id)?;
    for b in bindings {
        close_binding_decisions_tx(
            tx,
            ws,
            project_id,
            b.node_id.as_str(),
            b.decision_id.as_ref().map(|d| d.as_str()),
            "project_archived",
            actor,
        )?;
    }
    Ok(())
}

/// Background periodic re-check loop driven by [`due_loop`] and woken whenever
/// `project_node_bindings` or `projects` rows change.
pub fn background_task(
    workspaces: Arc<Workspaces>,
    clock: Arc<dyn steve_runtime::Clock>,
) -> impl std::future::Future<Output = ()> + Send {
    let service = ProjectAccessService::from_workspaces(workspaces);
    let wake = service
        .store
        .commit_wake(&["project_node_bindings", "projects"]);
    let source = Arc::new(ProjectBindingCheckSource { service });
    due_loop(
        source,
        clock,
        wake,
        Backoff {
            base: Duration::from_secs(2),
            max: FALLBACK,
            factor: 2,
            jitter: Jitter::None,
            attempts: None,
            reset_after: None,
        },
    )
}

struct ProjectBindingCheckSource {
    service: ProjectAccessService,
}

impl DueSource for ProjectBindingCheckSource {
    fn name(&self) -> &'static str {
        "project_bindings.check"
    }

    async fn next_due(&self) -> Result<Option<i64>, DueError> {
        let store = self.service.store.clone();
        tokio::task::spawn_blocking(move || store.read(|r| store_projects::next_due_check_at(r)))
            .await
            .map_err(|e| DueError(e.to_string()))?
            .map_err(|e| DueError(e.to_string()))
    }

    async fn run_due(&self, now_ms: i64) -> Result<(), DueError> {
        self.service
            .run_due_checks(now_ms)
            .await
            .map(|_| ())
            .map_err(|e| DueError(e.to_string()))
    }
}

/// Validate a binding's `path` according to `mode` and whether it targets the colocated local Node.
pub fn validate_binding_path(
    node_id: &str,
    mode: ProjectNodeBindingMode,
    raw_path: Option<&str>,
) -> Result<Option<String>, ApiError> {
    let invalid = || ApiError::bad_request(steve_i18n::t!("hub.project.binding_invalid_path"));
    match mode {
        ProjectNodeBindingMode::Directory => {
            let raw = raw_path.map(str::trim).unwrap_or("");
            if raw.is_empty()
                || raw.len() > MAX_PROJECT_PATH_LEN
                || raw.chars().any(char::is_control)
                || raw.split('/').any(|seg| seg == "..")
            {
                return Err(invalid());
            }
            if node_id == "local" {
                if !raw.starts_with('/') {
                    return Err(invalid());
                }
                let cleaned = crate::api::projects::normalize(raw)
                    .trim_end_matches('/')
                    .to_owned();
                if cleaned.is_empty()
                    || crate::wire::node_binding::root_id(FsPath::new(&cleaned)).is_none()
                {
                    return Err(invalid());
                }
                return Ok(Some(cleaned));
            }
            if raw.starts_with('/') {
                let cleaned = crate::api::projects::normalize(raw)
                    .trim_end_matches('/')
                    .to_owned();
                if cleaned.is_empty() {
                    return Err(invalid());
                }
                return Ok(Some(cleaned));
            }
            let cleaned = raw.trim_end_matches('/');
            if cleaned.is_empty() {
                return Err(invalid());
            }
            let (root, rel) = cleaned.split_once('/').unwrap_or((cleaned, ""));
            if na::RootId::new(root).is_err() || na::RelPath::new(rel).is_err() {
                return Err(invalid());
            }
            Ok(Some(cleaned.to_owned()))
        }
        ProjectNodeBindingMode::RemoteGit => {
            if raw_path.is_some_and(|p| !p.trim().is_empty()) {
                return Err(ApiError::Invalid(vec!["path".into()]));
            }
            Ok(None)
        }
    }
}

/// Format a composite `subject_id` for a `(project_id, node_id)` decision card.
pub fn binding_subject_id(project_id: &str, node_id: &str) -> String {
    format!("{project_id}:{node_id}")
}

fn parse_subject_id(subject_id: &str) -> Option<(String, String)> {
    let (project_id, node_id) = subject_id.split_once(':')?;
    if project_id.is_empty() || node_id.is_empty() {
        return None;
    }
    Some((project_id.to_owned(), node_id.to_owned()))
}

fn require_fs_owner(c: &Ctx) -> Result<(), ApiError> {
    crate::api::projects::require_fs_owner(c)
}

fn validate_open_revision(decision: &Decision, revision: Option<i64>) -> Result<(), ApiError> {
    if decision.status != DecisionStatus::Open {
        return Err(ApiError::Json(409, steve_i18n::t!("core.decision.handled")));
    }
    if let Some(rev) = revision
        && rev != decision.revision
    {
        return Err(ApiError::Json(409, steve_i18n::t!("core.decision.handled")));
    }
    Ok(())
}

fn decision_to_obj(decision: &Decision) -> Result<Obj, ApiError> {
    match serde_json::to_value(decision) {
        Ok(Value::Object(map)) => Ok(map),
        Ok(_) => Err(ApiError::internal("decision did not serialize as object")),
        Err(e) => Err(ApiError::internal(e.to_string())),
    }
}

fn resolve_node_name_tx(
    c: &mut impl steve_store::Read,
    node_id: &str,
) -> steve_store::Result<String> {
    if node_id == "local" {
        return Ok("Hub".to_owned());
    }
    Ok(steve_store::node_directory::name(c, node_id)?
        .filter(|n| !n.trim().is_empty())
        .unwrap_or_else(|| node_id.to_owned()))
}

fn upsert_alert_card_tx(
    tx: &mut W<'_>,
    ws: &str,
    project_id: &str,
    node_id: &str,
    current_decision_id: Option<&str>,
    prompt: &DecisionPrompt,
) -> steve_store::Result<String> {
    let subject_id = binding_subject_id(project_id, node_id);
    let options: Vec<String> = PROJECT_NODE_ACCESS_ALERT_OPTIONS
        .iter()
        .map(|s| (*s).to_owned())
        .collect();
    let existing = match current_decision_id {
        Some(did) => DecisionRows(tx).get(did)?.filter(|d| {
            d.workspace_id == ws
                && d.status == DecisionStatus::Open
                && d.subject_type == PROJECT_NODE_ACCESS_ALERT_SUBJECT
        }),
        None => None,
    };
    let existing = match existing {
        Some(d) => Some(d),
        None => DecisionRows(tx).open_for(ws, PROJECT_NODE_ACCESS_ALERT_SUBJECT, &subject_id)?,
    };
    if let Some(open) = existing {
        let _ = DecisionRows(tx).update_template(&open.id, prompt, &options)?;
        metrics::counter!(
            "steve_project_binding_alerts_total",
            "action" => "updated"
        )
        .increment(1);
        return Ok(open.id);
    }
    let settled = decision_repo::settled_count(
        tx,
        ws,
        PROJECT_NODE_ACCESS_ALERT_SUBJECT,
        &subject_id,
        "fail",
    )?;
    let (opened, _) = DecisionRows(tx).open_in(&NewDecision {
        workspace_id: ws.to_owned(),
        kind: "fail".into(),
        subject_type: PROJECT_NODE_ACCESS_ALERT_SUBJECT.into(),
        subject_id: subject_id.clone(),
        item_id: None,
        session_id: None,
        question: String::new(),
        question_template: Some(prompt.clone()),
        draft: None,
        options: Some(options),
        requested_by: "steve".into(),
        source: Some(DecisionSource::Revision {
            revision: format!("{subject_id}:{settled}"),
        }),
        wait: None,
    })?;
    metrics::counter!(
        "steve_project_binding_alerts_total",
        "action" => "opened"
    )
    .increment(1);
    Ok(opened.id)
}

#[allow(clippy::too_many_arguments)]
fn upsert_proposal_card_tx(
    tx: &mut W<'_>,
    ws: &str,
    project_id: &str,
    node_id: &str,
    current_decision_id: Option<&str>,
    requested_by: &str,
    mode: ProjectNodeBindingMode,
    target_path: Option<&str>,
    reuse_if_same_target: bool,
    prompt: &DecisionPrompt,
) -> steve_store::Result<String> {
    let subject_id = binding_subject_id(project_id, node_id);
    // Any stale open alert card on `(project_id, node_id)` must be superseded in the same tx so
    // it can never approve/delete a replacement proposal (#4761886889).
    close_alert_card_tx(
        tx,
        ws,
        project_id,
        node_id,
        current_decision_id,
        "replaced_by_proposal",
    )?;
    let options: Vec<String> = PROJECT_NODE_BINDING_PROPOSAL_OPTIONS
        .iter()
        .map(|s| (*s).to_owned())
        .collect();
    if reuse_if_same_target
        && let Some(did) = current_decision_id
        && let Some(open) = DecisionRows(tx).get(did)?.filter(|d| {
            d.workspace_id == ws
                && d.status == DecisionStatus::Open
                && d.subject_type == PROJECT_NODE_BINDING_PROPOSAL_SUBJECT
                && d.subject_id == subject_id
                && matches!(
                    &d.question_template,
                    Some(DecisionPrompt::ProjectNodeBindingProposal { mode: m, path: p, .. })
                        if *m == mode && p.as_deref() == target_path
                )
        })
        && DecisionRows(tx).update_template(&open.id, prompt, &options)?
    {
        return Ok(open.id);
    }
    let _ = supersede_open_decisions_for_subject(
        tx,
        ws,
        PROJECT_NODE_BINDING_PROPOSAL_SUBJECT,
        &subject_id,
        current_decision_id,
        "proposal_target_changed",
        Some("steve"),
    )?;
    let settled = decision_repo::settled_count(
        tx,
        ws,
        PROJECT_NODE_BINDING_PROPOSAL_SUBJECT,
        &subject_id,
        "propose",
    )?;
    let (opened, _) = DecisionRows(tx).open_in(&NewDecision {
        workspace_id: ws.to_owned(),
        kind: "propose".into(),
        subject_type: PROJECT_NODE_BINDING_PROPOSAL_SUBJECT.into(),
        subject_id: subject_id.clone(),
        item_id: None,
        session_id: None,
        question: String::new(),
        question_template: Some(prompt.clone()),
        draft: None,
        options: Some(options),
        requested_by: requested_by.to_owned(),
        source: Some(DecisionSource::Revision {
            revision: format!("{subject_id}:{settled}"),
        }),
        wait: None,
    })?;
    Ok(opened.id)
}

fn supersede_open_decisions_for_subject(
    tx: &mut W<'_>,
    ws: &str,
    subject_type: &str,
    subject_id: &str,
    current_decision_id: Option<&str>,
    reason: &str,
    actor: Option<&str>,
) -> steve_store::Result<usize> {
    let mut closed = 0usize;
    if let Some(did) = current_decision_id
        && let Some(d) = DecisionRows(tx).get(did)?
        && d.workspace_id == ws
        && d.status == DecisionStatus::Open
        && d.subject_type == subject_type
        && DecisionRows(tx).apply_by(
            &d,
            DecisionChange::Supersede,
            &json!({ "auto_closed": true, "reason": reason }),
            None,
            actor,
        )?
    {
        closed += 1;
    }
    while let Some(d) = DecisionRows(tx).open_for(ws, subject_type, subject_id)? {
        if !DecisionRows(tx).apply_by(
            &d,
            DecisionChange::Supersede,
            &json!({ "auto_closed": true, "reason": reason }),
            None,
            actor,
        )? {
            break;
        }
        closed += 1;
    }
    if closed > 0 && subject_type == PROJECT_NODE_ACCESS_ALERT_SUBJECT {
        metrics::counter!(
            "steve_project_binding_alerts_total",
            "action" => "auto_closed"
        )
        .increment(closed as u64);
    }
    Ok(closed)
}

fn close_alert_card_tx(
    tx: &mut W<'_>,
    ws: &str,
    project_id: &str,
    node_id: &str,
    current_decision_id: Option<&str>,
    reason: &str,
) -> steve_store::Result<()> {
    let subject_id = binding_subject_id(project_id, node_id);
    let _ = supersede_open_decisions_for_subject(
        tx,
        ws,
        PROJECT_NODE_ACCESS_ALERT_SUBJECT,
        &subject_id,
        current_decision_id,
        reason,
        Some("steve"),
    )?;
    Ok(())
}

fn close_binding_decisions_tx(
    tx: &mut W<'_>,
    ws: &str,
    project_id: &str,
    node_id: &str,
    current_decision_id: Option<&str>,
    reason: &str,
    actor: Option<&str>,
) -> steve_store::Result<()> {
    let subject_id = binding_subject_id(project_id, node_id);
    for subject_type in [
        PROJECT_NODE_ACCESS_ALERT_SUBJECT,
        PROJECT_NODE_BINDING_PROPOSAL_SUBJECT,
    ] {
        let _ = supersede_open_decisions_for_subject(
            tx,
            ws,
            subject_type,
            &subject_id,
            current_decision_id,
            reason,
            actor,
        )?;
    }
    Ok(())
}

fn check_owner_bind_preconditions(
    r: &mut impl steve_store::Read,
    ws: &str,
    me: &str,
    project_id: &str,
    node_id: &str,
    mode: ProjectNodeBindingMode,
) -> Result<store_projects::ProjectBrief, BindingWriteError> {
    if !Members::new(r).is_owner(ws, me)? {
        return Err(ApiError::Json(403, steve_i18n::t!("hub.project.binding_owner_only")).into());
    }
    let Some(proj) = store_projects::project(r, ws, project_id)? else {
        return Err(ApiError::not_found(Noun::Project.missing()).into());
    };
    if proj.archived {
        return Err(ApiError::Json(409, steve_i18n::t!("hub.project.binding_archived")).into());
    }
    if mode == ProjectNodeBindingMode::RemoteGit
        && proj.remote_url.as_deref().is_none_or(str::is_empty)
    {
        return Err(
            ApiError::Json(409, steve_i18n::t!("hub.project.binding_remote_required")).into(),
        );
    }
    if node_id != "local" {
        // Check ownership first so non-owners never observe whether another user's Node
        // exists or is paused/revoked.
        if steve_store::node_directory::owner(r, node_id)?.as_deref() != Some(me) {
            return Err(
                ApiError::not_found(steve_i18n::t!("hub.project.binding_node_not_found")).into(),
            );
        }
        match crate::wire::node_binding::remote_refusal(r, node_id, ws)? {
            None => {}
            Some(crate::wire::node_binding::RemoteRefusal::Shared) => {
                return Err(ApiError::Json(403, steve_i18n::t!("hub.node.remote.shared")).into());
            }
            Some(crate::wire::node_binding::RemoteRefusal::Inactive) => {
                return Err(ApiError::Json(
                    409,
                    steve_i18n::t!("hub.project.binding_node_inactive"),
                )
                .into());
            }
            Some(crate::wire::node_binding::RemoteRefusal::NotOwner) => {
                return Err(ApiError::not_found(steve_i18n::t!(
                    "hub.project.binding_node_not_found"
                ))
                .into());
            }
        }
    }
    Ok(proj)
}

fn offline_probe(checked_at: i64, detail: &str) -> AccessProbeResult {
    AccessProbeResult {
        access_status: ProjectNodeAccessStatus::Error,
        access_reason: Some(ProjectNodeAccessReason::NodeOffline),
        access_detail: Some(detail.to_owned()),
        resolved_path: None,
        is_git: false,
        default_branch: None,
        checked_at,
    }
}

fn unsupported_probe(checked_at: i64) -> AccessProbeResult {
    AccessProbeResult {
        access_status: ProjectNodeAccessStatus::Error,
        access_reason: Some(ProjectNodeAccessReason::UnsupportedNode),
        access_detail: Some("node does not support repository access checks; upgrade node".into()),
        resolved_path: None,
        is_git: false,
        default_branch: None,
        checked_at,
    }
}

fn map_node_response(
    mode: ProjectNodeBindingMode,
    resp: na::CheckRepoAccessResponse,
    checked_at: i64,
) -> AccessProbeResult {
    match resp.outcome {
        na::RepoAccessOutcome::Verified => AccessProbeResult {
            access_status: ProjectNodeAccessStatus::Verified,
            access_reason: None,
            access_detail: None,
            resolved_path: resp.resolved_path,
            is_git: resp.is_git,
            default_branch: resp.default_branch,
            checked_at,
        },
        na::RepoAccessOutcome::Denied => AccessProbeResult {
            access_status: ProjectNodeAccessStatus::Denied,
            access_reason: Some(map_failure_code(mode, resp.reason)),
            access_detail: resp.detail,
            resolved_path: None,
            is_git: false,
            default_branch: None,
            checked_at,
        },
        na::RepoAccessOutcome::Error => AccessProbeResult {
            access_status: ProjectNodeAccessStatus::Error,
            access_reason: Some(map_failure_code(mode, resp.reason)),
            access_detail: resp.detail,
            resolved_path: None,
            is_git: false,
            default_branch: None,
            checked_at,
        },
    }
}

fn map_failure_code(
    mode: ProjectNodeBindingMode,
    code: Option<na::RepoAccessFailureCode>,
) -> ProjectNodeAccessReason {
    match code {
        Some(na::RepoAccessFailureCode::AuthFailed) => ProjectNodeAccessReason::AuthFailed,
        Some(na::RepoAccessFailureCode::RepoNotFound) => ProjectNodeAccessReason::RepoNotFound,
        Some(na::RepoAccessFailureCode::DirMissing) => ProjectNodeAccessReason::DirMissing,
        Some(na::RepoAccessFailureCode::OutsideRoots) => ProjectNodeAccessReason::OutsideRoots,
        Some(na::RepoAccessFailureCode::NodeExecDisabled) => {
            ProjectNodeAccessReason::NodeExecDisabled
        }
        Some(na::RepoAccessFailureCode::GitUnavailable) => ProjectNodeAccessReason::GitUnavailable,
        Some(na::RepoAccessFailureCode::NetworkError) => ProjectNodeAccessReason::NetworkError,
        Some(na::RepoAccessFailureCode::Timeout) => ProjectNodeAccessReason::Timeout,
        Some(na::RepoAccessFailureCode::InvalidTarget) => match mode {
            ProjectNodeBindingMode::Directory => ProjectNodeAccessReason::DirMissing,
            ProjectNodeBindingMode::RemoteGit => ProjectNodeAccessReason::RepoNotFound,
        },
        Some(na::RepoAccessFailureCode::Unknown) | None => ProjectNodeAccessReason::Unknown,
    }
}

fn map_node_rpc_error(
    mode: ProjectNodeBindingMode,
    err: na::Error,
    checked_at: i64,
) -> AccessProbeResult {
    match err.code {
        na::Code::Unsupported => unsupported_probe(checked_at),
        na::Code::Unavailable => offline_probe(checked_at, &err.safe_detail),
        na::Code::Timeout => AccessProbeResult {
            access_status: ProjectNodeAccessStatus::Error,
            access_reason: Some(ProjectNodeAccessReason::Timeout),
            access_detail: Some(err.safe_detail),
            resolved_path: None,
            is_git: false,
            default_branch: None,
            checked_at,
        },
        na::Code::Forbidden => AccessProbeResult {
            access_status: ProjectNodeAccessStatus::Denied,
            access_reason: Some(ProjectNodeAccessReason::OutsideRoots),
            access_detail: Some(err.safe_detail),
            resolved_path: None,
            is_git: false,
            default_branch: None,
            checked_at,
        },
        na::Code::Invalid => AccessProbeResult {
            access_status: ProjectNodeAccessStatus::Denied,
            access_reason: Some(match mode {
                ProjectNodeBindingMode::Directory => ProjectNodeAccessReason::DirMissing,
                ProjectNodeBindingMode::RemoteGit => ProjectNodeAccessReason::RepoNotFound,
            }),
            access_detail: Some(err.safe_detail),
            resolved_path: None,
            is_git: false,
            default_branch: None,
            checked_at,
        },
        _ => AccessProbeResult {
            access_status: ProjectNodeAccessStatus::Error,
            access_reason: Some(ProjectNodeAccessReason::Unknown),
            access_detail: Some(err.safe_detail),
            resolved_path: None,
            is_git: false,
            default_branch: None,
            checked_at,
        },
    }
}

pub fn localized_access_failure(reason: ProjectNodeAccessReason) -> String {
    match reason {
        ProjectNodeAccessReason::AuthFailed => {
            steve_i18n::t!("hub.project.access.auth_failed")
        }
        ProjectNodeAccessReason::RepoNotFound => {
            steve_i18n::t!("hub.project.access.repo_not_found")
        }
        ProjectNodeAccessReason::DirMissing => {
            steve_i18n::t!("hub.project.access.dir_missing")
        }
        ProjectNodeAccessReason::OutsideRoots => {
            steve_i18n::t!("hub.project.access.outside_roots")
        }
        ProjectNodeAccessReason::NodeExecDisabled => {
            steve_i18n::t!("hub.project.access.node_exec_disabled")
        }
        ProjectNodeAccessReason::NodeOffline => {
            steve_i18n::t!("hub.project.access.node_offline")
        }
        ProjectNodeAccessReason::NodeUnauthorized => {
            steve_i18n::t!("hub.project.access.node_unauthorized")
        }
        ProjectNodeAccessReason::GitUnavailable => {
            steve_i18n::t!("hub.project.access.git_unavailable")
        }
        ProjectNodeAccessReason::NetworkError => {
            steve_i18n::t!("hub.project.access.network_error")
        }
        ProjectNodeAccessReason::Timeout => steve_i18n::t!("hub.project.access.timeout"),
        ProjectNodeAccessReason::RemoteMissing => {
            steve_i18n::t!("hub.project.binding_remote_required")
        }
        ProjectNodeAccessReason::UnsupportedNode => {
            steve_i18n::t!("hub.project.access.unsupported_node")
        }
        ProjectNodeAccessReason::Unknown => steve_i18n::t!("hub.project.access.unknown"),
    }
}

#[derive(Debug)]
pub(crate) enum BindingWriteError {
    Api(ApiError),
    Store(StoreError),
}

impl From<ApiError> for BindingWriteError {
    fn from(e: ApiError) -> Self {
        Self::Api(e)
    }
}

impl From<StoreError> for BindingWriteError {
    fn from(e: StoreError) -> Self {
        Self::Store(e)
    }
}

impl From<BindingWriteError> for ApiError {
    fn from(e: BindingWriteError) -> Self {
        match e {
            BindingWriteError::Api(api) => api,
            BindingWriteError::Store(err) => {
                tracing::error!("project node access write error: {err}");
                ApiError::internal(steve_i18n::t!("hub.error.generic"))
            }
        }
    }
}

async fn persist_due_check_outcomes<F, Fut>(
    results: Vec<(store_projects::DueProjectBindingCheck, AccessProbeResult)>,
    mut persist: F,
) -> Result<usize, BackendError>
where
    F: FnMut(store_projects::DueProjectBindingCheck, AccessProbeResult) -> Fut,
    Fut: std::future::Future<Output = Result<(), ApiError>>,
{
    let count = results.len();
    let mut persist_error: Option<BackendError> = None;
    for (item, probe) in results {
        let project_id = item.binding.project_id.clone();
        let node_id = item.binding.node_id.clone();
        if let Err(e) = persist(item, probe).await {
            tracing::warn!(
                project = %project_id,
                node = %node_id,
                "failed persisting periodic project access check outcome: {e}"
            );
            if persist_error.is_none() {
                persist_error = Some(BackendError::msg(format!(
                    "failed persisting periodic project access check outcome: {e}"
                )));
            }
        }
    }
    if let Some(err) = persist_error {
        return Err(err);
    }
    Ok(count)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use steve_types::{Millis, NodeId, ProjectId, WorkspaceId};

    fn sample_due(node: &str) -> (store_projects::DueProjectBindingCheck, AccessProbeResult) {
        let now_ms = 1_000_000;
        let binding = ProjectNodeBinding {
            project_id: ProjectId::from("prj_test"),
            workspace_id: WorkspaceId::from("default"),
            node_id: NodeId::from(node),
            status: ProjectNodeBindingStatus::Active,
            mode: ProjectNodeBindingMode::Directory,
            path: Some("/srv/work/repo".into()),
            access_status: ProjectNodeAccessStatus::Verified,
            access_reason: None,
            access_detail: None,
            verified_at: Some(Millis(now_ms)),
            next_check_at: Some(Millis(now_ms + 1_000)),
            proposed_by: None,
            proposed_reason: None,
            decision_id: None,
            created: Millis(now_ms),
            updated: Millis(now_ms),
        };
        let due = store_projects::DueProjectBindingCheck {
            binding,
            project_name: "Test".into(),
            project_kind: "git".into(),
            remote_url: None,
            default_branch: None,
        };
        let probe = AccessProbeResult {
            access_status: ProjectNodeAccessStatus::Verified,
            access_reason: None,
            access_detail: None,
            resolved_path: Some("/srv/work/repo".into()),
            is_git: true,
            default_branch: None,
            checked_at: now_ms + 2_000,
        };
        (due, probe)
    }

    #[tokio::test]
    async fn run_due_checks_processes_batch_then_returns_persistence_error_for_backoff() {
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_ref = calls.clone();
        let res = persist_due_check_outcomes(
            vec![sample_due("nod_one"), sample_due("nod_two")],
            move |item, _probe| {
                let calls_ref = calls_ref.clone();
                async move {
                    calls_ref.fetch_add(1, Ordering::SeqCst);
                    if item.binding.node_id.as_str() == "nod_one" {
                        return Err(ApiError::internal("simulated sqlite write failure"));
                    }
                    Ok(())
                }
            },
        )
        .await;
        assert_eq!(
            calls.load(Ordering::SeqCst),
            2,
            "all batch items must still be processed before propagating error"
        );
        assert!(
            res.is_err(),
            "persistence error must propagate so due_loop applies backoff"
        );
    }
}
