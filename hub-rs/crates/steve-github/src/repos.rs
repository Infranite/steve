//! Linked repositories: what a connection can see, linking a repo (with a
//! repository hook for PATs, else polling), its settings, and the read endpoints the GitHub page uses
//! (`GET /github`, PRs, issues, deliveries). Routes are relative to `/api`, behind the `Caller` layer.

use std::collections::{HashMap, HashSet};

use axum::extract::{Path, Query};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Extension, Json, Router};
use rand::RngExt;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use steve_modules::vault::VaultResult;
use steve_modules::{ApiError, Body, Caller, Modules};
use steve_store::uid;
use zeroize::Zeroizing;

use crate::GitHub;
use crate::adapters::{github_app, github_pat};
use crate::api::GhError;
use crate::hooks::HOOK_SECRET_FIELD;
use crate::sync::latest_checks;
use steve_store::github::CheckRow;
use steve_store::github::PrRow;
use steve_store::github::RepoRow;

/// How long the list of repos a connection can see is reused.
const AVAILABLE_TTL_MS: i64 = 5 * 60_000;
/// GitHub REST path for listing repositories accessible to a PAT, including organization
/// repositories where the token owner is a member.
const PAT_REPOS_PATH: &str = "/user/repos?affiliation=owner,collaborator,organization_member";

/// Events of a PAT repository hook: the App's list, plus `status` for legacy CI. (The
/// installation events an App also gets have no repository-hook counterpart.)
pub const REPO_HOOK_EVENTS: [&str; 9] = [
    "pull_request",
    "pull_request_review",
    "pull_request_review_comment",
    "check_suite",
    "check_run",
    "workflow_run",
    "issues",
    "issue_comment",
    "status",
];

/// The repo settings, with defaults.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Settings {
    /// `squash|merge|rebase`.
    pub merge_method: String,
    pub delete_branch: bool,
    /// `supplement|signal`.
    pub ci_fail: String,
    pub pr_review: bool,
    /// `all|unlinked|external`.
    pub pr_review_scope: String,
    pub issue_triage: bool,
    pub auto_review_merge: bool,
    pub reviewer_bot_id: Option<String>,
    /// Optional owner-declared required/gate check names (unioned with GitHub branch rulesets /
    /// branch protection when filtering CI failure proposals).
    pub required_checks: Vec<String>,
}

const ENUMS: [(&str, &[&str]); 3] = [
    ("merge_method", &["squash", "merge", "rebase"]),
    ("ci_fail", &["supplement", "signal"]),
    ("pr_review_scope", &["all", "unlinked", "external"]),
];
const BOOLS: [&str; 4] = [
    "delete_branch",
    "pr_review",
    "issue_triage",
    "auto_review_merge",
];
const REQUIRED_CHECKS_KEY: &str = "required_checks";
const REVIEWER_BOT_ID_KEY: &str = "reviewer_bot_id";

fn parse_required_checks(v: &Value) -> Option<Vec<String>> {
    let arr = v.as_array()?;
    if arr.len() > crate::ci_triage::REQUIRED_CHECKS_MAX_COUNT {
        return None;
    }
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let name = item.as_str()?.trim();
        if name.is_empty() || name.chars().count() > crate::ci_triage::REQUIRED_CHECK_NAME_MAX_CHARS
        {
            return None;
        }
        if !out.iter().any(|x: &String| x.eq_ignore_ascii_case(name)) {
            out.push(name.to_owned());
        }
    }
    Some(out)
}

impl Settings {
    /// From `gh_repos.settings`; missing or odd values take the default.
    pub fn of(v: &Value) -> Self {
        let e = |k: &str, d: &str| {
            let allowed = ENUMS
                .iter()
                .find(|(n, _)| *n == k)
                .map(|x| x.1)
                .unwrap_or(&[]);
            v[k].as_str()
                .filter(|x| allowed.contains(x))
                .unwrap_or(d)
                .to_string()
        };
        let reviewer_bot_id = v[REVIEWER_BOT_ID_KEY]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        Self {
            merge_method: e("merge_method", "squash"),
            delete_branch: v["delete_branch"].as_bool().unwrap_or(true),
            ci_fail: e("ci_fail", "supplement"),
            pr_review: v["pr_review"].as_bool().unwrap_or(false),
            pr_review_scope: e("pr_review_scope", "all"),
            issue_triage: v["issue_triage"].as_bool().unwrap_or(false),
            auto_review_merge: v["auto_review_merge"].as_bool().unwrap_or(false),
            reviewer_bot_id,
            required_checks: parse_required_checks(&v[REQUIRED_CHECKS_KEY]).unwrap_or_default(),
        }
    }

    pub fn to_json(&self) -> Value {
        json!({
            "merge_method": self.merge_method, "delete_branch": self.delete_branch,
            "ci_fail": self.ci_fail,
            "pr_review": self.pr_review, "pr_review_scope": self.pr_review_scope,
            "issue_triage": self.issue_triage,
            "auto_review_merge": self.auto_review_merge,
            "reviewer_bot_id": self.reviewer_bot_id,
            "required_checks": self.required_checks,
        })
    }

    /// Checks a patch key by key (`400 参数不对：settings.<key>`) and returns the merged settings.
    pub fn patched(current: &Value, patch: &Map<String, Value>) -> Result<Value, ApiError> {
        let mut bad = Vec::new();
        let mut out = Self::of(current).to_json();
        for (k, v) in patch {
            if k == REQUIRED_CHECKS_KEY {
                if let Some(list) = parse_required_checks(v) {
                    out[k] = json!(list);
                } else {
                    bad.push(format!("settings.{k}"));
                }
                continue;
            }
            if k == REVIEWER_BOT_ID_KEY {
                if v.is_null() {
                    out[k] = Value::Null;
                } else if let Some(s) = v.as_str() {
                    let trimmed = s.trim();
                    out[k] = if trimmed.is_empty() {
                        Value::Null
                    } else {
                        json!(trimmed)
                    };
                } else {
                    bad.push(format!("settings.{k}"));
                }
                continue;
            }
            let ok = match ENUMS.iter().find(|(n, _)| n == k) {
                Some((_, allowed)) => v.as_str().is_some_and(|s| allowed.contains(&s)),
                None => BOOLS.contains(&k.as_str()) && v.is_boolean(),
            };
            if ok {
                out[k] = v.clone();
            } else {
                bad.push(format!("settings.{k}"));
            }
        }
        if bad.is_empty() {
            Ok(out)
        } else {
            Err(ApiError::Invalid(bad))
        }
    }
}

/// A repo a connection can see.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Available {
    pub gh_id: i64,
    pub owner: String,
    pub name: String,
    pub full_name: String,
    pub private: bool,
    pub default_branch: String,
}

fn available_of(v: &Value) -> Option<Available> {
    let full = v["full_name"].as_str()?;
    let (owner, name) = full.split_once('/')?;
    Some(Available {
        gh_id: v["id"].as_i64()?,
        owner: owner.into(),
        name: name.into(),
        full_name: full.into(),
        private: v["private"].as_bool().unwrap_or(false),
        default_branch: v["default_branch"].as_str().unwrap_or("main").into(),
    })
}

static AVAILABLE_SPACE: steve_runtime::cache::CacheSpace<String, Vec<Available>> =
    steve_runtime::cache::CacheSpace {
        name: "github-repositories",
        ttl: std::time::Duration::from_millis(AVAILABLE_TTL_MS as u64),
        stale_for: std::time::Duration::ZERO,
        share_pct: 10,
        tags: |id| {
            vec![
                steve_runtime::cache::Tag::of("connection", id),
                steve_runtime::cache::Tag::of("github-list", id),
            ]
        },
        weigh: |v| {
            v.iter()
                .map(|r| {
                    r.owner.len() + r.name.len() + r.full_name.len() + r.default_branch.len() + 128
                })
                .sum::<usize>()
                .min(u32::MAX as usize) as u32
        },
    };
pub(crate) type AvailableCache = steve_runtime::cache::Cached<String, Vec<Available>>;
pub(crate) fn available_cache(caches: &steve_runtime::cache::Caches) -> AvailableCache {
    caches.space(&AVAILABLE_SPACE)
}
pub(crate) const AVAILABLE_SPEC: (&str, u8) = (AVAILABLE_SPACE.name, AVAILABLE_SPACE.share_pct);

/// `owner/name` of a GitHub remote URL (https, `git@github.com:`, `ssh://`), lowercased.
pub fn parse_remote(url: &str) -> Option<String> {
    steve_node_api::github_repo(url)
}

fn gh_err(e: GhError) -> ApiError {
    match e {
        GhError::Status { status: 404, .. } => ApiError::not_found("仓库"),
        e => ApiError::rule(e.to_string()),
    }
}

/// A check row as the web shows it: `ok|fail|pending|skipped`.
pub fn check_state(c: &CheckRow) -> &'static str {
    if c.status != "completed" {
        return "pending";
    }
    match crate::sync::CheckConclusion::parse(c.conclusion.as_deref()) {
        Some(crate::sync::CheckConclusion::Success) => "ok",
        Some(conclusion) if conclusion.is_failure() => "fail",
        Some(_) => "skipped",
        None => "pending",
    }
}

/// `Pr`.
pub fn pr_out(
    c: &mut impl steve_store::Read,
    repo: &RepoRow,
    p: &PrRow,
) -> steve_store::Result<Value> {
    let rows = steve_store::github::checks_for_sha(c, &repo.id, &p.head_sha)?;
    let pipeline = steve_store::change_requests::ChangeRequests(c)
        .get(&p.workspace_id, &p.id)?
        .map(|s| s.to_pipeline_view(steve_flow::change_request::MAX_REWORK_ROUNDS));
    let checks: Vec<Value> = latest_checks(&rows)
        .into_iter()
        .map(|k| json!({"name": k.name, "state": check_state(k), "url": k.url, "job_id": k.job_id}))
        .collect();
    let item = match &p.item_id {
        Some(id) => steve_store::item_repo::item_brief(c, &p.workspace_id, id)?
            .map(|(title, status)| json!({"id": id, "title": title, "status": status})),
        None => None,
    };
    Ok(json!({
        "id": p.id, "repo": repo.full_name, "number": p.number, "title": p.title, "url": p.url,
        "state": p.state, "draft": p.draft, "head_ref": p.head_ref, "head_sha": p.head_sha,
        "checks_state": p.checks_state, "checks": checks, "review_state": p.review_state,
        "mergeable": p.mergeable, "item": item, "link_source": p.link_source,
        "opened_by": p.opened_by, "updated": p.updated,
        "pipeline": pipeline,
    }))
}

/// Connection summary inside a linked repository response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RepoConnectionOut {
    pub id: String,
    pub kind: &'static str,
    pub account: String,
}

/// Project summary inside a linked repository response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RepoProjectOut {
    pub id: String,
    pub name: String,
}

/// Typed `Repo` view returned by `GET /github`, `POST /github/repos`, `GET /github/repos/:id`, and `PATCH /github/repos/:id`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RepoOut {
    pub id: String,
    pub full_name: String,
    pub private: bool,
    pub default_branch: String,
    pub connection: RepoConnectionOut,
    pub project: Option<RepoProjectOut>,
    pub ingest: String,
    pub healthy: bool,
    pub problem: Option<String>,
    pub last_delivery: Option<i64>,
    pub settings: Settings,
    pub open_prs: i64,
    pub open_issues: i64,
    pub enabled: bool,
    pub revision: i64,
}

/// Registered GitHub App view inside `GET /github`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct OverviewApp {
    pub app_id: i64,
    pub slug: String,
    pub owner: String,
    pub html_url: String,
    pub private: bool,
    pub installed: bool,
    pub connection_id: Option<String>,
    pub installed_account: Option<String>,
    pub account_type: Option<String>,
}

/// Connection view inside `GET /github`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct OverviewConnection {
    pub id: String,
    pub kind: &'static str,
    pub account: String,
    pub status: String,
    pub app_id: Option<i64>,
    pub target: Option<String>,
    pub target_type: Option<String>,
}

/// Repository link suggestion inside `GET /github`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct OverviewSuggestion {
    pub project_id: String,
    pub full_name: String,
    pub gh_id: i64,
    pub connection_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repo_id: Option<String>,
}

/// Typed response for `GET /github`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct OverviewResponse {
    pub apps: Vec<OverviewApp>,
    pub connections: Vec<OverviewConnection>,
    pub repos: Vec<RepoOut>,
    pub suggestions: Vec<OverviewSuggestion>,
}

/// `Repo`.
pub fn repo_out(c: &mut impl steve_store::Read, r: &RepoRow) -> steve_store::Result<RepoOut> {
    let (adapter, account, status) =
        steve_store::connections::connection_label(c, &r.connection_id)?.unwrap_or_default();
    let project = match &r.project_id {
        Some(p) => steve_store::projects::project(c, &r.workspace_id, p)?.map(|x| RepoProjectOut {
            id: p.clone(),
            name: x.name,
        }),
        None => None,
    };
    let (open_prs, open_issues) = steve_store::github::open_counts(c, &r.id)?;
    let lost = r.poll_state["lost_access"].as_bool() == Some(true);
    Ok(RepoOut {
        id: r.id.clone(),
        full_name: r.full_name.clone(),
        private: r.private,
        default_branch: r.default_branch.clone(),
        connection: RepoConnectionOut {
            id: r.connection_id.clone(),
            kind: if adapter == github_app::ID {
                "app"
            } else {
                "pat"
            },
            account,
        },
        project,
        ingest: r.ingest.clone(),
        healthy: r.enabled && status == "ok",
        problem: lost.then(|| steve_i18n::t!("github.repo.lost_access")),
        last_delivery: r.last_delivery,
        settings: Settings::of(&r.settings),
        open_prs,
        open_issues,
        enabled: r.enabled,
        revision: r.revision,
    })
}

impl GitHub {
    /// A GitHub connection the caller may use (`404 没有这个连接` otherwise): `(adapter, account)`.
    fn own_connection(&self, who: &Caller, id: &str) -> VaultResult<String> {
        let c = self.connections().get(who, id)?;
        if c.adapter != github_app::ID && c.adapter != github_pat::ID {
            return Err(ApiError::not_found("连接").into());
        }
        Ok(c.adapter)
    }

    /// A repo of the caller's workspace (`404 没有这个仓库`).
    pub fn own_repo(&self, ws: &str, id: &str) -> VaultResult<RepoRow> {
        Ok(self
            .store()
            .read(|c| steve_store::github::repo_get(c, id).map_err(ApiError::from))?
            .filter(|r| r.workspace_id == ws)
            .ok_or_else(|| ApiError::not_found("仓库"))?)
    }

    pub(crate) fn forget_available(&self, connection: &str) {
        self.0
            .caches
            .invalidate(&[steve_runtime::cache::Tag::of("github-list", connection)]);
    }

    /// The repos a connection can see (cached 5 minutes unless `fresh`). App:
    /// `GET /installation/repositories`; PAT: `GET /user/repos?affiliation=owner,collaborator,organization_member`.
    pub async fn available(
        &self,
        ws: &str,
        connection: &str,
        fresh: bool,
    ) -> VaultResult<Vec<Available>> {
        let key = connection.to_owned();
        if fresh {
            self.0
                .caches
                .invalidate(&[steve_runtime::cache::Tag::of("github-list", &key)]);
        }
        let list = self
            .0
            .available
            .get_or_load(key, || async {
                let conn = self.conn(ws, connection)?;
                let list = if conn.cx().adapter() == github_app::ID {
                    conn.get_all("/installation/repositories", Some("repositories"))
                        .await
                } else {
                    conn.get_all(PAT_REPOS_PATH, None).await
                }
                .map_err(gh_err)?;
                Ok::<_, steve_modules::vault::VaultError>(
                    list.iter().filter_map(available_of).collect(),
                )
            })
            .await?;
        Ok(list.as_ref().clone())
    }

    /// `GET /github`.
    pub async fn overview(&self, who: &Caller) -> VaultResult<OverviewResponse> {
        let ws = who.ws.clone();
        let conns: Vec<_> = self
            .connections()
            .list(who)?
            .into_iter()
            .filter(|c| {
                c.status != "revoked"
                    && (c.adapter == github_app::ID || c.adapter == github_pat::ID)
            })
            .collect();
        let (apps, conns_out, repos, projects, active_projects) = self.store().read(|c| {
            let mut co = Vec::with_capacity(conns.len());
            for x in &conns {
                let account = steve_store::connections::connection_label(c, &x.id)?
                    .map(|l| l.1)
                    .unwrap_or_default();
                let cfg = steve_store::connections::config(c, &x.id)?.unwrap_or(Value::Null);
                let app_id = if x.adapter == github_app::ID {
                    cfg["app_id"].as_i64()
                } else {
                    None
                };
                let target = cfg["account_login"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .map(String::from);
                let target_type = cfg["account_type"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .map(String::from);
                co.push(OverviewConnection {
                    id: x.id.clone(),
                    kind: if x.adapter == github_app::ID {
                        "app"
                    } else {
                        "pat"
                    },
                    account,
                    status: x.status.clone(),
                    app_id,
                    target,
                    target_type,
                });
            }
            let apps: Vec<OverviewApp> = steve_store::github::apps(c, &ws)?
                .into_iter()
                .map(|a| {
                    let cm = co
                        .iter()
                        .find(|m| m.app_id == Some(a.app_id) && m.status != "revoked");
                    let installed = cm.is_some();
                    let connection_id = cm.map(|m| m.id.clone());
                    let installed_account = cm.and_then(|m| m.target.clone());
                    let account_type = cm.and_then(|m| m.target_type.clone()).or_else(|| {
                        (!a.owner.is_empty()
                            && steve_store::accounts::is_user_handle(c, &ws, &a.owner)
                                .unwrap_or(false))
                        .then(|| "User".to_string())
                    });
                    // Steve manifests create private Apps (`"public": false`); an installed target
                    // differing from the App's owner is only possible if made public on GitHub.
                    let private = !installed_account.as_deref().is_some_and(|inst| {
                        !a.owner.is_empty() && !inst.eq_ignore_ascii_case(&a.owner)
                    });
                    OverviewApp {
                        app_id: a.app_id,
                        slug: a.slug,
                        owner: a.owner,
                        html_url: a.html_url,
                        private,
                        installed,
                        connection_id,
                        installed_account,
                        account_type,
                    }
                })
                .collect();
            let rows = steve_store::github::repos(c, &ws)?;
            let mut repos = Vec::with_capacity(rows.len());
            for r in &rows {
                repos.push(repo_out(c, r)?);
            }
            let projects: Vec<(String, String)> = steve_store::projects::git_projects(c, &ws)?
                .into_iter()
                .filter(|(id, _, _)| !rows.iter().any(|r| r.project_id.as_deref() == Some(id)))
                .map(|(id, _, path)| (id, path))
                .collect();
            let active_projects: HashSet<String> = steve_store::projects::active_names(c, &ws)?
                .into_iter()
                .map(|(id, _)| id)
                .collect();
            Ok::<_, ApiError>((apps, co, (rows, repos), projects, active_projects))
        })?;
        let (rows, repos) = repos;
        let mut suggestions: Vec<OverviewSuggestion> = Vec::new();
        if !projects.is_empty() {
            let ids: Vec<String> = projects.iter().map(|(id, _)| id.clone()).collect();
            let on_nodes = match self.git_nodes() {
                Some(n) => n.origins(&ids).await,
                None => None,
            };
            let remotes: Vec<(String, String)> = match on_nodes {
                Some(found) => ids
                    .into_iter()
                    .zip(found)
                    .filter_map(|(id, r)| r.map(|r| (id, r)))
                    .collect(),
                None => Vec::new(),
            };
            if !remotes.is_empty() {
                let mut ordered_conns: Vec<_> = conns
                    .iter()
                    .enumerate()
                    .filter(|(_, c)| c.status != "revoked" && c.status != "paused")
                    .collect();
                ordered_conns
                    .sort_by_key(|(idx, c)| (c.adapter != github_app::ID, c.status != "ok", *idx));
                let active_conn_ids: HashSet<&str> =
                    ordered_conns.iter().map(|(_, c)| c.id.as_str()).collect();
                let mut seen_projects: HashSet<String> = HashSet::new();
                let mut seen_gh_ids: HashSet<i64> = HashSet::new();
                let mut seen_origins: HashSet<String> = HashSet::new();
                for (project, full) in &remotes {
                    let norm = full.to_ascii_lowercase();
                    if seen_projects.contains(project) || seen_origins.contains(&norm) {
                        continue;
                    }
                    if let Some(r) = rows.iter().find(|r| {
                        r.enabled
                            && active_conn_ids.contains(r.connection_id.as_str())
                            && r.full_name.eq_ignore_ascii_case(full)
                            && r.project_id
                                .as_deref()
                                .is_none_or(|pid| !active_projects.contains(pid))
                            && !seen_gh_ids.contains(&r.gh_id)
                    }) {
                        seen_projects.insert(project.clone());
                        seen_gh_ids.insert(r.gh_id);
                        seen_origins.insert(norm);
                        suggestions.push(OverviewSuggestion {
                            project_id: project.clone(),
                            full_name: r.full_name.clone(),
                            gh_id: r.gh_id,
                            connection_id: r.connection_id.clone(),
                            repo_id: Some(r.id.clone()),
                        });
                    }
                }
                for (_, c) in ordered_conns {
                    let Ok(list) = self.available(&ws, &c.id, false).await else {
                        continue;
                    };
                    for (project, full) in &remotes {
                        let norm = full.to_ascii_lowercase();
                        if seen_projects.contains(project) || seen_origins.contains(&norm) {
                            continue;
                        }
                        if let Some(a) = list.iter().find(|a| {
                            a.full_name.eq_ignore_ascii_case(full)
                                && !rows.iter().any(|r| r.gh_id == a.gh_id)
                                && !seen_gh_ids.contains(&a.gh_id)
                        }) {
                            seen_projects.insert(project.clone());
                            seen_gh_ids.insert(a.gh_id);
                            seen_origins.insert(norm);
                            suggestions.push(OverviewSuggestion {
                                project_id: project.clone(),
                                full_name: a.full_name.clone(),
                                gh_id: a.gh_id,
                                connection_id: c.id.clone(),
                                repo_id: None,
                            });
                        }
                    }
                }
            }
        }
        Ok(OverviewResponse {
            apps,
            connections: conns_out,
            repos,
            suggestions,
        })
    }

    /// `GET /github/available?connection=`.
    pub async fn available_out(&self, who: &Caller, connection: &str) -> VaultResult<Value> {
        self.own_connection(who, connection)?;
        let list = self.available(&who.ws, connection, false).await?;
        let linked: Vec<i64> = self
            .store()
            .read(|c| steve_store::github::repos(c, &who.ws).map_err(ApiError::from))?
            .iter()
            .map(|r| r.gh_id)
            .collect();
        Ok(Value::Array(
            list.iter()
                .map(|a| {
                    json!({"gh_id": a.gh_id, "full_name": a.full_name, "private": a.private,
                           "linked": linked.contains(&a.gh_id)})
                })
                .collect(),
        ))
    }

    /// `POST /github/repos`. PAT: a repository hook if the token may create one, else polling.
    pub async fn link_repo(
        &self,
        who: &Caller,
        connection: &str,
        gh_id: i64,
        project: Option<&str>,
    ) -> VaultResult<RepoOut> {
        let adapter = self.own_connection(who, connection)?;
        let ws = who.ws.clone();
        self.validate_repo_link(&ws, gh_id, project)?;
        let a = self.available_repo_for_link(&ws, connection, gh_id).await?;
        let now = self.now();
        let mut row = RepoRow {
            id: uid("ghr"),
            workspace_id: ws.clone(),
            connection_id: connection.into(),
            gh_id,
            owner: a.owner.clone(),
            name: a.name.clone(),
            full_name: a.full_name.clone(),
            default_branch: a.default_branch.clone(),
            private: a.private,
            project_id: project.map(String::from),
            ingest: "app".into(),
            hook_id: None,
            last_delivery: None,
            poll_state: json!({}),
            settings: json!({}),
            enabled: true,
            revision: 1,
            created: now,
            updated: now,
        };
        let mut hook_item = None;
        if adapter == github_pat::ID {
            hook_item = self
                .attach_pat_hook(&ws, &who.me, connection, &a, &mut row)
                .await;
        }
        let res = self.persist_repo_link(who, &row, project);
        if res.is_err() {
            // Lost a race: undo the hook.
            self.remove_hook(&ws, &who.me, &row, hook_item.as_deref())
                .await;
        }
        let out = res?;
        self.announce_repo_link(who, &row);
        Ok(out)
    }

    /// Validate before any remote work; persistence repeats the check to close the race.
    fn validate_repo_link(&self, ws: &str, gh_id: i64, project: Option<&str>) -> VaultResult<()> {
        self.store().read(|c| {
            if let Some(p) = project {
                check_project(c, &ws, p, None)?;
            }
            if steve_store::github::repo_by_gh(c, &ws, gh_id)
                .map_err(ApiError::from)?
                .is_some()
            {
                return Err(
                    ApiError::conflict(steve_i18n::t!("github.repo.already_linked")).into(),
                );
            }
            Ok::<_, steve_modules::vault::VaultError>(())
        })
    }

    /// Refresh a cached miss once before declaring the GitHub repository unavailable.
    async fn available_repo_for_link(
        &self,
        ws: &str,
        connection: &str,
        gh_id: i64,
    ) -> VaultResult<Available> {
        let mut a = self
            .available(&ws, connection, false)
            .await?
            .into_iter()
            .find(|a| a.gh_id == gh_id);
        if a.is_none() {
            a = self
                .available(&ws, connection, true)
                .await?
                .into_iter()
                .find(|a| a.gh_id == gh_id);
        }
        Ok(a.ok_or_else(|| ApiError::not_found("仓库"))?)
    }

    /// Try the PAT hook and retain its secret identity for cleanup if persistence later fails.
    async fn attach_pat_hook(
        &self,
        ws: &str,
        me: &str,
        connection: &str,
        a: &Available,
        row: &mut RepoRow,
    ) -> Option<String> {
        match self.create_hook(ws, me, connection, a).await {
            Ok((hook, item)) => {
                row.ingest = "repo_hook".into();
                row.hook_id = Some(hook);
                row.poll_state = json!({"hook_item": item});
                Some(item)
            }
            Err(e) => {
                tracing::info!(repo = %a.full_name, error = %e, "no repository hook, polling");
                row.ingest = "poll".into();
                None
            }
        }
    }

    /// Commit the row, audit and response atomically after repeating project/repo validation.
    fn persist_repo_link(
        &self,
        who: &Caller,
        row: &RepoRow,
        project: Option<&str>,
    ) -> VaultResult<RepoOut> {
        let ws = &row.workspace_id;
        let gh_id = row.gh_id;
        let connection = &row.connection_id;
        self.store().write(|tx| {
            if let Some(p) = project {
                check_project(tx, &ws, p, None)?;
            }
            if steve_store::github::repo_by_gh(tx, &ws, gh_id).map_err(ApiError::from)?.is_some() {
                return Err(ApiError::conflict(steve_i18n::t!("github.repo.already_linked")).into());
            }
            steve_store::github::insert_repo(tx, row).map_err(ApiError::from)?;
            tx.audit(
                &ws,
                &who.me,
                "github.repo_link",
                &row.id,
                &json!({"full_name": row.full_name, "connection": connection, "project": project, "ingest": row.ingest}),
            )
            .map_err(ApiError::from)?;
            crate::events::emit_config(tx, ws, &row.id);
            Ok::<_, steve_modules::vault::VaultError>(repo_out(tx, row).map_err(ApiError::from)?)
        })
    }

    /// Publish the committed repository, then install the workspace's first-repo templates.
    fn announce_repo_link(&self, who: &Caller, row: &RepoRow) {
        let ws = &row.workspace_id;
        // The first repo of the workspace brings the “PR 检查失败” flow.
        match self.install_template(&ws, &who.me) {
            Ok(Some(f)) => tracing::info!(flow = %f, "github flow template installed"),
            Ok(None) => {}
            Err(e) => tracing::warn!(error = %e, "github flow template not installed"),
        }
        tracing::info!(repo = %row.full_name, ingest = %row.ingest, "github repo linked");
    }

    /// Creates the PAT repository hook and its secret item: `(hook id, vault item)`.
    async fn create_hook(
        &self,
        ws: &str,
        me: &str,
        connection: &str,
        a: &Available,
    ) -> Result<(i64, String), String> {
        // checked before the secret item exists, so a refusal leaves nothing behind
        let conn = self
            .conn_for_write(ws, connection)
            .map_err(|e| e.to_string())?;
        let bytes: [u8; 32] = rand::rng().random();
        let secret = Zeroizing::new(hex::encode(bytes));
        let (gh, w, m, title, s) = (
            self.clone(),
            ws.to_string(),
            me.to_string(),
            format!("GitHub Webhook {}", a.full_name),
            secret.clone(),
        );
        let item = tokio::task::spawn_blocking(move || {
            gh.connections().vault().create_credential(
                &w,
                &m,
                &title,
                None,
                vec![(HOOK_SECRET_FIELD.into(), s)],
            )
        })
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())?;
        let body = json!({
            "name": "web", "active": true, "events": REPO_HOOK_EVENTS,
            "config": {
                "url": format!("{}/hooks/{connection}", self.public_url()),
                "content_type": "json", "insecure_ssl": "0", "secret": secret.as_str(),
            },
        });
        match conn
            .post(&format!("/repos/{}/hooks", a.full_name), &body)
            .await
        {
            Ok(v) if v["id"].as_i64().is_some() => {
                self.remember_secret(&item, secret);
                Ok((v["id"].as_i64().unwrap_or_default(), item))
            }
            r => {
                self.destroy_item(ws, me, &item).await;
                Err(match r {
                    Err(e) => e.to_string(),
                    Ok(_) => "GitHub 没有给出 hook 编号".into(),
                })
            }
        }
    }

    async fn destroy_item(&self, ws: &str, me: &str, item: &str) {
        self.forget_secret(item);
        let (gh, ws, me, item) = (
            self.clone(),
            ws.to_string(),
            me.to_string(),
            item.to_string(),
        );
        let r = tokio::task::spawn_blocking(move || {
            gh.store()
                .write(|tx| gh.connections().vault().destroy_item(tx, &ws, &me, &item))
        })
        .await;
        if !matches!(r, Ok(Ok(_))) {
            tracing::error!("could not destroy a GitHub webhook secret item");
        }
    }

    /// Deletes a repo's hook on GitHub (best effort) and its secret.
    async fn remove_hook(&self, ws: &str, me: &str, r: &RepoRow, item: Option<&str>) {
        if let Some(h) = r.hook_id
            && let Ok(conn) = self.conn_for_write(ws, &r.connection_id)
        {
            match conn
                .delete(&format!("/repos/{}/hooks/{h}", r.full_name))
                .await
            {
                Ok(()) | Err(GhError::Status { status: 404, .. }) => {}
                Err(e) => {
                    tracing::warn!(repo = %r.full_name, error = %e, "github hook not deleted")
                }
            }
        }
        if let Some(i) = item {
            self.destroy_item(ws, me, i).await;
        }
    }

    /// `GET /github/repos/:id`: one `Repo`.
    pub fn repo_detail(&self, who: &Caller, id: &str) -> VaultResult<RepoOut> {
        let r = self.own_repo(&who.ws, id)?;
        Ok(self
            .store()
            .read(|c| repo_out(c, &r).map_err(ApiError::from))?)
    }

    /// `PATCH /github/repos/:id {project_id?, settings?, enabled?}`.
    pub fn patch_repo(&self, who: &Caller, id: &str, body: &Value) -> VaultResult<RepoOut> {
        let r = self.own_repo(&who.ws, id)?;
        self.own_connection(who, &r.connection_id)?;
        let p = RepoPatch::parse(body)?;
        let ws = who.ws.clone();
        let now = self.now();
        let (out, closed_notices) = self.store().write(|w| {
            let (repo, changed, closed_notices) = patch_repo_tx(w, &ws, &who.me, id, &p, now)?;
            if changed {
                crate::events::emit_config(w, &ws, id);
            }
            let out = repo_out(w, &repo).map_err(ApiError::from)?;
            Ok::<_, ApiError>((out, closed_notices))
        })?;
        crate::ci_triage::NoticeMetric::closed_infra(
            crate::ci_triage::InfraNoticeCloseReason::RepoDisabled,
            closed_notices,
        )
        .record();
        Ok(out)
    }

    /// `DELETE /github/repos/:id`: the PAT hook and its secret go too; PR and issue rows are
    /// deleted, items keep their artifacts and links.
    pub async fn unlink_repo(&self, who: &Caller, id: &str) -> VaultResult<Value> {
        let r = self.own_repo(&who.ws, id)?;
        let item = r.poll_state["hook_item"].as_str().map(String::from);
        self.remove_hook(&who.ws, &who.me, &r, item.as_deref())
            .await;
        let closed_notices = self.store().write(|tx| {
            let closed = crate::ci_triage::close_repo_infra_streak_notices(
                tx,
                &r.workspace_id,
                &r.id,
                crate::ci_triage::InfraNoticeCloseReason::RepoUnlinked,
                self.now(),
            )
            .map_err(ApiError::from)?;
            steve_store::github::delete_repo(tx, &r.id).map_err(ApiError::from)?;
            tx.audit(
                &who.ws,
                &who.me,
                "github.repo_unlink",
                &r.id,
                &json!({"full_name": r.full_name}),
            )
            .map_err(ApiError::from)?;
            crate::events::emit_config(tx, &who.ws, id);
            Ok::<_, ApiError>(closed)
        })?;
        crate::ci_triage::NoticeMetric::closed_infra(
            crate::ci_triage::InfraNoticeCloseReason::RepoUnlinked,
            closed_notices,
        )
        .record();
        Ok(json!({"ok": true}))
    }

    /// `GET /github/prs?repo=&state=open|all&item=`.
    pub fn prs_out(&self, who: &Caller, q: &ListQuery) -> VaultResult<Value> {
        if let Some(r) = &q.repo {
            self.own_repo(&who.ws, r)?;
        }
        let open_only = match q.state.as_deref() {
            None | Some("open") => true,
            Some("all") => false,
            Some(_) => return Err(ApiError::invalid("state").into()),
        };
        Ok(self.store().read(|c| {
            let mut out = Vec::new();
            let mut repos: HashMap<String, RepoRow> = HashMap::new();
            for p in steve_store::github::prs(
                c,
                &who.ws,
                q.repo.as_deref(),
                open_only,
                q.item.as_deref(),
            )? {
                if !repos.contains_key(&p.repo_id)
                    && let Some(r) = steve_store::github::repo_get(c, &p.repo_id)?
                {
                    repos.insert(r.id.clone(), r);
                }
                if let Some(r) = repos.get(&p.repo_id) {
                    out.push(pr_out(c, r, &p)?);
                }
            }
            Ok::<_, ApiError>(Value::Array(out))
        })?)
    }

    /// `GET /github/issues?repo=&state=`.
    pub fn issues_out(&self, who: &Caller, q: &ListQuery) -> VaultResult<Value> {
        if let Some(r) = &q.repo {
            self.own_repo(&who.ws, r)?;
        }
        let state = match q.state.as_deref() {
            None | Some("all") => None,
            Some(s @ ("open" | "closed")) => Some(s),
            Some(_) => return Err(ApiError::invalid("state").into()),
        };
        Ok(self.store().read(|c| {
            let mut out = Vec::new();
            for i in steve_store::github::issues(c, &who.ws, q.repo.as_deref(), state)? {
                let item = match &i.item_id {
                    Some(id) => steve_store::item_repo::item_brief(c, &who.ws, id)?
                        .map(|(t, s)| json!({"id": id, "title": t, "status": s})),
                    None => None,
                };
                out.push(json!({
                    "id": i.id, "repo_id": i.repo_id, "number": i.number, "title": i.title,
                    "state": i.state, "labels": i.labels, "url": i.url, "item": item,
                }));
            }
            Ok::<_, ApiError>(Value::Array(out))
        })?)
    }

    /// `GET /github/deliveries?repo=&limit=` (≤100, default 50).
    pub fn deliveries_out(&self, who: &Caller, q: &ListQuery) -> VaultResult<Value> {
        if let Some(r) = &q.repo {
            self.own_repo(&who.ws, r)?;
        }
        let limit = match q.limit.as_deref() {
            None => 50,
            Some(l) => l
                .parse::<i64>()
                .ok()
                .filter(|n| (1..=100).contains(n))
                .ok_or_else(|| ApiError::invalid("limit"))?,
        };
        Ok(self.store().read(|c| {
            let mut rows = Vec::new();
            for d in steve_store::github::deliveries(
                c,
                &who.ws,
                q.repo.as_deref(),
                limit,
                q.automation.as_deref() == Some("only"),
            )? {
                let trace = crate::automation::delivery_trace(c, &who.ws, &d)?;
                rows.push(
                    json!({"id": d.delivery_id, "received": d.received, "event": d.event,
                    "action": d.action, "status": d.status, "error": d.error, "repo_id": d.repo_id,
                    "automation": trace}),
                );
            }
            Ok::<_, ApiError>(Value::Array(rows))
        })?)
    }
}

/// The project may take this repo: it exists in `ws`, is not archived, and has no other repo
/// (`409 这个项目已经关联了 <repo>`). `except`: the repo being patched.
pub(crate) fn check_project(
    c: &mut impl steve_store::Read,
    ws: &str,
    project: &str,
    except: Option<&str>,
) -> Result<(), ApiError> {
    match steve_store::projects::project(c, ws, project)? {
        Some(p) if !p.archived => {}
        _ => return Err(ApiError::not_found("项目")),
    }
    if let Some(other) = steve_store::github::repo_of_project(c, ws, project)?
        && Some(other.id.as_str()) != except
    {
        return Err(ApiError::conflict(steve_i18n::t!(
            "github.repo.project_taken",
            repo = other.full_name
        )));
    }
    Ok(())
}

/// A checked `PATCH /github/repos/:id` body (also the `gh.repo.patch` operation's parameters).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RepoPatch {
    /// `Some(None)`: unlink the project.
    pub project_id: Option<Option<String>>,
    pub settings: Option<Map<String, Value>>,
    pub enabled: Option<bool>,
}

impl RepoPatch {
    /// `ignore`: keys allowed besides the three (an operation's `op`, `id`).
    pub fn parse_with(body: &Value, ignore: &[&str]) -> Result<Self, ApiError> {
        let Some(obj) = body.as_object() else {
            return Err(ApiError::invalid("body"));
        };
        let bad: Vec<String> = obj
            .keys()
            .filter(|k| {
                !["project_id", "settings", "enabled"].contains(&k.as_str())
                    && !ignore.contains(&k.as_str())
            })
            .cloned()
            .collect();
        if !bad.is_empty() {
            return Err(ApiError::Invalid(bad));
        }
        let project_id = match obj.get("project_id") {
            None => None,
            Some(Value::Null) => Some(None),
            Some(Value::String(s)) if !s.is_empty() && s.len() <= 100 => Some(Some(s.clone())),
            Some(_) => return Err(ApiError::invalid("project_id")),
        };
        let settings = match obj.get("settings") {
            None => None,
            Some(Value::Object(m)) => Some(m.clone()),
            Some(_) => return Err(ApiError::invalid("settings")),
        };
        let enabled = match obj.get("enabled") {
            None => None,
            Some(Value::Bool(b)) => Some(*b),
            Some(_) => return Err(ApiError::invalid("enabled")),
        };
        Ok(Self {
            project_id,
            settings,
            enabled,
        })
    }

    pub fn parse(body: &Value) -> Result<Self, ApiError> {
        Self::parse_with(body, &[])
    }

    fn keys(&self) -> Vec<&'static str> {
        let mut k = Vec::new();
        if self.project_id.is_some() {
            k.push("project_id");
        }
        if self.settings.is_some() {
            k.push("settings");
        }
        if self.enabled.is_some() {
            k.push("enabled");
        }
        k
    }
}

/// What a repo patch can change, for revisions and undo.
pub fn repo_snapshot(r: &RepoRow) -> Value {
    json!({"project_id": r.project_id, "settings": r.settings, "enabled": r.enabled})
}

/// Verifies inside an existing store handle that `connection_id` belongs to `ws`, is a GitHub
/// connection (`github_app` or `github_pat`), and is owned/visible to `actor`. Includes revoked
/// connections so owners can still unbind or disable their own repositories.
pub(crate) fn own_github_connection_in_tx(
    c: &mut impl steve_store::Read,
    ws: &str,
    actor: &str,
    connection_id: &str,
) -> Result<steve_store::connections::ConnectionSource, ApiError> {
    let conn = steve_store::connections::Connections::new(c)
        .source(ws, connection_id)?
        .filter(|c| c.adapter == github_app::ID || c.adapter == github_pat::ID)
        .ok_or_else(|| ApiError::not_found("连接"))?;
    let viewer = steve_store::base::Viewer::bare(ws, actor);
    if !crate::resolve::connection_visible_readonly(c, &viewer, &conn)? {
        return Err(ApiError::not_found("连接"));
    }
    Ok(conn)
}

/// Applies a patch inside `tx`: checks, revision + 1 and a `revisions` row when something changed,
/// audit `github.repo_patch`. Returns the row after and whether it changed. `404 没有这个仓库`.
pub fn patch_repo_tx(
    tx: &mut steve_store::W<'_>,
    ws: &str,
    actor: &str,
    id: &str,
    p: &RepoPatch,
    now: i64,
) -> Result<(RepoRow, bool, u64), ApiError> {
    let mut r = steve_store::github::repo_get(tx, id)?
        .filter(|r| r.workspace_id == ws)
        .ok_or_else(|| ApiError::not_found("仓库"))?;
    let conn = own_github_connection_in_tx(tx, ws, actor, &r.connection_id)?;
    let before = repo_snapshot(&r);
    if let Some(project) = &p.project_id {
        if let Some(project) = project {
            if conn.status == "revoked" {
                return Err(ApiError::conflict(steve_i18n::t!(
                    "github.repo.connection_revoked"
                )));
            }
            check_project(tx, ws, project, Some(&r.id))?;
        }
        r.project_id = project.clone();
    }
    if let Some(m) = &p.settings {
        let next_settings = Settings::patched(&r.settings, m)?;
        if let Some(bot_id) = next_settings[REVIEWER_BOT_ID_KEY]
            .as_str()
            .filter(|s| !s.is_empty())
            && !matches!(steve_store::BotRows(tx).local(ws, bot_id)?, Some((_, true)))
        {
            return Err(ApiError::Invalid(vec!["settings.reviewer_bot_id".into()]).into());
        }
        r.settings = next_settings;
    }
    let was_enabled = r.enabled;
    if let Some(e) = p.enabled {
        if e && conn.status == "revoked" {
            return Err(ApiError::conflict(steve_i18n::t!(
                "github.repo.connection_revoked"
            )));
        }
        r.enabled = e;
        if e && let Some(o) = r.poll_state.as_object_mut() {
            o.remove("lost_access");
        }
    }
    let after = repo_snapshot(&r);
    let changed = after != before;
    let mut closed_notices = 0u64;
    if changed {
        r.revision += 1;
        r.updated = now;
        if was_enabled && !r.enabled {
            crate::ci_triage::clear_default_branch_infra_streak(
                &mut r.poll_state,
                &r.default_branch,
            );
        }
        steve_store::github::update_repo(tx, &r)?;
        if was_enabled && !r.enabled {
            closed_notices = crate::ci_triage::close_repo_infra_streak_notices(
                tx,
                ws,
                &r.id,
                crate::ci_triage::InfraNoticeCloseReason::RepoDisabled,
                now,
            )?;
        }
        steve_store::audit_repo::revise(
            tx, ws, "gh_repo", &r.id, r.revision, &before, &after, actor,
        )?;
        tx.audit(
            ws,
            actor,
            "github.repo_patch",
            &r.id,
            &json!({"keys": p.keys()}),
        )?;
    }
    Ok((r, changed, closed_notices))
}

/// Query of the list endpoints.
#[derive(Debug, Default, Deserialize)]
pub struct ListQuery {
    pub repo: Option<String>,
    pub state: Option<String>,
    pub item: Option<String>,
    pub limit: Option<String>,
    pub automation: Option<String>,
}

#[derive(Deserialize)]
struct AvailableQuery {
    connection: Option<String>,
}

#[derive(Deserialize)]
struct LinkBody {
    connection_id: String,
    gh_id: i64,
    #[serde(default)]
    project_id: Option<String>,
}

/// The routes, relative to `/api`, behind the `Caller` layer.
pub fn routes(gh: GitHub) -> Router<Modules> {
    Router::new()
        .route("/github", get(overview))
        .route("/github/available", get(available))
        .route("/github/repos", post(link))
        .route(
            "/github/repos/{id}",
            get(detail).patch(patch).delete(unlink),
        )
        .route("/github/repos/{id}/sync", post(sync_now))
        .route("/github/prs", get(prs))
        .route("/github/prs/{id}/timeline", get(pr_timeline))
        .route("/github/prs/{id}/merge", post(crate::accept::request_merge))
        .route(
            "/github/items/{id}/delivery",
            axum::routing::put(crate::delivery::declare),
        )
        .route("/github/issues", get(issues))
        .route("/github/deliveries", get(deliveries))
        .route(
            "/github/analysis/{id}/comment-draft",
            post(crate::automation::comment_draft),
        )
        .layer(Extension(gh.clone()))
        .merge(crate::link::routes(gh))
}

async fn overview(
    Extension(gh): Extension<GitHub>,
    who: Caller,
) -> VaultResult<Json<OverviewResponse>> {
    Ok(Json(gh.overview(&who).await?))
}

async fn available(
    Extension(gh): Extension<GitHub>,
    who: Caller,
    Query(q): Query<AvailableQuery>,
) -> VaultResult<Json<Value>> {
    let c = q
        .connection
        .filter(|c| !c.is_empty())
        .ok_or_else(|| ApiError::invalid("connection"))?;
    Ok(Json(gh.available_out(&who, &c).await?))
}

async fn link(
    Extension(gh): Extension<GitHub>,
    who: Caller,
    Body(b): Body<LinkBody>,
) -> VaultResult<Json<RepoOut>> {
    let mut c = steve_modules::Check::new();
    c.len("connection_id", &b.connection_id, 1, 100)
        .that("gh_id", b.gh_id > 0)
        .opt_len("project_id", b.project_id.as_deref(), 1, 100);
    c.done()?;
    let out = gh
        .link_repo(&who, &b.connection_id, b.gh_id, b.project_id.as_deref())
        .await?;
    // First sync in the background, so existing PRs show up without waiting for a webhook.
    gh.spawn_poll(out.id.clone());
    Ok(Json(out))
}

async fn detail(
    Extension(gh): Extension<GitHub>,
    who: Caller,
    Path(id): Path<String>,
) -> VaultResult<Json<RepoOut>> {
    Ok(Json(gh.repo_detail(&who, &id)?))
}

async fn patch(
    Extension(gh): Extension<GitHub>,
    who: Caller,
    Path(id): Path<String>,
    Body(b): Body<Value>,
) -> VaultResult<Json<RepoOut>> {
    Ok(Json(gh.patch_repo(&who, &id, &b)?))
}

async fn unlink(
    Extension(gh): Extension<GitHub>,
    who: Caller,
    Path(id): Path<String>,
) -> VaultResult<Json<Value>> {
    Ok(Json(gh.unlink_repo(&who, &id).await?))
}

async fn sync_now(
    Extension(gh): Extension<GitHub>,
    who: Caller,
    Path(id): Path<String>,
) -> VaultResult<Response> {
    gh.own_repo(&who.ws, &id)?;
    gh.spawn_poll(id);
    Ok((StatusCode::ACCEPTED, Json(json!({"ok": true}))).into_response())
}

async fn prs(
    Extension(gh): Extension<GitHub>,
    who: Caller,
    Query(q): Query<ListQuery>,
) -> VaultResult<Json<Value>> {
    Ok(Json(gh.prs_out(&who, &q)?))
}

async fn pr_timeline(
    Extension(gh): Extension<GitHub>,
    who: Caller,
    Path(id): Path<String>,
) -> VaultResult<Json<steve_types::ChangeRequestTimelineResponse>> {
    let ws = who.ws.clone();
    let payload = gh
        .store()
        .read::<_, steve_store::StoreError>(|r| {
            let Some(pr) = steve_store::github::pr_get(r, &id)?.filter(|p| p.workspace_id == ws)
            else {
                return Ok(None);
            };
            let mut repo = steve_store::change_requests::ChangeRequests(r);
            let state = repo
                .get(&ws, &pr.id)?
                .map(|s| s.to_pipeline_view(steve_flow::change_request::MAX_REWORK_ROUNDS));
            let timeline = repo.timeline(&ws, &pr.id)?;
            Ok(Some(steve_types::ChangeRequestTimelineResponse {
                state,
                timeline,
            }))
        })?
        .ok_or_else(|| ApiError::not_found("PR"))?;
    Ok(Json(payload))
}

async fn issues(
    Extension(gh): Extension<GitHub>,
    who: Caller,
    Query(q): Query<ListQuery>,
) -> VaultResult<Json<Value>> {
    Ok(Json(gh.issues_out(&who, &q)?))
}

async fn deliveries(
    Extension(gh): Extension<GitHub>,
    who: Caller,
    Query(q): Query<ListQuery>,
) -> VaultResult<Json<Value>> {
    Ok(Json(gh.deliveries_out(&who, &q)?))
}

#[cfg(test)]
mod tests {
    #[tokio::test]
    async fn changed_connection_invalidates_available_repositories_immediately() {
        let caches = steve_runtime::cache::Caches::new(Default::default());
        let cache = caches.space(&AVAILABLE_SPACE);
        let key = "connection".to_string();
        cache
            .get_or_load(key.clone(), || async { Ok::<_, ()>(vec![]) })
            .await
            .unwrap();
        caches.invalidate(&[steve_runtime::cache::Tag::of("connection", &key)]);
        let repo = Available {
            gh_id: 1,
            owner: "owner".into(),
            name: "new".into(),
            full_name: "owner/new".into(),
            private: true,
            default_branch: "main".into(),
        };
        let list = cache
            .get_or_load(key, || async { Ok::<_, ()>(vec![repo]) })
            .await
            .unwrap();
        assert_eq!(list[0].name, "new");
    }

    use super::*;

    #[test]
    fn remotes() {
        for u in [
            "https://github.com/Steve-Test/demo.git",
            "https://github.com/steve-test/demo",
            "git@github.com:steve-test/demo.git",
            "ssh://git@github.com/steve-test/demo.git",
            "https://lee@github.com/steve-test/demo.git\n",
        ] {
            assert_eq!(parse_remote(u).as_deref(), Some("steve-test/demo"), "{u}");
        }
        assert_eq!(parse_remote("https://gitlab.com/a/b.git"), None);
        assert_eq!(parse_remote("https://github.com/a"), None);
        assert_eq!(parse_remote("https://github.com/a/b/c"), None);
    }

    #[test]
    fn check_state_classifies_structured_conclusions() {
        let mk = |status: &str, conclusion: Option<&str>| CheckRow {
            repo_id: "ghr_1".into(),
            workspace_id: "default".into(),
            head_sha: "abc".into(),
            kind: "check_run".into(),
            ext_id: "1".into(),
            name: "build".into(),
            status: status.into(),
            conclusion: conclusion.map(String::from),
            url: String::new(),
            run_id: None,
            job_id: None,
            summary: String::new(),
            started: None,
            completed: None,
            updated: 0,
        };
        assert_eq!(check_state(&mk("queued", None)), "pending");
        assert_eq!(check_state(&mk("in_progress", Some("failure"))), "pending");
        assert_eq!(check_state(&mk("completed", None)), "pending");
        assert_eq!(check_state(&mk("completed", Some("success"))), "ok");
        assert_eq!(check_state(&mk("completed", Some("skipped"))), "skipped");
        assert_eq!(check_state(&mk("completed", Some("neutral"))), "skipped");
        assert_eq!(check_state(&mk("completed", Some("cancelled"))), "skipped");
        assert_eq!(check_state(&mk("completed", Some("stale"))), "skipped");
        assert_eq!(check_state(&mk("completed", Some("failure"))), "fail");
        assert_eq!(check_state(&mk("completed", Some("timed_out"))), "fail");
        assert_eq!(
            check_state(&mk("completed", Some("action_required"))),
            "fail"
        );
        assert_eq!(
            check_state(&mk("completed", Some("startup_failure"))),
            "fail"
        );
    }
}
