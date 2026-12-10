//! State sync and the signals that follow it. One handler for both ways in:
//! webhook deliveries ([`crate::hooks`]) and what the poll ([`crate::poll`]) sees, so a change seen
//! twice is applied twice to the same rows and produces no second event.
//!
//! Events come from *transitions* of the stored state, computed in the same transaction as the
//! write: a PR that was open and is now merged, a commit whose checks were not settled and now are.
//! Seeing the same state again changes nothing. The `external_id` of every signal is derived from
//! the change itself (never from a delivery id), so S1's dedupe holds as a second line.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use steve_modules::ApiError;
use steve_modules::accounts::connections::{Health, ProviderError};
use steve_store::uid;

use crate::GitHub;
use crate::events::{Actor, SignalEvent};
use crate::link;
use crate::repos::Settings;
use steve_store::github::CheckRow;
use steve_store::github::IssueRow;
use steve_store::github::PrRow;
use steve_store::github::RepoRow;

/// Where a change came from (stored with a delivery as JSON: `{"app":{"ws":…,"app_id":…}}`, …).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Source {
    /// `/hooks/github`: an App delivery; `ws` is the App's workspace and `app_id` is the verified
    /// GitHub App id (optional for deserializing deliveries recorded before `app_id` existed).
    App {
        ws: String,
        #[serde(default)]
        app_id: Option<i64>,
    },
    /// `/hooks/<connection_id>`: a PAT repository hook.
    Conn { ws: String, connection_id: String },
    /// The poll of one repo.
    Poll { repo_id: String },
}

impl Source {
    /// Bounded source kind label for metrics.
    pub fn kind(&self) -> &'static str {
        match self {
            Self::App { .. } => "app",
            Self::Conn { .. } => "conn",
            Self::Poll { .. } => "poll",
        }
    }
}

/// How a delivery ended (`gh_deliveries.status`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Outcome {
    /// `ok|ignored|failed`.
    pub status: &'static str,
    pub error: Option<String>,
    pub ws: Option<String>,
    pub repo_id: Option<String>,
}

impl Outcome {
    fn ok(ws: &str, repo: Option<&str>) -> Self {
        Self {
            status: "ok",
            error: None,
            ws: Some(ws.into()),
            repo_id: repo.map(String::from),
        }
    }
    fn ignored(ws: Option<&str>, repo: Option<&str>, why: &str) -> Self {
        Self {
            status: "ignored",
            error: Some(why.into()),
            ws: ws.map(String::from),
            repo_id: repo.map(String::from),
        }
    }
    fn failed(ws: Option<&str>, repo: Option<&str>, why: String) -> Self {
        Self {
            status: "failed",
            error: Some(why),
            ws: ws.map(String::from),
            repo_id: repo.map(String::from),
        }
    }
}

/// What one transaction changed, published and ingested after the commit.
#[derive(Default)]
pub(crate) struct Effects {
    pub(crate) gh: BTreeSet<String>,
    pub(crate) signals: Vec<SignalEvent>,
    /// A non-fatal problem (a list GitHub would not give), kept on the delivery.
    pub(crate) note: Option<String>,
    /// What people with a say in the repository wrote on a PR linked to an item, for that item
    /// (2026-11-09: a linked PR's comments and reviews reach its item).
    pub(crate) supplements: Vec<crate::after::PrSupplement>,
    /// Automatic infrastructure CI workflow reruns on the owner's own pull requests.
    pub(crate) auto_reruns: Vec<crate::after::AutoRerun>,
    /// Owner to-do candidates and upstream completion sync transitions (`#1207`).
    pub(crate) attention: Vec<steve_types::AttentionCandidate>,
    /// Processed late (a retry, the recovery after a restart): its view may be older than what is
    /// stored meanwhile, which then stays.
    pub(crate) late: bool,
    /// Check settlement metrics recorded only after the write transaction commits.
    pub(crate) check_metrics: Vec<(&'static str, &'static str)>,
    /// CI failure classification metrics `(scope, category, action)` recorded after commit.
    pub(crate) triage_metrics: Vec<(&'static str, &'static str, &'static str)>,
    /// PR owner CI-failure chat notice outcomes recorded after commit.
    pub(crate) notice_metrics: Vec<&'static str>,
    /// Automatic owner-PR CI rerun reservation outcomes recorded after commit.
    pub(crate) auto_rerun_metrics: Vec<crate::ci_triage::AutoRerunOutcome>,
    /// Typed GitHub thread-notice lifecycle metrics recorded after commit.
    pub(crate) github_notice_metrics: Vec<crate::ci_triage::NoticeMetric>,
}

/// Structured GitHub check conclusion values (REST API `2022-11-28`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckConclusion {
    Success,
    Skipped,
    Neutral,
    Failure,
    TimedOut,
    ActionRequired,
    StartupFailure,
    Cancelled,
    Stale,
    Other,
}

impl CheckConclusion {
    /// Parses GitHub's structured `conclusion` field without text heuristics.
    pub fn parse(raw: Option<&str>) -> Option<Self> {
        let s = raw?;
        Some(match s {
            "success" => Self::Success,
            "skipped" => Self::Skipped,
            "neutral" => Self::Neutral,
            "failure" => Self::Failure,
            "timed_out" => Self::TimedOut,
            "action_required" => Self::ActionRequired,
            "startup_failure" => Self::StartupFailure,
            "cancelled" => Self::Cancelled,
            "stale" => Self::Stale,
            _ => Self::Other,
        })
    }

    /// True only for actionable CI failure conclusions.
    pub const fn is_failure(self) -> bool {
        matches!(
            self,
            Self::Failure | Self::TimedOut | Self::ActionRequired | Self::StartupFailure
        )
    }

    /// True when the check completed cleanly without failing, cancelling, or going stale.
    pub const fn is_passing(self) -> bool {
        matches!(self, Self::Success | Self::Skipped | Self::Neutral)
    }
}

pub(crate) fn row_is_failure(c: &CheckRow) -> bool {
    c.status == "completed"
        && CheckConclusion::parse(c.conclusion.as_deref()).is_some_and(CheckConclusion::is_failure)
}

pub(crate) fn row_is_passing(c: &CheckRow) -> bool {
    c.status == "completed"
        && CheckConclusion::parse(c.conclusion.as_deref()).is_some_and(CheckConclusion::is_passing)
}

/// The aggregate of a commit's checks: `none|pending|success|failure`, and whether every check is
/// done. Reruns: only the newest run per name counts (GitHub's `filter=latest`).
pub fn checks_state(rows: &[CheckRow]) -> (&'static str, bool) {
    let latest = latest_checks(rows);
    if latest.is_empty() {
        return ("none", true);
    }
    let pending = latest.iter().any(|c| c.status != "completed");
    let failed = latest.iter().any(|c| row_is_failure(c));
    if failed {
        ("failure", !pending)
    } else if pending {
        ("pending", false)
    } else if latest.iter().all(|c| row_is_passing(c)) {
        ("success", true)
    } else {
        ("none", true)
    }
}

/// The newest row per `(kind, name)`: highest numeric check run id, else latest update.
pub fn latest_checks(rows: &[CheckRow]) -> Vec<&CheckRow> {
    let mut by: BTreeMap<(&str, &str), &CheckRow> = BTreeMap::new();
    for r in rows {
        let key = (r.kind.as_str(), r.name.as_str());
        let newer = |old: &CheckRow| match (r.ext_id.parse::<i64>(), old.ext_id.parse::<i64>()) {
            (Ok(a), Ok(b)) if r.kind == "check_run" => a > b,
            _ => r.updated > old.updated,
        };
        match by.get(&key) {
            Some(old) if !newer(old) => {}
            _ => {
                by.insert(key, r);
            }
        }
    }
    by.into_values().collect()
}

/// A settled outcome worth a signal: `failure` once nothing is pending, or `success`.
#[cfg(test)]
fn settled(rows: &[CheckRow]) -> Option<&'static str> {
    match checks_state(rows) {
        ("failure", true) => Some("failure"),
        ("success", _) => Some("success"),
        _ => None,
    }
}

/// Formats actionable failing checks into the structured `payload.failed` array.
const MAX_PAYLOAD_ANNOTATIONS_PER_CHECK: usize = 5;
const MAX_PAYLOAD_ANNOTATION_CHARS: usize = 300;

fn failed_entries(
    failing: &[&CheckRow],
    annotations: Option<&BTreeMap<String, Vec<crate::ci_triage::CheckAnnotation>>>,
) -> Vec<Value> {
    failing
        .iter()
        .map(|c| {
            let mut obj = serde_json::Map::new();
            obj.insert("name".into(), json!(c.name));
            obj.insert("conclusion".into(), json!(c.conclusion));
            obj.insert("job_id".into(), json!(c.job_id));
            obj.insert("run_id".into(), json!(c.run_id));
            obj.insert("url".into(), json!(c.url));
            if let Some(anns) = annotations.and_then(|m| m.get(&c.ext_id)) {
                let compact: Vec<Value> = anns
                    .iter()
                    .filter(|a| !a.message.trim().is_empty() || !a.title.trim().is_empty())
                    .take(MAX_PAYLOAD_ANNOTATIONS_PER_CHECK)
                    .map(|a| {
                        let mut a_obj = serde_json::Map::new();
                        if !a.path.is_empty() {
                            a_obj.insert("path".into(), json!(cut(&a.path, 200)));
                        }
                        if !a.annotation_level.is_empty() {
                            a_obj.insert("level".into(), json!(a.annotation_level));
                        }
                        if !a.title.is_empty() {
                            a_obj.insert(
                                "title".into(),
                                json!(cut(&a.title, MAX_PAYLOAD_ANNOTATION_CHARS)),
                            );
                        }
                        if !a.message.is_empty() {
                            a_obj.insert(
                                "message".into(),
                                json!(cut(&a.message, MAX_PAYLOAD_ANNOTATION_CHARS)),
                            );
                        }
                        Value::Object(a_obj)
                    })
                    .collect();
                if !compact.is_empty() {
                    obj.insert("annotations".into(), Value::Array(compact));
                }
            }
            Value::Object(obj)
        })
        .collect()
}

#[cfg(test)]
fn failed_list(rows: &[CheckRow]) -> Vec<Value> {
    let failing: Vec<&CheckRow> = latest_checks(rows)
        .into_iter()
        .filter(|c| row_is_failure(c))
        .collect();
    failed_entries(&failing, None)
}

/// ISO 8601 → Unix ms.
pub fn ts(v: &Value) -> Option<i64> {
    match v {
        Value::String(s) => chrono::DateTime::parse_from_rfc3339(s)
            .ok()
            .map(|d| d.timestamp_millis()),
        // Some payloads (installation) carry Unix seconds.
        Value::Number(n) => n.as_i64().map(|s| s * 1000),
        _ => None,
    }
}

/// GitHub REST and webhook `updated_at` timestamps use RFC 3339 with 1-second resolution.
const GITHUB_TIMESTAMP_PRECISION_MS: i64 = 1_000;

/// Truncates a Unix-ms timestamp down to GitHub's 1-second precision so local millisecond
/// updates to `gh_prs.updated` (e.g. from `check_run`, `review`, or linking) do not make a
/// same-second GitHub `pull_request` webhook appear stale.
fn floor_to_github_sec_ms(ms: i64) -> i64 {
    ms.div_euclid(GITHUB_TIMESTAMP_PRECISION_MS) * GITHUB_TIMESTAMP_PRECISION_MS
}

fn s(v: &Value) -> String {
    v.as_str().unwrap_or_default().to_string()
}

fn cut(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

fn actor(v: &Value) -> Option<Actor> {
    let login = v["login"].as_str().filter(|l| !l.is_empty())?;
    Some(Actor {
        login: login.into(),
        kind: v["type"].as_str().unwrap_or("User").into(),
    })
}

/// `mergeable_state` → `clean|dirty|blocked|unknown`; `None` keeps what we had (webhooks often
/// leave it out or `null`).
fn mergeable(v: &Value) -> Option<String> {
    let m = v.as_str()?;
    Some(
        match m {
            "clean" | "unstable" | "has_hooks" => "clean",
            "dirty" => "dirty",
            "blocked" | "behind" | "draft" => "blocked",
            _ => "unknown",
        }
        .into(),
    )
}

/// The run and job of an Actions check (`…/actions/runs/<run>/job/<job>`).
fn actions_ids(url: &str) -> (Option<i64>, Option<i64>) {
    let mut run = None;
    let mut job = None;
    let parts: Vec<&str> = url.split('/').collect();
    for w in parts.windows(2) {
        match w[0] {
            "runs" => run = run.or(w[1].parse().ok()),
            "job" | "jobs" => job = job.or(w[1].parse().ok()),
            _ => {}
        }
    }
    (run, job)
}

/// A check run (webhook `check_run`, `GET …/check-runs`) as a row.
pub fn check_from_run(repo: &RepoRow, v: &Value, now: i64) -> Option<CheckRow> {
    let id = v["id"].as_i64()?;
    let html = v["html_url"]
        .as_str()
        .or(v["details_url"].as_str())
        .unwrap_or_default();
    let is_actions = v["app"]["slug"].as_str() == Some("github-actions");
    let (run, job) = actions_ids(v["details_url"].as_str().unwrap_or(html));
    Some(CheckRow {
        repo_id: repo.id.clone(),
        workspace_id: repo.workspace_id.clone(),
        head_sha: v["head_sha"].as_str()?.into(),
        kind: "check_run".into(),
        ext_id: id.to_string(),
        name: s(&v["name"]),
        status: v["status"].as_str().unwrap_or("queued").into(),
        conclusion: v["conclusion"].as_str().map(String::from),
        url: html.into(),
        run_id: if is_actions { run } else { None },
        // Actions check runs share their id with the job.
        job_id: if is_actions { job.or(Some(id)) } else { None },
        summary: cut(v["output"]["title"].as_str().unwrap_or_default(), 200),
        started: ts(&v["started_at"]),
        completed: ts(&v["completed_at"]),
        updated: now,
    })
}

/// An Actions job (`GET …/actions/runs/{id}/jobs`) as a check row: its check run id from
/// `check_run_url`.
pub fn check_from_job(repo: &RepoRow, v: &Value, now: i64) -> Option<CheckRow> {
    let job = v["id"].as_i64()?;
    let ext = v["check_run_url"]
        .as_str()
        .and_then(|u| u.rsplit('/').next())
        .and_then(|x| x.parse::<i64>().ok())
        .unwrap_or(job);
    Some(CheckRow {
        repo_id: repo.id.clone(),
        workspace_id: repo.workspace_id.clone(),
        head_sha: v["head_sha"].as_str()?.into(),
        kind: "check_run".into(),
        ext_id: ext.to_string(),
        name: s(&v["name"]),
        status: v["status"].as_str().unwrap_or("queued").into(),
        conclusion: v["conclusion"].as_str().map(String::from),
        url: s(&v["html_url"]),
        run_id: v["run_id"].as_i64(),
        job_id: Some(job),
        summary: String::new(),
        started: ts(&v["started_at"]),
        completed: ts(&v["completed_at"]),
        updated: now,
    })
}

/// A legacy commit status (`status` event, `GET …/status`) as a row.
pub fn check_from_status(repo: &RepoRow, sha: &str, v: &Value, now: i64) -> Option<CheckRow> {
    let context = v["context"].as_str().filter(|c| !c.is_empty())?;
    let state = v["state"].as_str().unwrap_or("pending");
    let (status, conclusion) = match state {
        "success" => ("completed", Some("success")),
        "failure" | "error" => ("completed", Some("failure")),
        _ => ("in_progress", None),
    };
    Some(CheckRow {
        repo_id: repo.id.clone(),
        workspace_id: repo.workspace_id.clone(),
        head_sha: sha.into(),
        kind: "status".into(),
        ext_id: context.into(),
        name: context.into(),
        status: status.into(),
        conclusion: conclusion.map(String::from),
        url: s(&v["target_url"]),
        run_id: None,
        job_id: None,
        summary: cut(v["description"].as_str().unwrap_or_default(), 200),
        started: ts(&v["created_at"]),
        completed: conclusion.and(ts(&v["updated_at"])),
        updated: now,
    })
}

/// Maximum write-transaction retries in [`GitHub::apply_as`] when concurrent check or PR updates
/// cause a commit to settle as failed inside the write lock without pre-fetched live-head
/// verification. One retry handles the common poll+webhook two-step settlement race; three retries
/// bound consecutive concurrent PR/head target churn without looping indefinitely.
const MAX_HEAD_VERIFY_TX_RETRIES: usize = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HeadState {
    Live,
    Superseded,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum HeadTarget {
    Pr { number: i64, sha: String },
    Branch { branch: String, sha: String },
}

#[derive(Default, Debug, Clone, PartialEq, Eq)]
struct HeadSnapshot {
    branches: BTreeMap<(String, String), HeadState>,
    prs: BTreeMap<(i64, String), HeadState>,
    /// Live head SHA of `repo.default_branch` captured during `verify_heads`.
    default_branch_head: Option<String>,
}

impl HeadSnapshot {
    fn branch_state(&self, branch: &str, sha: &str) -> Option<HeadState> {
        self.branches
            .get(&(branch.to_string(), sha.to_string()))
            .copied()
    }

    fn pr_state(&self, number: i64, sha: &str) -> Option<HeadState> {
        self.prs.get(&(number, sha.to_string())).copied()
    }

    fn insert_branch(&mut self, branch: &str, sha: &str, state: HeadState) {
        self.branches
            .insert((branch.to_string(), sha.to_string()), state);
    }

    fn insert_pr(&mut self, number: i64, sha: &str, state: HeadState) {
        self.prs.insert((number, sha.to_string()), state);
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum BranchRefHead {
    Found(String),
    Missing,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum PrRefHead {
    Open(String),
    Closed,
}

enum ApplyTxError {
    Api(ApiError),
    MissingHeads {
        repo: Box<RepoRow>,
        targets: Vec<HeadTarget>,
    },
}

impl From<steve_store::StoreError> for ApplyTxError {
    fn from(e: steve_store::StoreError) -> Self {
        Self::Api(ApiError::from(e))
    }
}

impl From<ApiError> for ApplyTxError {
    fn from(e: ApiError) -> Self {
        Self::Api(e)
    }
}

/// The pieces of a change that need GitHub (fetched before the transaction).
#[derive(Default)]
struct Fetched {
    checks: Vec<CheckRow>,
    heads: HeadSnapshot,
    /// Structured GitHub check-run annotations keyed by check-run `ext_id`.
    annotations: BTreeMap<String, Vec<crate::ci_triage::CheckAnnotation>>,
    /// Structured check-run `output.{title, summary}` keyed by check-run `ext_id`.
    output_text: BTreeMap<String, (Option<String>, Option<String>)>,
    /// Freshly fetched repository-declared required check contexts per branch.
    required_checks: BTreeMap<String, BTreeSet<String>>,
    /// Structured per-job step facts extracted from Actions `/jobs` (`has_steps`,
    /// `has_failed_step`, `has_cancelled_step`, `has_timed_out_step`), keyed by check-run `ext_id`.
    job_steps: BTreeMap<String, crate::ci_triage::JobStepFacts>,
    /// Live latest-attempt workflow run state (`status`, `conclusion`, `run_attempt`) keyed by
    /// Actions `run_id` (from `GET /repos/{o}/{r}/actions/runs/{id}`).
    live_runs: BTreeMap<i64, crate::ci_triage::LiveRunState>,
    /// `workflow_run.run_attempt` from the incoming webhook payload (if any).
    webhook_run_attempts: BTreeMap<i64, u64>,
    /// `workflow_run.path` from the incoming webhook payload (if any).
    webhook_workflow_paths: BTreeMap<i64, String>,
    /// Complete latest-attempt Actions job rows fetched for failing workflow runs so out-of-order
    /// webhooks observe cancelled/unacquired siblings and newer attempts.
    run_jobs: BTreeMap<i64, Vec<CheckRow>>,
    /// Structured workflow YAML `jobs.<id>.needs` graph resolved onto job display names, keyed by
    /// Actions `run_id`.
    job_needs: BTreeMap<i64, BTreeMap<String, Vec<String>>>,
    /// Structured workflow YAML `jobs.<id>.timeout-minutes` limits (ms) resolved onto job display
    /// names, keyed by Actions `run_id`.
    job_timeouts_ms: BTreeMap<i64, BTreeMap<String, i64>>,
    /// Workflow `run_id`s whose Contents API workflow YAML fetch failed with a transient error
    /// (HTTP 408/429/5xx, rate limit, unreachable, or network timeout).
    workflow_yaml_transient_errors: BTreeSet<i64>,
}

impl GitHub {
    /// Applies one change. Never panics on odd payloads: what cannot be read is `ignored`.
    pub async fn apply(&self, src: &Source, event: &str, payload: &Value) -> Outcome {
        self.apply_as(src, event, payload, false).await
    }

    /// [`GitHub::apply`]; `late`: processed after it was received (a retry, the recovery), so an
    /// older view than the stored one is not applied.
    pub(crate) async fn apply_as(
        &self,
        src: &Source,
        event: &str,
        payload: &Value,
        late: bool,
    ) -> Outcome {
        // Which connection, and in which workspace.
        let resolved = match src {
            Source::App { ws, app_id } => {
                let inst = payload["installation"]["id"].as_i64();
                match inst {
                    None => {
                        return if event == "ping" {
                            self.app_ping(ws, *app_id)
                        } else {
                            Outcome::ignored(Some(ws), None, "没有安装编号")
                        };
                    }
                    Some(i) => match self.store().read(|c| match app_id {
                        Some(aid) => {
                            steve_store::connections::app_installation_connections(c, ws, *aid, i)
                                .map_err(ApiError::from)
                        }
                        None => steve_store::connections::installation_connections(c, ws, i)
                            .map_err(ApiError::from),
                    }) {
                        Ok(v) if !v.is_empty() => (ws.clone(), v),
                        Ok(_) => {
                            return Outcome::ignored(Some(ws), None, "这个安装没有对应的连接");
                        }
                        Err(e) => return Outcome::failed(Some(ws), None, e.to_string()),
                    },
                }
            }
            Source::Conn { ws, connection_id } => (ws.clone(), vec![connection_id.clone()]),
            Source::Poll { repo_id } => {
                match self
                    .store()
                    .read(|c| steve_store::github::repo_get(c, repo_id).map_err(ApiError::from))
                {
                    Ok(Some(r)) => (r.workspace_id, vec![r.connection_id]),
                    Ok(None) => return Outcome::ignored(None, None, "仓库已经取消关联"),
                    Err(e) => return Outcome::failed(None, None, e.to_string()),
                }
            }
        };
        let (ws, conns) = resolved;
        match event {
            "installation" | "installation_repositories" => {
                return self.installation(&ws, &conns, event, payload).await;
            }
            _ => {}
        }
        // Everything else is about one linked repository of that connection.
        let Some(gh_id) = payload["repository"]["id"].as_i64() else {
            return if event == "ping" {
                self.touch_connections(&ws, &conns)
            } else {
                Outcome::ignored(Some(&ws), None, "没有仓库")
            };
        };
        let repo = match self
            .store()
            .read(|c| steve_store::github::repo_by_gh(c, &ws, gh_id).map_err(ApiError::from))
        {
            Ok(Some(r)) if conns.contains(&r.connection_id) => r,
            Ok(_) => return Outcome::ignored(Some(&ws), None, "这个仓库没有关联"),
            Err(e) => return Outcome::failed(Some(&ws), None, e.to_string()),
        };
        let from_hook = !matches!(src, Source::Poll { .. });
        let fetched = match if repo.enabled {
            self.fetch(&repo, event, payload).await
        } else {
            Ok(Fetched::default())
        } {
            // tried again later rather than applied without it
            Err((e, true)) => return Outcome::failed(Some(&ws), Some(&repo.id), e),
            f => f,
        };
        let note = fetched.as_ref().err().map(|(e, _)| e.clone());
        let mut fetched = fetched.unwrap_or_default();
        let now = self.now();
        let mut retries = 0usize;
        let (
            out,
            check_metrics,
            triage_metrics,
            notice_metrics,
            auto_rerun_metrics,
            github_notice_metrics,
        ) = loop {
            let res = self.store().write(|tx| {
                // Re-read under the writer lock: a settings change while fetching must win.
                let Some(repo) = steve_store::github::repo_get(tx, &repo.id)?
                    .filter(|r| r.connection_id == repo.connection_id)
                else {
                    return Ok((
                        Outcome::ignored(Some(&ws), None, "这个仓库没有关联"),
                        Vec::new(),
                        Vec::new(),
                        Vec::new(),
                        Vec::new(),
                        Vec::new(),
                    ));
                };
                if !repo.enabled {
                    return Ok((
                        Outcome::ignored(Some(&ws), Some(&repo.id), "这个仓库已停用"),
                        Vec::new(),
                        Vec::new(),
                        Vec::new(),
                        Vec::new(),
                        Vec::new(),
                    ));
                }
                let mut fx = Effects {
                    note: note.clone(),
                    late,
                    ..Default::default()
                };
                if from_hook {
                    steve_store::github::set_last_delivery(tx, &repo.id, now)?;
                }
                self.dispatch(tx, &repo, event, payload, &fetched, now, &mut fx)?;
                crate::after::emit(tx, &repo.workspace_id, &repo.connection_id, &mut fx)?;
                let mut out = Outcome::ok(&ws, Some(&repo.id));
                out.error = fx.note.clone();
                Ok::<_, ApplyTxError>((
                    out,
                    fx.check_metrics,
                    fx.triage_metrics,
                    fx.notice_metrics,
                    fx.auto_rerun_metrics,
                    fx.github_notice_metrics,
                ))
            });
            match res {
                Ok(done) => break done,
                Err(ApplyTxError::MissingHeads {
                    repo: tx_repo,
                    targets,
                }) => {
                    if retries >= MAX_HEAD_VERIFY_TX_RETRIES {
                        return Outcome::failed(
                            Some(&ws),
                            Some(&tx_repo.id),
                            steve_i18n::t!(
                                "github.sync.head_verify_retry_exhausted",
                                limit = MAX_HEAD_VERIFY_TX_RETRIES
                            ),
                        );
                    }
                    retries += 1;
                    if let Err(err) = self
                        .verify_heads(&tx_repo, &targets, &mut fetched.heads)
                        .await
                    {
                        return Outcome::failed(Some(&ws), Some(&tx_repo.id), err);
                    }
                }
                Err(ApplyTxError::Api(e)) => {
                    return Outcome::failed(Some(&ws), Some(&repo.id), e.to_string());
                }
            }
        };
        for (scope, outcome) in check_metrics {
            record_check_signal(scope, outcome);
        }
        for (scope, category, action) in triage_metrics {
            record_ci_triage(scope, category, action);
        }
        for outcome in notice_metrics {
            record_ci_owner_notice(outcome);
        }
        for outcome in auto_rerun_metrics {
            outcome.record_metric();
        }
        for metric in github_notice_metrics {
            metric.record();
        }
        out
    }

    /// The App-level `ping` (no installation): every repo of the App's installations is reachable.
    fn app_ping(&self, ws: &str, verified_app_id: Option<i64>) -> Outcome {
        let Some(app_id) = verified_app_id else {
            return Outcome::ok(ws, None);
        };
        let now = self.now();
        let r = self.store().write(|tx| {
            let conns = steve_store::connections::app_connections(tx, ws, app_id)?;
            for c in conns {
                for r in steve_store::github::repos_of_connection(tx, &c)? {
                    steve_store::github::set_last_delivery(tx, &r.id, now)?;
                }
            }
            Ok::<_, ApiError>(())
        });
        match r {
            Ok(()) => Outcome::ok(ws, None),
            Err(e) => Outcome::failed(Some(ws), None, e.to_string()),
        }
    }

    fn touch_connections(&self, ws: &str, conns: &[String]) -> Outcome {
        let now = self.now();
        let r = self.store().write(|tx| {
            for c in conns {
                for r in steve_store::github::repos_of_connection(tx, c)? {
                    steve_store::github::set_last_delivery(tx, &r.id, now)?;
                }
            }
            Ok::<_, ApiError>(())
        });
        match r {
            Ok(()) => Outcome::ok(ws, None),
            Err(e) => Outcome::failed(Some(ws), None, e.to_string()),
        }
    }

    /// `installation` and `installation_repositories`: repos the App can no longer see are
    /// disabled (`enabled=0`, “GitHub App 不再能访问这个仓库”), and come back when re-added.
    async fn installation(
        &self,
        ws: &str,
        conns: &[String],
        event: &str,
        payload: &Value,
    ) -> Outcome {
        let action = payload["action"].as_str().unwrap_or_default();
        let ids = |k: &str| -> Vec<i64> {
            payload[k]
                .as_array()
                .map(|a| a.iter().filter_map(|r| r["id"].as_i64()).collect())
                .unwrap_or_default()
        };
        // (gh ids or all, enable?)
        let (target, enable): (Option<Vec<i64>>, bool) = match (event, action) {
            ("installation_repositories", "removed") => (Some(ids("repositories_removed")), false),
            ("installation_repositories", "added") => (Some(ids("repositories_added")), true),
            ("installation", "deleted" | "suspend") => (None, false),
            ("installation", "unsuspend" | "new_permissions_accepted") => (None, true),
            _ => {
                for c in conns {
                    self.forget_available(c);
                }
                return Outcome::ok(ws, None);
            }
        };
        for c in conns {
            self.forget_available(c);
        }
        let now = self.now();
        let res = self.store().write(|tx| {
            let mut fx = Effects::default();
            let mut closed_notices = 0u64;
            for c in conns {
                for mut r in steve_store::github::repos_of_connection(tx, c)? {
                    if target.as_ref().is_some_and(|t| !t.contains(&r.gh_id)) {
                        continue;
                    }
                    let lost = r.poll_state["lost_access"].as_bool() == Some(true);
                    if enable && !lost {
                        continue;
                    }
                    if !enable && !r.enabled && lost {
                        continue;
                    }
                    if enable {
                        r.enabled = true;
                        if let Some(o) = r.poll_state.as_object_mut() {
                            o.remove("lost_access");
                        }
                    } else {
                        r.enabled = false;
                        r.poll_state["lost_access"] = json!(true);
                        crate::ci_triage::clear_default_branch_infra_streak(
                            &mut r.poll_state,
                            &r.default_branch,
                        );
                    }
                    r.updated = now;
                    steve_store::github::update_repo(tx, &r)?;
                    if !enable {
                        closed_notices += crate::ci_triage::close_repo_infra_streak_notices(
                            tx,
                            ws,
                            &r.id,
                            crate::ci_triage::InfraNoticeCloseReason::RepoDisabled,
                            now,
                        )?;
                    }
                    fx.gh.insert(r.id.clone());
                }
            }
            let first = conns.first().map(String::as_str).unwrap_or_default();
            crate::after::emit(tx, ws, first, &mut fx)?;
            Ok::<_, ApiError>(closed_notices)
        });
        match res {
            Ok(closed_notices) => {
                crate::ci_triage::NoticeMetric::closed_infra(
                    crate::ci_triage::InfraNoticeCloseReason::RepoDisabled,
                    closed_notices,
                )
                .record();
                if event == "installation" {
                    for c in conns {
                        if let Ok(cx) = self.connections().cx(ws, c) {
                            let h = if enable {
                                Health::Ok
                            } else {
                                Health::Auth("GitHub App 已经被卸载或暂停了".into())
                            };
                            cx.report(h).await;
                        }
                    }
                }
                Outcome::ok(ws, None)
            }
            Err(e) => Outcome::failed(Some(ws), None, e.to_string()),
        }
    }
}

fn is_transient_gh_error(e: &crate::api::GhError) -> bool {
    matches!(
        e,
        crate::api::GhError::Network
            | crate::api::GhError::Unreachable
            | crate::api::GhError::RateLimited { .. }
            | crate::api::GhError::Status { status: 500.., .. }
            | crate::api::GhError::Token(ProviderError::Transient(_))
    )
}

fn branch_ref_path(full_name: &str, branch: &str) -> String {
    let mut url = url::Url::parse("https://api.github.com").expect("static valid url");
    if let Ok(mut segs) = url.path_segments_mut() {
        segs.push("repos");
        for part in full_name.split('/').filter(|s| !s.is_empty()) {
            segs.push(part);
        }
        segs.push("git");
        segs.push("ref");
        segs.push("heads");
        for part in branch.split('/').filter(|s| !s.is_empty()) {
            segs.push(part);
        }
    }
    url.path().to_string()
}

fn parse_branch_head(body: &Value, branch: &str) -> Result<BranchRefHead, crate::api::GhError> {
    let want = format!("refs/heads/{branch}");
    let parse_entry = |obj: &Value| -> Result<Option<String>, crate::api::GhError> {
        let Some(ref_name) = obj.get("ref").and_then(Value::as_str) else {
            return Err(crate::api::GhError::Decode);
        };
        if ref_name == want {
            let sha = obj["object"]["sha"]
                .as_str()
                .filter(|s| !s.is_empty())
                .ok_or(crate::api::GhError::Decode)?;
            Ok(Some(sha.to_string()))
        } else {
            Ok(None)
        }
    };
    if let Some(arr) = body.as_array() {
        for entry in arr {
            if let Some(sha) = parse_entry(entry)? {
                return Ok(BranchRefHead::Found(sha));
            }
        }
        Ok(BranchRefHead::Missing)
    } else if body.is_object() {
        match parse_entry(body)? {
            Some(sha) => Ok(BranchRefHead::Found(sha)),
            None => Err(crate::api::GhError::Decode),
        }
    } else {
        Err(crate::api::GhError::Decode)
    }
}

fn parse_pr_head(body: &Value) -> Result<PrRefHead, crate::api::GhError> {
    let Some(state) = body.get("state").and_then(Value::as_str) else {
        return Err(crate::api::GhError::Decode);
    };
    if state != "open" {
        return Ok(PrRefHead::Closed);
    }
    let sha = body["head"]["sha"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or(crate::api::GhError::Decode)?;
    Ok(PrRefHead::Open(sha.to_string()))
}

fn status_default_branch<'a>(repo: &'a RepoRow, payload: &Value) -> Option<&'a str> {
    let branches = payload["branches"].as_array()?;
    branches
        .iter()
        .any(|entry| entry["name"].as_str() == Some(repo.default_branch.as_str()))
        .then_some(repo.default_branch.as_str())
}

fn fail_key_of(failing: &[&CheckRow]) -> String {
    let ids: BTreeSet<&str> = failing.iter().map(|c| c.ext_id.as_str()).collect();
    ids.into_iter().collect::<Vec<_>>().join(",")
}

fn failure_head_targets(
    repo: &RepoRow,
    sha: &str,
    branch: Option<&str>,
    open_prs: &[PrRow],
    simulated_checks: &[CheckRow],
) -> Vec<HeadTarget> {
    use crate::ci_triage::{
        SignalCheckOutcome, ci_failure_external_id_for_branch, ci_failure_external_id_for_pr,
        effective_required_checks, evaluate_checks_for_signal, has_emitted_ci_failure,
    };

    let settings = Settings::of(&repo.settings);
    let mut targets = Vec::new();
    if !open_prs.is_empty() {
        for pr in open_prs {
            let pr_req = effective_required_checks(
                &repo.poll_state,
                &settings.required_checks,
                &pr.base_ref,
            );
            if let SignalCheckOutcome::Failed { failing } =
                evaluate_checks_for_signal(simulated_checks, Some(&pr_req))
            {
                let external_id =
                    ci_failure_external_id_for_pr(&pr.id, sha, &fail_key_of(&failing));
                if !has_emitted_ci_failure(&repo.poll_state, &external_id) {
                    targets.push(HeadTarget::Pr {
                        number: pr.number,
                        sha: sha.to_string(),
                    });
                }
            }
        }
    } else if branch == Some(repo.default_branch.as_str()) {
        let br_req = effective_required_checks(
            &repo.poll_state,
            &settings.required_checks,
            &repo.default_branch,
        );
        if let SignalCheckOutcome::Failed { failing } =
            evaluate_checks_for_signal(simulated_checks, Some(&br_req))
        {
            let external_id = ci_failure_external_id_for_branch(
                &repo.id,
                &repo.default_branch,
                sha,
                &fail_key_of(&failing),
            );
            if !has_emitted_ci_failure(&repo.poll_state, &external_id) {
                targets.push(HeadTarget::Branch {
                    branch: repo.default_branch.clone(),
                    sha: sha.to_string(),
                });
            }
        }
    }
    targets
}

fn poll_check_rows(repo: &RepoRow, p: &Value, sha: &str, now: i64) -> Vec<CheckRow> {
    let mut rows: Vec<CheckRow> = p["check_runs"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|v| check_from_run(repo, v, now))
                .collect()
        })
        .unwrap_or_default();
    if let Some(st) = p["statuses"].as_array() {
        rows.extend(
            st.iter()
                .filter_map(|v| check_from_status(repo, sha, v, now)),
        );
    }
    rows
}

fn simulate_checks(existing: &[CheckRow], incoming: &[CheckRow], sha: &str) -> Vec<CheckRow> {
    let mut out = existing.to_vec();
    for r in incoming.iter().filter(|r| r.head_sha == sha) {
        if let Some(pos) = out
            .iter()
            .position(|b| b.kind == r.kind && b.ext_id == r.ext_id)
        {
            out[pos] = r.clone();
        } else {
            out.push(r.clone());
        }
    }
    out
}

fn extract_job_step_facts(v: &Value) -> crate::ci_triage::JobStepFacts {
    let steps = v["steps"].as_array();
    let has_steps = steps.is_some_and(|a| !a.is_empty());
    let has_failed_step = steps.is_some_and(|a| {
        a.iter()
            .any(|s| s["conclusion"].as_str() == Some("failure"))
    });
    let has_cancelled_step = steps.is_some_and(|a| {
        a.iter()
            .any(|s| s["conclusion"].as_str() == Some("cancelled"))
    });
    let has_timed_out_step = steps.is_some_and(|a| {
        a.iter()
            .any(|s| s["conclusion"].as_str() == Some("timed_out"))
    });
    crate::ci_triage::JobStepFacts {
        has_steps,
        has_failed_step,
        has_cancelled_step,
        has_timed_out_step,
    }
}

fn record_workflow_yaml_metric(outcome: &'static str) {
    metrics::counter!(
        "steve_github_workflow_yaml_fetch_total",
        "outcome" => outcome,
    )
    .increment(1);
}

#[derive(Clone)]
enum WorkflowYamlFetch {
    Loaded(crate::workflow_yaml::WorkflowDef),
    Unavailable,
    TransientError,
}

fn is_transient_yaml_fetch_error(err: &crate::api::GhError) -> bool {
    is_transient_gh_error(err)
        || matches!(
            err,
            crate::api::GhError::Status {
                status: 408 | 429,
                ..
            }
        )
}

async fn fetch_workflow_def(
    conn: &crate::api::GhConn,
    repo: &RepoRow,
    wf_path: &str,
    ref_sha: &str,
    cache: &mut BTreeMap<(String, String), WorkflowYamlFetch>,
) -> WorkflowYamlFetch {
    let key = (wf_path.to_owned(), ref_sha.to_owned());
    if let Some(cached) = cache.get(&key) {
        return cached.clone();
    }
    let Some(url) = crate::workflow_yaml::contents_api_path(&repo.full_name, wf_path, ref_sha)
    else {
        tracing::warn!(
            repo = %repo.full_name,
            wf_path,
            ref_sha,
            "skipping unsafe or empty workflow YAML path"
        );
        record_workflow_yaml_metric("invalid_path");
        cache.insert(key, WorkflowYamlFetch::Unavailable);
        return WorkflowYamlFetch::Unavailable;
    };
    let parsed = match conn.get(&url).await {
        Ok(body) => match crate::workflow_yaml::decode_github_contents_yaml(&body) {
            Ok(yaml) => {
                record_workflow_yaml_metric("ok");
                WorkflowYamlFetch::Loaded(crate::workflow_yaml::parse_workflow_yaml(&yaml))
            }
            Err(crate::workflow_yaml::ContentsDecodeError::TooLarge) => {
                tracing::warn!(
                    repo = %repo.full_name,
                    wf_path,
                    ref_sha,
                    "workflow YAML exceeded max byte cap"
                );
                record_workflow_yaml_metric("too_large");
                WorkflowYamlFetch::Unavailable
            }
            Err(crate::workflow_yaml::ContentsDecodeError::InvalidPayload) => {
                tracing::warn!(
                    repo = %repo.full_name,
                    wf_path,
                    ref_sha,
                    "unexpected GitHub contents payload for workflow YAML"
                );
                record_workflow_yaml_metric("decode_error");
                WorkflowYamlFetch::Unavailable
            }
        },
        Err(crate::api::GhError::Status { status: 404, .. }) => {
            tracing::debug!(
                repo = %repo.full_name,
                wf_path,
                ref_sha,
                "workflow YAML not found at ref"
            );
            record_workflow_yaml_metric("not_found");
            WorkflowYamlFetch::Unavailable
        }
        Err(err) => {
            tracing::debug!(
                repo = %repo.full_name,
                wf_path,
                ref_sha,
                %err,
                "failed to fetch workflow YAML"
            );
            record_workflow_yaml_metric("error");
            if is_transient_yaml_fetch_error(&err) {
                WorkflowYamlFetch::TransientError
            } else {
                WorkflowYamlFetch::Unavailable
            }
        }
    };
    cache.insert(key, parsed.clone());
    parsed
}

#[allow(clippy::too_many_arguments)]
async fn fetch_prioritized_annotations(
    conn: &crate::api::GhConn,
    repo: &RepoRow,
    f: &mut Fetched,
    failing_run_ids: &[String],
    cancelled_run_ids: &[String],
    seen_ann: &mut BTreeSet<String>,
    known_required_lower: &BTreeSet<String>,
) {
    let find_check = |ext_id: &str| -> Option<&CheckRow> {
        f.run_jobs
            .values()
            .flatten()
            .chain(f.checks.iter())
            .find(|c| c.ext_id == ext_id)
    };
    let has_dag_needs = |c: &CheckRow| -> bool {
        let Some(rid) = c.run_id else {
            return false;
        };
        let lower = c.name.trim().to_ascii_lowercase();
        f.job_needs
            .get(&rid)
            .and_then(|m| {
                m.get(&lower).or_else(|| {
                    m.iter()
                        .find(|(k, _)| k.trim().eq_ignore_ascii_case(&lower))
                        .map(|(_, v)| v)
                })
            })
            .is_some_and(|deps| !deps.is_empty())
    };
    let is_gate_id = |ext_id: &str| -> bool {
        find_check(ext_id).is_some_and(|c| {
            known_required_lower.contains(&c.name.trim().to_ascii_lowercase()) || has_dag_needs(c)
        })
    };
    let mut prioritized_ids: Vec<String> = Vec::new();
    for id in failing_run_ids.iter().filter(|id| !is_gate_id(id)) {
        prioritized_ids.push(id.clone());
    }
    prioritized_ids.extend(failing_run_ids.iter().cloned());

    // Fetch annotations on `cancelled` jobs ONLY when positively observed with `steps: []`
    // (supporting pre-existing `#870` `is_unacquired_job` detection, follow-up F1). Step-running
    // cancelled jobs are classified strictly via structured workflow `timeout-minutes` & step enums.
    let empty_step_priority = |ext_id: &str| -> (u8, u8) {
        let waited = find_check(ext_id)
            .is_some_and(|c| matches!((c.started, c.completed), (Some(s), Some(e)) if e > s));
        let root_job = find_check(ext_id).is_some_and(|c| !has_dag_needs(c));
        (u8::from(!root_job), u8::from(!waited))
    };
    let mut empty_step_cancelled: Vec<&String> = cancelled_run_ids
        .iter()
        .filter(|id| f.job_steps.get(id.as_str()).is_some_and(|s| !s.has_steps))
        .collect();
    empty_step_cancelled.sort_by_key(|id| empty_step_priority(id));
    for id in empty_step_cancelled {
        prioritized_ids.push(id.clone());
    }

    let remaining = crate::ci_triage::MAX_ANNOTATIONS_FETCH_PER_SYNC.saturating_sub(seen_ann.len());
    for ext_id in prioritized_ids
        .into_iter()
        .filter(|id| seen_ann.insert(id.clone()))
        .take(remaining)
    {
        if ext_id.parse::<i64>().is_err() {
            continue;
        }
        let ann_path = format!(
            "/repos/{}/check-runs/{ext_id}/annotations?per_page={}",
            repo.full_name,
            crate::ci_triage::ANNOTATIONS_PER_PAGE
        );
        if let Ok(body) = conn.get(&ann_path).await {
            let parsed = crate::ci_triage::parse_annotations(&body);
            if !parsed.is_empty() {
                f.annotations.insert(ext_id, parsed);
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn inspect_actions_run(
    conn: &crate::api::GhConn,
    repo: &RepoRow,
    rid: i64,
    now: i64,
    fallback_sha: &str,
    f: &mut Fetched,
    failing_run_ids: &mut Vec<String>,
    cancelled_run_ids: &mut Vec<String>,
    workflow_cache: &mut BTreeMap<(String, String), WorkflowYamlFetch>,
) {
    let run_path = format!("/repos/{}/actions/runs/{rid}", repo.full_name);
    let mut wf_path = f.webhook_workflow_paths.get(&rid).cloned();
    let mut ref_sha = (!fallback_sha.is_empty()).then(|| fallback_sha.to_owned());
    if let Ok(run_body) = conn.get(&run_path).await {
        let status = run_body["status"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let conclusion = run_body["conclusion"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let run_attempt = run_body["run_attempt"].as_u64();
        if status.is_some() || conclusion.is_some() || run_attempt.is_some() {
            f.live_runs.insert(
                rid,
                crate::ci_triage::LiveRunState {
                    status,
                    conclusion,
                    run_attempt,
                },
            );
        }
        if let Some(p) = run_body["path"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            wf_path = Some(p.to_owned());
        }
        if let Some(s) = run_body["head_sha"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            ref_sha = Some(s.to_owned());
        }
    }
    if !f.run_jobs.contains_key(&rid) {
        let jobs_path = format!(
            "/repos/{}/actions/runs/{rid}/jobs?filter=latest",
            repo.full_name
        );
        if let Ok(job_list) = conn.get_all(&jobs_path, Some("jobs")).await {
            let mut rows = Vec::with_capacity(job_list.len());
            for v in &job_list {
                let step_facts = extract_job_step_facts(v);
                if let Some(row) = check_from_job(repo, v, now) {
                    f.job_steps.insert(row.ext_id.clone(), step_facts);
                    if crate::ci_triage::is_actionable_failure(&row)
                        && !failing_run_ids.contains(&row.ext_id)
                    {
                        failing_run_ids.push(row.ext_id.clone());
                    } else if row.status == "completed"
                        && row.conclusion.as_deref() == Some("cancelled")
                        && !cancelled_run_ids.contains(&row.ext_id)
                    {
                        cancelled_run_ids.push(row.ext_id.clone());
                    }
                    rows.push(row);
                }
            }
            f.run_jobs.insert(rid, rows);
        }
    }
    if !f.job_needs.contains_key(&rid)
        && let (Some(wf_path), Some(ref_sha)) = (wf_path.as_deref(), ref_sha.as_deref())
        && let Some(jobs) = f.run_jobs.get(&rid)
        && !jobs.is_empty()
    {
        let job_names: Vec<&str> = jobs.iter().map(|j| j.name.as_str()).collect();
        match fetch_workflow_def(conn, repo, wf_path, ref_sha, workflow_cache).await {
            WorkflowYamlFetch::Loaded(def) => {
                let resolved = def.resolve_for_jobs(&job_names);
                f.job_needs.insert(rid, resolved.job_needs);
                if !resolved.job_timeouts_ms.is_empty() {
                    f.job_timeouts_ms.insert(rid, resolved.job_timeouts_ms);
                }
            }
            WorkflowYamlFetch::TransientError => {
                f.workflow_yaml_transient_errors.insert(rid);
            }
            WorkflowYamlFetch::Unavailable => {}
        }
    }
}

fn expire_stale_cr_decisions(
    tx: &mut steve_store::W<'_>,
    ws: &str,
    cr_id: &str,
    reason: &str,
    now: i64,
) -> Result<usize, ApiError> {
    let prefix = format!("{cr_id}:");
    let open = steve_store::decision_repo::open_for_type(
        tx,
        ws,
        steve_flow::change_request::ESCALATION_SUBJECT_TYPE,
    )?;
    let mut expired = 0;
    for d in open {
        if d.subject_id != cr_id && !d.subject_id.starts_with(&prefix) {
            continue;
        }
        if d.result.get("expire_reason").is_some() {
            continue;
        }
        let mut meta = match d.result.clone() {
            Value::Object(map) => map,
            _ => serde_json::Map::new(),
        };
        meta.insert("expire_reason".into(), json!(reason));
        meta.insert("expired_at".into(), json!(now));
        let meta_val = Value::Object(meta);
        if steve_store::DecisionRows(tx).apply(
            &d,
            steve_store::decision_repo::DecisionChange::Expire,
            &meta_val,
            None,
        )? {
            expired += 1;
        }
    }
    Ok(expired)
}

impl GitHub {
    async fn verify_heads(
        &self,
        repo: &RepoRow,
        targets: &[HeadTarget],
        heads: &mut HeadSnapshot,
    ) -> Result<(), String> {
        if targets.is_empty() {
            return Ok(());
        }
        let conn = self
            .conn(&repo.workspace_id, &repo.connection_id)
            .map_err(|e| e.to_string())?;
        for target in targets {
            match target {
                HeadTarget::Pr { number, sha } => {
                    if heads.pr_state(*number, sha).is_some() {
                        continue;
                    }
                    let pr_path = format!("/repos/{}/pulls/{number}", repo.full_name);
                    let state = match conn.get(&pr_path).await {
                        Ok(v) => match parse_pr_head(&v) {
                            Ok(PrRefHead::Open(head_sha)) if head_sha == *sha => HeadState::Live,
                            Ok(PrRefHead::Open(_) | PrRefHead::Closed) => HeadState::Superseded,
                            Err(e) => {
                                return Err(steve_i18n::t!(
                                    "github.sync.fetch_pr_failed",
                                    error = e
                                ));
                            }
                        },
                        Err(crate::api::GhError::Status { status: 404, .. }) => {
                            HeadState::Superseded
                        }
                        Err(e) => {
                            return Err(steve_i18n::t!("github.sync.fetch_pr_failed", error = e));
                        }
                    };
                    heads.insert_pr(*number, sha, state);
                }
                HeadTarget::Branch { branch, sha } => {
                    if heads.branch_state(branch, sha).is_some() {
                        continue;
                    }
                    let ref_path = branch_ref_path(&repo.full_name, branch);
                    let state = match conn.get(&ref_path).await {
                        Ok(v) => match parse_branch_head(&v, branch) {
                            Ok(BranchRefHead::Found(head)) => {
                                if branch == &repo.default_branch {
                                    heads.default_branch_head = Some(head.clone());
                                }
                                if head == *sha {
                                    HeadState::Live
                                } else {
                                    HeadState::Superseded
                                }
                            }
                            Ok(BranchRefHead::Missing) => HeadState::Superseded,
                            Err(e) => {
                                return Err(steve_i18n::t!(
                                    "github.sync.fetch_branch_head_failed",
                                    error = e
                                ));
                            }
                        },
                        Err(crate::api::GhError::Status { status: 404, .. }) => {
                            HeadState::Superseded
                        }
                        Err(e) => {
                            return Err(steve_i18n::t!(
                                "github.sync.fetch_branch_head_failed",
                                error = e
                            ));
                        }
                    };
                    heads.insert_branch(branch, sha, state);
                }
            }
        }
        Ok(())
    }

    /// Lists GitHub has to give for a check event: the check runs of a completed suite, the jobs of
    /// a workflow run, live PR/branch head verification before emitting a check failure, plus
    /// best-effort B-46 triage inputs (failing check annotations, repo-declared required status
    /// checks, and default-branch live head SHA). Errors on the primary list are kept on the
    /// delivery; supplementary triage reads are non-fatal.
    /// `Err((message, transient))`: `transient` when GitHub did not answer or failed itself, so the
    /// delivery is tried again; otherwise the change is applied without what could not be read.
    async fn fetch(
        &self,
        repo: &RepoRow,
        event: &str,
        payload: &Value,
    ) -> Result<Fetched, (String, bool)> {
        let mut f = Fetched::default();
        let now = self.now();
        let list_path = match event {
            "check_suite" if payload["check_suite"]["status"] == "completed" => {
                let sha = s(&payload["check_suite"]["head_sha"]);
                if sha.is_empty() {
                    return Ok(f);
                }
                Some(format!(
                    "/repos/{}/commits/{sha}/check-runs",
                    repo.full_name
                ))
            }
            "workflow_run" if payload["workflow_run"]["status"] == "completed" => {
                let Some(run) = payload["workflow_run"]["id"].as_i64() else {
                    return Ok(f);
                };
                let ev_attempt = payload["workflow_run"]["run_attempt"].as_u64();
                if let Some(attempt) = ev_attempt {
                    f.webhook_run_attempts.insert(run, attempt);
                }
                if let Some(wf_path) = payload["workflow_run"]["path"]
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    f.webhook_workflow_paths.insert(run, wf_path.to_owned());
                }
                let concl = payload["workflow_run"]["conclusion"]
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
                // Seed fallback state from the webhook payload; step 0 below always refreshes from
                // live `GET /actions/runs/{run}` so an in-progress or passed newer attempt wins.
                f.live_runs.insert(
                    run,
                    crate::ci_triage::LiveRunState {
                        status: Some("completed".to_owned()),
                        conclusion: concl,
                        run_attempt: ev_attempt,
                    },
                );
                Some(format!(
                    "/repos/{}/actions/runs/{run}/jobs?filter=latest",
                    repo.full_name
                ))
            }
            _ => None,
        };
        let mut failing_run_ids: Vec<String> = Vec::new();
        let mut cancelled_run_ids: Vec<String> = Vec::new();
        let mut collect_run_meta = |v: &Value| {
            let Some(id) = v["id"].as_i64() else {
                return;
            };
            let ext = id.to_string();
            let title = v["output"]["title"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            let summary = v["output"]["summary"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            if title.is_some() || summary.is_some() {
                f.output_text.insert(ext.clone(), (title, summary));
            }
            if v["status"].as_str() == Some("completed") {
                if crate::ci_triage::is_actionable_failure_conclusion(v["conclusion"].as_str())
                    && !failing_run_ids.contains(&ext)
                {
                    failing_run_ids.push(ext);
                } else if v["conclusion"].as_str() == Some("cancelled")
                    && !cancelled_run_ids.contains(&ext)
                {
                    cancelled_run_ids.push(ext);
                }
            }
        };

        if let Some(path) = list_path {
            let conn = self
                .conn(&repo.workspace_id, &repo.connection_id)
                .map_err(|e| (e.to_string(), false))?;
            if event == "check_suite" {
                let list = conn.get_all(&path, Some("check_runs")).await.map_err(|e| {
                    (
                        steve_i18n::t!("github.sync.fetch_checks_failed", error = e),
                        is_transient_gh_error(&e),
                    )
                })?;
                for v in &list {
                    collect_run_meta(v);
                }
                f.checks = list
                    .iter()
                    .filter_map(|v| check_from_run(repo, v, now))
                    .collect();
            } else {
                let list = conn.get_all(&path, Some("jobs")).await.map_err(|e| {
                    (
                        steve_i18n::t!("github.sync.fetch_jobs_failed", error = e),
                        is_transient_gh_error(&e),
                    )
                })?;
                let mut checks = Vec::with_capacity(list.len());
                for v in &list {
                    let step_facts = extract_job_step_facts(v);
                    if let Some(row) = check_from_job(repo, v, now) {
                        f.job_steps.insert(row.ext_id.clone(), step_facts);
                        checks.push(row);
                    }
                }
                f.checks = checks;
                if let Some(run) = payload["workflow_run"]["id"].as_i64() {
                    f.run_jobs.insert(run, f.checks.clone());
                }
                for c in &f.checks {
                    if crate::ci_triage::is_actionable_failure(c)
                        && !failing_run_ids.contains(&c.ext_id)
                    {
                        failing_run_ids.push(c.ext_id.clone());
                    } else if c.status == "completed"
                        && c.conclusion.as_deref() == Some("cancelled")
                        && !cancelled_run_ids.contains(&c.ext_id)
                    {
                        cancelled_run_ids.push(c.ext_id.clone());
                    }
                }
            }
        } else if event == "check_run" {
            collect_run_meta(&payload["check_run"]);
        } else if event == "poll_checks"
            && let Some(arr) = payload["check_runs"].as_array()
        {
            for v in arr {
                collect_run_meta(v);
            }
        }

        let (sha, branch, incoming): (String, Option<&str>, Vec<CheckRow>) = match event {
            "check_run" => {
                let sha = s(&payload["check_run"]["head_sha"]);
                let branch = payload["check_run"]["check_suite"]["head_branch"].as_str();
                let incoming = check_from_run(repo, &payload["check_run"], now)
                    .into_iter()
                    .collect();
                (sha, branch, incoming)
            }
            "check_suite" | "workflow_run" => {
                let key = if event == "check_suite" {
                    "check_suite"
                } else {
                    "workflow_run"
                };
                let sha = s(&payload[key]["head_sha"]);
                let branch = payload[key]["head_branch"].as_str();
                let incoming = f
                    .checks
                    .iter()
                    .filter(|r| r.head_sha == sha)
                    .cloned()
                    .collect();
                (sha, branch, incoming)
            }
            "status" => {
                let sha = s(&payload["sha"]);
                let branch = status_default_branch(repo, payload);
                let incoming = check_from_status(repo, &sha, payload, now)
                    .into_iter()
                    .collect();
                (sha, branch, incoming)
            }
            "poll_checks" => {
                let sha = s(&payload["sha"]);
                let incoming = poll_check_rows(repo, payload, &sha, now);
                (sha, None, incoming)
            }
            _ => return Ok(f),
        };

        let mut failing_actions_runs: BTreeSet<i64> = BTreeSet::new();
        let mut cancelled_rows_by_ext: BTreeMap<String, CheckRow> = BTreeMap::new();
        if !sha.is_empty() && !incoming.is_empty() {
            let (existing_checks, open_prs) = self
                .store()
                .read(|c| {
                    let existing = steve_store::github::checks_for_sha(c, &repo.id, &sha)?;
                    let prs: Vec<PrRow> = steve_store::github::prs_with_head(c, &repo.id, &sha)?
                        .into_iter()
                        .filter(|p| p.state == "open")
                        .collect();
                    Ok::<_, ApiError>((existing, prs))
                })
                .map_err(|e| (e.to_string(), true))?;
            let simulated = simulate_checks(&existing_checks, &incoming, &sha);
            for row in latest_checks(&simulated) {
                if row_is_failure(row) {
                    if let Some(rid) = row.run_id {
                        failing_actions_runs.insert(rid);
                    }
                    if !failing_run_ids.contains(&row.ext_id) {
                        failing_run_ids.push(row.ext_id.clone());
                    }
                } else if row.status == "completed"
                    && row.conclusion.as_deref() == Some("cancelled")
                {
                    if !cancelled_run_ids.contains(&row.ext_id) {
                        cancelled_run_ids.push(row.ext_id.clone());
                    }
                    cancelled_rows_by_ext.insert(row.ext_id.clone(), row.clone());
                }
            }
            let targets = failure_head_targets(repo, &sha, branch, &open_prs, &simulated);
            if !targets.is_empty() {
                self.verify_heads(repo, &targets, &mut f.heads)
                    .await
                    .map_err(|e| (e, true))?;
            }
        }

        // Best-effort supplementary B-46 triage reads (non-fatal on 403/404/network error).
        let has_completed = !failing_run_ids.is_empty()
            || !f.checks.is_empty()
            || (event == "check_run"
                && payload["check_run"]["status"].as_str() == Some("completed"))
            || event == "poll_checks"
            || event == "status";
        if !has_completed {
            return Ok(f);
        }
        let Ok(conn) = self.conn(&repo.workspace_id, &repo.connection_id) else {
            return Ok(f);
        };

        // 0. For failing Actions workflow runs — and completed runs with cancelled jobs when
        //    inspection slots remain — fetch live run state (`status`, `conclusion`, `run_attempt`
        //    matching `ops/cut-release.py`), latest-attempt job/step facts, and workflow YAML
        //    (`jobs.<id>.needs` + `timeout-minutes`) at `head_sha` without text heuristics.
        let mut workflow_cache = BTreeMap::new();
        let mut inspected_runs: BTreeSet<i64> = BTreeSet::new();
        for rid in failing_actions_runs
            .iter()
            .copied()
            .take(crate::ci_triage::MAX_RUNS_INSPECT_PER_SYNC)
        {
            inspected_runs.insert(rid);
            inspect_actions_run(
                &conn,
                repo,
                rid,
                now,
                &sha,
                &mut f,
                &mut failing_run_ids,
                &mut cancelled_run_ids,
                &mut workflow_cache,
            )
            .await;
        }

        let mut cancelled_run_candidates: BTreeMap<i64, u8> = BTreeMap::new();
        for row in cancelled_rows_by_ext.values() {
            let Some(rid) = row.run_id else {
                continue;
            };
            if inspected_runs.contains(&rid) {
                continue;
            }
            let rank = if f
                .job_steps
                .get(&row.ext_id)
                .is_some_and(|s| s.has_timed_out_step)
            {
                0
            } else if matches!((row.started, row.completed), (Some(s), Some(e)) if e > s)
                || row.started.is_none()
                || row.completed.is_none()
            {
                1
            } else {
                2
            };
            cancelled_run_candidates
                .entry(rid)
                .and_modify(|prev| *prev = (*prev).min(rank))
                .or_insert(rank);
        }
        if event == "workflow_run"
            && let Some(rid) = payload["workflow_run"]["id"].as_i64()
            && payload["workflow_run"]["conclusion"].as_str() == Some("cancelled")
            && !inspected_runs.contains(&rid)
        {
            cancelled_run_candidates.entry(rid).or_insert(1);
        }
        let mut ordered_cancelled_runs: Vec<(u8, i64)> = cancelled_run_candidates
            .into_iter()
            .map(|(rid, rank)| (rank, rid))
            .collect();
        ordered_cancelled_runs.sort();
        for (_, rid) in ordered_cancelled_runs
            .into_iter()
            .take(crate::ci_triage::MAX_RUNS_INSPECT_PER_SYNC.saturating_sub(inspected_runs.len()))
        {
            inspected_runs.insert(rid);
            inspect_actions_run(
                &conn,
                repo,
                rid,
                now,
                &sha,
                &mut f,
                &mut failing_run_ids,
                &mut cancelled_run_ids,
                &mut workflow_cache,
            )
            .await;
        }

        // 1. Check-run annotations for failing checks and empty-step cancelled checks
        //    (`scripts/rerun-unacquired.py` / F1), strictly prioritized so required gates and
        //    downstream aggregators never starve root failing jobs.
        let settings_req = Settings::of(&repo.settings).required_checks;
        let mut known_required_lower: BTreeSet<String> =
            crate::ci_triage::effective_required_checks(
                &repo.poll_state,
                &settings_req,
                &repo.default_branch,
            )
            .into_iter()
            .map(|s| s.trim().to_ascii_lowercase())
            .collect();
        if let Some(obj) = repo.poll_state["required_checks"].as_object() {
            for entry in obj.values() {
                if let Some(arr) = entry["contexts"].as_array() {
                    for v in arr {
                        if let Some(s) = v.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                            known_required_lower.insert(s.to_ascii_lowercase());
                        }
                    }
                }
            }
        }
        let mut seen_ann: BTreeSet<String> = BTreeSet::new();
        fetch_prioritized_annotations(
            &conn,
            repo,
            &mut f,
            &failing_run_ids,
            &cancelled_run_ids,
            &mut seen_ann,
            &known_required_lower,
        )
        .await;

        // 2. Repository-declared required/gate checks (Rule ⑤: rulesets + classic branch protection).
        let mut rule_branches = BTreeSet::new();
        rule_branches.insert(repo.default_branch.clone());
        let pr_arrays = [
            payload["check_suite"]["pull_requests"].as_array(),
            payload["check_run"]["pull_requests"].as_array(),
            payload["workflow_run"]["pull_requests"].as_array(),
        ];
        for arr in pr_arrays.into_iter().flatten() {
            for pr in arr {
                if let Some(base) = pr["base"]["ref"]
                    .as_str()
                    .map(str::trim)
                    .filter(|b| !b.is_empty())
                {
                    rule_branches.insert(base.to_owned());
                }
            }
        }
        for rule_branch in rule_branches {
            if !crate::ci_triage::required_checks_stale(&repo.poll_state, &rule_branch, now) {
                continue;
            }
            let mut contexts = BTreeSet::new();
            let mut authoritative = false;
            let rules_path = format!("/repos/{}/rules/branches/{rule_branch}", repo.full_name);
            match conn.get(&rules_path).await {
                Ok(body) => {
                    authoritative = true;
                    contexts.extend(crate::ci_triage::parse_rulesets_required_checks(&body));
                }
                Err(crate::api::GhError::Status { status: 404, .. }) => {
                    authoritative = true;
                }
                Err(_) => {}
            }
            let branch_path = format!("/repos/{}/branches/{rule_branch}", repo.full_name);
            match conn.get(&branch_path).await {
                Ok(body) => {
                    authoritative = true;
                    contexts.extend(crate::ci_triage::parse_branch_protection_required_checks(
                        &body,
                    ));
                }
                Err(crate::api::GhError::Status { status: 404, .. }) => {
                    authoritative = true;
                }
                Err(_) => {}
            }
            if authoritative {
                f.required_checks.insert(rule_branch, contexts);
            }
        }

        Ok(f)
    }

    #[allow(clippy::too_many_arguments)]
    fn dispatch(
        &self,
        tx: &mut steve_store::W<'_>,
        repo: &RepoRow,
        event: &str,
        p: &Value,
        fetched: &Fetched,
        now: i64,
        fx: &mut Effects,
    ) -> Result<(), ApplyTxError> {
        let action = p["action"].as_str().unwrap_or_default();
        match event {
            "pull_request" => {
                let requested: Vec<String> =
                    if action == "review_requested" || action == "review_request_removed" {
                        p["requested_reviewer"]["login"]
                            .as_str()
                            .map(|l| vec![l.to_string()])
                            .unwrap_or_default()
                    } else if action == "poll" {
                        p["pull_request"]["requested_reviewers"]
                            .as_array()
                            .map(|a| {
                                a.iter()
                                    .filter_map(|u| u["login"].as_str().map(String::from))
                                    .collect()
                            })
                            .unwrap_or_default()
                    } else {
                        Vec::new()
                    };
                self.sync_pr(
                    tx,
                    repo,
                    &p["pull_request"],
                    action,
                    &requested,
                    &p["sender"],
                    None,
                    now,
                    fx,
                )?;
            }
            "pull_request_review" => {
                let Some(pr) = self.sync_pr(
                    tx,
                    repo,
                    &p["pull_request"],
                    "",
                    &[],
                    &p["sender"],
                    None,
                    now,
                    fx,
                )?
                else {
                    return Ok(());
                };
                self.review(tx, repo, pr, p, now, fx)?;
            }
            "check_run" => {
                let mut rows: Vec<CheckRow> = check_from_run(repo, &p["check_run"], now)
                    .into_iter()
                    .collect();
                rows.extend(fetched.checks.iter().cloned());
                let branch = p["check_run"]["check_suite"]["head_branch"].as_str();
                self.write_checks(tx, repo, rows, branch, fetched, now, fx)?;
            }
            "check_suite" | "workflow_run" => {
                let key = if event == "check_suite" {
                    "check_suite"
                } else {
                    "workflow_run"
                };
                let sha = s(&p[key]["head_sha"]);
                if sha.is_empty() {
                    return Ok(());
                }
                let branch = p[key]["head_branch"].as_str();
                // Jobs of a workflow run land on their check run rows (same id), adding
                // `run_id`/`job_id`.
                let mut rows = fetched.checks.clone();
                rows.retain(|r| r.head_sha == sha);
                self.write_checks_for(tx, repo, &sha, rows, branch, fetched, now, fx)?;
            }
            "status" => {
                let sha = s(&p["sha"]);
                let branch = status_default_branch(repo, p);
                if let Some(row) = check_from_status(repo, &sha, p, now) {
                    self.write_checks_for(tx, repo, &sha, vec![row], branch, fetched, now, fx)?;
                }
            }
            // The poll's view of one commit: its check runs and statuses.
            "poll_checks" => {
                let sha = s(&p["sha"]);
                let rows = poll_check_rows(repo, p, &sha, now);
                self.write_checks_for(tx, repo, &sha, rows, None, fetched, now, fx)?;
            }
            "issues" => self.sync_issue(tx, repo, &p["issue"], &p["sender"], now, fx)?,
            "issue_comment" if action == "created" => self.comment(tx, repo, p, fx)?,
            "pull_request_review_comment" if action == "created" => {
                self.review_comment(tx, repo, p, fx)?
            }
            _ => {}
        }
        Ok(())
    }

    /// The bot login of the repo's connection (`<slug>[bot]`) and its kind.
    fn conn_login(&self, c: &mut impl steve_store::Read, repo: &RepoRow) -> (String, String) {
        steve_store::connections::connection_label(c, &repo.connection_id)
            .ok()
            .flatten()
            .map(|(a, h, _)| (a, h))
            .unwrap_or_default()
    }

    /// Upserts a PR from GitHub's object; returns the row as stored. A PR not linked yet is
    /// matched to an item; `steve`: the item of a PR Steve just opened. Signals:
    /// merged/closed after being open, and review requests for one of the workspace's users.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn sync_pr(
        &self,
        tx: &mut steve_store::W<'_>,
        repo: &RepoRow,
        v: &Value,
        action: &str,
        requested: &[String],
        sender: &Value,
        steve: Option<&str>,
        now: i64,
        fx: &mut Effects,
    ) -> Result<Option<PrRow>, ApiError> {
        let Some(number) = v["number"].as_i64() else {
            return Ok(None);
        };
        let prev = steve_store::github::pr_by_number(tx, &repo.id, number)?;
        // processed late, an older view than the one stored (a newer delivery came first) changes
        // nothing: GitHub's `updated_at` orders them
        if fx.late
            && let (Some(p), Some(t)) = (&prev, ts(&v["updated_at"]))
            && t < floor_to_github_sec_ms(p.updated)
        {
            return Ok(Some(p.clone()));
        }
        let head_sha = s(&v["head"]["sha"]);
        let merged = v["merged"].as_bool() == Some(true) || !v["merged_at"].is_null();
        let state = match v["state"].as_str() {
            Some("closed") if merged => "merged",
            Some("closed") => "closed",
            _ => "open",
        };
        if let Some(p) = &prev
            && p.state == "merged"
            && state != "merged"
        {
            return Ok(Some(p.clone()));
        }
        let author = s(&v["user"]["login"]);
        let (adapter, bot) = self.conn_login(tx, repo);
        let opened_by = match &prev {
            _ if steve.is_some() => "steve".to_string(),
            Some(p) if p.opened_by == "steve" => "steve".to_string(),
            _ if adapter == crate::adapters::github_app::ID && author == bot && !bot.is_empty() => {
                "steve".into()
            }
            _ if steve_store::accounts::is_user_handle(tx, &repo.workspace_id, &author)? => {
                "me".into()
            }
            _ => "other".into(),
        };
        let checks = steve_store::github::checks_for_sha(tx, &repo.id, &head_sha)?;
        let checks_state = checks_state(&checks).0.to_string();
        let mut review_state = prev
            .as_ref()
            .map(|p| p.review_state.clone())
            .unwrap_or_else(|| "none".into());
        if !requested.is_empty() && matches!(review_state.as_str(), "none" | "commented") {
            review_state = "requested".into();
        }
        if action == "review_request_removed"
            && review_state == "requested"
            && v["requested_reviewers"]
                .as_array()
                .is_some_and(|a| a.is_empty())
        {
            review_state = "none".into();
        }
        let updated = ts(&v["updated_at"]).unwrap_or(now);
        let mut row = PrRow {
            id: prev
                .as_ref()
                .map(|p| p.id.clone())
                .unwrap_or_else(|| uid("ghp")),
            workspace_id: repo.workspace_id.clone(),
            repo_id: repo.id.clone(),
            number,
            gh_id: v["id"].as_i64().unwrap_or_default(),
            title: cut(&s(&v["title"]), 500),
            url: s(&v["html_url"]),
            state: state.into(),
            draft: v["draft"].as_bool().unwrap_or(false),
            head_ref: s(&v["head"]["ref"]),
            head_sha: head_sha.clone(),
            base_ref: s(&v["base"]["ref"]),
            author_login: author.clone(),
            author_account_id: prev.as_ref().and_then(|p| p.author_account_id.clone()),
            opened_by,
            body_excerpt: cut(v["body"].as_str().unwrap_or_default(), 2000),
            checks_state,
            review_state,
            mergeable: mergeable(&v["mergeable_state"])
                .or_else(|| prev.as_ref().and_then(|p| p.mergeable.clone())),
            item_id: prev.as_ref().and_then(|p| p.item_id.clone()),
            link_source: prev.as_ref().and_then(|p| p.link_source.clone()),
            created: prev
                .as_ref()
                .map(|p| p.created)
                .or_else(|| ts(&v["created_at"]))
                .unwrap_or(now),
            updated,
            merged_at: ts(&v["merged_at"]),
            closed_at: ts(&v["closed_at"]),
        };
        let is_fork = v["head"]["repo"].is_null()
            || v["base"]["repo"]["id"].as_i64().is_none()
            || v["head"]["repo"]["id"].as_i64() != v["base"]["repo"]["id"].as_i64();
        // Steve's own PR, else a match for one nobody linked (or unlinked) yet.
        let linked = match steve {
            Some(item) => Some((item.to_string(), "steve")),
            None if row.item_id.is_none() && row.link_source.is_none() => {
                link::match_item(tx, repo, &row, is_fork)?
            }
            None => None,
        };
        if let Some((item, source)) = &linked {
            row.item_id = Some(item.clone());
            row.link_source = Some((*source).into());
        }
        if prev.as_ref() != Some(&row) {
            steve_store::github::upsert_pr(tx, &row)?;
            fx.gh.insert(row.id.clone());
            if let Some(item) = &row.item_id {
                tx.emit(steve_types::DomainEvent::from(
                    steve_types::WorkEvent::Item {
                        ws: row.workspace_id.clone().into(),
                        id: {
                            let value: String = item.clone();
                            steve_types::ItemId::from(value)
                        },
                    },
                ));
            }
        }
        if let Some((item, source)) = &linked {
            let line = if *source == "steve" {
                format!("开了 PR #{}", row.number)
            } else {
                link::linked_line(repo, &row)
            };
            link::attach(tx, repo, &row, item, Some(&line), now)?;
        }
        // Persist explicit GitHub PR assignees (Rule ④ owner resolution) and clear notice state on close.
        let assignees_opt: Option<Vec<String>> = v["assignees"].as_array().map(|arr| {
            arr.iter()
                .filter_map(|u| u["login"].as_str().map(String::from))
                .collect()
        });
        let is_open = row.state == "open";
        let is_fresh_pr_view = match (&prev, ts(&v["updated_at"])) {
            (Some(p), Some(t)) => t >= floor_to_github_sec_ms(p.updated),
            (Some(_), None) => false,
            (None, _) => true,
        };
        let has_review_payload = v["requested_reviewers"].is_array()
            || matches!(action, "review_requested" | "review_request_removed");
        if assignees_opt.is_some() || has_review_payload || (!is_open && is_fresh_pr_view) {
            let poll_opt = steve_store::github::Repositories::new(tx).poll_state(&repo.id)?;
            if let Some(mut st) = poll_opt {
                let mut dirty = false;
                if is_fresh_pr_view {
                    let removed_rev = (action == "review_request_removed")
                        .then(|| requested.first().map(String::as_str))
                        .flatten();
                    let added_rev = if action == "review_request_removed" {
                        &[]
                    } else {
                        requested
                    };
                    dirty |= crate::attention::sync_pr_attention(
                        tx,
                        repo,
                        &row,
                        v,
                        action,
                        added_rev,
                        removed_rev,
                        sender["login"].as_str(),
                        &mut st,
                        &mut fx.attention,
                    )?;
                } else if let Some(assignees) = assignees_opt.as_deref() {
                    dirty |= crate::ci_triage::update_pr_assignees_in_poll_state(
                        &mut st, &row.id, is_open, assignees,
                    );
                }
                if !is_open && is_fresh_pr_view {
                    dirty |= crate::ci_triage::clear_pr_auto_rerun_state(&mut st, &row.id);
                }
                if dirty {
                    steve_store::github::Repositories::new(tx).set_poll_state(&repo.id, &st)?;
                }
            }
        }
        if !is_open && is_fresh_pr_view {
            crate::ci_triage::expire_stale_ci_decisions(
                tx,
                &repo.workspace_id,
                crate::ci_triage::CiCardInvalidation::PrClosed {
                    repo: &repo.full_name,
                    number: row.number,
                    merged: row.state == "merged",
                },
                now,
            )?;
            expire_stale_cr_decisions(
                tx,
                &repo.workspace_id,
                &row.id,
                if row.state == "merged" {
                    "pr_merged"
                } else {
                    "pr_closed"
                },
                now,
            )?;
        }
        let head_changed = prev.as_ref().is_some_and(|p| p.head_sha != row.head_sha);
        let draft_to_ready = prev.as_ref().is_some_and(|p| p.draft) && !row.draft;
        let auto_rm = Settings::of(&repo.settings).auto_review_merge;
        if is_open && is_fresh_pr_view {
            let mut tracked = steve_store::change_requests::ChangeRequests(tx)
                .get(&repo.workspace_id, &row.id)?
                .is_some();
            if head_changed {
                expire_stale_cr_decisions(tx, &repo.workspace_id, &row.id, "head_updated", now)?;
            }
            if head_changed && (tracked || auto_rm) {
                let mut cr_repo = steve_store::change_requests::ChangeRequests(tx);
                let trusted_origin_item_id = (!is_fork
                    && matches!(
                        row.link_source.as_deref(),
                        Some("steve" | "rework" | "branch" | "manual")
                    ))
                .then_some(row.item_id.as_deref())
                .flatten();
                cr_repo.reset_for_new_head(
                    &repo.workspace_id,
                    "github",
                    &repo.id,
                    &row.id,
                    row.number,
                    &row.head_sha,
                    trusted_origin_item_id,
                    now,
                )?;
                let short_sha: String = row.head_sha.chars().take(8).collect();
                cr_repo.append_timeline(
                    &repo.workspace_id,
                    &row.id,
                    steve_types::ChangeRequestStage::WaitingCi,
                    "head_updated",
                    &format!("New head commit pushed ({short_sha})"),
                    &json!({ "head_ref": row.head_ref, "head_sha": row.head_sha }),
                    Some(&row.head_sha),
                    "github",
                    now,
                )?;
                tracked = true;
                fx.signals.push(self.pr_signal(
                    repo,
                    &row,
                    "github.pr_synchronized",
                    format!("pr_sync:{}:{}", row.id, row.head_sha),
                    format!(
                        "{} · PR #{} 有新提交：{}",
                        repo.full_name, row.number, row.title
                    ),
                    actor(sender).or_else(|| actor(&v["user"])),
                    updated,
                    json!([]),
                ));
            }
            if (draft_to_ready || head_changed || prev.is_none())
                && !row.draft
                && row.checks_state == "success"
                && (tracked || auto_rm)
            {
                fx.signals.push(self.pr_signal(
                    repo,
                    &row,
                    "github.pr_ready",
                    format!("pr_ready:{}:{}", row.id, row.head_sha),
                    format!("{} · PR #{} 已就绪且检查通过", repo.full_name, row.number),
                    actor(sender).or_else(|| actor(&v["user"])),
                    updated,
                    json!([]),
                ));
            }
        }
        // Closed: after being open here, or new but closed since the repo was linked.
        let was_open = match &prev {
            Some(p) => p.state == "open",
            None => row.closed_at.is_some_and(|t| t >= repo.created),
        };
        if row.state != "open" && was_open {
            let (ty, verb) = if row.state == "merged" {
                ("github.pr_merged", "已合并")
            } else {
                ("github.pr_closed", "已关闭")
            };
            let ext = format!(
                "{}:{}:{}",
                ty.trim_start_matches("github."),
                row.id,
                row.closed_at.unwrap_or(updated)
            );
            let summary = format!(
                "{} · PR #{} {verb}：{}",
                repo.full_name, row.number, row.title
            );
            let mut cr_repo = steve_store::change_requests::ChangeRequests(tx);
            if cr_repo.get(&repo.workspace_id, &row.id)?.is_some() {
                let cr_stage = if row.state == "merged" {
                    steve_types::ChangeRequestStage::Merged
                } else {
                    steve_types::ChangeRequestStage::Closed
                };
                if cr_repo.mark_terminal(&repo.workspace_id, &row.id, cr_stage, now)? {
                    cr_repo.append_timeline(
                        &repo.workspace_id,
                        &row.id,
                        cr_stage,
                        if row.state == "merged" {
                            "merged_on_host"
                        } else {
                            "closed_on_host"
                        },
                        &summary,
                        &json!({ "state": row.state }),
                        Some(&row.head_sha),
                        "github",
                        now,
                    )?;
                }
            }
            fx.signals.push(self.pr_signal(
                repo,
                &row,
                ty,
                ext,
                summary,
                actor(sender).or_else(|| actor(&v["user"])),
                row.closed_at.unwrap_or(updated),
                json!([]),
            ));
        }
        // Review requested from one of the workspace's users.
        let fresh = prev.is_none() && updated >= repo.created;
        let newly = prev.as_ref().is_some_and(|p| p.review_state != "requested") || fresh;
        if row.state == "open" && newly && action != "review_request_removed" {
            for login in requested {
                if steve_store::accounts::is_user_handle(tx, &repo.workspace_id, login)? {
                    let summary = format!(
                        "{} 请你评审 PR #{}：{}",
                        row.author_login, row.number, row.title
                    );
                    let ext = format!(
                        "review_requested:{}:{}:{}",
                        row.id,
                        login.to_lowercase(),
                        row.head_sha
                    );
                    let mut ev = self.pr_signal(
                        repo,
                        &row,
                        "github.review_requested",
                        ext,
                        summary,
                        actor(sender).or_else(|| actor(&v["user"])),
                        updated,
                        json!([]),
                    );
                    ev.group_key = None;
                    fx.signals.push(ev);
                }
            }
        }
        Ok(Some(row))
    }

    #[allow(clippy::too_many_arguments)]
    fn pr_signal(
        &self,
        repo: &RepoRow,
        pr: &PrRow,
        ty: &str,
        external_id: String,
        summary: String,
        actor: Option<Actor>,
        occurred: i64,
        failed: Value,
    ) -> SignalEvent {
        let ci_state = match pr.checks_state.as_str() {
            "success" => "passed",
            "failure" => "failed",
            "pending" => "pending",
            _ => "none",
        };
        let also = match ty {
            "github.check_passed" | "github.pr_ready" => {
                vec![steve_flow::change_request::CHECKS_PASSED.to_string()]
            }
            "github.check_failed" => vec![steve_flow::change_request::CHECKS_FAILED.to_string()],
            "github.pr_synchronized" => vec![steve_flow::change_request::UPDATED.to_string()],
            "github.pr_merged" => vec![steve_flow::change_request::MERGED.to_string()],
            "github.pr_closed" => vec![steve_flow::change_request::CLOSED.to_string()],
            _ => Vec::new(),
        };
        SignalEvent {
            type_key: ty.into(),
            external_id,
            occurred,
            thread_key: Some(format!("pr:{}", pr.id)),
            group_key: Some(format!("repo:{}", repo.id)),
            scope_ext_id: Some(repo.full_name.clone()),
            actor,
            summary: cut(&summary, 200),
            payload: json!({
                "platform": "github",
                "cr_id": pr.id,
                "repo_id": repo.id,
                "repo_name": repo.full_name,
                "head_branch": pr.head_ref,
                "base_branch": pr.base_ref,
                "default_branch": repo.default_branch,
                "is_draft": pr.draft,
                "ci_state": ci_state,
                "origin_item_id": pr.item_id,
                "repo": repo.full_name, "number": pr.number, "title": pr.title, "url": pr.url,
                "head_ref": pr.head_ref, "head_sha": pr.head_sha, "item_id": pr.item_id,
                "failed": failed, "ci_fail": Settings::of(&repo.settings).ci_fail,
            }),
            also,
            record_only: false,
        }
    }

    /// `pull_request_review`: the review state, and `github.review` on PRs Steve opened or that
    /// belong to an item.
    fn review(
        &self,
        tx: &mut steve_store::W<'_>,
        repo: &RepoRow,
        mut pr: PrRow,
        p: &Value,
        now: i64,
        fx: &mut Effects,
    ) -> Result<(), ApiError> {
        let r = &p["review"];
        let state = r["state"].as_str().unwrap_or_default().to_lowercase();
        let new_state = match (p["action"].as_str(), state.as_str()) {
            (Some("dismissed"), _) | (_, "dismissed") => "none",
            (_, "approved") => "approved",
            (_, "changes_requested") => "changes_requested",
            (_, "commented") if pr.review_state == "none" => "commented",
            _ => pr.review_state.as_str(),
        }
        .to_string();
        if new_state != pr.review_state {
            pr.review_state = new_state;
            pr.updated = pr.updated.max(now);
            steve_store::github::upsert_pr(tx, &pr)?;
            fx.gh.insert(pr.id.clone());
            if let Some(item) = &pr.item_id {
                tx.emit(steve_types::DomainEvent::from(
                    steve_types::WorkEvent::Item {
                        ws: pr.workspace_id.clone().into(),
                        id: {
                            let value: String = item.clone();
                            steve_types::ItemId::from(value)
                        },
                    },
                ));
            }
        }
        if p["action"].as_str() != Some("submitted") {
            return Ok(());
        }
        let (_, bot) = self.conn_login(tx, repo);
        let reviewer = s(&r["user"]["login"]);
        crate::attention::on_review_submitted(tx, repo, &pr, &reviewer, &mut fx.attention)?;
        let watched = pr.opened_by == "steve" || pr.item_id.is_some();
        let body = r["body"].as_str().unwrap_or_default().trim();
        let verb = match state.as_str() {
            "approved" => "批准了",
            "changes_requested" => "要求修改",
            "commented" if !body.is_empty() => "评论了",
            _ => return Ok(()),
        };
        if watched && reviewer != bot {
            let ext = format!("review:{}", r["id"].as_i64().unwrap_or_default());
            supplement(
                fx,
                &pr,
                &r["author_association"],
                &ext,
                format!("{reviewer} 在 PR #{} {verb}", pr.number),
                body,
            );
            let summary = format!("{reviewer} {verb} PR #{}", pr.number);
            let at = ts(&r["submitted_at"]).unwrap_or(now);
            let mut ev = self.pr_signal(
                repo,
                &pr,
                "github.review",
                ext,
                summary,
                actor(&r["user"]),
                at,
                json!([]),
            );
            ev.group_key = None;
            fx.signals.push(ev);
        }
        Ok(())
    }

    /// `issue_comment.created` on a PR linked to an item, not by Steve: `github.pr_comment`.
    /// Comment bodies are not stored.
    fn comment(
        &self,
        tx: &mut steve_store::W<'_>,
        repo: &RepoRow,
        p: &Value,
        fx: &mut Effects,
    ) -> Result<(), ApiError> {
        if p["issue"]["pull_request"].is_null() {
            return Ok(());
        }
        let Some(n) = p["issue"]["number"].as_i64() else {
            return Ok(());
        };
        let Some(pr) = steve_store::github::pr_by_number(tx, &repo.id, n)? else {
            return Ok(());
        };
        let (_, bot) = self.conn_login(tx, repo);
        let who = s(&p["comment"]["user"]["login"]);
        if pr.item_id.is_none() || who == bot {
            return Ok(());
        }
        let body = p["comment"]["body"].as_str().unwrap_or_default();
        let summary = format!("{who} 评论了 PR #{}：{}", pr.number, cut(body.trim(), 60));
        let ext = format!(
            "comment:{}",
            p["comment"]["id"].as_i64().unwrap_or_default()
        );
        supplement(
            fx,
            &pr,
            &p["comment"]["author_association"],
            &ext,
            format!("{who} 在 PR #{} 评论", pr.number),
            body.trim(),
        );
        let at = ts(&p["comment"]["created_at"]).unwrap_or_else(|| self.now());
        let mut ev = self.pr_signal(
            repo,
            &pr,
            "github.pr_comment",
            ext,
            summary,
            actor(&p["comment"]["user"]),
            at,
            json!([]),
        );
        ev.group_key = None;
        fx.signals.push(ev);
        Ok(())
    }

    /// `pull_request_review_comment.created` (a comment on a line) on a PR linked to an item, not by
    /// Steve: `github.review_comment`, and the comment for the item.
    fn review_comment(
        &self,
        tx: &mut steve_store::W<'_>,
        repo: &RepoRow,
        p: &Value,
        fx: &mut Effects,
    ) -> Result<(), ApiError> {
        let Some(n) = p["pull_request"]["number"].as_i64() else {
            return Ok(());
        };
        let Some(pr) = steve_store::github::pr_by_number(tx, &repo.id, n)? else {
            return Ok(());
        };
        let (_, bot) = self.conn_login(tx, repo);
        let c = &p["comment"];
        let who = s(&c["user"]["login"]);
        if pr.item_id.is_none() || who == bot {
            return Ok(());
        }
        let body = c["body"].as_str().unwrap_or_default().trim();
        let place = match (c["path"].as_str(), c["line"].as_i64()) {
            (Some(f), Some(l)) => format!("{f}:{l}"),
            (Some(f), None) => f.to_string(),
            _ => String::new(),
        };
        let ext = format!("review_comment:{}", c["id"].as_i64().unwrap_or_default());
        supplement(
            fx,
            &pr,
            &c["author_association"],
            &ext,
            format!("{who} 在 PR #{} 的 {place} 评论", pr.number),
            body,
        );
        let at = ts(&c["created_at"]).unwrap_or_else(|| self.now());
        let mut ev = self.pr_signal(
            repo,
            &pr,
            "github.review_comment",
            ext,
            format!(
                "{who} 在 {place} 评论了 PR #{}：{}",
                pr.number,
                cut(body, 60)
            ),
            actor(&c["user"]),
            at,
            json!([]),
        );
        ev.group_key = None;
        fx.signals.push(ev);
        Ok(())
    }

    /// Issues (not PRs listed as issues). `github.issue_opened` for issues opened since the repo
    /// was linked.
    fn sync_issue(
        &self,
        tx: &mut steve_store::W<'_>,
        repo: &RepoRow,
        v: &Value,
        sender: &Value,
        now: i64,
        fx: &mut Effects,
    ) -> Result<(), ApiError> {
        let Some(number) = v["number"].as_i64() else {
            return Ok(());
        };
        if !v["pull_request"].is_null() {
            return Ok(());
        }
        let prev = steve_store::github::issue_by_number(tx, &repo.id, number)?;
        let labels: Vec<String> = v["labels"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|l| l["name"].as_str().map(String::from))
                    .collect()
            })
            .unwrap_or_default();
        let created = ts(&v["created_at"]).unwrap_or(now);
        let row = IssueRow {
            id: prev
                .as_ref()
                .map(|i| i.id.clone())
                .unwrap_or_else(|| uid("ghi")),
            workspace_id: repo.workspace_id.clone(),
            repo_id: repo.id.clone(),
            number,
            title: cut(&s(&v["title"]), 500),
            url: s(&v["html_url"]),
            state: v["state"].as_str().unwrap_or("open").into(),
            labels,
            author_login: s(&v["user"]["login"]),
            author_account_id: prev.as_ref().and_then(|i| i.author_account_id.clone()),
            item_id: prev.as_ref().and_then(|i| i.item_id.clone()),
            created: prev.as_ref().map(|i| i.created).unwrap_or(created),
            updated: ts(&v["updated_at"]).unwrap_or(now),
        };
        if prev.as_ref() != Some(&row) {
            steve_store::github::upsert_issue(tx, &row)?;
            fx.gh.insert(row.id.clone());
        }
        crate::attention::sync_issue_attention(
            tx,
            repo,
            &row,
            v,
            sender["login"].as_str(),
            &mut fx.attention,
        )?;
        if prev.is_none() && row.state == "open" && created >= repo.created {
            fx.signals.push(SignalEvent {
                type_key: "github.issue_opened".into(),
                external_id: format!("issue_opened:{}", row.id),
                occurred: created,
                thread_key: Some(format!("issue:{}", row.id)),
                group_key: Some(format!("repo:{}", repo.id)),
                scope_ext_id: Some(repo.full_name.clone()),
                actor: actor(sender).or_else(|| actor(&v["user"])),
                summary: cut(
                    &format!("{} · #{} {}", repo.full_name, row.number, row.title),
                    200,
                ),
                payload: json!({
                    "repo": repo.full_name, "number": row.number, "title": row.title,
                    "url": row.url, "head_ref": null, "head_sha": null, "item_id": row.item_id,
                    "failed": [],
                }),
                also: Vec::new(),
                record_only: false,
            });
        }
        Ok(())
    }

    /// Upserts an issue Steve just created and links it to `item_id` without firing a spurious
    /// `github.issue_opened` automation signal.
    pub(crate) fn sync_issue_for_item(
        &self,
        tx: &mut steve_store::W<'_>,
        repo: &RepoRow,
        v: &Value,
        item_id: &str,
        now: i64,
        fx: &mut Effects,
    ) -> Result<Option<IssueRow>, ApiError> {
        let Some(number) = v["number"].as_i64() else {
            return Ok(None);
        };
        if !v["pull_request"].is_null() {
            return Ok(None);
        }
        let prev = steve_store::github::issue_by_number(tx, &repo.id, number)?;
        let labels: Vec<String> = v["labels"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|l| l["name"].as_str().map(String::from))
                    .collect()
            })
            .unwrap_or_default();
        let created = ts(&v["created_at"]).unwrap_or(now);
        let row = IssueRow {
            id: prev
                .as_ref()
                .map(|i| i.id.clone())
                .unwrap_or_else(|| uid("ghi")),
            workspace_id: repo.workspace_id.clone(),
            repo_id: repo.id.clone(),
            number,
            title: cut(&s(&v["title"]), 500),
            url: s(&v["html_url"]),
            state: v["state"].as_str().unwrap_or("open").into(),
            labels,
            author_login: s(&v["user"]["login"]),
            author_account_id: prev.as_ref().and_then(|i| i.author_account_id.clone()),
            item_id: Some(item_id.to_owned()),
            created: prev.as_ref().map(|i| i.created).unwrap_or(created),
            updated: ts(&v["updated_at"]).unwrap_or(now),
        };
        if prev.as_ref() != Some(&row) {
            steve_store::github::upsert_issue(tx, &row)?;
            fx.gh.insert(row.id.clone());
        }
        Ok(Some(row))
    }

    /// Check rows that may span commits (a `check_run` event plus whatever came with it).
    #[allow(clippy::too_many_arguments)]
    fn write_checks(
        &self,
        tx: &mut steve_store::W<'_>,
        repo: &RepoRow,
        rows: Vec<CheckRow>,
        branch: Option<&str>,
        fetched: &Fetched,
        now: i64,
        fx: &mut Effects,
    ) -> Result<(), ApplyTxError> {
        let mut by: BTreeMap<String, Vec<CheckRow>> = BTreeMap::new();
        for r in rows {
            by.entry(r.head_sha.clone()).or_default().push(r);
        }
        for (sha, rows) in by {
            self.write_checks_for(tx, repo, &sha, rows, branch, fetched, now, fx)?;
        }
        Ok(())
    }

    /// Writes one commit's checks, recomputes `checks_state` of its PRs, verifies live head SHAs
    /// (`#793`), and applies B-46 triage (Rules ①–⑤) before emitting signals, rerun proposals, or
    /// owner notices. Only heads positively verified as [`HeadState::Live`] may emit
    /// `github.check_failed`.
    #[allow(clippy::too_many_arguments)]
    fn write_checks_for(
        &self,
        tx: &mut steve_store::W<'_>,
        repo: &RepoRow,
        sha: &str,
        rows: Vec<CheckRow>,
        branch: Option<&str>,
        fetched: &Fetched,
        now: i64,
        fx: &mut Effects,
    ) -> Result<(), ApplyTxError> {
        use crate::ci_triage::{
            AutoRerunOutcome, CI_INFRA_STREAK_NOTICE_CODE, CheckEvidence, CiCardInvalidation,
            CiFailureOwner, GithubNoticeCode, InfraNoticeCloseReason, NoticeMetric,
            OWNER_PR_AUTO_RERUN_BUDGET, OwnedPrCiAction, OwnedPrCiFacts, SignalCheckOutcome,
            WriteCapability, build_ci_failure_prompt, cached_default_branch_head,
            ci_failure_external_id_for_branch, ci_failure_external_id_for_pr, classify_ci_failure,
            classify_owned_pr_ci_notice_suppression, close_repo_infra_streak_notices,
            decide_owned_pr_ci_action, default_branch_infra_streak_causal_key,
            effective_required_checks, evaluate_checks_for_signal,
            evaluate_checks_for_signal_with_context, expire_stale_ci_decisions, filter_gate_checks,
            has_emitted_ci_failure, is_auto_rerun_eligible_failure, is_sha_superseded,
            max_prior_run_reruns, merge_open_ci_item_proposal, open_or_merge_ci_rerun_decision,
            owner_pr_auto_reruns_used, record_default_branch_infra_streak,
            record_emitted_ci_failure, reserve_owner_pr_auto_rerun, resolve_pr_owner,
            store_required_checks, update_default_branch_head,
        };
        use steve_types::{CiFailureTarget, CiSuggestedAction};

        if sha.is_empty() {
            return Ok(());
        }
        let heads = &fetched.heads;
        let mut poll_state = steve_store::github::Repositories::new(tx)
            .poll_state(&repo.id)?
            .unwrap_or_else(|| repo.poll_state.clone());
        let mut poll_state_dirty = false;
        for (rule_branch, contexts) in &fetched.required_checks {
            store_required_checks(&mut poll_state, rule_branch, contexts, now);
            poll_state_dirty = true;
        }
        if let Some(live_sha) = heads.default_branch_head.as_deref()
            && update_default_branch_head(&mut poll_state, live_sha)
        {
            poll_state_dirty = true;
        }
        let mut repo_view = repo.clone();
        repo_view.poll_state = poll_state.clone();

        let before = steve_store::github::checks_for_sha(tx, &repo.id, sha)?;
        for r in &rows {
            // Unchanged rows are not rewritten (no churn on every poll).
            let same = before.iter().any(|b| {
                b.kind == r.kind
                    && b.ext_id == r.ext_id
                    && b.status == r.status
                    && b.conclusion == r.conclusion
                    && b.name == r.name
                    && (r.job_id.is_none() || b.job_id == r.job_id)
                    && (r.started.is_none() || b.started == r.started)
                    && (r.completed.is_none() || b.completed == r.completed)
            });
            if !same {
                steve_store::github::upsert_check(tx, r)?;
            }
        }
        let after = steve_store::github::checks_for_sha(tx, &repo.id, sha)?;
        let (raw_state, after_done) = checks_state(&after);
        let non_failing_settled = !after.is_empty()
            && raw_state == "none"
            && after_done
            && (before.is_empty() || checks_state(&before) != ("none", true));
        let settings = Settings::of(&repo.settings);

        fn build_evidence<'a>(
            failing: &[&'a CheckRow],
            ctx: &crate::ci_triage::RunTriageContext<'a>,
            fetched: &'a Fetched,
        ) -> Vec<CheckEvidence<'a>> {
            let aggregators = crate::ci_triage::dependent_aggregator_ext_ids(failing, Some(ctx));
            failing
                .iter()
                .map(|c| {
                    let (title, summary) = fetched
                        .output_text
                        .get(&c.ext_id)
                        .map(|(t, s)| (t.as_deref(), s.as_deref()))
                        .unwrap_or((None, None));
                    let annotations = fetched
                        .annotations
                        .get(&c.ext_id)
                        .map(Vec::as_slice)
                        .unwrap_or(&[]);
                    CheckEvidence {
                        check: c,
                        output_title: title,
                        output_summary: summary,
                        annotations,
                        is_aggregator: aggregators.contains(&c.ext_id),
                        is_timed_out: crate::ci_triage::is_structured_timeout_job(c, Some(ctx)),
                    }
                })
                .collect()
        }
        let pr_checks_state = |req: &BTreeSet<String>| -> &'static str {
            if req.is_empty() {
                return checks_state(&after).0;
            }
            let latest = latest_checks(&after);
            let scoped = filter_gate_checks(&latest, Some(req));
            let owned: Vec<CheckRow> = scoped.into_iter().cloned().collect();
            checks_state(&owned).0
        };

        let triage_ctx = crate::ci_triage::RunTriageContext {
            annotations: Some(&fetched.annotations),
            output_text: Some(&fetched.output_text),
            job_steps: Some(&fetched.job_steps),
            live_runs: Some(&fetched.live_runs),
            webhook_run_attempts: Some(&fetched.webhook_run_attempts),
            run_jobs: Some(&fetched.run_jobs),
            job_needs: Some(&fetched.job_needs),
            job_timeouts_ms: Some(&fetched.job_timeouts_ms),
            workflow_yaml_transient_errors: Some(&fetched.workflow_yaml_transient_errors),
        };
        let prs: Vec<PrRow> = steve_store::github::prs_with_head(tx, &repo.id, sha)?
            .into_iter()
            .filter(|p| p.state == "open")
            .collect();
        for mut pr in prs.clone() {
            let pr_state = heads.pr_state(pr.number, sha);
            let pr_req =
                effective_required_checks(&poll_state, &settings.required_checks, &pr.base_ref);
            let before_passed = matches!(
                evaluate_checks_for_signal(&before, Some(&pr_req)),
                SignalCheckOutcome::Passed
            );
            let after_eval =
                evaluate_checks_for_signal_with_context(&after, Some(&pr_req), Some(&triage_ctx));
            if pr_state == Some(HeadState::Superseded) {
                tracing::info!(
                    repo = %repo.full_name,
                    pr = pr.number,
                    sha,
                    "github check signal suppressed: PR head superseded"
                );
                expire_stale_ci_decisions(
                    tx,
                    &repo.workspace_id,
                    CiCardInvalidation::PrShaSuperseded {
                        repo: &repo.full_name,
                        number: pr.number,
                        stale_sha: sha,
                    },
                    now,
                )?;
                if let SignalCheckOutcome::Failed { failing } = &after_eval {
                    let external_id =
                        ci_failure_external_id_for_pr(&pr.id, sha, &fail_key_of(failing));
                    if !has_emitted_ci_failure(&poll_state, &external_id) {
                        fx.check_metrics.push(("pr", "superseded"));
                    }
                }
                continue;
            }
            let state = pr_checks_state(&pr_req);
            if pr.checks_state != state {
                pr.checks_state = state.into();
                pr.updated = pr.updated.max(now);
                steve_store::github::upsert_pr(tx, &pr)?;
                if let Some(item) = &pr.item_id {
                    tx.emit(steve_types::DomainEvent::from(
                        steve_types::WorkEvent::Item {
                            ws: pr.workspace_id.clone().into(),
                            id: {
                                let value: String = item.clone();
                                steve_types::ItemId::from(value)
                            },
                        },
                    ));
                }
            }
            fx.gh.insert(pr.id.clone());

            match after_eval {
                SignalCheckOutcome::Passed => {
                    expire_stale_ci_decisions(
                        tx,
                        &repo.workspace_id,
                        CiCardInvalidation::PrChecksPassed {
                            repo: &repo.full_name,
                            number: pr.number,
                            sha,
                        },
                        now,
                    )?;
                    crate::attention::on_pr_checks_passed(tx, repo, &pr, &mut fx.attention)?;
                    if !before_passed {
                        fx.check_metrics.push(("pr", "passed"));
                        fx.signals.push(self.pr_signal(
                            repo,
                            &pr,
                            "github.check_passed",
                            format!("checks:{}:{sha}:success", pr.id),
                            format!("PR #{} 检查通过", pr.number),
                            None,
                            now,
                            json!([]),
                        ));
                    } else if non_failing_settled {
                        fx.check_metrics.push(("pr", "non_failing"));
                    }
                }
                SignalCheckOutcome::Failed { failing } => {
                    let fail_key = fail_key_of(&failing);
                    let external_id = ci_failure_external_id_for_pr(&pr.id, sha, &fail_key);
                    if has_emitted_ci_failure(&poll_state, &external_id) {
                        continue;
                    }
                    if pr_state != Some(HeadState::Live) {
                        return Err(ApplyTxError::MissingHeads {
                            repo: Box::new(repo.clone()),
                            targets: vec![HeadTarget::Pr {
                                number: pr.number,
                                sha: sha.to_string(),
                            }],
                        });
                    }
                    let failed = failed_entries(&failing, Some(&fetched.annotations));
                    let names: Vec<&str> = failing.iter().map(|c| c.name.as_str()).collect();
                    let evidence = build_evidence(&failing, &triage_ctx, fetched);
                    let classification = classify_ci_failure(&evidence);
                    let owner = resolve_pr_owner(tx, &repo_view, &pr)?;
                    let prompt = build_ci_failure_prompt(
                        &repo.full_name,
                        CiFailureTarget::PullRequest {
                            number: pr.number,
                            title: (!pr.title.trim().is_empty()).then(|| pr.title.clone()),
                            branch: (!pr.head_ref.trim().is_empty()).then(|| pr.head_ref.clone()),
                        },
                        sha,
                        &pr.url,
                        &failing,
                        &classification,
                    );
                    let dedupe_key = prompt.ci_failure_dedupe_key();
                    let infra_reasons: Vec<&str> = classification
                        .infra_reasons
                        .iter()
                        .map(|r| r.as_str())
                        .collect();
                    let resolved_item_id = match &owner {
                        CiFailureOwner::Item { item_id } => Some(item_id.clone()),
                        _ => pr.item_id.clone(),
                    };
                    crate::attention::on_pr_checks_failed(
                        tx,
                        repo,
                        &pr,
                        resolved_item_id.as_deref(),
                        &mut fx.attention,
                    )?;
                    let mut ev = self.pr_signal(
                        repo,
                        &pr,
                        "github.check_failed",
                        external_id.clone(),
                        format!(
                            "{} · PR #{} 检查失败：{}",
                            repo.full_name,
                            pr.number,
                            names.join("、")
                        ),
                        None,
                        now,
                        json!(failed),
                    );
                    if let Some(obj) = ev.payload.as_object_mut() {
                        obj.insert("repo_id".into(), json!(repo.id));
                        obj.insert("item_id".into(), json!(resolved_item_id));
                        obj.insert("category".into(), json!(classification.category));
                        obj.insert(
                            "suggested_action".into(),
                            json!(classification.suggested_action),
                        );
                        obj.insert("infra_reasons".into(), json!(infra_reasons));
                        obj.insert("run_ids".into(), json!(classification.rerun_run_ids));
                        obj.insert("owner".into(), json!(owner));
                        obj.insert("dedupe_key".into(), json!(dedupe_key));
                    }
                    let wants_rerun = classification.suggested_action
                        == CiSuggestedAction::RerunFailedJobs
                        && !classification.rerun_run_ids.is_empty();
                    match owner {
                        CiFailureOwner::Item { .. } => {
                            // Routed to the linked item by `GhItemLink`; never opens a second item.
                        }
                        CiFailureOwner::External {
                            owner: owner_name,
                            notify_owner,
                            opened_by_workspace_user,
                        } => {
                            // Rule ④: PR already has an owner / external lane -> never open a new item.
                            ev.record_only = true;
                            let prior_reruns = max_prior_run_reruns(
                                &classification.rerun_run_ids,
                                &fetched.live_runs,
                                &fetched.webhook_run_attempts,
                            );
                            let local_used = owner_pr_auto_reruns_used(&poll_state, &pr.id, sha);
                            let effective_used = local_used.max(prior_reruns);
                            let write_capability =
                                match steve_modules::accounts::connections::may_write_in(
                                    tx,
                                    &repo.workspace_id,
                                    &repo.connection_id,
                                    Some(crate::adapters::WRITE_CAP),
                                )
                                .map_err(ApplyTxError::Api)?
                                {
                                    Err(
                                        steve_modules::accounts::connections::WriteRefusal::Never(
                                            _,
                                        ),
                                    ) => WriteCapability::Disabled,
                                    Ok(())
                                    | Err(
                                        steve_modules::accounts::connections::WriteRefusal::Later(
                                            _,
                                        ),
                                    ) => WriteCapability::Available,
                                };
                            let facts = OwnedPrCiFacts {
                                opened_by_workspace_user,
                                notify_owner,
                                category: classification.category,
                                infra_reasons: &classification.infra_reasons,
                                wants_rerun,
                                write_capability,
                                effective_reruns_used: effective_used,
                            };
                            match decide_owned_pr_ci_action(&facts) {
                                OwnedPrCiAction::AutoRerun => {
                                    let decision_payload = ev.payload.clone();
                                    let budget_used = reserve_owner_pr_auto_rerun(
                                        &mut poll_state,
                                        &pr.id,
                                        sha,
                                        effective_used,
                                        &external_id,
                                        now,
                                    );
                                    poll_state_dirty = true;
                                    if let Some(obj) = ev.payload.as_object_mut() {
                                        obj.insert(
                                            "auto_rerun".into(),
                                            json!({
                                                "budget_used": budget_used,
                                                "budget_limit": OWNER_PR_AUTO_RERUN_BUDGET,
                                            }),
                                        );
                                    }
                                    fx.auto_reruns.push(crate::after::AutoRerun {
                                        external_id: external_id.clone(),
                                        repo_id: repo.id.clone(),
                                        repo_full_name: repo.full_name.clone(),
                                        pr_id: pr.id.clone(),
                                        pr_number: pr.number,
                                        pr_url: pr.url.clone(),
                                        head_sha: sha.to_owned(),
                                        run_ids: classification.rerun_run_ids.clone(),
                                        budget_used,
                                        budget_limit: OWNER_PR_AUTO_RERUN_BUDGET,
                                        prompt: prompt.clone(),
                                        decision_payload,
                                        fail_key: fail_key.clone(),
                                    });
                                }
                                OwnedPrCiAction::AskOwnerRerun => {
                                    if opened_by_workspace_user
                                        && wants_rerun
                                        && is_auto_rerun_eligible_failure(
                                            classification.category,
                                            &classification.infra_reasons,
                                        )
                                        && write_capability == WriteCapability::Available
                                        && effective_used >= OWNER_PR_AUTO_RERUN_BUDGET
                                    {
                                        fx.auto_rerun_metrics
                                            .push(AutoRerunOutcome::BudgetExhausted);
                                    }
                                    open_or_merge_ci_rerun_decision(
                                        tx,
                                        repo,
                                        &prompt,
                                        &ev.payload,
                                        &fail_key,
                                    )?;
                                }
                                OwnedPrCiAction::SuppressNotice => {
                                    if notify_owner {
                                        let decision = classify_owned_pr_ci_notice_suppression(
                                            &poll_state,
                                            &pr,
                                        );
                                        fx.notice_metrics.push(decision.metric_label());
                                        tracing::debug!(
                                            repo = %repo.full_name,
                                            pr = pr.number,
                                            sha,
                                            owner = %owner_name,
                                            checks = %names.join(", "),
                                            reason = decision.metric_label(),
                                            "github PR owner CI notice suppressed"
                                        );
                                    }
                                }
                            }
                        }
                        CiFailureOwner::None => {
                            if wants_rerun {
                                open_or_merge_ci_rerun_decision(
                                    tx,
                                    repo,
                                    &prompt,
                                    &ev.payload,
                                    &fail_key,
                                )?;
                                ev.record_only = true;
                            } else if merge_open_ci_item_proposal(
                                tx,
                                &repo.workspace_id,
                                &prompt,
                                &ev.payload,
                            )?
                            .is_some()
                            {
                                ev.record_only = true;
                            }
                        }
                    }
                    let mut cr_repo = steve_store::change_requests::ChangeRequests(tx);
                    if cr_repo.get(&repo.workspace_id, &pr.id)?.is_some()
                        && cr_repo.set_stage_if_head(
                            &repo.workspace_id,
                            &pr.id,
                            sha,
                            steve_types::ChangeRequestStage::WaitingCi,
                            None,
                            None,
                            now,
                        )?
                    {
                        cr_repo.append_timeline(
                            &repo.workspace_id,
                            &pr.id,
                            steve_types::ChangeRequestStage::WaitingCi,
                            "checks_failed",
                            &ev.summary,
                            &json!({ "failed": failed }),
                            Some(sha),
                            "github",
                            now,
                        )?;
                    }
                    poll_state_dirty |= record_emitted_ci_failure(&mut poll_state, &external_id);
                    fx.triage_metrics.push((
                        "pr",
                        ci_category_label(classification.category),
                        ci_action_label(classification.suggested_action),
                    ));
                    fx.check_metrics.push(("pr", "failed"));
                    fx.signals.push(ev);
                }
                _ if non_failing_settled => {
                    fx.check_metrics.push(("pr", "non_failing"));
                }
                _ => {}
            }
        }

        if prs.is_empty() && branch == Some(repo.default_branch.as_str()) {
            let b = &repo.default_branch;
            let branch_req = effective_required_checks(&poll_state, &settings.required_checks, b);
            let before_passed = matches!(
                evaluate_checks_for_signal(&before, Some(&branch_req)),
                SignalCheckOutcome::Passed
            );
            let after_eval = evaluate_checks_for_signal_with_context(
                &after,
                Some(&branch_req),
                Some(&triage_ctx),
            );
            let live_head = heads
                .default_branch_head
                .as_deref()
                .or_else(|| cached_default_branch_head(&poll_state));
            match after_eval {
                SignalCheckOutcome::Passed => {
                    expire_stale_ci_decisions(
                        tx,
                        &repo.workspace_id,
                        CiCardInvalidation::BranchChecksPassed {
                            repo: &repo.full_name,
                            branch: b,
                            sha,
                        },
                        now,
                    )?;
                    if !before_passed {
                        let (dirty, _) = record_default_branch_infra_streak(
                            &mut poll_state,
                            b,
                            &format!("{sha}:passed"),
                            false,
                            true,
                        );
                        poll_state_dirty |= dirty;
                        let closed = close_repo_infra_streak_notices(
                            tx,
                            &repo.workspace_id,
                            &repo.id,
                            InfraNoticeCloseReason::Recovered,
                            now,
                        )?;
                        if closed > 0 {
                            fx.github_notice_metrics.push(NoticeMetric::closed_infra(
                                InfraNoticeCloseReason::Recovered,
                                closed,
                            ));
                        }
                        fx.check_metrics.push(("branch", "passed"));
                        fx.signals.push(SignalEvent {
                            type_key: "github.check_passed".into(),
                            external_id: format!("checks:{}:{b}:{sha}:success", repo.id),
                            occurred: now,
                            thread_key: Some(format!("branch:{}:{b}", repo.id)),
                            group_key: Some(format!("repo:{}", repo.id)),
                            scope_ext_id: Some(repo.full_name.clone()),
                            actor: None,
                            summary: cut(&format!("{} · {b} 检查通过", repo.full_name), 200),
                            payload: json!({
                                "repo": repo.full_name, "repo_id": repo.id, "number": null, "title": null,
                                "url": format!("https://github.com/{}/commit/{sha}", repo.full_name),
                                "head_ref": b, "head_sha": sha, "item_id": null, "failed": [],
                            }),
                            also: Vec::new(),
                            record_only: false,
                        });
                        fx.gh.insert(repo.id.clone());
                    } else if non_failing_settled {
                        fx.check_metrics.push(("branch", "non_failing"));
                    }
                }
                SignalCheckOutcome::Failed { failing } => {
                    let fail_key = fail_key_of(&failing);
                    let external_id =
                        ci_failure_external_id_for_branch(&repo.id, b, sha, &fail_key);
                    let branch_state = heads.branch_state(b, sha);
                    if branch_state == Some(HeadState::Superseded) {
                        expire_stale_ci_decisions(
                            tx,
                            &repo.workspace_id,
                            CiCardInvalidation::BranchShaSuperseded {
                                repo: &repo.full_name,
                                branch: b,
                                stale_sha: sha,
                            },
                            now,
                        )?;
                    }
                    if !has_emitted_ci_failure(&poll_state, &external_id) {
                        match branch_state {
                            Some(HeadState::Superseded) => {
                                tracing::info!(
                                    repo = %repo.full_name,
                                    branch = %b,
                                    sha,
                                    "github check signal suppressed: branch head superseded"
                                );
                                fx.check_metrics.push(("branch", "superseded"));
                            }
                            None => {
                                return Err(ApplyTxError::MissingHeads {
                                    repo: Box::new(repo.clone()),
                                    targets: vec![HeadTarget::Branch {
                                        branch: b.clone(),
                                        sha: sha.to_string(),
                                    }],
                                });
                            }
                            Some(HeadState::Live) => {
                                // Rule ② defense-in-depth against cached default-branch head.
                                if is_sha_superseded(sha, live_head) {
                                    fx.check_metrics.push(("branch", "superseded"));
                                } else {
                                    let failed =
                                        failed_entries(&failing, Some(&fetched.annotations));
                                    let names: Vec<&str> =
                                        failing.iter().map(|c| c.name.as_str()).collect();
                                    let evidence = build_evidence(&failing, &triage_ctx, fetched);
                                    let classification = classify_ci_failure(&evidence);
                                    let commit_url = format!(
                                        "https://github.com/{}/commit/{sha}",
                                        repo.full_name
                                    );
                                    let prompt = build_ci_failure_prompt(
                                        &repo.full_name,
                                        CiFailureTarget::Branch { name: b.clone() },
                                        sha,
                                        &commit_url,
                                        &failing,
                                        &classification,
                                    );
                                    let dedupe_key = prompt.ci_failure_dedupe_key();
                                    let infra_reasons: Vec<&str> = classification
                                        .infra_reasons
                                        .iter()
                                        .map(|r| r.as_str())
                                        .collect();
                                    let payload = json!({
                                        "repo": repo.full_name, "repo_id": repo.id, "number": null, "title": null,
                                        "url": commit_url, "head_ref": b, "head_sha": sha, "item_id": null,
                                        "failed": failed,
                                        "category": classification.category,
                                        "suggested_action": classification.suggested_action,
                                        "infra_reasons": infra_reasons,
                                        "run_ids": classification.rerun_run_ids,
                                        "owner": CiFailureOwner::None,
                                        "dedupe_key": dedupe_key,
                                    });
                                    let wants_rerun = classification.suggested_action
                                        == CiSuggestedAction::RerunFailedJobs
                                        && !classification.rerun_run_ids.is_empty();
                                    let mut record_only = false;
                                    if wants_rerun {
                                        let attempt_key = format!("{sha}:{fail_key}");
                                        let (dirty, alert_count) =
                                            record_default_branch_infra_streak(
                                                &mut poll_state,
                                                b,
                                                &attempt_key,
                                                true,
                                                false,
                                            );
                                        poll_state_dirty |= dirty;
                                        if let Some(count) = alert_count {
                                            let reasons_text = if infra_reasons.is_empty() {
                                                "timeout".to_owned()
                                            } else {
                                                infra_reasons.join(", ")
                                            };
                                            let text = steve_i18n::t!(
                                                "github.ci.consecutive_infra_alert",
                                                repo = repo.full_name,
                                                branch = b,
                                                count = count,
                                                reasons = reasons_text
                                            );
                                            let params = json!({
                                                "repo": repo.full_name,
                                                "branch": b,
                                                "count": count,
                                                "reasons": reasons_text,
                                            });
                                            let causal_key =
                                                default_branch_infra_streak_causal_key(&repo.id);
                                            steve_store::thread::post_notice_with_causal_key(
                                                tx,
                                                &repo.workspace_id,
                                                "system",
                                                "warn",
                                                &text,
                                                Some(CI_INFRA_STREAK_NOTICE_CODE),
                                                Some(&params),
                                                None,
                                                Some(&causal_key),
                                                false,
                                                now,
                                            )?;
                                            fx.github_notice_metrics.push(NoticeMetric::emitted(
                                                GithubNoticeCode::CiConsecutiveInfraAlert,
                                            ));
                                        }
                                        open_or_merge_ci_rerun_decision(
                                            tx, repo, &prompt, &payload, &fail_key,
                                        )?;
                                        record_only = true;
                                    } else {
                                        let (dirty, _) = record_default_branch_infra_streak(
                                            &mut poll_state,
                                            b,
                                            &format!("{sha}:code_fail"),
                                            false,
                                            true,
                                        );
                                        poll_state_dirty |= dirty;
                                        let closed = close_repo_infra_streak_notices(
                                            tx,
                                            &repo.workspace_id,
                                            &repo.id,
                                            InfraNoticeCloseReason::Reset,
                                            now,
                                        )?;
                                        if closed > 0 {
                                            fx.github_notice_metrics.push(
                                                NoticeMetric::closed_infra(
                                                    InfraNoticeCloseReason::Reset,
                                                    closed,
                                                ),
                                            );
                                        }
                                        if merge_open_ci_item_proposal(
                                            tx,
                                            &repo.workspace_id,
                                            &prompt,
                                            &payload,
                                        )?
                                        .is_some()
                                        {
                                            record_only = true;
                                        }
                                    }
                                    poll_state_dirty |=
                                        record_emitted_ci_failure(&mut poll_state, &external_id);
                                    fx.triage_metrics.push((
                                        "branch",
                                        ci_category_label(classification.category),
                                        ci_action_label(classification.suggested_action),
                                    ));
                                    fx.check_metrics.push(("branch", "failed"));
                                    fx.signals.push(SignalEvent {
                                        type_key: "github.check_failed".into(),
                                        external_id,
                                        occurred: now,
                                        thread_key: Some(format!("branch:{}:{b}", repo.id)),
                                        group_key: Some(format!("repo:{}", repo.id)),
                                        scope_ext_id: Some(repo.full_name.clone()),
                                        actor: None,
                                        summary: cut(
                                            &format!(
                                                "{} · {b} 检查失败：{}",
                                                repo.full_name,
                                                names.join("、")
                                            ),
                                            200,
                                        ),
                                        payload,
                                        also: Vec::new(),
                                        record_only,
                                    });
                                    fx.gh.insert(repo.id.clone());
                                }
                            }
                        }
                    }
                }
                _ if non_failing_settled => {
                    fx.check_metrics.push(("branch", "non_failing"));
                }
                _ => {}
            }
        }
        if poll_state_dirty {
            steve_store::github::Repositories::new(tx).set_poll_state(&repo.id, &poll_state)?;
        }
        Ok(())
    }
}

fn record_check_signal(scope: &'static str, outcome: &'static str) {
    metrics::counter!(
        "steve_github_check_signal_total",
        "scope" => scope,
        "outcome" => outcome,
    )
    .increment(1);
}

fn ci_category_label(category: steve_types::CiFailureCategory) -> &'static str {
    match category {
        steve_types::CiFailureCategory::Infrastructure => "infrastructure",
        steve_types::CiFailureCategory::CodeFailure => "code_failure",
        steve_types::CiFailureCategory::Unknown => "unknown",
    }
}

fn ci_action_label(action: steve_types::CiSuggestedAction) -> &'static str {
    match action {
        steve_types::CiSuggestedAction::RerunFailedJobs => "rerun_failed_jobs",
        steve_types::CiSuggestedAction::FixCode => "fix_code",
        steve_types::CiSuggestedAction::Investigate => "investigate",
    }
}

fn record_ci_triage(scope: &'static str, category: &'static str, action: &'static str) {
    metrics::counter!(
        "steve_github_ci_triage_total",
        "scope" => scope,
        "category" => category,
        "action" => action,
    )
    .increment(1);
}

fn record_ci_owner_notice(outcome: &'static str) {
    metrics::counter!(
        "steve_github_ci_owner_notice_total",
        "outcome" => outcome,
    )
    .increment(1);
}

/// Who may speak to an item through its PR: the repository's owner, members and collaborators.
/// Anyone else's comment stays a signal (as an IM thread passes on only its item's raiser and you).
const SAY_IN_REPO: [&str; 3] = ["OWNER", "MEMBER", "COLLABORATOR"];

/// The longest comment passed on to an item, in characters.
const SUPPLEMENT_MAX: usize = 4000;

/// Queues `body` for the PR's item when its author has a say in the repository: quoted, as text from
/// outside is for the agent.
fn supplement(
    fx: &mut Effects,
    pr: &PrRow,
    association: &Value,
    ext: &str,
    who: String,
    body: &str,
) {
    let (Some(item), Some(a)) = (&pr.item_id, association.as_str()) else {
        return;
    };
    if body.is_empty() || !SAY_IN_REPO.contains(&a) {
        return;
    }
    fx.supplements.push(crate::after::PrSupplement {
        item: item.clone(),
        external_id: ext.into(),
        text: format!(
            "GitHub：{who}（{}）：\n{}",
            pr.url,
            steve_modules::outbound::quote_untrusted(&cut(body, SUPPLEMENT_MAX))
        ),
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(name: &str, ext: &str, status: &str, conclusion: Option<&str>) -> CheckRow {
        CheckRow {
            repo_id: "ghr_1".into(),
            workspace_id: "default".into(),
            head_sha: "abc".into(),
            kind: "check_run".into(),
            ext_id: ext.into(),
            name: name.into(),
            status: status.into(),
            conclusion: conclusion.map(String::from),
            url: String::new(),
            run_id: None,
            job_id: None,
            summary: String::new(),
            started: None,
            completed: None,
            updated: 0,
        }
    }

    #[test]
    fn checks_state_follows_the_spec() {
        assert_eq!(checks_state(&[]), ("none", true));
        assert_eq!(settled(&[]), None);
        let ok = row("build", "1", "completed", Some("success"));
        let skip = row("lint", "2", "completed", Some("skipped"));
        let neutral = row("docs", "3", "completed", Some("neutral"));
        assert_eq!(
            checks_state(&[ok.clone(), skip.clone(), neutral.clone()]),
            ("success", true)
        );
        assert_eq!(settled(std::slice::from_ref(&skip)), Some("success"));
        assert_eq!(settled(std::slice::from_ref(&neutral)), Some("success"));
        assert!(failed_list(&[ok.clone(), skip.clone(), neutral.clone()]).is_empty());

        for non_failing in ["cancelled", "stale", "unknown_future_conclusion"] {
            let c = row("plugins (macos-15)", "20", "completed", Some(non_failing));
            assert_eq!(
                checks_state(std::slice::from_ref(&c)),
                ("none", true),
                "{non_failing}"
            );
            assert_eq!(
                checks_state(&[ok.clone(), c.clone()]),
                ("none", true),
                "{non_failing} with success"
            );
            assert_eq!(settled(&[ok.clone(), c.clone()]), None, "{non_failing}");
            assert!(failed_list(&[ok.clone(), c]).is_empty(), "{non_failing}");
        }

        let running = row("e2e", "4", "in_progress", None);
        assert_eq!(
            checks_state(&[ok.clone(), running.clone()]),
            ("pending", false)
        );
        let cancelled = row("plugins (macos-15)", "21", "completed", Some("cancelled"));
        assert_eq!(
            checks_state(&[cancelled.clone(), running]),
            ("pending", false)
        );

        for bad in ["failure", "timed_out", "action_required", "startup_failure"] {
            let f = row("e2e", "5", "completed", Some(bad));
            assert_eq!(
                checks_state(&[ok.clone(), f.clone()]),
                ("failure", true),
                "{bad}"
            );
            assert_eq!(settled(&[ok.clone(), f.clone()]), Some("failure"), "{bad}");
            assert_eq!(
                failed_list(&[ok.clone(), f.clone(), cancelled.clone()])
                    .iter()
                    .filter_map(|v| v["name"].as_str())
                    .collect::<Vec<_>>(),
                vec!["e2e"],
                "only real failures appear in failed_list for {bad}"
            );
            // failure wins over pending, but is not settled yet
            assert_eq!(
                checks_state(&[f, row("x", "6", "queued", None)]),
                ("failure", false)
            );
        }

        // Non-completed rows must never be classified as failure or passing even if conclusion is set.
        for incomplete in ["queued", "in_progress"] {
            for conclusion in ["failure", "startup_failure", "success"] {
                let pending = row("e2e", "40", incomplete, Some(conclusion));
                assert!(!row_is_failure(&pending), "{incomplete}/{conclusion}");
                assert!(!row_is_passing(&pending), "{incomplete}/{conclusion}");
                assert_eq!(
                    checks_state(std::slice::from_ref(&pending)),
                    ("pending", false),
                    "{incomplete}/{conclusion}"
                );
            }
        }

        // Judgement relies strictly on GitHub's structured conclusion, never check names or text.
        let named_failure_but_cancelled = CheckRow {
            summary: "error: build failed".into(),
            ..row("failure", "30", "completed", Some("cancelled"))
        };
        assert_eq!(checks_state(&[named_failure_but_cancelled]), ("none", true));
        let named_cancelled_but_failed = CheckRow {
            summary: "cancelled by concurrency".into(),
            ..row("cancelled", "31", "completed", Some("failure"))
        };
        assert_eq!(
            checks_state(&[named_cancelled_but_failed]),
            ("failure", true)
        );

        let status_pending = CheckRow {
            kind: "status".into(),
            ..row("ci/legacy", "ci/legacy", "in_progress", None)
        };
        assert_eq!(checks_state(&[ok, status_pending]), ("pending", false));
    }

    #[test]
    fn branch_ref_path_and_parse_branch_head_handle_edge_cases() {
        assert_eq!(
            branch_ref_path("Infranite/steve", "main"),
            "/repos/Infranite/steve/git/ref/heads/main"
        );
        assert_eq!(
            branch_ref_path("Infranite/steve", "release/v1.0#rc?a=1 b"),
            "/repos/Infranite/steve/git/ref/heads/release/v1.0%23rc%3Fa=1%20b"
        );

        let single = json!({
            "ref": "refs/heads/main",
            "object": { "type": "commit", "sha": "1111111111111111111111111111111111111111" }
        });
        assert_eq!(
            parse_branch_head(&single, "main"),
            Ok(BranchRefHead::Found(
                "1111111111111111111111111111111111111111".into()
            ))
        );

        let prefix_array = json!([
            {
                "ref": "refs/heads/main-v2",
                "object": { "type": "commit", "sha": "2222222222222222222222222222222222222222" }
            },
            {
                "ref": "refs/heads/main",
                "object": { "type": "commit", "sha": "3333333333333333333333333333333333333333" }
            }
        ]);
        assert_eq!(
            parse_branch_head(&prefix_array, "main"),
            Ok(BranchRefHead::Found(
                "3333333333333333333333333333333333333333".into()
            ))
        );

        let missing_array = json!([
            {
                "ref": "refs/heads/main-v2",
                "object": { "type": "commit", "sha": "2222222222222222222222222222222222222222" }
            }
        ]);
        assert_eq!(
            parse_branch_head(&missing_array, "main"),
            Ok(BranchRefHead::Missing)
        );
        assert_eq!(
            parse_branch_head(&json!([]), "main"),
            Ok(BranchRefHead::Missing)
        );
        assert_eq!(
            parse_branch_head(
                &json!({"ref": "refs/heads/main", "object": {"sha": ""}}),
                "main"
            ),
            Err(crate::api::GhError::Decode)
        );
        assert_eq!(
            parse_branch_head(
                &json!({"ref": "refs/heads/main-v2", "object": {"sha": "2222"}}),
                "main"
            ),
            Err(crate::api::GhError::Decode)
        );
        assert_eq!(
            parse_branch_head(&Value::Null, "main"),
            Err(crate::api::GhError::Decode)
        );
    }

    #[test]
    fn parse_pr_head_head_snapshot_and_transient_errors_fail_closed() {
        assert_eq!(
            parse_pr_head(&json!({
                "state": "open",
                "head": {"sha": "1111111111111111111111111111111111111111"}
            })),
            Ok(PrRefHead::Open(
                "1111111111111111111111111111111111111111".into()
            ))
        );
        assert_eq!(
            parse_pr_head(&json!({"state": "closed", "head": {"sha": ""}})),
            Ok(PrRefHead::Closed)
        );
        assert_eq!(
            parse_pr_head(&json!({"state": "open", "head": {"sha": ""}})),
            Err(crate::api::GhError::Decode)
        );
        assert_eq!(parse_pr_head(&json!({})), Err(crate::api::GhError::Decode));

        let mut heads = HeadSnapshot::default();
        assert_eq!(heads.branch_state("main", "sha1"), None);
        assert_eq!(heads.pr_state(12, "sha1"), None);
        heads.insert_branch("main", "sha1", HeadState::Live);
        heads.insert_branch("main", "sha0", HeadState::Superseded);
        heads.insert_pr(12, "sha1", HeadState::Live);
        heads.insert_pr(12, "sha0", HeadState::Superseded);
        assert_eq!(heads.branch_state("main", "sha1"), Some(HeadState::Live));
        assert_eq!(
            heads.branch_state("main", "sha0"),
            Some(HeadState::Superseded)
        );
        assert_eq!(heads.branch_state("main", "sha2"), None);
        assert_eq!(heads.pr_state(12, "sha1"), Some(HeadState::Live));
        assert_eq!(heads.pr_state(12, "sha0"), Some(HeadState::Superseded));
        assert_eq!(heads.pr_state(12, "sha2"), None);

        assert!(is_transient_gh_error(&crate::api::GhError::Network));
        assert!(is_transient_gh_error(&crate::api::GhError::Unreachable));
        assert!(is_transient_gh_error(&crate::api::GhError::RateLimited {
            wait_secs: 5
        }));
        assert!(is_transient_gh_error(&crate::api::GhError::Status {
            status: 503,
            message: "unavailable".into()
        }));
        assert!(is_transient_gh_error(&crate::api::GhError::Token(
            ProviderError::Transient("mint 503".into())
        )));

        assert!(!is_transient_gh_error(&crate::api::GhError::Unauthorized));
        assert!(!is_transient_gh_error(&crate::api::GhError::Decode));
        assert!(!is_transient_gh_error(&crate::api::GhError::Status {
            status: 403,
            message: "forbidden".into()
        }));
        assert!(!is_transient_gh_error(&crate::api::GhError::Status {
            status: 404,
            message: "not found".into()
        }));
        assert!(!is_transient_gh_error(&crate::api::GhError::Token(
            ProviderError::Auth("bad key".into())
        )));
    }

    #[test]
    fn a_rerun_replaces_the_failed_run() {
        let failed = row("build", "10", "completed", Some("failure"));
        let rerun = row("build", "11", "completed", Some("success"));
        assert_eq!(checks_state(&[failed.clone(), rerun]), ("success", true));
        let queued = row("build", "12", "queued", None);
        assert_eq!(checks_state(&[failed, queued]), ("pending", false));
    }

    #[test]
    fn actions_ids_from_urls() {
        assert_eq!(
            actions_ids("https://github.com/o/r/actions/runs/8001/job/9001"),
            (Some(8001), Some(9001))
        );
        assert_eq!(actions_ids("https://ci.example/build/1"), (None, None));
    }

    #[test]
    fn mergeable_states() {
        assert_eq!(mergeable(&json!("clean")).as_deref(), Some("clean"));
        assert_eq!(mergeable(&json!("dirty")).as_deref(), Some("dirty"));
        assert_eq!(mergeable(&json!("behind")).as_deref(), Some("blocked"));
        assert_eq!(mergeable(&json!("unknown")).as_deref(), Some("unknown"));
        assert_eq!(mergeable(&Value::Null), None);
    }

    #[test]
    fn extract_job_step_facts_collects_timed_out_failed_and_cancelled_steps() {
        let empty = extract_job_step_facts(&json!({"steps": []}));
        assert!(!empty.has_steps);
        assert!(!empty.has_failed_step);
        assert!(!empty.has_cancelled_step);
        assert!(!empty.has_timed_out_step);

        let timed_out = extract_job_step_facts(&json!({
            "steps": [
                {"name": "Checkout", "conclusion": "success"},
                {"name": "Slow step", "conclusion": "timed_out"}
            ]
        }));
        assert!(timed_out.has_steps);
        assert!(!timed_out.has_failed_step);
        assert!(!timed_out.has_cancelled_step);
        assert!(timed_out.has_timed_out_step);

        let mixed = extract_job_step_facts(&json!({
            "steps": [
                {"name": "Build", "conclusion": "failure"},
                {"name": "Test", "conclusion": "cancelled"}
            ]
        }));
        assert!(mixed.has_steps);
        assert!(mixed.has_failed_step);
        assert!(mixed.has_cancelled_step);
        assert!(!mixed.has_timed_out_step);
    }

    #[test]
    fn floor_to_github_sec_ms_matches_github_second_precision() {
        let local_ms = 1_796_722_554_054;
        let floored = floor_to_github_sec_ms(local_ms);
        assert_eq!(floored, 1_796_722_554_000);
        // Same-second GitHub `updated_at` is treated as fresh (`>=`).
        assert!(1_796_722_554_000 >= floored);
        // Strictly older second remains rejected (`<`).
        assert!(1_796_722_553_000 < floored);
    }
}
