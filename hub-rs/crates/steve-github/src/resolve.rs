//! Strongly typed, read-only resolution of the GitHub repository backing a project or item.
//!
//! Never mutates `gh_repos` or `parties` on read paths; when an unbound matching repository is
//! discovered from a project's Git `origin` remote, surfaces [`UnlinkedReason::RepoSuggested`] so
//! the owner can confirm binding explicitly in `#/settings/connections/github/{repo_id}`.

use std::collections::{HashMap, HashSet};

use steve_store::base::Viewer;
use steve_store::connections::ConnectionSource;
use steve_store::github::RepoRow;
use steve_store::{Accounts, Contacts, Item, Members, Read, StoreError};

use crate::GitHub;
use crate::adapters::{github_app, github_pat};

/// Typed error returned when GitHub repository resolution cannot read local storage.
///
/// `Display` intentionally hides underlying SQLite details so error boundaries do not leak raw
/// storage diagnostics to callers.
#[derive(Debug, thiserror::Error)]
pub enum ResolveError {
    #[error("storage error while resolving GitHub repository")]
    Storage(#[from] StoreError),
}

/// Outcome of resolving the GitHub repository backing a project or item.
#[derive(Debug, Clone)]
pub enum ProjectRepoResolution {
    /// The project has an enabled `gh_repos` row on an active (non-revoked) connection.
    Direct(RepoRow),
    /// No usable GitHub repository could be resolved; carries the deterministic reason and
    /// recovery guidance without mutating `gh_repos`.
    Unlinked(UnlinkedReason),
}

impl ProjectRepoResolution {
    /// Bounded `&'static str` outcome label for `steve_github_repo_resolve_total`.
    pub fn outcome(&self) -> &'static str {
        match self {
            Self::Direct(_) => "direct",
            Self::Unlinked(r) => r.code(),
        }
    }

    /// The resolved enabled repository row, if any.
    pub fn repo(&self) -> Option<&RepoRow> {
        match self {
            Self::Direct(r) => Some(r),
            Self::Unlinked(_) => None,
        }
    }

    /// Consumes `self` into `Some(repo)` or `None`.
    pub fn into_repo(self) -> Option<RepoRow> {
        match self {
            Self::Direct(r) => Some(r),
            Self::Unlinked(_) => None,
        }
    }
}

/// Deterministic diagnostic reason why an item or project has no usable linked GitHub repo.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UnlinkedReason {
    NoItemContext,
    ItemNotFound,
    NoProject,
    ProjectNotFound {
        project_id: String,
    },
    ProjectArchived {
        project_id: String,
        project_name: String,
    },
    NotGitProject {
        project_id: String,
        project_name: String,
        kind: String,
    },
    RepoDisabled {
        project_id: String,
        project_name: String,
        repo_id: String,
        full_name: String,
    },
    RepoConnectionRevoked {
        project_id: String,
        project_name: String,
        repo_id: String,
        full_name: String,
    },
    RepoSuggested {
        project_id: String,
        project_name: String,
        repo_id: String,
        full_name: String,
    },
    RepoBoundElsewhere {
        project_id: String,
        project_name: String,
        repo_id: String,
        full_name: String,
        other_project_id: String,
        other_project_name: String,
    },
    NoGitHubConnection {
        project_id: String,
        project_name: String,
        detected_origin: Option<String>,
    },
    OriginUnavailable {
        project_id: String,
        project_name: String,
    },
    RepoNotLinkedVisible {
        project_id: String,
        project_name: String,
        full_name: String,
    },
    RepoNotAccessible {
        project_id: String,
        project_name: String,
        full_name: String,
    },
}

impl UnlinkedReason {
    /// Bounded snake_case diagnostic code for metrics and typed errors.
    pub fn code(&self) -> &'static str {
        match self {
            Self::NoItemContext => "no_item_context",
            Self::ItemNotFound => "item_not_found",
            Self::NoProject => "no_project",
            Self::ProjectNotFound { .. } => "project_not_found",
            Self::ProjectArchived { .. } => "project_archived",
            Self::NotGitProject { .. } => "not_git_project",
            Self::RepoDisabled { .. } => "repo_disabled",
            Self::RepoConnectionRevoked { .. } => "repo_connection_revoked",
            Self::RepoSuggested { .. } => "repo_suggested",
            Self::RepoBoundElsewhere { .. } => "repo_bound_elsewhere",
            Self::NoGitHubConnection { .. } => "no_github_connection",
            Self::OriginUnavailable { .. } => "origin_unavailable",
            Self::RepoNotLinkedVisible { .. } => "repo_not_linked_visible",
            Self::RepoNotAccessible { .. } => "repo_not_accessible",
        }
    }

    /// Hash-route recovery URL in the Steve web UI when owner action can resolve the state.
    pub fn recovery_path(&self) -> Option<String> {
        match self {
            Self::RepoDisabled { repo_id, .. }
            | Self::RepoSuggested { repo_id, .. }
            | Self::RepoBoundElsewhere { repo_id, .. } => {
                Some(format!("#/settings/connections/github/{repo_id}"))
            }
            Self::RepoConnectionRevoked { .. }
            | Self::NoGitHubConnection { .. }
            | Self::OriginUnavailable { .. }
            | Self::RepoNotLinkedVisible { .. }
            | Self::RepoNotAccessible { .. } => Some("#/settings/connections/github".to_string()),
            Self::NoItemContext
            | Self::ItemNotFound
            | Self::NoProject
            | Self::ProjectNotFound { .. }
            | Self::ProjectArchived { .. }
            | Self::NotGitProject { .. } => None,
        }
    }

    /// Structured, actionable diagnostic message surfaced to agents and callers.
    pub fn message(&self) -> String {
        match self {
            Self::NoItemContext => {
                "This tool call is not attached to an item session (reason: no_item_context)."
                    .into()
            }
            Self::ItemNotFound => {
                "This item could not be found in the current workspace (reason: item_not_found)."
                    .into()
            }
            Self::NoProject => {
                "This item is not assigned to a project (reason: no_project). Assign a Git project linked to GitHub before using GitHub tools."
                    .into()
            }
            Self::ProjectNotFound { project_id } => format!(
                "Project {project_id} does not exist in this workspace (reason: project_not_found)."
            ),
            Self::ProjectArchived {
                project_id,
                project_name,
            } => format!(
                "Project '{project_name}' ({project_id}) is archived (reason: project_archived). Restore the project or move this item to an active project."
            ),
            Self::NotGitProject {
                project_id,
                project_name,
                kind,
            } => format!(
                "Project '{project_name}' ({project_id}) is a '{kind}' project, not a Git repository (reason: not_git_project)."
            ),
            Self::RepoDisabled {
                project_id,
                project_name,
                repo_id,
                full_name,
            } => format!(
                "GitHub repository {full_name} for project '{project_name}' ({project_id}) is disabled (reason: repo_disabled). Re-enable it in #/settings/connections/github/{repo_id}."
            ),
            Self::RepoConnectionRevoked {
                project_id,
                project_name,
                repo_id,
                full_name,
            } => format!(
                "GitHub repository {full_name} for project '{project_name}' ({project_id}) belongs to a revoked GitHub connection (reason: repo_connection_revoked). Reconnect GitHub in #/settings/connections/github and update or re-bind the repository in #/settings/connections/github/{repo_id}."
            ),
            Self::RepoSuggested {
                project_id,
                project_name,
                repo_id,
                full_name,
            } => format!(
                "Suggested repository binding: project '{project_name}' ({project_id}) has origin {full_name}, which matches unbound workspace repository {full_name} ({repo_id}), but Steve never binds repositories automatically on read-only paths. Confirm the binding in #/settings/connections/github/{repo_id} or via an explicit repository bind operation (reason: repo_suggested)."
            ),
            Self::RepoBoundElsewhere {
                project_id,
                project_name,
                repo_id,
                full_name,
                other_project_id,
                other_project_name,
            } => format!(
                "GitHub repository {full_name} matching project '{project_name}' ({project_id}) is already bound to active project '{other_project_name}' ({other_project_id}) (reason: repo_bound_elsewhere). Adjust its project binding in #/settings/connections/github/{repo_id}."
            ),
            Self::NoGitHubConnection {
                project_id,
                project_name,
                detected_origin: Some(origin),
            } => format!(
                "This item is not linked to a GitHub repository: project '{project_name}' ({project_id}, origin {origin}) has no active GitHub App or PAT connection in this workspace (reason: no_github_connection). Connect GitHub and link {origin} in #/settings/connections/github."
            ),
            Self::NoGitHubConnection {
                project_id,
                project_name,
                detected_origin: None,
            } => format!(
                "This item is not linked to a GitHub repository: project '{project_name}' ({project_id}) has no active GitHub App or PAT connection in this workspace (reason: no_github_connection). Connect GitHub in #/settings/connections/github."
            ),
            Self::OriginUnavailable {
                project_id,
                project_name,
            } => format!(
                "This item is not linked to a GitHub repository: no linked GitHub repository was found for project '{project_name}' ({project_id}), and no GitHub 'origin' remote could be read from the project Node (reason: origin_unavailable). Ensure the project's Node is online with a GitHub origin remote or link it manually in #/settings/connections/github."
            ),
            Self::RepoNotLinkedVisible {
                project_id,
                project_name,
                full_name,
            } => format!(
                "This item is not linked to a GitHub repository: project '{project_name}' ({project_id}) points to {full_name}, which is not linked in this workspace yet (reason: repo_not_linked_visible). Open #/settings/connections/github to add/link {full_name} (if it is in a GitHub organization, re-check the organization access or PAT scopes)."
            ),
            Self::RepoNotAccessible {
                project_id,
                project_name,
                full_name,
            } => format!(
                "This item is not linked to a GitHub repository: project '{project_name}' ({project_id}) points to {full_name}, and no active GitHub connection is accessible to this caller (reason: repo_not_accessible). Link {full_name} or grant connection access in #/settings/connections/github."
            ),
        }
    }
}

fn record_outcome(res: &ProjectRepoResolution) {
    metrics::counter!("steve_github_repo_resolve_total", "outcome" => res.outcome()).increment(1);
}

fn record_storage_error() {
    metrics::counter!("steve_github_repo_resolve_total", "outcome" => "storage_error").increment(1);
}

/// Purely read-only equivalent of `Connections::own`: checks workspace, non-deleted account party
/// visibility for `viewer`, and personal ownership (`user_id`), without calling `ensure_base`.
pub(crate) fn connection_visible_readonly(
    c: &mut impl Read,
    viewer: &Viewer,
    conn: &ConnectionSource,
) -> Result<bool, StoreError> {
    let Some(account) = Accounts(c)
        .get(&conn.account_id)?
        .filter(|a| a.workspace_id == viewer.ws)
    else {
        return Ok(false);
    };
    let mut contacts = Contacts::new(c);
    let Some(party) = contacts.party(&account.party_id)? else {
        return Ok(false);
    };
    if party.status == "deleted" || !viewer.sees(&party.visibility, &party.created_by) {
        return Ok(false);
    }
    let mine = contacts
        .current_party(&account.party_id)?
        .and_then(|p| p.user_id)
        .is_none_or(|u| u == viewer.user);
    Ok(mine)
}

impl GitHub {
    /// Resolves the active GitHub repository for `item_id` without mutating bindings or contacts,
    /// emitting `steve_github_repo_resolve_total` once per call.
    pub async fn resolve_item_repo(
        &self,
        ws: &str,
        caller: &str,
        item_id: Option<&str>,
    ) -> Result<(Option<Item>, ProjectRepoResolution), ResolveError> {
        let Some(item_id) = item_id.filter(|id| !id.is_empty()) else {
            let res = ProjectRepoResolution::Unlinked(UnlinkedReason::NoItemContext);
            record_outcome(&res);
            return Ok((None, res));
        };
        let item = match self.store().items().get(item_id) {
            Ok(item) => item.filter(|i| i.workspace_id == ws),
            Err(e) => {
                record_storage_error();
                return Err(ResolveError::Storage(e));
            }
        };
        let Some(item) = item else {
            let res = ProjectRepoResolution::Unlinked(UnlinkedReason::ItemNotFound);
            record_outcome(&res);
            return Ok((None, res));
        };
        let Some(project_id) = item.project_id.as_deref().filter(|id| !id.is_empty()) else {
            let res = ProjectRepoResolution::Unlinked(UnlinkedReason::NoProject);
            record_outcome(&res);
            return Ok((Some(item), res));
        };
        let res = self.resolve_project_repo(ws, caller, project_id).await?;
        Ok((Some(item), res))
    }

    /// Resolves the enabled GitHub repository for `project_id` on a non-revoked connection without
    /// mutating `gh_repos` or `parties`, emitting `steve_github_repo_resolve_total` once.
    pub async fn resolve_project_repo(
        &self,
        ws: &str,
        caller: &str,
        project_id: &str,
    ) -> Result<ProjectRepoResolution, ResolveError> {
        match self
            .resolve_project_repo_inner(ws, caller, project_id)
            .await
        {
            Ok(res) => {
                record_outcome(&res);
                Ok(res)
            }
            Err(e) => {
                record_storage_error();
                Err(e)
            }
        }
    }

    async fn resolve_project_repo_inner(
        &self,
        ws: &str,
        caller: &str,
        project_id: &str,
    ) -> Result<ProjectRepoResolution, ResolveError> {
        struct Snapshot {
            project: Option<steve_store::projects::ProjectBrief>,
            direct: Option<RepoRow>,
            workspace_repos: Vec<RepoRow>,
            active_projects: HashMap<String, String>,
            active_conn_ids: HashSet<String>,
            visible_conn_ids: HashSet<String>,
        }

        let ws_own = ws.to_owned();
        let pid_own = project_id.to_owned();
        let caller_own = caller.to_owned();
        let snap = self.store().read(move |c| {
            let project = steve_store::projects::project(c, &ws_own, &pid_own)?;
            let direct = steve_store::github::repo_of_project(c, &ws_own, &pid_own)?;
            let workspace_repos = steve_store::github::repos(c, &ws_own)?;
            let active_projects: HashMap<String, String> =
                steve_store::projects::active_names(c, &ws_own)?
                    .into_iter()
                    .collect();
            let active_github_conns = steve_store::connections::Connections::new(c)
                .sources_in_workspace_for_adapters(&ws_own, &[github_app::ID, github_pat::ID])?;
            let is_member = !caller_own.is_empty()
                && !caller_own.starts_with("svc:")
                && Members::new(c).role(&ws_own, &caller_own)?.is_some();
            let viewer = if is_member {
                Viewer::bare(&ws_own, &caller_own)
            } else {
                Viewer::bare(&ws_own, "")
            };
            let mut active_conn_ids = HashSet::with_capacity(active_github_conns.len());
            let mut visible_conn_ids = HashSet::with_capacity(active_github_conns.len());
            for conn in &active_github_conns {
                active_conn_ids.insert(conn.id.clone());
                if connection_visible_readonly(c, &viewer, conn)? {
                    visible_conn_ids.insert(conn.id.clone());
                }
            }
            Ok::<_, StoreError>(Snapshot {
                project,
                direct,
                workspace_repos,
                active_projects,
                active_conn_ids,
                visible_conn_ids,
            })
        })?;

        let Some(project) = snap.project else {
            return Ok(ProjectRepoResolution::Unlinked(
                UnlinkedReason::ProjectNotFound {
                    project_id: project_id.to_owned(),
                },
            ));
        };
        if project.archived {
            return Ok(ProjectRepoResolution::Unlinked(
                UnlinkedReason::ProjectArchived {
                    project_id: project_id.to_owned(),
                    project_name: project.name,
                },
            ));
        }
        if project.kind != "git" {
            return Ok(ProjectRepoResolution::Unlinked(
                UnlinkedReason::NotGitProject {
                    project_id: project_id.to_owned(),
                    project_name: project.name,
                    kind: project.kind,
                },
            ));
        }
        if let Some(repo) = snap.direct {
            if !snap.active_conn_ids.contains(&repo.connection_id) {
                return Ok(ProjectRepoResolution::Unlinked(
                    UnlinkedReason::RepoConnectionRevoked {
                        project_id: project_id.to_owned(),
                        project_name: project.name,
                        repo_id: repo.id,
                        full_name: repo.full_name,
                    },
                ));
            }
            return if repo.enabled {
                Ok(ProjectRepoResolution::Direct(repo))
            } else {
                Ok(ProjectRepoResolution::Unlinked(
                    UnlinkedReason::RepoDisabled {
                        project_id: project_id.to_owned(),
                        project_name: project.name,
                        repo_id: repo.id,
                        full_name: repo.full_name,
                    },
                ))
            };
        }

        // GitNodes::origins already normalizes remote URLs to lowercase `owner/name`
        // (`github_repo(&url)`), returning `None` for non-GitHub remotes or offline nodes.
        let origin_full = match self.git_nodes() {
            Some(nodes) => nodes
                .origins(&[project_id.to_owned()])
                .await
                .and_then(|mut found| found.pop())
                .flatten(),
            None => None,
        };

        let Some(full_name) = origin_full else {
            return Ok(ProjectRepoResolution::Unlinked(
                if snap.active_conn_ids.is_empty() {
                    UnlinkedReason::NoGitHubConnection {
                        project_id: project_id.to_owned(),
                        project_name: project.name,
                        detected_origin: None,
                    }
                } else {
                    UnlinkedReason::OriginUnavailable {
                        project_id: project_id.to_owned(),
                        project_name: project.name,
                    }
                },
            ));
        };

        let suggested = snap
            .workspace_repos
            .iter()
            .filter(|r| {
                r.enabled
                    && snap.active_conn_ids.contains(&r.connection_id)
                    && snap.visible_conn_ids.contains(&r.connection_id)
                    && r.full_name.eq_ignore_ascii_case(&full_name)
                    && r.project_id
                        .as_deref()
                        .is_none_or(|pid| !snap.active_projects.contains_key(pid))
            })
            .min_by_key(|r| r.project_id.is_some());

        if let Some(candidate) = suggested {
            return Ok(ProjectRepoResolution::Unlinked(
                UnlinkedReason::RepoSuggested {
                    project_id: project_id.to_owned(),
                    project_name: project.name,
                    repo_id: candidate.id.clone(),
                    full_name: candidate.full_name.clone(),
                },
            ));
        }

        if let Some((repo, other_pid, other_name)) = snap.workspace_repos.iter().find_map(|r| {
            if !snap.active_conn_ids.contains(&r.connection_id)
                || !snap.visible_conn_ids.contains(&r.connection_id)
                || !r.full_name.eq_ignore_ascii_case(&full_name)
            {
                return None;
            }
            let pid = r.project_id.as_deref()?;
            if pid == project_id {
                return None;
            }
            snap.active_projects
                .get(pid)
                .map(|name| (r, pid.to_owned(), name.clone()))
        }) {
            return Ok(ProjectRepoResolution::Unlinked(
                UnlinkedReason::RepoBoundElsewhere {
                    project_id: project_id.to_owned(),
                    project_name: project.name,
                    repo_id: repo.id.clone(),
                    full_name: repo.full_name.clone(),
                    other_project_id: other_pid,
                    other_project_name: other_name,
                },
            ));
        }

        if let Some(disabled) = snap.workspace_repos.iter().find(|r| {
            !r.enabled
                && snap.active_conn_ids.contains(&r.connection_id)
                && snap.visible_conn_ids.contains(&r.connection_id)
                && r.full_name.eq_ignore_ascii_case(&full_name)
                && r.project_id
                    .as_deref()
                    .is_none_or(|pid| !snap.active_projects.contains_key(pid))
        }) {
            return Ok(ProjectRepoResolution::Unlinked(
                UnlinkedReason::RepoDisabled {
                    project_id: project_id.to_owned(),
                    project_name: project.name,
                    repo_id: disabled.id.clone(),
                    full_name: disabled.full_name.clone(),
                },
            ));
        }

        if snap.active_conn_ids.is_empty() {
            return Ok(ProjectRepoResolution::Unlinked(
                UnlinkedReason::NoGitHubConnection {
                    project_id: project_id.to_owned(),
                    project_name: project.name,
                    detected_origin: Some(full_name),
                },
            ));
        }

        let has_hidden_repo = snap.workspace_repos.iter().any(|r| {
            snap.active_conn_ids.contains(&r.connection_id)
                && !snap.visible_conn_ids.contains(&r.connection_id)
                && r.full_name.eq_ignore_ascii_case(&full_name)
        });

        if snap.visible_conn_ids.is_empty() || has_hidden_repo {
            Ok(ProjectRepoResolution::Unlinked(
                UnlinkedReason::RepoNotAccessible {
                    project_id: project_id.to_owned(),
                    project_name: project.name,
                    full_name,
                },
            ))
        } else {
            Ok(ProjectRepoResolution::Unlinked(
                UnlinkedReason::RepoNotLinkedVisible {
                    project_id: project_id.to_owned(),
                    project_name: project.name,
                    full_name,
                },
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::error::Error as _;
    use std::sync::{Arc, Mutex};

    use super::*;

    #[derive(Default)]
    struct CounterStore(Mutex<BTreeMap<(String, Vec<(String, String)>), u64>>);

    struct TestCounter {
        key: (String, Vec<(String, String)>),
        store: Arc<CounterStore>,
    }

    impl metrics::CounterFn for TestCounter {
        fn increment(&self, value: u64) {
            let mut map = self.store.0.lock().unwrap_or_else(|e| e.into_inner());
            *map.entry(self.key.clone()).or_insert(0) += value;
        }

        fn absolute(&self, value: u64) {
            let mut map = self.store.0.lock().unwrap_or_else(|e| e.into_inner());
            map.entry(self.key.clone())
                .and_modify(|v| *v = (*v).max(value))
                .or_insert(value);
        }
    }

    struct TestRecorder(Arc<CounterStore>);

    impl metrics::Recorder for TestRecorder {
        fn describe_counter(
            &self,
            _key: metrics::KeyName,
            _unit: Option<metrics::Unit>,
            _description: metrics::SharedString,
        ) {
        }
        fn describe_gauge(
            &self,
            _key: metrics::KeyName,
            _unit: Option<metrics::Unit>,
            _description: metrics::SharedString,
        ) {
        }
        fn describe_histogram(
            &self,
            _key: metrics::KeyName,
            _unit: Option<metrics::Unit>,
            _description: metrics::SharedString,
        ) {
        }
        fn register_counter(
            &self,
            key: &metrics::Key,
            _metadata: &metrics::Metadata<'_>,
        ) -> metrics::Counter {
            let labels = key
                .labels()
                .map(|l| (l.key().to_string(), l.value().to_string()))
                .collect();
            metrics::Counter::from_arc(Arc::new(TestCounter {
                key: (key.name().to_string(), labels),
                store: self.0.clone(),
            }))
        }
        fn register_gauge(
            &self,
            _key: &metrics::Key,
            _metadata: &metrics::Metadata<'_>,
        ) -> metrics::Gauge {
            metrics::Gauge::noop()
        }
        fn register_histogram(
            &self,
            _key: &metrics::Key,
            _metadata: &metrics::Metadata<'_>,
        ) -> metrics::Histogram {
            metrics::Histogram::noop()
        }
    }

    #[test]
    fn resolve_error_hides_raw_sqlite_details_while_preserving_source() {
        let err = ResolveError::Storage(StoreError::Storage(
            "SQLite error: no such table: gh_repos".into(),
        ));
        let display = err.to_string().to_lowercase();
        assert!(!display.contains("sqlite"), "{display}");
        assert!(!display.contains("no such table"), "{display}");
        assert!(!display.contains("gh_repos"), "{display}");
        assert!(
            err.source()
                .is_some_and(|s| s.to_string().contains("no such table: gh_repos"))
        );
    }

    #[test]
    fn record_outcome_and_storage_error_emit_resolve_counter() {
        let store = Arc::new(CounterStore::default());
        let recorder = TestRecorder(store.clone());
        metrics::with_local_recorder(&recorder, || {
            record_outcome(&ProjectRepoResolution::Unlinked(
                UnlinkedReason::RepoSuggested {
                    project_id: "prj_1".into(),
                    project_name: "demo".into(),
                    repo_id: "ghr_1".into(),
                    full_name: "acme/demo".into(),
                },
            ));
            record_outcome(&ProjectRepoResolution::Unlinked(
                UnlinkedReason::RepoConnectionRevoked {
                    project_id: "prj_1".into(),
                    project_name: "demo".into(),
                    repo_id: "ghr_1".into(),
                    full_name: "acme/demo".into(),
                },
            ));
            record_storage_error();
        });
        let map = store.0.lock().unwrap();
        assert_eq!(
            map.get(&(
                "steve_github_repo_resolve_total".into(),
                vec![("outcome".into(), "repo_suggested".into())]
            )),
            Some(&1)
        );
        assert_eq!(
            map.get(&(
                "steve_github_repo_resolve_total".into(),
                vec![("outcome".into(), "repo_connection_revoked".into())]
            )),
            Some(&1)
        );
        assert_eq!(
            map.get(&(
                "steve_github_repo_resolve_total".into(),
                vec![("outcome".into(), "storage_error".into())]
            )),
            Some(&1)
        );
    }
}
