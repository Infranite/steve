//! Deterministic CI failure triage (B-46):
//! 1. Deduplicate per `(repo, PR/branch, head_sha)` and merge subsequent updates into the same card.
//! 2. Reuse [`crate::sync::CheckConclusion::is_failure`] as the single source of truth for
//!    actionable failures (`failure`, `timed_out`, `action_required`, `startup_failure`);
//!    `cancelled`, `skipped`, `stale`, `neutral`, and superseded commits never trigger proposals.
//! 3. Classify infrastructure failures from structured GitHub fields and platform annotations using
//!    a typed rule table, proposing `rerun_failed_jobs` (and alerting maintainers on consecutive
//!    default-branch infrastructure failures); when unsure, classify as `Unknown` and treat as real.
//! 4. Detect existing PR owners (linked item, active delivery ref, workspace owner / external lane,
//!    explicit assignees, draft WIP) so owned PRs forward summaries instead of opening new items.
//! 5. Scope check evaluation to repository-declared required/gate checks (rulesets, branch
//!    protection, or repo `settings.required_checks`) plus failing/pending same-workflow-run
//!    dependencies, ignoring non-gate checks and optional failures when required checks passed.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use steve_store::github::{CheckRow, PrRow, RepoRow};
use steve_store::{DecisionRows, NewDecision, Read, Result as StoreResult, W};
use steve_types::{
    CiFailedCheck, CiFailureCategory, CiFailureTarget, CiSuggestedAction, DecisionPrompt,
    DecisionStatus,
};

use crate::sync::{CheckConclusion, latest_checks, row_is_failure, row_is_passing};

/// Cache TTL for repository-declared required status checks stored in `gh_repos.poll_state`.
pub const REQUIRED_CHECKS_TTL_MS: i64 = 10 * 60_000;
/// Maximum number of owner-configured `settings.required_checks` entries.
pub const REQUIRED_CHECKS_MAX_COUNT: usize = 64;
/// Maximum character length of one configured required check name.
pub const REQUIRED_CHECK_NAME_MAX_CHARS: usize = 200;
/// Maximum failing check runs whose annotations are fetched during a single sync event.
pub const MAX_ANNOTATIONS_FETCH_PER_SYNC: usize = 10;
/// Maximum failing Actions workflow runs inspected per sync for run conclusion and job steps.
pub const MAX_RUNS_INSPECT_PER_SYNC: usize = 4;
/// Substring written by GitHub Actions on the platform annotation when a job waited out its queue
/// without acquiring a hosted runner (matches `scripts/rerun-unacquired.py::UNACQUIRED`).
pub const UNACQUIRED_ANNOTATION: &str = "not acquired by Runner";
/// Substring written by GitHub Actions on the platform annotation when a job is cancelled because
/// it exceeded its configured `timeout-minutes` (or runner maximum execution time), e.g.
/// `"The job has exceeded the maximum execution time of 45m0s"`.
pub const MAX_EXECUTION_TIME_ANNOTATION: &str = "has exceeded the maximum execution time of";
/// Default workflow gate check that runs with `if: always()` even on cancelled/unacquired runs
/// (matches `scripts/rerun-unacquired.py::GATE`).
pub const DEFAULT_GATE_CHECK: &str = "CI gate";
/// Page size for GitHub check-run annotations requests.
pub const ANNOTATIONS_PER_PAGE: usize = 50;
/// Number of consecutive default-branch infrastructure failures before alerting the maintainer.
pub const CONSECUTIVE_INFRA_ALERT_THRESHOLD: u64 = 2;
/// `decisions.subject_type` for infrastructure rerun proposals (no repair item created).
pub const CI_RERUN_SUBJECT: &str = "gh_ci_rerun";
/// Number of recent settled proposals inspected when deduplicating CI cards.
pub const CI_DEDUPE_SCAN_LIMIT: u64 = 200;
/// Maximum characters retained in the collapsible raw-JSON details of a CI proposal card.
pub const CI_RAW_DETAIL_MAX_CHARS: usize = 16_384;
/// Maximum recently emitted `github.check_failed` external IDs retained per repo in `poll_state`.
pub const MAX_EMITTED_CI_FAILURES: usize = 128;
/// Maximum open-PR entries retained per repo in `poll_state["pr_ci_notices"]`.
pub const MAX_PR_CI_NOTICES: usize = 128;
/// `gh_repos.poll_state` key tracking the canonical failing check-name set last announced per PR.
const PR_CI_NOTICES_KEY: &str = "pr_ci_notices";

/// Structured GitHub check-run annotation returned by `GET /repos/{o}/{r}/check-runs/{id}/annotations`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CheckAnnotation {
    pub path: String,
    pub annotation_level: String,
    pub title: String,
    pub message: String,
}

impl CheckAnnotation {
    /// Platform/runner annotations from GitHub Actions attach to empty path or `.github`.
    /// Source-file annotations point to real repository files (`src/...`, `web/...`, etc.).
    pub fn is_platform_path(&self) -> bool {
        let p = self.path.trim();
        p.is_empty() || p == ".github" || p.starts_with(".github/")
    }

    /// True when this annotation explicitly identifies a code error on a repository source file.
    pub fn is_source_code_failure(&self) -> bool {
        !self.is_platform_path() && self.annotation_level.eq_ignore_ascii_case("failure")
    }
}

/// Parses the JSON array from `GET /repos/{o}/{r}/check-runs/{id}/annotations`.
pub fn parse_annotations(body: &Value) -> Vec<CheckAnnotation> {
    body.as_array()
        .map(|arr| {
            arr.iter()
                .map(|a| CheckAnnotation {
                    path: a["path"].as_str().unwrap_or_default().trim().to_owned(),
                    annotation_level: a["annotation_level"]
                        .as_str()
                        .unwrap_or_default()
                        .trim()
                        .to_owned(),
                    title: a["title"].as_str().unwrap_or_default().trim().to_owned(),
                    message: a["message"].as_str().unwrap_or_default().trim().to_owned(),
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Deterministic infrastructure failure cause identified from the typed rule table.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InfraReason {
    RunnerNotAcquired,
    RunnerLostCommunication,
    RunnerShutdown,
    ActionsServiceError,
    ArtifactServiceError,
    ActionDownloadError,
    TokenExpired,
    GitHubUpstreamHttpError,
}

impl InfraReason {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::RunnerNotAcquired => "runner_not_acquired",
            Self::RunnerLostCommunication => "runner_lost_communication",
            Self::RunnerShutdown => "runner_shutdown",
            Self::ActionsServiceError => "actions_service_error",
            Self::ArtifactServiceError => "artifact_service_error",
            Self::ActionDownloadError => "action_download_error",
            Self::TokenExpired => "token_expired",
            Self::GitHubUpstreamHttpError => "github_upstream_http_error",
        }
    }
}

struct InfraRule {
    reason: InfraReason,
    /// Canonical lowercase platform/runner phrase (matched only on platform evidence).
    needle: &'static str,
}

/// Typed classification table for GitHub Actions runner/platform infrastructure failures.
/// Matched exclusively against structured check output and platform annotations (never free-form
/// guesses over arbitrary test output).
const INFRA_RULES: &[InfraRule] = &[
    InfraRule {
        reason: InfraReason::RunnerNotAcquired,
        needle: "the job was not acquired by runner",
    },
    InfraRule {
        reason: InfraReason::RunnerNotAcquired,
        needle: "failed because it was not acquired",
    },
    InfraRule {
        reason: InfraReason::RunnerNotAcquired,
        needle: "waiting for a runner to pick up this job",
    },
    InfraRule {
        reason: InfraReason::RunnerLostCommunication,
        needle: "lost communication with the server",
    },
    InfraRule {
        reason: InfraReason::RunnerShutdown,
        needle: "the runner has received a shutdown signal",
    },
    InfraRule {
        reason: InfraReason::ActionsServiceError,
        needle: "github actions service encountered an internal error",
    },
    InfraRule {
        reason: InfraReason::ActionsServiceError,
        needle: "an internal error occurred while processing your request",
    },
    InfraRule {
        reason: InfraReason::ArtifactServiceError,
        needle: "unable to download artifact",
    },
    InfraRule {
        reason: InfraReason::ArtifactServiceError,
        needle: "failed to upload artifact",
    },
    InfraRule {
        reason: InfraReason::ArtifactServiceError,
        needle: "artifact service responded",
    },
    InfraRule {
        reason: InfraReason::ArtifactServiceError,
        needle: "upload artifact failed",
    },
    InfraRule {
        reason: InfraReason::ArtifactServiceError,
        needle: "artifact download failed",
    },
    InfraRule {
        reason: InfraReason::ArtifactServiceError,
        needle: "timed out while waiting for artifact",
    },
    InfraRule {
        reason: InfraReason::ActionDownloadError,
        needle: "failed to download action",
    },
    InfraRule {
        reason: InfraReason::ActionDownloadError,
        needle: "missing download info for",
    },
    InfraRule {
        reason: InfraReason::TokenExpired,
        needle: "the token has expired",
    },
    InfraRule {
        reason: InfraReason::TokenExpired,
        needle: "github token has expired",
    },
    InfraRule {
        reason: InfraReason::TokenExpired,
        needle: "could not refresh token",
    },
    InfraRule {
        reason: InfraReason::GitHubUpstreamHttpError,
        needle: "status code 618",
    },
    InfraRule {
        reason: InfraReason::GitHubUpstreamHttpError,
        needle: "http status 618",
    },
    InfraRule {
        reason: InfraReason::GitHubUpstreamHttpError,
        needle: "returned 618",
    },
    InfraRule {
        reason: InfraReason::GitHubUpstreamHttpError,
        needle: "status code 502",
    },
    InfraRule {
        reason: InfraReason::GitHubUpstreamHttpError,
        needle: "status code 503",
    },
    InfraRule {
        reason: InfraReason::GitHubUpstreamHttpError,
        needle: "status code 504",
    },
    InfraRule {
        reason: InfraReason::GitHubUpstreamHttpError,
        needle: "http status 502",
    },
    InfraRule {
        reason: InfraReason::GitHubUpstreamHttpError,
        needle: "http status 503",
    },
    InfraRule {
        reason: InfraReason::GitHubUpstreamHttpError,
        needle: "http status 504",
    },
];

/// Structured evidence collected for one actionable failing check.
#[derive(Debug, Clone)]
pub struct CheckEvidence<'a> {
    pub check: &'a CheckRow,
    pub output_title: Option<&'a str>,
    pub output_summary: Option<&'a str>,
    pub annotations: &'a [CheckAnnotation],
}

/// Deterministic classification output for a failing commit's checks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CiClassification {
    pub category: CiFailureCategory,
    pub suggested_action: CiSuggestedAction,
    pub infra_reasons: Vec<InfraReason>,
    pub rerun_run_ids: Vec<i64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PerCheckClass {
    Infrastructure(InfraReason),
    TimedOut,
    CodeFailure,
    Unknown,
}

fn match_infra_text(text: &str) -> Option<InfraReason> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    INFRA_RULES
        .iter()
        .find(|rule| lower.contains(rule.needle))
        .map(|rule| rule.reason)
}

fn contains_max_execution_time_phrase(text: &str) -> bool {
    text.to_ascii_lowercase()
        .contains(MAX_EXECUTION_TIME_ANNOTATION)
}

/// True when structured platform annotations or check output report that the job hit its execution
/// time limit (`timeout-minutes` / runner maximum execution time).
pub fn has_max_execution_time_evidence(
    check: &CheckRow,
    output_title: Option<&str>,
    output_summary: Option<&str>,
    annotations: &[CheckAnnotation],
) -> bool {
    annotations.iter().any(|a| {
        a.is_platform_path()
            && (contains_max_execution_time_phrase(&a.title)
                || contains_max_execution_time_phrase(&a.message))
    }) || contains_max_execution_time_phrase(&check.summary)
        || output_title.is_some_and(contains_max_execution_time_phrase)
        || output_summary.is_some_and(contains_max_execution_time_phrase)
}

fn classify_one(ev: &CheckEvidence<'_>) -> PerCheckClass {
    if ev.check.conclusion.as_deref() == Some("timed_out")
        || has_max_execution_time_evidence(
            ev.check,
            ev.output_title,
            ev.output_summary,
            ev.annotations,
        )
    {
        return PerCheckClass::TimedOut;
    }
    for ann in ev.annotations {
        if ann.is_platform_path()
            && let Some(reason) =
                match_infra_text(&ann.title).or_else(|| match_infra_text(&ann.message))
        {
            return PerCheckClass::Infrastructure(reason);
        }
    }
    if let Some(reason) = match_infra_text(&ev.check.summary)
        .or_else(|| ev.output_title.and_then(match_infra_text))
        .or_else(|| ev.output_summary.and_then(match_infra_text))
    {
        return PerCheckClass::Infrastructure(reason);
    }
    if ev
        .annotations
        .iter()
        .any(CheckAnnotation::is_source_code_failure)
    {
        return PerCheckClass::CodeFailure;
    }
    PerCheckClass::Unknown
}

/// Classifies a commit's actionable failing checks deterministically.
/// - All checks matched as infrastructure -> `Infrastructure` + `RerunFailedJobs` (if Actions `run_id`
///   exists, else `Investigate`).
/// - All checks timed out (`conclusion == "timed_out"` or cancelled at `timeout-minutes` with
///   [`MAX_EXECUTION_TIME_ANNOTATION`], optionally alongside infrastructure) -> `Timeout` +
///   `Investigate`.
/// - Any source-file failure annotation -> `CodeFailure` + `FixCode`.
/// - Otherwise (unsure) -> `Unknown` + `FixCode` (treated as a real failure).
pub fn classify_ci_failure(evidence: &[CheckEvidence<'_>]) -> CiClassification {
    let rerun_run_ids: Vec<i64> = evidence
        .iter()
        .filter_map(|e| e.check.run_id)
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    if evidence.is_empty() {
        return CiClassification {
            category: CiFailureCategory::Unknown,
            suggested_action: CiSuggestedAction::FixCode,
            infra_reasons: Vec::new(),
            rerun_run_ids,
        };
    }

    let mut classes = Vec::with_capacity(evidence.len());
    let mut non_gate_classes = Vec::with_capacity(evidence.len());
    let mut infra_set = BTreeSet::new();
    for ev in evidence {
        let c = classify_one(ev);
        if let PerCheckClass::Infrastructure(reason) = c {
            infra_set.insert(reason);
        }
        let pure_gate = is_gate_aggregator(&ev.check.name)
            && !ev
                .annotations
                .iter()
                .any(CheckAnnotation::is_source_code_failure);
        if !pure_gate {
            non_gate_classes.push(c);
        }
        classes.push(c);
    }
    let effective = if non_gate_classes.is_empty() {
        classes.as_slice()
    } else {
        non_gate_classes.as_slice()
    };
    let infra_reasons: Vec<InfraReason> = infra_set.into_iter().collect();
    let can_rerun = !rerun_run_ids.is_empty();

    if effective
        .iter()
        .all(|c| matches!(c, PerCheckClass::Infrastructure(_)))
    {
        return CiClassification {
            category: CiFailureCategory::Infrastructure,
            suggested_action: if can_rerun {
                CiSuggestedAction::RerunFailedJobs
            } else {
                CiSuggestedAction::Investigate
            },
            infra_reasons,
            rerun_run_ids,
        };
    }

    if effective.iter().all(|c| {
        matches!(
            c,
            PerCheckClass::TimedOut | PerCheckClass::Infrastructure(_)
        )
    }) {
        return CiClassification {
            category: CiFailureCategory::Timeout,
            suggested_action: CiSuggestedAction::Investigate,
            infra_reasons,
            rerun_run_ids,
        };
    }

    if classes
        .iter()
        .any(|c| matches!(c, PerCheckClass::CodeFailure))
    {
        return CiClassification {
            category: CiFailureCategory::CodeFailure,
            suggested_action: CiSuggestedAction::FixCode,
            infra_reasons,
            rerun_run_ids,
        };
    }

    CiClassification {
        category: CiFailureCategory::Unknown,
        suggested_action: CiSuggestedAction::FixCode,
        infra_reasons,
        rerun_run_ids,
    }
}

/// True when `name` is a workflow gate/aggregator check (such as `CI gate`) that runs with
/// `if: always()` solely to summarize upstream jobs in the same workflow run.
pub fn is_gate_aggregator(name: &str) -> bool {
    let lower = name.trim().to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "ci gate" | "ci-gate" | "ci_gate" | "merge gate" | "merge-gate" | "merge_gate"
    )
}

/// Extracts `RUNNER` from `"{job} ({RUNNER})"` or `"{job} ({RUNNER}, ...)"`, matching
/// `scripts/rerun-unacquired.py::platform(name, job)`.
pub fn platform_of_job<'a>(name: &'a str, job: &str) -> Option<&'a str> {
    let rest = name.trim().strip_prefix(job)?.strip_prefix(" (")?;
    let inner = rest.strip_suffix(')')?;
    if inner.contains('(') || inner.contains(')') {
        return None;
    }
    let runner = match inner.split_once(", ") {
        Some((r, _)) => r,
        None if !inner.contains(',') => inner,
        None => return None,
    };
    (!runner.is_empty()).then_some(runner)
}

/// Live state of an Actions workflow run's latest attempt from `GET /repos/{o}/{r}/actions/runs/{id}`
/// (matching `ops/cut-release.py`, which always evaluates a run's latest attempt).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LiveRunState {
    pub status: Option<String>,
    pub conclusion: Option<String>,
    pub run_attempt: Option<u64>,
}

/// Supplementary per-sync run metadata used to suppress non-failure runs:
/// - superseded earlier attempts when a newer attempt of the same run is queued, running, or passed,
/// - manually or concurrency-cancelled workflow runs whose `if: always()` gate check failed, and
/// - unacquired hosted-runner runs matching `scripts/rerun-unacquired.py` (no step ran +
///   `"not acquired by Runner"` annotation, with every other failed/cancelled job being a gate
///   or starved `rust (RUNNER)` aggregator).
#[derive(Debug, Default)]
pub struct RunTriageContext<'a> {
    pub annotations: Option<&'a BTreeMap<String, Vec<CheckAnnotation>>>,
    pub output_text: Option<&'a BTreeMap<String, (Option<String>, Option<String>)>>,
    /// `true` = Actions job ran at least one step (`steps` non-empty); `false` = `steps: []`.
    pub job_has_steps: Option<&'a BTreeMap<String, bool>>,
    /// Live latest-attempt workflow run state (`status`, `conclusion`, `run_attempt`) keyed by
    /// Actions `run_id`.
    pub live_runs: Option<&'a BTreeMap<i64, LiveRunState>>,
    /// `workflow_run.run_attempt` from the incoming webhook payload (if any), used to detect
    /// delayed webhooks from an earlier attempt superseded by a newer `live_runs[rid].run_attempt`.
    pub webhook_run_attempts: Option<&'a BTreeMap<i64, u64>>,
    /// Complete latest-attempt Actions job rows fetched from `/actions/runs/{run_id}/jobs` for
    /// failing workflow runs.
    pub run_jobs: Option<&'a BTreeMap<i64, Vec<CheckRow>>>,
}

fn contains_unacquired_phrase(text: &str) -> bool {
    text.to_ascii_lowercase()
        .contains(&UNACQUIRED_ANNOTATION.to_ascii_lowercase())
}

fn is_unacquired_job(c: &CheckRow, ctx: Option<&RunTriageContext<'_>>) -> bool {
    if c.status != "completed" || c.run_id.is_none() {
        return false;
    }
    // Same `FAILED` conclusion set as `scripts/rerun-unacquired.py:35`.
    if !matches!(
        c.conclusion.as_deref(),
        Some("failure" | "cancelled" | "timed_out" | "startup_failure")
    ) {
        return false;
    }
    let Some(cx) = ctx else {
        return false;
    };
    // `scripts/rerun-unacquired.py`: must positively observe empty `steps` (`steps: []`) from
    // `/actions/runs/{id}/jobs`; if `/jobs` was unavailable (`None`) or any step ran (`Some(true)`),
    // NEVER treat the job as unacquired.
    if cx.job_has_steps.and_then(|m| m.get(&c.ext_id)).copied() != Some(false) {
        return false;
    }
    let ann_hit = cx
        .annotations
        .and_then(|m| m.get(&c.ext_id))
        .is_some_and(|anns| {
            anns.iter().any(|a| {
                a.is_platform_path()
                    && (contains_unacquired_phrase(&a.message)
                        || contains_unacquired_phrase(&a.title))
            })
        });
    if ann_hit {
        return true;
    }
    if contains_unacquired_phrase(&c.summary) {
        return true;
    }
    cx.output_text
        .and_then(|m| m.get(&c.ext_id))
        .is_some_and(|(title, summary)| {
            title.as_deref().is_some_and(contains_unacquired_phrase)
                || summary.as_deref().is_some_and(contains_unacquired_phrase)
        })
}

/// True when `c` is a GitHub Actions job that was marked `conclusion = "cancelled"` because it
/// exceeded its execution time limit (`timeout-minutes` / [`MAX_EXECUTION_TIME_ANNOTATION`]),
/// distinct from unacquired runners and manually cancelled jobs.
pub fn is_timeout_cancelled_job(c: &CheckRow, ctx: Option<&RunTriageContext<'_>>) -> bool {
    if c.status != "completed" || c.run_id.is_none() || c.conclusion.as_deref() != Some("cancelled")
    {
        return false;
    }
    let Some(cx) = ctx else {
        return false;
    };
    if is_unacquired_job(c, ctx) {
        return false;
    }
    let anns = cx
        .annotations
        .and_then(|m| m.get(&c.ext_id))
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let (title, summary) = cx
        .output_text
        .and_then(|m| m.get(&c.ext_id))
        .map(|(t, s)| (t.as_deref(), s.as_deref()))
        .unwrap_or((None, None));
    has_max_execution_time_evidence(c, title, summary, anns)
}

enum RunVerdict<'a> {
    /// A newer attempt of this workflow run is currently queued or running on GitHub.
    Pending,
    /// This run's latest attempt is not an actionable failure (superseded by a newer attempt,
    /// manually cancelled, or unacquired runner matching `scripts/rerun-unacquired.py`).
    Suppressed,
    /// This run's latest attempt genuinely failed; `stale_ext_ids` lists failing check-run IDs
    /// belonging to an earlier attempt that are absent from the latest attempt's jobs, and
    /// `timeout_jobs` lists latest-attempt sibling jobs cancelled at `timeout-minutes`.
    Active {
        stale_ext_ids: BTreeSet<String>,
        timeout_jobs: Vec<&'a CheckRow>,
    },
}

fn inspect_failing_run<'a>(
    rid: i64,
    latest: &[&'a CheckRow],
    ctx: Option<&RunTriageContext<'a>>,
) -> RunVerdict<'a> {
    let live = ctx.and_then(|cx| cx.live_runs).and_then(|m| m.get(&rid));
    let fetched_jobs = ctx.and_then(|cx| cx.run_jobs).and_then(|m| m.get(&rid));

    // 1. Live latest-attempt workflow run check (matching `ops/cut-release.py`):
    //    - If the latest attempt is still queued/in_progress, do NOT emit a failure from an earlier
    //      attempt (e.g. Attempt 1's `CI gate` failure while Attempt 2 is running).
    //    - If the incoming webhook was for an earlier `run_attempt` than live `run_attempt`, ignore.
    //    - If the latest attempt completed as a non-failure other than `cancelled` (`success`,
    //      `skipped`, `neutral`, etc.), suppress immediately. For `conclusion == "cancelled"`,
    //      inspect the latest attempt's jobs first so a job cancelled at `timeout-minutes` is
    //      distinguished from manual/concurrency cancellation.
    let mut live_completed_cancelled = false;
    if let Some(run) = live {
        if let Some(status) = run.status.as_deref()
            && !status.eq_ignore_ascii_case("completed")
        {
            return RunVerdict::Pending;
        }
        if let (Some(live_attempt), Some(ev_attempt)) = (
            run.run_attempt,
            ctx.and_then(|cx| cx.webhook_run_attempts)
                .and_then(|m| m.get(&rid))
                .copied(),
        ) && live_attempt > ev_attempt
        {
            return RunVerdict::Suppressed;
        }
        if run
            .status
            .as_deref()
            .is_some_and(|s| s.eq_ignore_ascii_case("completed"))
            && let Some(concl) = run.conclusion.as_deref()
        {
            if concl.eq_ignore_ascii_case("cancelled") {
                live_completed_cancelled = true;
            } else if CheckConclusion::parse(Some(concl)).is_some_and(|c| !c.is_failure()) {
                return RunVerdict::Suppressed;
            }
        }
    }

    // 2. Live latest-attempt jobs (`GET /actions/runs/{rid}/jobs?filter=latest`):
    //    - Any job not yet completed means the latest attempt is still running -> Pending.
    //    - Zero actionable failures and zero timeout-cancelled jobs in the latest attempt ->
    //      earlier failure was superseded.
    //    - Any stored failing/timeout row whose `ext_id` is absent from the latest attempt's jobs
    //      is from an earlier attempt (e.g. Attempt 1's `CI gate`) and must not emit a failure.
    let mut stale_ext_ids: BTreeSet<String> = BTreeSet::new();
    let has_fetched_jobs = fetched_jobs.is_some_and(|jobs| !jobs.is_empty());
    let run_checks: Vec<&'a CheckRow> = if let Some(jobs) = fetched_jobs
        && !jobs.is_empty()
    {
        if jobs.iter().any(|j| j.status != "completed") {
            return RunVerdict::Pending;
        }
        let latest_job_ids: BTreeSet<&str> = jobs.iter().map(|j| j.ext_id.as_str()).collect();
        for row in latest.iter().copied().filter(|c| {
            c.run_id == Some(rid) && (is_actionable_failure(c) || is_timeout_cancelled_job(c, ctx))
        }) {
            if !latest_job_ids.contains(row.ext_id.as_str()) {
                stale_ext_ids.insert(row.ext_id.clone());
            }
        }
        // Prefer stored rows for matching latest-attempt `ext_id`s so `output.title` summaries
        // from check-runs are preserved, while excluding stale earlier-attempt rows.
        let mut by_ext: BTreeMap<&str, &'a CheckRow> = BTreeMap::new();
        for job in jobs {
            by_ext.insert(job.ext_id.as_str(), job);
        }
        for row in latest
            .iter()
            .copied()
            .filter(|c| c.run_id == Some(rid) && latest_job_ids.contains(c.ext_id.as_str()))
        {
            by_ext.insert(row.ext_id.as_str(), row);
        }
        by_ext.into_values().collect()
    } else {
        latest
            .iter()
            .copied()
            .filter(|c| c.run_id == Some(rid))
            .collect()
    };

    let timeout_jobs: Vec<&'a CheckRow> = run_checks
        .iter()
        .copied()
        .filter(|c| is_timeout_cancelled_job(c, ctx))
        .collect();
    if has_fetched_jobs
        && !run_checks.iter().any(|c| is_actionable_failure(c))
        && timeout_jobs.is_empty()
    {
        return RunVerdict::Suppressed;
    }
    if live_completed_cancelled && timeout_jobs.is_empty() {
        return RunVerdict::Suppressed;
    }

    if is_run_suppressed_non_failure(&run_checks, ctx) {
        return RunVerdict::Suppressed;
    }

    RunVerdict::Active {
        stale_ext_ids,
        timeout_jobs,
    }
}

fn is_run_suppressed_non_failure(
    run_checks: &[&CheckRow],
    ctx: Option<&RunTriageContext<'_>>,
) -> bool {
    // Exact `scripts/rerun-unacquired.py::decide` semantics:
    // every failed/cancelled job in the run must be either an unacquired job (positively observed
    // `steps: []` + `"not acquired by Runner"` platform annotation), the `CI gate` aggregator, or a
    // platform `rust (RUNNER)` job whose `rust-build`/`rust-test` went unacquired.
    // Whole-run cancellation (`workflow_run.conclusion == "cancelled"`) is handled authoritatively
    // in `inspect_failing_run` step 1 via live `GET /actions/runs/{rid}`, so step-running
    // `timeout-minutes` hangs (`conclusion == "cancelled"` with non-empty `steps` and
    // `workflow_run.conclusion == "failure"`) are never misclassified as non-failures.
    let unacquired_ids: BTreeSet<&str> = run_checks
        .iter()
        .filter(|c| is_unacquired_job(c, ctx))
        .map(|c| c.ext_id.as_str())
        .collect();
    if unacquired_ids.is_empty() {
        return false;
    }
    let mut starved: BTreeSet<&str> = BTreeSet::new();
    for c in run_checks
        .iter()
        .filter(|c| unacquired_ids.contains(c.ext_id.as_str()))
    {
        if let Some(p) =
            platform_of_job(&c.name, "rust-build").or_else(|| platform_of_job(&c.name, "rust-test"))
        {
            starved.insert(p);
        }
    }
    run_checks
        .iter()
        .filter(|c| {
            is_actionable_failure(c)
                || (c.status == "completed" && c.conclusion.as_deref() == Some("cancelled"))
        })
        .all(|c| {
            unacquired_ids.contains(c.ext_id.as_str())
                || is_gate_aggregator(&c.name)
                || platform_of_job(&c.name, "rust").is_some_and(|p| starved.contains(p))
        })
}

/// True when `conclusion` is an actionable CI failure (single source of truth in
/// [`CheckConclusion::is_failure`]: `failure`, `timed_out`, `action_required`, `startup_failure`).
pub fn is_actionable_failure_conclusion(conclusion: Option<&str>) -> bool {
    CheckConclusion::parse(conclusion).is_some_and(CheckConclusion::is_failure)
}

/// True when `conclusion` is non-passing yet not an actionable failure (`cancelled`, `stale`, etc.).
pub fn is_non_passing_conclusion(conclusion: Option<&str>) -> bool {
    CheckConclusion::parse(conclusion).is_some_and(|c| !c.is_passing() && !c.is_failure())
}

/// True when `c` is a completed actionable failure.
pub fn is_actionable_failure(c: &CheckRow) -> bool {
    row_is_failure(c)
}

/// True when `sha` is deterministically older than the known live branch/PR head SHA.
pub fn is_sha_superseded(sha: &str, live_head: Option<&str>) -> bool {
    let sha = sha.trim();
    if sha.is_empty() {
        return false;
    }
    live_head
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .is_some_and(|live| !live.eq_ignore_ascii_case(sha))
}

/// Filters latest check rows to repository-declared required/gate checks, expanding to sibling
/// jobs in the same workflow run only while at least one required check in that run has not
/// explicitly succeeded (`status == "completed" && conclusion == "success"`).
///
/// When all required checks in a workflow run succeeded, optional failing sibling jobs in that
/// same run are excluded instead of triggering false failure proposals.
/// When `required_contexts` is `None` or empty (unprotected repository with no declared gate
/// checks), returns all `latest` rows unchanged.
pub fn filter_gate_checks<'a>(
    latest: &[&'a CheckRow],
    required_contexts: Option<&BTreeSet<String>>,
) -> Vec<&'a CheckRow> {
    let Some(required) = required_contexts.filter(|s| !s.is_empty()) else {
        return latest.to_vec();
    };
    let required_lower: BTreeSet<String> = required
        .iter()
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .collect();
    if required_lower.is_empty() {
        return latest.to_vec();
    }
    let matches_required =
        |c: &CheckRow| required_lower.contains(&c.name.trim().to_ascii_lowercase());
    let unsucceeded_required_run_ids: BTreeSet<i64> = latest
        .iter()
        .filter(|c| matches_required(c))
        .filter(|c| !(c.status == "completed" && c.conclusion.as_deref() == Some("success")))
        .filter_map(|c| c.run_id)
        .collect();
    latest
        .iter()
        .copied()
        .filter(|c| {
            matches_required(c)
                || c.run_id
                    .is_some_and(|run_id| unsucceeded_required_run_ids.contains(&run_id))
        })
        .collect()
}

/// Signal-level evaluation of a commit's checks under Rules ② and ⑤.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SignalCheckOutcome<'a> {
    /// No eligible checks present yet.
    None,
    /// At least one eligible check is still queued/in_progress.
    Pending,
    /// All eligible checks completed without `failure`/`timed_out`, but at least one was
    /// `cancelled`/`action_required`/`stale` — neither `check_failed` nor `check_passed`.
    CancelledOrNeutral,
    /// All eligible checks completed with `success`/`skipped`/`neutral`.
    Passed,
    /// All eligible checks completed and at least one ended with `failure` or `timed_out`.
    Failed { failing: Vec<&'a CheckRow> },
}

/// Evaluates `rows` for signal emission after applying:
/// - latest-run superseding per `(kind, name)`;
/// - Rule ⑤ required/gate check scoping (when declared);
/// - Rule ② actionable failure filtering (`CheckConclusion::is_failure()`), plus
/// - non-failure suppression for manually cancelled runs and unacquired hosted-runner runs
///   matching `scripts/rerun-unacquired.py`.
pub fn evaluate_checks_for_signal<'a>(
    rows: &'a [CheckRow],
    required_contexts: Option<&BTreeSet<String>>,
) -> SignalCheckOutcome<'a> {
    evaluate_checks_for_signal_with_context(rows, required_contexts, None)
}

/// Like [`evaluate_checks_for_signal`], additionally consulting `ctx` (annotations, Actions job
/// step presence, workflow run conclusions, and sibling run jobs) to suppress non-failure runs
/// (unacquired hosted runners matching `scripts/rerun-unacquired.py` and cancelled workflow runs
/// whose `if: always()` gate check failed).
pub fn evaluate_checks_for_signal_with_context<'a>(
    rows: &'a [CheckRow],
    required_contexts: Option<&BTreeSet<String>>,
    ctx: Option<&RunTriageContext<'a>>,
) -> SignalCheckOutcome<'a> {
    let latest = latest_checks(rows);
    let scoped = filter_gate_checks(&latest, required_contexts);
    if scoped.is_empty() {
        return SignalCheckOutcome::None;
    }
    if scoped.iter().any(|c| c.status != "completed") {
        return SignalCheckOutcome::Pending;
    }
    let failing: Vec<&'a CheckRow> = scoped
        .iter()
        .copied()
        .filter(|c| is_actionable_failure(c) || is_timeout_cancelled_job(c, ctx))
        .collect();
    if !failing.is_empty() {
        let failing_run_ids: BTreeSet<i64> = failing.iter().filter_map(|c| c.run_id).collect();
        let mut pending_runs: BTreeSet<i64> = BTreeSet::new();
        let mut suppressed_runs: BTreeSet<i64> = BTreeSet::new();
        let mut stale_attempt_ext_ids: BTreeSet<String> = BTreeSet::new();
        let mut extra_timeout_jobs: Vec<&'a CheckRow> = Vec::new();
        for rid in failing_run_ids {
            match inspect_failing_run(rid, &latest, ctx) {
                RunVerdict::Pending => {
                    pending_runs.insert(rid);
                }
                RunVerdict::Suppressed => {
                    suppressed_runs.insert(rid);
                }
                RunVerdict::Active {
                    stale_ext_ids,
                    timeout_jobs,
                } => {
                    stale_attempt_ext_ids.extend(stale_ext_ids);
                    extra_timeout_jobs.extend(timeout_jobs);
                }
            }
        }
        let mut kept: Vec<&'a CheckRow> = failing
            .into_iter()
            .filter(|c| match c.run_id {
                Some(rid) => {
                    !pending_runs.contains(&rid)
                        && !suppressed_runs.contains(&rid)
                        && !stale_attempt_ext_ids.contains(&c.ext_id)
                }
                None => true,
            })
            .collect();
        let mut kept_ids: BTreeSet<&str> = kept.iter().map(|c| c.ext_id.as_str()).collect();
        for job in extra_timeout_jobs {
            if kept_ids.insert(job.ext_id.as_str()) {
                kept.push(job);
            }
        }
        if !kept.is_empty() {
            kept.sort_by(|a, b| {
                (a.kind.as_str(), a.name.as_str()).cmp(&(b.kind.as_str(), b.name.as_str()))
            });
            return SignalCheckOutcome::Failed { failing: kept };
        }
        if !pending_runs.is_empty() {
            return SignalCheckOutcome::Pending;
        }
        return SignalCheckOutcome::CancelledOrNeutral;
    }
    if scoped
        .iter()
        .any(|c| is_non_passing_conclusion(c.conclusion.as_deref()))
    {
        return SignalCheckOutcome::CancelledOrNeutral;
    }
    SignalCheckOutcome::Passed
}

/// Extracts required status check context names from `GET /repos/{o}/{r}/rules/branches/{b}`.
pub fn parse_rulesets_required_checks(body: &Value) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    let Some(rules) = body.as_array() else {
        return out;
    };
    for rule in rules {
        if rule["type"].as_str() != Some("required_status_checks") {
            continue;
        }
        if let Some(checks) = rule["parameters"]["required_status_checks"].as_array() {
            for check in checks {
                if let Some(ctx) = check["context"]
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    out.insert(ctx.to_owned());
                }
            }
        }
    }
    out
}

/// Extracts required status check context names from `GET /repos/{o}/{r}/branches/{b}`.
pub fn parse_branch_protection_required_checks(body: &Value) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    let prot = &body["protection"];
    if prot["enabled"].as_bool() != Some(true) {
        return out;
    }
    let rsc = &prot["required_status_checks"];
    if let Some(contexts) = rsc["contexts"].as_array() {
        for ctx in contexts {
            if let Some(name) = ctx.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                out.insert(name.to_owned());
            }
        }
    }
    if let Some(checks) = rsc["checks"].as_array() {
        for check in checks {
            if let Some(name) = check["context"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                out.insert(name.to_owned());
            }
        }
    }
    out
}

/// True when cached GitHub required checks for `branch` are missing or older than
/// [`REQUIRED_CHECKS_TTL_MS`].
pub fn required_checks_stale(poll_state: &Value, branch: &str, now: i64) -> bool {
    let entry = &poll_state["required_checks"][branch];
    match entry["fetched_at"].as_i64() {
        Some(ts) => now.saturating_sub(ts) >= REQUIRED_CHECKS_TTL_MS,
        None => true,
    }
}

/// Persists fetched GitHub required check contexts for `branch` inside `gh_repos.poll_state`.
pub fn store_required_checks(
    poll_state: &mut Value,
    branch: &str,
    contexts: &BTreeSet<String>,
    now: i64,
) {
    if !poll_state.is_object() {
        *poll_state = json!({});
    }
    if !poll_state["required_checks"].is_object() {
        poll_state["required_checks"] = json!({});
    }
    let list: Vec<&str> = contexts.iter().map(String::as_str).collect();
    poll_state["required_checks"][branch] = json!({
        "contexts": list,
        "fetched_at": now,
    });
}

/// Returns the union of cached GitHub required checks for `branch` and owner-configured
/// `settings.required_checks`.
pub fn effective_required_checks(
    poll_state: &Value,
    settings_required: &[String],
    branch: &str,
) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    if let Some(arr) = poll_state["required_checks"][branch]["contexts"].as_array() {
        for v in arr {
            if let Some(s) = v.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                out.insert(s.to_owned());
            }
        }
    }
    for s in settings_required {
        let t = s.trim();
        if !t.is_empty() {
            out.insert(t.to_owned());
        }
    }
    out
}

/// Stores or removes the latest known GitHub assignees for an open PR inside `gh_repos.poll_state`.
pub fn update_pr_assignees_in_poll_state(
    poll_state: &mut Value,
    pr_id: &str,
    is_open: bool,
    assignees: &[String],
) -> bool {
    if !poll_state.is_object() {
        *poll_state = json!({});
    }
    let clean: Vec<String> = assignees
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect();
    if !is_open || clean.is_empty() {
        return poll_state
            .get_mut("pr_assignees")
            .and_then(Value::as_object_mut)
            .and_then(|m| m.remove(pr_id))
            .is_some();
    }
    if !poll_state["pr_assignees"].is_object() {
        poll_state["pr_assignees"] = json!({});
    }
    let next = json!(clean);
    if poll_state["pr_assignees"][pr_id] == next {
        return false;
    }
    poll_state["pr_assignees"][pr_id] = next;
    true
}

/// Reads stored GitHub assignees for `pr_id` from `gh_repos.poll_state`.
pub fn pr_assignees_from_poll_state(poll_state: &Value, pr_id: &str) -> Vec<String> {
    poll_state["pr_assignees"][pr_id]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(str::trim).filter(|s| !s.is_empty()))
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

/// Records the latest observed live head SHA for the repository's default branch.
pub fn update_default_branch_head(poll_state: &mut Value, sha: &str) -> bool {
    let sha = sha.trim();
    if sha.is_empty() {
        return false;
    }
    if !poll_state.is_object() {
        *poll_state = json!({});
    }
    if poll_state["default_branch_head_sha"].as_str() == Some(sha) {
        return false;
    }
    poll_state["default_branch_head_sha"] = json!(sha);
    true
}

/// Returns the cached live head SHA for the repository's default branch, if previously observed.
pub fn cached_default_branch_head(poll_state: &Value) -> Option<&str> {
    poll_state["default_branch_head_sha"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

/// Tracks consecutive infrastructure failures on the default branch.
/// Returns `Some(streak_count)` when a new infrastructure failure brings the streak to at least
/// [`CONSECUTIVE_INFRA_ALERT_THRESHOLD`], or `None` otherwise.
pub fn record_default_branch_infra_streak(
    poll_state: &mut Value,
    branch: &str,
    attempt_key: &str,
    is_infra_failure: bool,
    reset_to_zero: bool,
) -> (bool, Option<u64>) {
    if !poll_state.is_object() {
        *poll_state = json!({});
    }
    let key = "default_branch_infra_streak";
    if reset_to_zero {
        let had = poll_state[key]["count"].as_u64().unwrap_or(0) > 0;
        if had {
            poll_state[key] = json!({ "branch": branch, "count": 0, "last_key": "" });
        }
        return (had, None);
    }
    if !is_infra_failure {
        return (false, None);
    }
    let prev_branch = poll_state[key]["branch"].as_str().unwrap_or_default();
    let prev_last = poll_state[key]["last_key"].as_str().unwrap_or_default();
    if prev_branch == branch && prev_last == attempt_key {
        return (false, None);
    }
    let prev_count = if prev_branch == branch {
        poll_state[key]["count"].as_u64().unwrap_or(0)
    } else {
        0
    };
    let next_count = prev_count.saturating_add(1);
    poll_state[key] = json!({
        "branch": branch,
        "count": next_count,
        "last_key": attempt_key,
    });
    let alert = (next_count >= CONSECUTIVE_INFRA_ALERT_THRESHOLD).then_some(next_count);
    (true, alert)
}

/// Deterministic `github.check_failed` signal `external_id` for a pull request head commit.
pub fn ci_failure_external_id_for_pr(pr_id: &str, sha: &str, fail_key: &str) -> String {
    format!("checks:{pr_id}:{sha}:failure:{fail_key}")
}

/// Deterministic `github.check_failed` signal `external_id` for a default-branch head commit.
pub fn ci_failure_external_id_for_branch(
    repo_id: &str,
    branch: &str,
    sha: &str,
    fail_key: &str,
) -> String {
    format!("checks:{repo_id}:{branch}:{sha}:failure:{fail_key}")
}

/// True when `external_id` was already emitted as a `github.check_failed` signal for this repo.
pub fn has_emitted_ci_failure(poll_state: &Value, external_id: &str) -> bool {
    poll_state["emitted_ci_failures"]
        .as_array()
        .is_some_and(|arr| arr.iter().any(|v| v.as_str() == Some(external_id)))
}

/// Records `external_id` in `gh_repos.poll_state["emitted_ci_failures"]` (bounded FIFO of size
/// [`MAX_EMITTED_CI_FAILURES`]) so signal deduplication tracks actual emissions rather than
/// re-evaluating `before` checks under a newer live run context.
pub fn record_emitted_ci_failure(poll_state: &mut Value, external_id: &str) -> bool {
    let external_id = external_id.trim();
    if external_id.is_empty() {
        return false;
    }
    if !poll_state.is_object() {
        *poll_state = json!({});
    }
    if !poll_state["emitted_ci_failures"].is_array() {
        poll_state["emitted_ci_failures"] = json!([]);
    }
    let Some(arr) = poll_state["emitted_ci_failures"].as_array_mut() else {
        return false;
    };
    if arr.iter().any(|v| v.as_str() == Some(external_id)) {
        return false;
    }
    arr.push(json!(external_id));
    if arr.len() > MAX_EMITTED_CI_FAILURES {
        let excess = arr.len() - MAX_EMITTED_CI_FAILURES;
        arr.drain(..excess);
    }
    true
}

/// Persisted union of failing check names already announced to the workspace channel for a PR.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct PrCiNoticeState {
    checks: Vec<String>,
    updated_at: i64,
}

/// Deterministic decision for posting an owned-PR CI-failure chat notice to the Steve channel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OwnerNoticeDecision {
    /// At least one unannounced failing check name on an open, non-draft, unassigned owned PR (`poll_state` updated).
    Post,
    /// PR already has one or more explicit GitHub assignees — suppress chat notice.
    SuppressedAssigned,
    /// PR is a draft WIP — suppress chat notice.
    SuppressedDraft,
    /// Every currently failing check name was already announced for this PR (equal or shrinking set).
    SuppressedDuplicate,
}

impl OwnerNoticeDecision {
    /// Bounded Prometheus `outcome` label for `steve_github_ci_owner_notice_total`.
    pub const fn metric_label(self) -> &'static str {
        match self {
            Self::Post => "posted",
            Self::SuppressedAssigned => "suppressed_assigned",
            Self::SuppressedDraft => "suppressed_draft",
            Self::SuppressedDuplicate => "suppressed_duplicate",
        }
    }
}

fn check_notice_key(c: &CheckRow) -> Option<&str> {
    let name = c.name.trim();
    if !name.is_empty() {
        return Some(name);
    }
    let ext = c.ext_id.trim();
    (!ext.is_empty()).then_some(ext)
}

fn row_clears_announced_check(c: &CheckRow, all_settled_passed: bool) -> bool {
    if c.status != "completed" {
        return false;
    }
    match CheckConclusion::parse(c.conclusion.as_deref()) {
        Some(CheckConclusion::Success | CheckConclusion::Neutral) => true,
        // Keep downstream `skipped` jobs from clearing an announced check during an active failure.
        Some(CheckConclusion::Skipped) => all_settled_passed,
        _ => false,
    }
}

fn all_required_checks_passing(latest: &[&CheckRow], required_contexts: &BTreeSet<String>) -> bool {
    let required_lower: BTreeSet<String> = required_contexts
        .iter()
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .collect();
    if required_lower.is_empty() {
        return false;
    }
    required_lower.iter().all(|req| {
        let mut seen = false;
        for c in latest {
            if c.name.trim().to_ascii_lowercase() == *req {
                seen = true;
                if !row_is_passing(c) {
                    return false;
                }
            }
        }
        seen
    })
}

fn remove_empty_pr_ci_notices_root(poll_state: &mut Value) {
    if poll_state
        .get(PR_CI_NOTICES_KEY)
        .and_then(Value::as_object)
        .is_some_and(Map::is_empty)
        && let Some(root) = poll_state.as_object_mut()
    {
        root.remove(PR_CI_NOTICES_KEY);
    }
}

fn enforce_pr_ci_notices_cap(poll_state: &mut Value, keep_pr_id: Option<&str>) -> bool {
    let Some(map) = poll_state
        .get_mut(PR_CI_NOTICES_KEY)
        .and_then(Value::as_object_mut)
    else {
        return false;
    };
    if map.len() <= MAX_PR_CI_NOTICES {
        return false;
    }
    let excess = map.len() - MAX_PR_CI_NOTICES;
    let mut candidates: Vec<(i64, String)> = map
        .iter()
        .filter(|(k, _)| keep_pr_id != Some(k.as_str()))
        .map(|(k, v)| {
            let ts = serde_json::from_value::<PrCiNoticeState>(v.clone())
                .map_or(i64::MIN, |s| s.updated_at);
            (ts, k.clone())
        })
        .collect();
    candidates.sort();
    let mut evicted = 0usize;
    for (_, key) in candidates.into_iter().take(excess) {
        if map.remove(&key).is_some() {
            evicted += 1;
        }
    }
    if evicted > 0 {
        tracing::debug!(
            evicted,
            cap = MAX_PR_CI_NOTICES,
            "evicted oldest pr_ci_notices entries"
        );
    }
    evicted > 0
}

/// Returns the sorted, deduplicated set of failing check names for `(repo, PR)` notice dedupe.
/// Falls back to external check IDs only when every check name is blank.
pub fn failing_check_names_set(failing: &[&CheckRow]) -> Vec<String> {
    let names: BTreeSet<String> = failing
        .iter()
        .map(|c| c.name.trim())
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect();
    if !names.is_empty() {
        return names.into_iter().collect();
    }
    failing
        .iter()
        .map(|c| c.ext_id.trim())
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

/// Decides whether an owned-PR CI failure should post an `OwnerNotice` to the Steve channel.
/// Posts only when `failing` introduces at least one name not already announced for `pr.id`, and
/// persists the union in `poll_state["pr_ci_notices"][pr.id]` capped at [`MAX_PR_CI_NOTICES`].
pub fn decide_pr_ci_owner_notice(
    poll_state: &mut Value,
    pr: &PrRow,
    failing: &[&CheckRow],
    now: i64,
) -> (OwnerNoticeDecision, bool) {
    if pr.draft {
        return (OwnerNoticeDecision::SuppressedDraft, false);
    }
    if !pr_assignees_from_poll_state(poll_state, &pr.id).is_empty() {
        return (OwnerNoticeDecision::SuppressedAssigned, false);
    }
    let failing_names = failing_check_names_set(failing);
    if failing_names.is_empty() {
        return (OwnerNoticeDecision::SuppressedDuplicate, false);
    }
    let mut announced: BTreeSet<String> = poll_state
        .get(PR_CI_NOTICES_KEY)
        .and_then(|m| m.get(&pr.id))
        .and_then(|v| serde_json::from_value::<PrCiNoticeState>(v.clone()).ok())
        .map(|s| s.checks.into_iter().collect())
        .unwrap_or_default();
    if failing_names.iter().all(|name| announced.contains(name)) {
        return (OwnerNoticeDecision::SuppressedDuplicate, false);
    }
    announced.extend(failing_names);
    if !poll_state.is_object() {
        *poll_state = json!({});
    }
    if !poll_state[PR_CI_NOTICES_KEY].is_object() {
        poll_state[PR_CI_NOTICES_KEY] = json!({});
    }
    poll_state[PR_CI_NOTICES_KEY][&pr.id] = serde_json::to_value(PrCiNoticeState {
        checks: announced.into_iter().collect(),
        updated_at: now,
    })
    .expect("PrCiNoticeState serializes");
    enforce_pr_ci_notices_cap(poll_state, Some(&pr.id));
    (OwnerNoticeDecision::Post, true)
}

/// Reconciles `poll_state["pr_ci_notices"][pr_id]` against observed passing checks on `after`.
/// Clears only check names seen passing, or the whole entry once the PR is settled green with
/// every required check present; keeps unrelated unstarted checks across fast partial workflows.
pub fn reconcile_pr_ci_notice_passes(
    poll_state: &mut Value,
    pr_id: &str,
    after: &[CheckRow],
    required_contexts: &BTreeSet<String>,
    all_settled_passed: bool,
    now: i64,
) -> bool {
    if poll_state
        .get(PR_CI_NOTICES_KEY)
        .and_then(Value::as_object)
        .is_none_or(|m| !m.contains_key(pr_id))
    {
        return false;
    }
    let latest = latest_checks(after);
    if all_settled_passed && all_required_checks_passing(&latest, required_contexts) {
        return clear_pr_ci_notice(poll_state, pr_id);
    }
    if latest.is_empty() {
        return false;
    }
    let Some(mut state) = poll_state
        .get(PR_CI_NOTICES_KEY)
        .and_then(|m| m.get(pr_id))
        .and_then(|v| serde_json::from_value::<PrCiNoticeState>(v.clone()).ok())
    else {
        return false;
    };
    let mut key_all_passing: BTreeMap<&str, bool> = BTreeMap::new();
    for c in &latest {
        let Some(key) = check_notice_key(c) else {
            continue;
        };
        let passed = row_clears_announced_check(c, all_settled_passed);
        key_all_passing
            .entry(key)
            .and_modify(|all| *all &= passed)
            .or_insert(passed);
    }
    let before_len = state.checks.len();
    state
        .checks
        .retain(|name| key_all_passing.get(name.as_str()).copied() != Some(true));
    if state.checks.len() == before_len {
        return false;
    }
    if state.checks.is_empty() {
        return clear_pr_ci_notice(poll_state, pr_id);
    }
    state.updated_at = now;
    poll_state[PR_CI_NOTICES_KEY][pr_id] =
        serde_json::to_value(state).expect("PrCiNoticeState serializes");
    true
}

/// Clears any persisted PR CI-failure chat notice state once checks pass or the PR closes.
pub fn clear_pr_ci_notice(poll_state: &mut Value, pr_id: &str) -> bool {
    let removed = poll_state
        .get_mut(PR_CI_NOTICES_KEY)
        .and_then(Value::as_object_mut)
        .and_then(|m| m.remove(pr_id))
        .is_some();
    if removed {
        remove_empty_pr_ci_notices_root(poll_state);
    }
    removed
}

/// Removes `poll_state["pr_ci_notices"]` entries whose PR is closed, deleted, belongs to another
/// repo, or holds malformed state, then enforces [`MAX_PR_CI_NOTICES`].
pub fn prune_closed_pr_ci_notices(
    c: &mut impl Read,
    repo_id: &str,
    poll_state: &mut Value,
) -> StoreResult<bool> {
    let Some(root_val) = poll_state.get(PR_CI_NOTICES_KEY) else {
        return Ok(false);
    };
    let Some(map_snapshot) = root_val.as_object() else {
        let removed = poll_state
            .as_object_mut()
            .and_then(|root| root.remove(PR_CI_NOTICES_KEY))
            .is_some();
        return Ok(removed);
    };
    let entries: Vec<(String, Value)> = map_snapshot
        .iter()
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    let mut stale = Vec::new();
    for (pr_id, val) in entries {
        let valid_shape =
            serde_json::from_value::<PrCiNoticeState>(val).is_ok_and(|s| !s.checks.is_empty());
        let is_live_open = valid_shape
            && matches!(
                steve_store::github::pr_get(c, &pr_id)?,
                Some(pr) if pr.repo_id == repo_id && pr.state == "open"
            );
        if !is_live_open {
            stale.push(pr_id);
        }
    }
    let mut dirty = false;
    if !stale.is_empty()
        && let Some(map) = poll_state
            .get_mut(PR_CI_NOTICES_KEY)
            .and_then(Value::as_object_mut)
    {
        for pr_id in &stale {
            dirty |= map.remove(pr_id).is_some();
        }
    }
    if dirty {
        tracing::debug!(
            repo_id,
            removed = stale.len(),
            "pruned orphaned pr_ci_notices entries"
        );
    }
    dirty |= enforce_pr_ci_notices_cap(poll_state, None);
    remove_empty_pr_ci_notices_root(poll_state);
    Ok(dirty)
}

/// Deterministic owner of a PR whose CI checks failed (Rule ④).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CiFailureOwner {
    /// PR is owned by a Steve item (`gh_prs.item_id` or active `item_delivery_refs`).
    Item { item_id: String },
    /// PR is already owned by the workspace owner, an external implementation lane, explicit PR
    /// assignees, or draft WIP author — never open a new proposal item.
    External { owner: String, notify_owner: bool },
    /// No owner (default branch failure or unassigned external PR).
    None,
}

/// Resolves the deterministic owner of `pr` (Rule ④).
pub fn resolve_pr_owner(
    c: &mut impl Read,
    repo: &RepoRow,
    pr: &PrRow,
) -> StoreResult<CiFailureOwner> {
    if let Some(item_id) = pr.item_id.as_deref().filter(|s| !s.trim().is_empty()) {
        return Ok(CiFailureOwner::Item {
            item_id: item_id.to_owned(),
        });
    }
    if let Some(item_id) = steve_store::item_delivery::active_item_for_pr(
        c,
        &repo.workspace_id,
        &repo.full_name,
        pr.number,
    )? {
        return Ok(CiFailureOwner::Item { item_id });
    }
    if pr.opened_by == "me" {
        let owner = if pr.author_login.trim().is_empty() {
            "owner".to_owned()
        } else {
            pr.author_login.clone()
        };
        return Ok(CiFailureOwner::External {
            owner,
            notify_owner: true,
        });
    }
    let assignees = pr_assignees_from_poll_state(&repo.poll_state, &pr.id);
    if !assignees.is_empty() {
        let mut notify = false;
        for login in &assignees {
            if steve_store::accounts::is_user_handle(c, &repo.workspace_id, login)? {
                notify = true;
                break;
            }
        }
        return Ok(CiFailureOwner::External {
            owner: assignees.join(", "),
            notify_owner: notify,
        });
    }
    if pr.draft {
        let owner = if pr.author_login.trim().is_empty() {
            "draft".to_owned()
        } else {
            pr.author_login.clone()
        };
        return Ok(CiFailureOwner::External {
            owner,
            notify_owner: false,
        });
    }
    Ok(CiFailureOwner::None)
}

/// Builds a typed [`DecisionPrompt::CiFailureProposal`] from structured GitHub sync data.
#[allow(clippy::too_many_arguments)]
pub fn build_ci_failure_prompt(
    repo: &str,
    target: CiFailureTarget,
    head_sha: &str,
    url: &str,
    failing: &[&CheckRow],
    classification: &CiClassification,
) -> DecisionPrompt {
    let failed = failing
        .iter()
        .map(|c| CiFailedCheck {
            name: c.name.clone(),
            conclusion: c.conclusion.clone(),
            url: (!c.url.trim().is_empty()).then(|| c.url.clone()),
        })
        .collect();
    let mut prompt = DecisionPrompt::CiFailureProposal {
        repo: repo.to_owned(),
        target,
        head_sha: (!head_sha.trim().is_empty()).then(|| head_sha.to_owned()),
        url: (!url.trim().is_empty()).then(|| url.to_owned()),
        failed,
        category: classification.category,
        suggested_action: classification.suggested_action,
        configured_goal: None,
    };
    steve_modules::outbound::strip_decision_prompt_fences(&mut prompt);
    prompt
}

/// Merges two clean JSON payloads for a deduplicated CI failure decision card (no untrusted fences).
pub fn merge_ci_draft_json(
    existing_draft: &str,
    incoming_draft: &Value,
    merged_prompt: &DecisionPrompt,
) -> String {
    let mut base: Map<String, Value> = serde_json::from_str::<Value>(existing_draft)
        .ok()
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default();
    if let Some(inc) = incoming_draft.as_object() {
        for (k, v) in inc {
            if k == "run_ids" {
                let mut ids = BTreeSet::new();
                for src in [base.get("run_ids"), Some(v)] {
                    if let Some(arr) = src.and_then(Value::as_array) {
                        for n in arr.iter().filter_map(Value::as_i64) {
                            ids.insert(n);
                        }
                    }
                }
                base.insert("run_ids".into(), json!(ids.into_iter().collect::<Vec<_>>()));
            } else if k == "infra_reasons" {
                let mut reasons = BTreeSet::new();
                for src in [base.get("infra_reasons"), Some(v)] {
                    if let Some(arr) = src.and_then(Value::as_array) {
                        for r in arr.iter().filter_map(Value::as_str) {
                            reasons.insert(r.to_owned());
                        }
                    }
                }
                base.insert(
                    "infra_reasons".into(),
                    json!(reasons.into_iter().collect::<Vec<_>>()),
                );
            } else if k == "failed" {
                // Keep rich entries merged by check name (preserving job_id/url/conclusion).
                let mut by_name: Vec<Value> = base
                    .get("failed")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                if let Some(arr) = v.as_array() {
                    for entry in arr {
                        let Some(name) = entry["name"].as_str().map(str::trim) else {
                            continue;
                        };
                        if let Some(slot) = by_name.iter_mut().find(|e| {
                            e["name"]
                                .as_str()
                                .is_some_and(|n| n.trim().eq_ignore_ascii_case(name))
                        }) {
                            *slot = entry.clone();
                        } else {
                            by_name.push(entry.clone());
                        }
                    }
                }
                base.insert("failed".into(), Value::Array(by_name));
            } else {
                base.insert(k.clone(), v.clone());
            }
        }
    }
    if let DecisionPrompt::CiFailureProposal {
        category,
        suggested_action,
        ..
    } = merged_prompt
    {
        base.insert("category".into(), json!(category));
        base.insert("suggested_action".into(), json!(suggested_action));
    }
    let pretty = serde_json::to_string_pretty(&Value::Object(base))
        .unwrap_or_else(|_| incoming_draft.to_string());
    pretty.chars().take(CI_RAW_DETAIL_MAX_CHARS).collect()
}

/// Opens or merges an infrastructure rerun proposal card (`subject_type = "gh_ci_rerun"`)
/// keyed by `(repo, target, head_sha)` (Rules ① and ③).
///
/// - If an open card already exists for the same `(repo, target, head_sha)`, merges the new checks
///   and `run_ids` into it in place.
/// - If the owner already rejected (`no`) or dismissed the card for this exact commit, suppresses
///   re-opening.
/// - If a previous card was approved (`yes`, rerun executed) and a new failing run arrived, opens a
///   fresh card keyed by the new `fail_key`.
pub fn open_or_merge_ci_rerun_decision(
    tx: &mut W<'_>,
    repo: &RepoRow,
    prompt: &DecisionPrompt,
    draft_payload: &Value,
    fail_key: &str,
) -> StoreResult<Option<String>> {
    let Some(dedupe_key) = prompt.ci_failure_dedupe_key() else {
        return Ok(None);
    };
    // Cross-category dedupe: if a code-fix `item` proposal already exists for this exact
    // `(repo, target, head_sha)`, merge into the open item proposal (preserving higher severity)
    // or suppress after an already-settled item proposal instead of opening a conflicting rerun card.
    let item_proposals = steve_store::decision_repo::recent_templated_proposals(
        tx,
        &repo.workspace_id,
        "item",
        CI_DEDUPE_SCAN_LIMIT,
    )?;
    let matching_items: Vec<_> = item_proposals
        .into_iter()
        .filter(|d| {
            d.question_template
                .as_ref()
                .and_then(DecisionPrompt::ci_failure_dedupe_key)
                .as_deref()
                == Some(dedupe_key.as_str())
        })
        .collect();
    if let Some(open_item) = matching_items
        .iter()
        .find(|d| d.status == DecisionStatus::Open)
    {
        let merged_prompt = open_item
            .question_template
            .as_ref()
            .and_then(|prev| prev.merge_ci_failure(prompt))
            .unwrap_or_else(|| prompt.clone());
        let merged_draft = merge_ci_draft_json(&open_item.draft, draft_payload, &merged_prompt);
        DecisionRows(tx).update_template_and_draft(
            &open_item.id,
            &merged_prompt,
            &merged_draft,
            &open_item.options,
        )?;
        metrics::counter!(
            "steve_github_ci_dedupe_total",
            "subject" => "item",
            "outcome" => "merged"
        )
        .increment(1);
        return Ok(Some(open_item.id.clone()));
    }
    if matching_items.iter().any(|d| {
        matches!(
            d.status,
            DecisionStatus::Resolved | DecisionStatus::Dismissed
        )
    }) {
        metrics::counter!(
            "steve_github_ci_dedupe_total",
            "subject" => CI_RERUN_SUBJECT,
            "outcome" => "suppressed"
        )
        .increment(1);
        return Ok(None);
    }

    let existing_rows = steve_store::decision_repo::recent_templated_proposals(
        tx,
        &repo.workspace_id,
        CI_RERUN_SUBJECT,
        CI_DEDUPE_SCAN_LIMIT,
    )?;
    let matching: Vec<_> = existing_rows
        .into_iter()
        .filter(|d| {
            d.subject_id == dedupe_key
                || d.question_template
                    .as_ref()
                    .and_then(DecisionPrompt::ci_failure_dedupe_key)
                    .as_deref()
                    == Some(dedupe_key.as_str())
        })
        .collect();

    if let Some(open) = matching.iter().find(|d| d.status == DecisionStatus::Open) {
        let merged_prompt = open
            .question_template
            .as_ref()
            .and_then(|prev| prev.merge_ci_failure(prompt))
            .unwrap_or_else(|| prompt.clone());
        let merged_draft = merge_ci_draft_json(&open.draft, draft_payload, &merged_prompt);
        DecisionRows(tx).update_template_and_draft(
            &open.id,
            &merged_prompt,
            &merged_draft,
            &open.options,
        )?;
        metrics::counter!(
            "steve_github_ci_dedupe_total",
            "subject" => CI_RERUN_SUBJECT,
            "outcome" => "merged"
        )
        .increment(1);
        return Ok(Some(open.id.clone()));
    }

    // If the owner explicitly rejected or dismissed a rerun card for this exact SHA, do not spam
    // another card for the same commit.
    let suppressed = matching.iter().any(|d| {
        d.status == DecisionStatus::Dismissed
            || (d.status == DecisionStatus::Resolved && d.result["choice"].as_str() == Some("no"))
    });
    if suppressed {
        metrics::counter!(
            "steve_github_ci_dedupe_total",
            "subject" => CI_RERUN_SUBJECT,
            "outcome" => "suppressed"
        )
        .increment(1);
        return Ok(None);
    }

    let settled = steve_store::decision_repo::settled_count(
        tx,
        &repo.workspace_id,
        CI_RERUN_SUBJECT,
        &dedupe_key,
        "propose",
    )?;
    let pretty_draft: String = serde_json::to_string_pretty(draft_payload)
        .unwrap_or_else(|_| draft_payload.to_string())
        .chars()
        .take(CI_RAW_DETAIL_MAX_CHARS)
        .collect();
    let d = DecisionRows(tx).open(&NewDecision {
        workspace_id: repo.workspace_id.clone(),
        kind: "propose".into(),
        subject_type: CI_RERUN_SUBJECT.into(),
        subject_id: dedupe_key,
        item_id: None,
        session_id: None,
        question: String::new(),
        question_template: Some(prompt.clone()),
        draft: Some(pretty_draft),
        options: Some(vec!["yes".into(), "no".into()]),
        requested_by: "steve".into(),
        source: Some(steve_store::DecisionSource::Revision {
            revision: format!("ci_rerun:{settled}:{fail_key}"),
        }),
        wait: None,
    })?;
    metrics::counter!(
        "steve_github_ci_dedupe_total",
        "subject" => CI_RERUN_SUBJECT,
        "outcome" => "created"
    )
    .increment(1);
    Ok(Some(d.id))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn check(
        name: &str,
        ext: &str,
        status: &str,
        conclusion: Option<&str>,
        run_id: Option<i64>,
    ) -> CheckRow {
        CheckRow {
            repo_id: "ghr_1".into(),
            workspace_id: "default".into(),
            head_sha: "abc1234".into(),
            kind: "check_run".into(),
            ext_id: ext.into(),
            name: name.into(),
            status: status.into(),
            conclusion: conclusion.map(String::from),
            url: format!(
                "https://github.com/acme/widget/actions/runs/{}/job/{ext}",
                run_id.unwrap_or(1)
            ),
            run_id,
            job_id: run_id.map(|_| ext.parse().unwrap_or(1)),
            summary: String::new(),
            started: None,
            completed: None,
            updated: 0,
        }
    }

    #[test]
    fn rule2_reuses_check_conclusion_is_failure_as_single_source_of_truth() {
        let ok = check("build", "1", "completed", Some("success"), Some(10));
        let cancelled = check("lint", "2", "completed", Some("cancelled"), Some(10));
        let skipped = check("docs", "3", "completed", Some("skipped"), Some(10));
        let stale = check("old", "3b", "completed", Some("stale"), Some(10));
        let failed = check("test", "4", "completed", Some("failure"), Some(10));
        let timed_out = check("e2e", "5", "completed", Some("timed_out"), Some(10));
        let action_req = check(
            "deploy",
            "6",
            "completed",
            Some("action_required"),
            Some(10),
        );
        let startup_fail = check(
            "workflow",
            "7",
            "completed",
            Some("startup_failure"),
            Some(10),
        );

        assert_eq!(
            evaluate_checks_for_signal(&[ok.clone(), cancelled.clone()], None),
            SignalCheckOutcome::CancelledOrNeutral
        );
        assert_eq!(
            evaluate_checks_for_signal(&[ok.clone(), stale], None),
            SignalCheckOutcome::CancelledOrNeutral
        );
        assert_eq!(
            evaluate_checks_for_signal(&[ok.clone(), skipped.clone()], None),
            SignalCheckOutcome::Passed
        );
        assert_eq!(
            evaluate_checks_for_signal(&[ok.clone(), cancelled.clone(), failed.clone()], None),
            SignalCheckOutcome::Failed {
                failing: vec![&failed]
            }
        );
        assert_eq!(
            evaluate_checks_for_signal(&[ok.clone(), timed_out.clone()], None),
            SignalCheckOutcome::Failed {
                failing: vec![&timed_out]
            }
        );
        assert_eq!(
            evaluate_checks_for_signal(&[ok.clone(), action_req.clone()], None),
            SignalCheckOutcome::Failed {
                failing: vec![&action_req]
            }
        );
        assert_eq!(
            evaluate_checks_for_signal(&[ok, startup_fail.clone()], None),
            SignalCheckOutcome::Failed {
                failing: vec![&startup_fail]
            }
        );
        assert!(is_sha_superseded("aaa111", Some("bbb222")));
        assert!(!is_sha_superseded("aaa111", Some("AAA111")));
        assert!(!is_sha_superseded("aaa111", None));
    }

    #[test]
    fn rule5_gate_filter_excludes_optional_same_run_failures_when_required_checks_succeed() {
        let mut req = BTreeSet::new();
        req.insert("CI Gate".to_owned());

        let copilot = check("Copilot", "1", "completed", Some("failure"), None);
        let optional_wf = check(
            "nightly-bench",
            "2",
            "completed",
            Some("failure"),
            Some(999),
        );
        let optional_same_run = check(
            "advisory-fuzz",
            "30",
            "completed",
            Some("failure"),
            Some(500),
        );
        let dep_job = check("rust-test", "3", "completed", Some("failure"), Some(500));
        let gate_ok = check("CI Gate", "4", "completed", Some("success"), Some(500));
        let gate_fail = check("CI Gate", "5", "completed", Some("failure"), Some(500));
        let gate_skipped = check("CI Gate", "6", "completed", Some("skipped"), Some(500));

        // Only non-gate check failed before gate reported -> None (no false failure)
        assert_eq!(
            evaluate_checks_for_signal(&[copilot.clone(), optional_wf.clone()], Some(&req)),
            SignalCheckOutcome::None
        );
        // Gate passed while Copilot, optional workflow, AND same-run optional job failed -> Passed!
        assert_eq!(
            evaluate_checks_for_signal(
                &[
                    copilot.clone(),
                    optional_wf.clone(),
                    optional_same_run,
                    gate_ok
                ],
                Some(&req)
            ),
            SignalCheckOutcome::Passed
        );
        // Same-workflow dependency failed + gate failed -> includes both gate & dep, excludes Copilot/optional
        assert_eq!(
            evaluate_checks_for_signal(
                &[
                    copilot.clone(),
                    optional_wf.clone(),
                    dep_job.clone(),
                    gate_fail.clone()
                ],
                Some(&req)
            ),
            SignalCheckOutcome::Failed {
                failing: vec![&gate_fail, &dep_job]
            }
        );
        // Same-workflow dependency failed causing CI Gate to be skipped -> still surfaces failing dep!
        assert_eq!(
            evaluate_checks_for_signal(
                &[copilot, optional_wf, dep_job.clone(), gate_skipped],
                Some(&req)
            ),
            SignalCheckOutcome::Failed {
                failing: vec![&dep_job]
            }
        );
    }

    #[test]
    fn rule5_parses_rulesets_and_branch_protection() {
        let rulesets = json!([
            {
                "type": "required_status_checks",
                "parameters": {
                    "required_status_checks": [
                        { "context": "CI Gate", "integration_id": 15368 },
                        { "context": "lint", "integration_id": null }
                    ]
                }
            },
            { "type": "pull_request", "parameters": {} }
        ]);
        let parsed = parse_rulesets_required_checks(&rulesets);
        assert!(parsed.contains("CI Gate"));
        assert!(parsed.contains("lint"));
        assert_eq!(parsed.len(), 2);

        let branch = json!({
            "name": "main",
            "protection": {
                "enabled": true,
                "required_status_checks": {
                    "contexts": ["build", "test"]
                }
            }
        });
        let prot = parse_branch_protection_required_checks(&branch);
        assert!(prot.contains("build"));
        assert!(prot.contains("test"));
        assert_eq!(prot.len(), 2);
    }

    #[test]
    fn rule3_typed_infra_classifier_distinguishes_infra_code_and_unknown() {
        let runner_row = check("macos-test", "10", "completed", Some("failure"), Some(700));
        let runner_ann = [CheckAnnotation {
            path: ".github".into(),
            annotation_level: "failure".into(),
            title: String::new(),
            message:
                "The job was not acquired by Runner of type hosted even after multiple attempts"
                    .into(),
        }];
        let res = classify_ci_failure(&[CheckEvidence {
            check: &runner_row,
            output_title: None,
            output_summary: None,
            annotations: &runner_ann,
        }]);
        assert_eq!(res.category, CiFailureCategory::Infrastructure);
        assert_eq!(res.suggested_action, CiSuggestedAction::RerunFailedJobs);
        assert_eq!(res.infra_reasons, vec![InfraReason::RunnerNotAcquired]);
        assert_eq!(res.rerun_run_ids, vec![700]);

        // GitHub 618 download / artifact service error
        let dl_row = check("build", "11", "completed", Some("failure"), Some(701));
        let dl_ann = [CheckAnnotation {
            path: ".github/workflows/ci.yml".into(),
            annotation_level: "failure".into(),
            title: String::new(),
            message: "Failed to download action: received HTTP status 618".into(),
        }];
        let dl_res = classify_ci_failure(&[CheckEvidence {
            check: &dl_row,
            output_title: None,
            output_summary: None,
            annotations: &dl_ann,
        }]);
        assert_eq!(dl_res.category, CiFailureCategory::Infrastructure);
        assert_eq!(dl_res.suggested_action, CiSuggestedAction::RerunFailedJobs);

        // Source code error mentioning "status code 502" inside a repo source file is NOT infra!
        let code_row = check("unit-test", "12", "completed", Some("failure"), Some(702));
        let code_ann = [CheckAnnotation {
            path: "src/client.rs".into(),
            annotation_level: "failure".into(),
            title: "assertion failed".into(),
            message: "expected status code 502, got 200".into(),
        }];
        let code_res = classify_ci_failure(&[CheckEvidence {
            check: &code_row,
            output_title: None,
            output_summary: None,
            annotations: &code_ann,
        }]);
        assert_eq!(code_res.category, CiFailureCategory::CodeFailure);
        assert_eq!(code_res.suggested_action, CiSuggestedAction::FixCode);

        // Mixed infra + unknown -> real failure wins (Unknown + FixCode)
        let unknown_row = check("clippy", "13", "completed", Some("failure"), Some(700));
        let mixed = classify_ci_failure(&[
            CheckEvidence {
                check: &runner_row,
                output_title: None,
                output_summary: None,
                annotations: &runner_ann,
            },
            CheckEvidence {
                check: &unknown_row,
                output_title: None,
                output_summary: None,
                annotations: &[],
            },
        ]);
        assert_eq!(mixed.category, CiFailureCategory::Unknown);
        assert_eq!(mixed.suggested_action, CiSuggestedAction::FixCode);

        // Unsure / no evidence -> Unknown + FixCode
        let unsure = classify_ci_failure(&[CheckEvidence {
            check: &unknown_row,
            output_title: None,
            output_summary: None,
            annotations: &[],
        }]);
        assert_eq!(unsure.category, CiFailureCategory::Unknown);
        assert_eq!(unsure.suggested_action, CiSuggestedAction::FixCode);
    }

    #[test]
    fn rule3_consecutive_default_branch_infra_streak_alerts_and_resets() {
        let mut st = json!({});
        assert_eq!(
            record_default_branch_infra_streak(&mut st, "main", "sha1:10", true, false),
            (true, None)
        );
        // Same attempt replayed does not double-count.
        assert_eq!(
            record_default_branch_infra_streak(&mut st, "main", "sha1:10", true, false),
            (false, None)
        );
        // Second consecutive infra failure alerts maintainer.
        assert_eq!(
            record_default_branch_infra_streak(&mut st, "main", "sha2:11", true, false),
            (true, Some(2))
        );
        // Passing resets streak.
        assert_eq!(
            record_default_branch_infra_streak(&mut st, "main", "sha3:ok", false, true),
            (true, None)
        );
        assert_eq!(
            record_default_branch_infra_streak(&mut st, "main", "sha4:12", true, false),
            (true, None)
        );
    }

    fn temp_store() -> (tempfile::TempDir, steve_store::Store) {
        let dir = tempfile::tempdir().expect("tempdir");
        let store =
            steve_store::Store::open(dir.path().join("test.sqlite3"), steve_store::NoPublisher)
                .expect("open store");
        (dir, store)
    }

    fn sample_repo() -> RepoRow {
        RepoRow {
            id: "ghr_1".into(),
            workspace_id: "default".into(),
            connection_id: "conn_1".into(),
            gh_id: 1,
            owner: "acme".into(),
            name: "widget".into(),
            full_name: "acme/widget".into(),
            default_branch: "main".into(),
            private: true,
            project_id: None,
            ingest: "app".into(),
            hook_id: None,
            last_delivery: None,
            poll_state: json!({}),
            settings: json!({}),
            enabled: true,
            revision: 1,
            created: 1,
            updated: 1,
        }
    }

    fn sample_pr(number: i64, opened_by: &str, item_id: Option<&str>, draft: bool) -> PrRow {
        PrRow {
            id: format!("ghp_{number}"),
            workspace_id: "default".into(),
            repo_id: "ghr_1".into(),
            number,
            gh_id: number * 10,
            title: format!("PR #{number}"),
            url: format!("https://github.com/acme/widget/pull/{number}"),
            state: "open".into(),
            draft,
            head_ref: format!("feat/{number}"),
            head_sha: "deadbeef".into(),
            base_ref: "main".into(),
            author_login: "alice".into(),
            author_account_id: None,
            opened_by: opened_by.into(),
            body_excerpt: String::new(),
            checks_state: "failure".into(),
            review_state: "none".into(),
            mergeable: None,
            item_id: item_id.map(str::to_owned),
            link_source: None,
            created: 1,
            updated: 1,
            merged_at: None,
            closed_at: None,
        }
    }

    #[test]
    fn rule1_and_rule3_rerun_decision_dedupes_merges_and_respects_rejection() {
        let (_dir, store) = temp_store();
        let repo = sample_repo();
        let prompt_1 = DecisionPrompt::CiFailureProposal {
            repo: "acme/widget".into(),
            target: CiFailureTarget::Branch {
                name: "main".into(),
            },
            head_sha: Some("aaa111".into()),
            url: Some("https://github.com/acme/widget/commit/aaa111".into()),
            failed: vec![CiFailedCheck {
                name: "macos-1".into(),
                conclusion: Some("failure".into()),
                url: None,
            }],
            category: CiFailureCategory::Infrastructure,
            suggested_action: CiSuggestedAction::RerunFailedJobs,
            configured_goal: None,
        };
        let payload_1 = json!({
            "repo_id": "ghr_1",
            "run_ids": [501],
            "infra_reasons": ["runner_not_acquired"],
            "failed": [{"name": "macos-1", "conclusion": "failure", "run_id": 501}]
        });

        let id1 = store
            .write(|tx| open_or_merge_ci_rerun_decision(tx, &repo, &prompt_1, &payload_1, "10"))
            .unwrap()
            .expect("first rerun card");

        // Second failing shard on the SAME (repo, main, aaa111) merges into the SAME open card.
        let prompt_2 = DecisionPrompt::CiFailureProposal {
            repo: "acme/widget".into(),
            target: CiFailureTarget::Branch {
                name: "main".into(),
            },
            head_sha: Some("aaa111".into()),
            url: Some("https://github.com/acme/widget/commit/aaa111".into()),
            failed: vec![CiFailedCheck {
                name: "macos-2".into(),
                conclusion: Some("timed_out".into()),
                url: None,
            }],
            category: CiFailureCategory::Infrastructure,
            suggested_action: CiSuggestedAction::RerunFailedJobs,
            configured_goal: None,
        };
        let payload_2 = json!({
            "repo_id": "ghr_1",
            "run_ids": [502],
            "infra_reasons": ["artifact_service_error"],
            "failed": [{"name": "macos-2", "conclusion": "timed_out", "run_id": 502}]
        });
        let id2 = store
            .write(|tx| open_or_merge_ci_rerun_decision(tx, &repo, &prompt_2, &payload_2, "10,11"))
            .unwrap()
            .expect("merged rerun card");
        assert_eq!(id2, id1);

        let card = store.decisions().get(&id1).unwrap().expect("card");
        assert_eq!(card.revision, 2);
        let Some(DecisionPrompt::CiFailureProposal { failed, .. }) = card.question_template else {
            panic!("expected CiFailureProposal");
        };
        assert_eq!(failed.len(), 2);
        let draft: Value = serde_json::from_str(&card.draft).unwrap();
        assert_eq!(draft["run_ids"], json!([501, 502]));

        // Rejecting the card suppresses any further rerun card for the exact same SHA.
        store
            .decisions()
            .resolve(
                &id1,
                &json!({"choice": "no"}),
                steve_store::decision_repo::DecisionChange::Resolve,
                None,
            )
            .unwrap();
        let id3 = store
            .write(|tx| {
                open_or_merge_ci_rerun_decision(tx, &repo, &prompt_2, &payload_2, "10,11,12")
            })
            .unwrap();
        assert_eq!(id3, None, "rejected SHA must stay suppressed");
    }

    #[test]
    fn rule4_resolves_item_delivery_ref_owner_lane_assignees_and_draft() {
        let (_dir, store) = temp_store();
        let mut repo = sample_repo();

        // 1. Linked item_id -> Item
        let pr_linked = sample_pr(1, "other", Some("ST-42"), false);
        assert_eq!(
            store
                .read(|r| resolve_pr_owner(r, &repo, &pr_linked))
                .unwrap(),
            CiFailureOwner::Item {
                item_id: "ST-42".into()
            }
        );

        // 2. Active item_delivery_refs match even when gh_prs.item_id is None -> Item
        let item = store
            .items()
            .create(
                "default",
                &steve_store::NewItem {
                    title: "Fix feature".into(),
                    goal: "Ship PR #2".into(),
                    bot_id: String::new(),
                    project_id: None,
                    kind: None,
                    phase: None,
                    source: None,
                    parent: None,
                    tags: vec![],
                    requested_by: None,
                    title_fallback: false,
                },
            )
            .unwrap()
            .expect("created item");
        store
            .write(|w| {
                let scope = steve_store::item_delivery::scope(w, &item.id)?;
                let decl = steve_store::item_delivery::DeliveryDeclaration {
                    item: &item.id,
                    cycle: item.cycle,
                    expected_revision: item.cas_revision,
                    scope,
                    refs: &[steve_types::DeliveryRef {
                        repository: "acme/widget".into(),
                        number: 2,
                        target: "main".into(),
                        head: "deadbeef".into(),
                        base: Some("cafebabe".into()),
                        required: true,
                    }],
                };
                steve_store::item_delivery::declare(w, "default", "owner", &decl)
            })
            .unwrap();
        let pr_delivery = sample_pr(2, "other", None, false);
        assert_eq!(
            store
                .read(|r| resolve_pr_owner(r, &repo, &pr_delivery))
                .unwrap(),
            CiFailureOwner::Item {
                item_id: item.id.clone()
            }
        );

        // 3. opened_by == "me" (owner or external implementation lane) -> External(notify=true)
        let pr_me = sample_pr(3, "me", None, false);
        assert_eq!(
            store.read(|r| resolve_pr_owner(r, &repo, &pr_me)).unwrap(),
            CiFailureOwner::External {
                owner: "alice".into(),
                notify_owner: true
            }
        );

        // 4. Explicit GitHub assignees -> External
        let pr_assigned = sample_pr(4, "other", None, false);
        update_pr_assignees_in_poll_state(
            &mut repo.poll_state,
            &pr_assigned.id,
            true,
            &["lane-bot".into()],
        );
        assert_eq!(
            store
                .read(|r| resolve_pr_owner(r, &repo, &pr_assigned))
                .unwrap(),
            CiFailureOwner::External {
                owner: "lane-bot".into(),
                notify_owner: false
            }
        );

        // 5. Draft PR -> External(notify=false)
        let pr_draft = sample_pr(5, "other", None, true);
        assert_eq!(
            store
                .read(|r| resolve_pr_owner(r, &repo, &pr_draft))
                .unwrap(),
            CiFailureOwner::External {
                owner: "alice".into(),
                notify_owner: false
            }
        );

        // 6. Unassigned non-draft third-party PR -> None
        let pr_other = sample_pr(6, "other", None, false);
        assert_eq!(
            store
                .read(|r| resolve_pr_owner(r, &repo, &pr_other))
                .unwrap(),
            CiFailureOwner::None
        );
    }

    #[test]
    fn unacquired_and_cancelled_runs_match_rerun_unacquired_script_contract() {
        // Exact parity with `scripts/rerun-unacquired.py::platform(name, job)`.
        assert_eq!(
            platform_of_job("rust-build (macos-15)", "rust-build"),
            Some("macos-15")
        );
        assert_eq!(
            platform_of_job("rust-test (macos-15, 1/2)", "rust-test"),
            Some("macos-15")
        );
        assert_eq!(platform_of_job("rust (macos-15)", "rust"), Some("macos-15"));
        assert_eq!(platform_of_job("rust-test (macos-15, 1/2)", "rust"), None);
        assert!(is_gate_aggregator("CI gate"));
        assert!(is_gate_aggregator("CI Gate"));
        assert!(!is_gate_aggregator("rust-test"));

        let mut req = BTreeSet::new();
        req.insert("CI gate".to_owned());

        let linux_ok = check("web", "1", "completed", Some("success"), Some(500));
        let mac_unacq_cancelled = check(
            "rust-build (macos-15)",
            "2",
            "completed",
            Some("cancelled"),
            Some(500),
        );
        let mac_rust_skipped = check(
            "rust (macos-15)",
            "3",
            "completed",
            Some("skipped"),
            Some(500),
        );
        let gate_fail = check("CI gate", "4", "completed", Some("failure"), Some(500));

        let mut anns = BTreeMap::new();
        anns.insert(
            "2".to_owned(),
            vec![CheckAnnotation {
                path: ".github".into(),
                annotation_level: "failure".into(),
                title: String::new(),
                message:
                    "The job was not acquired by Runner of type hosted even after multiple attempts"
                        .into(),
            }],
        );
        let mut steps = BTreeMap::new();
        steps.insert("1".to_owned(), true);
        steps.insert("2".to_owned(), false);
        steps.insert("4".to_owned(), true);
        let ctx = RunTriageContext {
            annotations: Some(&anns),
            job_has_steps: Some(&steps),
            ..Default::default()
        };

        // 1) ST-544/545/548/549: unacquired macOS job cancelled + `if: always()` CI gate failed -> non-failure!
        assert_eq!(
            evaluate_checks_for_signal_with_context(
                &[
                    linux_ok.clone(),
                    mac_unacq_cancelled.clone(),
                    mac_rust_skipped.clone(),
                    gate_fail.clone(),
                ],
                Some(&req),
                Some(&ctx),
            ),
            SignalCheckOutcome::CancelledOrNeutral
        );

        // 2) Unacquired macOS job ended `failure` (0 steps) + starved `rust (macos-15)` failed + `CI gate` failed -> non-failure!
        let mac_unacq_failed = check(
            "rust-test (macos-15, 2/2)",
            "2",
            "completed",
            Some("failure"),
            Some(500),
        );
        let mac_rust_failed = check(
            "rust (macos-15)",
            "3",
            "completed",
            Some("failure"),
            Some(500),
        );
        assert_eq!(
            evaluate_checks_for_signal_with_context(
                &[
                    linux_ok.clone(),
                    mac_unacq_failed.clone(),
                    mac_rust_failed,
                    gate_fail.clone(),
                ],
                Some(&req),
                Some(&ctx),
            ),
            SignalCheckOutcome::CancelledOrNeutral
        );

        // 3) Job RAN steps (`job_has_steps == true`) -> NEVER suppressed as unacquired!
        let mut ran_steps = steps.clone();
        ran_steps.insert("2".to_owned(), true);
        let ctx_ran = RunTriageContext {
            annotations: Some(&anns),
            job_has_steps: Some(&ran_steps),
            ..Default::default()
        };
        assert!(matches!(
            evaluate_checks_for_signal_with_context(
                &[linux_ok.clone(), mac_unacq_failed, gate_fail.clone()],
                Some(&req),
                Some(&ctx_ran),
            ),
            SignalCheckOutcome::Failed { .. }
        ));

        // 4) Mixed: macOS unacquired AND Linux `web` actually failed -> MUST surface real failure!
        let web_failed = check("web", "1", "completed", Some("failure"), Some(500));
        assert!(matches!(
            evaluate_checks_for_signal_with_context(
                &[
                    web_failed,
                    mac_unacq_cancelled,
                    mac_rust_skipped,
                    gate_fail.clone(),
                ],
                Some(&req),
                Some(&ctx),
            ),
            SignalCheckOutcome::Failed { .. }
        ));

        // 5) Whole workflow run manually cancelled (`live_runs[500].conclusion = cancelled`) with failing `CI gate` -> non-failure!
        let mut live_runs = BTreeMap::new();
        live_runs.insert(
            500,
            LiveRunState {
                status: Some("completed".into()),
                conclusion: Some("cancelled".into()),
                run_attempt: Some(1),
            },
        );
        let ctx_cancelled_run = RunTriageContext {
            live_runs: Some(&live_runs),
            ..Default::default()
        };
        let web_cancelled = check("web", "1", "completed", Some("cancelled"), Some(500));
        assert_eq!(
            evaluate_checks_for_signal_with_context(
                &[web_cancelled.clone(), gate_fail.clone()],
                Some(&req),
                Some(&ctx_cancelled_run),
            ),
            SignalCheckOutcome::CancelledOrNeutral
        );

        // 5b) ST-550: Attempt 1 `CI gate` failed, while live Attempt 2 is still running -> Pending (no failure)!
        let mut live_running_a2 = BTreeMap::new();
        live_running_a2.insert(
            500,
            LiveRunState {
                status: Some("in_progress".into()),
                conclusion: None,
                run_attempt: Some(2),
            },
        );
        let ctx_running_a2 = RunTriageContext {
            live_runs: Some(&live_running_a2),
            ..Default::default()
        };
        assert_eq!(
            evaluate_checks_for_signal_with_context(
                &[linux_ok.clone(), gate_fail.clone()],
                Some(&req),
                Some(&ctx_running_a2),
            ),
            SignalCheckOutcome::Pending
        );

        // 5c) ST-550: Delayed Attempt 1 failure after live Attempt 2 already passed -> suppressed!
        let mut live_passed_a2 = BTreeMap::new();
        live_passed_a2.insert(
            500,
            LiveRunState {
                status: Some("completed".into()),
                conclusion: Some("success".into()),
                run_attempt: Some(2),
            },
        );
        let ctx_passed_a2 = RunTriageContext {
            live_runs: Some(&live_passed_a2),
            ..Default::default()
        };
        assert_eq!(
            evaluate_checks_for_signal_with_context(
                &[linux_ok.clone(), gate_fail.clone()],
                Some(&req),
                Some(&ctx_passed_a2),
            ),
            SignalCheckOutcome::CancelledOrNeutral
        );

        // 5d) Delayed Attempt 1 webhook (`run_attempt = 1`) superseded by live Attempt 2 (`run_attempt = 2`) -> suppressed,
        //     whereas Attempt 2's own webhook (`run_attempt = 2`) with real failure still surfaces!
        let mut live_failed_a2 = BTreeMap::new();
        live_failed_a2.insert(
            500,
            LiveRunState {
                status: Some("completed".into()),
                conclusion: Some("failure".into()),
                run_attempt: Some(2),
            },
        );
        let mut wh_a1 = BTreeMap::new();
        wh_a1.insert(500, 1);
        let ctx_stale_wh = RunTriageContext {
            live_runs: Some(&live_failed_a2),
            webhook_run_attempts: Some(&wh_a1),
            ..Default::default()
        };
        assert_eq!(
            evaluate_checks_for_signal_with_context(
                &[linux_ok.clone(), gate_fail.clone()],
                Some(&req),
                Some(&ctx_stale_wh),
            ),
            SignalCheckOutcome::CancelledOrNeutral
        );
        let mut wh_a2 = BTreeMap::new();
        wh_a2.insert(500, 2);
        let ctx_fresh_wh = RunTriageContext {
            live_runs: Some(&live_failed_a2),
            webhook_run_attempts: Some(&wh_a2),
            ..Default::default()
        };
        assert!(matches!(
            evaluate_checks_for_signal_with_context(
                &[linux_ok.clone(), gate_fail.clone()],
                Some(&req),
                Some(&ctx_fresh_wh),
            ),
            SignalCheckOutcome::Failed { .. }
        ));

        // 6a) Blocker 2 guard: a job that ran steps and was cancelled by GitHub `timeout-minutes`
        //     (`conclusion = "cancelled"`, `job_has_steps = true`, `"maximum execution time"`
        //     annotation) with `CI gate` failing and `workflow_run.conclusion = "failure"` MUST
        //     NEVER be suppressed as a non-failure!
        let timeout_cancelled = check(
            "rust-test (ubuntu-22.04, 1/4)",
            "60",
            "completed",
            Some("cancelled"),
            Some(500),
        );
        let mut timeout_anns = BTreeMap::new();
        timeout_anns.insert(
            "60".to_owned(),
            vec![CheckAnnotation {
                path: ".github".into(),
                annotation_level: "failure".into(),
                title: String::new(),
                message: "The job running on runner GitHub Actions 12 has exceeded the maximum execution time of 45 minutes.".into(),
            }],
        );
        let mut timeout_steps = BTreeMap::new();
        timeout_steps.insert("1".to_owned(), true);
        timeout_steps.insert("60".to_owned(), true);
        timeout_steps.insert("4".to_owned(), true);
        let mut live_failed_run = BTreeMap::new();
        live_failed_run.insert(
            500,
            LiveRunState {
                status: Some("completed".into()),
                conclusion: Some("failure".into()),
                run_attempt: Some(1),
            },
        );
        let ctx_timeout = RunTriageContext {
            annotations: Some(&timeout_anns),
            job_has_steps: Some(&timeout_steps),
            live_runs: Some(&live_failed_run),
            ..Default::default()
        };
        assert!(matches!(
            evaluate_checks_for_signal_with_context(
                &[
                    linux_ok.clone(),
                    timeout_cancelled.clone(),
                    gate_fail.clone()
                ],
                Some(&req),
                Some(&ctx_timeout),
            ),
            SignalCheckOutcome::Failed { .. }
        ));
        // Even with `ctx = None` (e.g. `/actions/runs/{rid}` unreachable), a cancelled sibling +
        // failing `CI gate` must NOT be speculatively swallowed as a cancelled run.
        assert!(matches!(
            evaluate_checks_for_signal_with_context(
                &[web_cancelled, gate_fail.clone()],
                Some(&req),
                None,
            ),
            SignalCheckOutcome::Failed { .. }
        ));

        // 6b) Mixed run: unacquired macOS job (`steps = false`) + step-running timed-out/cancelled
        //     Linux job (`steps = true`) + `CI gate` failure MUST surface as Failed (matches
        //     `scripts/rerun-unacquired.py`).
        let mut mixed_anns = anns.clone();
        mixed_anns.extend(timeout_anns);
        let mut mixed_steps = steps.clone();
        mixed_steps.insert("60".to_owned(), true);
        let ctx_mixed = RunTriageContext {
            annotations: Some(&mixed_anns),
            job_has_steps: Some(&mixed_steps),
            live_runs: Some(&live_failed_run),
            ..Default::default()
        };
        let mac_unacq_cancelled_2 = check(
            "rust-build (macos-15)",
            "2",
            "completed",
            Some("cancelled"),
            Some(500),
        );
        assert!(matches!(
            evaluate_checks_for_signal_with_context(
                &[
                    linux_ok.clone(),
                    mac_unacq_cancelled_2.clone(),
                    timeout_cancelled,
                    gate_fail.clone(),
                ],
                Some(&req),
                Some(&ctx_mixed),
            ),
            SignalCheckOutcome::Failed { .. }
        ));

        // 6c) Should-Fix 1 guard: `is_unacquired_job` requires positively observed `steps: []`
        //     (`Some(false)`) AND `run_id.is_some()`. Missing `/jobs` (`job_has_steps = None`) or
        //     non-Actions check (`run_id = None`) must NOT suppress as unacquired!
        let ctx_no_jobs = RunTriageContext {
            annotations: Some(&anns),
            job_has_steps: None,
            ..Default::default()
        };
        assert!(matches!(
            evaluate_checks_for_signal_with_context(
                &[linux_ok.clone(), mac_unacq_cancelled_2, gate_fail.clone()],
                Some(&req),
                Some(&ctx_no_jobs),
            ),
            SignalCheckOutcome::Failed { .. }
        ));
        let non_actions_unacq = check("external-ci", "2", "completed", Some("failure"), None);
        assert!(matches!(
            evaluate_checks_for_signal_with_context(&[non_actions_unacq], None, Some(&ctx),),
            SignalCheckOutcome::Failed { .. }
        ));

        // 6d) `stale_ext_ids`: stored `latest` contains Attempt 1 failing `ext_id = "1001"`
        //     alongside Attempt 2 failing `ext_id = "2001"`, while live Attempt 2 `run_jobs[500]`
        //     only contains `"2001"` (failed) and `"2002"` (passed). Stale Attempt 1 `"1001"`
        //     must be filtered out so only `"2001"` surfaces!
        let stale_a1 = check(
            "rust-test (macos-15)",
            "1001",
            "completed",
            Some("failure"),
            Some(500),
        );
        let live_a2_fail = check(
            "rust-test (ubuntu-22.04)",
            "2001",
            "completed",
            Some("failure"),
            Some(500),
        );
        let live_a2_pass = check(
            "rust-test (macos-15, a2)",
            "2002",
            "completed",
            Some("success"),
            Some(500),
        );
        let mut run_jobs_a2 = BTreeMap::new();
        run_jobs_a2.insert(500, vec![live_a2_fail.clone(), live_a2_pass.clone()]);
        let ctx_stale_filter = RunTriageContext {
            live_runs: Some(&live_failed_a2),
            run_jobs: Some(&run_jobs_a2),
            ..Default::default()
        };
        match evaluate_checks_for_signal_with_context(
            &[stale_a1, live_a2_fail, live_a2_pass],
            None,
            Some(&ctx_stale_filter),
        ) {
            SignalCheckOutcome::Failed { failing } => {
                let ids: Vec<&str> = failing.iter().map(|c| c.ext_id.as_str()).collect();
                assert_eq!(ids, vec!["2001"], "stale Attempt 1 ext_id must be excluded");
            }
            other => panic!("expected Failed with only Attempt 2 job, got {other:?}"),
        }

        // 7) Standalone `CI gate` failure with ALL siblings succeeding (0 cancelled, 0 unacquired)
        //    still surfaces as a real failure!
        assert!(matches!(
            evaluate_checks_for_signal_with_context(
                &[linux_ok, gate_fail.clone()],
                Some(&req),
                None
            ),
            SignalCheckOutcome::Failed { .. }
        ));

        // 8) Runtime infra failure + companion `CI gate` failure classifies as Infrastructure (not diluted to Unknown).
        let shutdown_job = check("macos-1", "10", "completed", Some("failure"), Some(500));
        let shutdown_ann = [CheckAnnotation {
            path: ".github".into(),
            annotation_level: "failure".into(),
            title: String::new(),
            message: "The runner has received a shutdown signal.".into(),
        }];
        let classified = classify_ci_failure(&[
            CheckEvidence {
                check: &shutdown_job,
                output_title: None,
                output_summary: None,
                annotations: &shutdown_ann,
            },
            CheckEvidence {
                check: &gate_fail,
                output_title: None,
                output_summary: None,
                annotations: &[],
            },
        ]);
        assert_eq!(classified.category, CiFailureCategory::Infrastructure);
        assert_eq!(
            classified.suggested_action,
            CiSuggestedAction::RerunFailedJobs
        );
    }

    #[test]
    fn emitted_ci_failure_tracking_is_idempotent_and_bounded() {
        let mut state = json!({});
        let id1 = ci_failure_external_id_for_branch("ghr_1", "main", "abc", "10,11");
        assert!(!has_emitted_ci_failure(&state, &id1));
        assert!(record_emitted_ci_failure(&mut state, &id1));
        assert!(has_emitted_ci_failure(&state, &id1));
        assert!(!record_emitted_ci_failure(&mut state, &id1));

        for i in 0..(MAX_EMITTED_CI_FAILURES + 10) {
            let id = ci_failure_external_id_for_pr("pr_1", "def", &i.to_string());
            assert!(record_emitted_ci_failure(&mut state, &id));
        }
        assert_eq!(
            state["emitted_ci_failures"].as_array().map(Vec::len),
            Some(MAX_EMITTED_CI_FAILURES)
        );
        assert!(
            !has_emitted_ci_failure(&state, &id1),
            "oldest emitted external_id should be evicted beyond FIFO bound"
        );
        let newest = ci_failure_external_id_for_pr(
            "pr_1",
            "def",
            &(MAX_EMITTED_CI_FAILURES + 9).to_string(),
        );
        assert!(has_emitted_ci_failure(&state, &newest));
    }

    #[test]
    fn timeout_cancelled_jobs_are_included_in_evidence_and_classified_as_timeout_investigate() {
        let mut req = BTreeSet::new();
        req.insert("CI gate".to_owned());

        let web_ok = check("web", "1", "completed", Some("success"), Some(881));
        let timed_out_job = check(
            "rust-test (ubuntu-22.04, 4/4)",
            "143716803912",
            "completed",
            Some("cancelled"),
            Some(881),
        );
        let gate_fail = check(
            "CI gate",
            "143748856866",
            "completed",
            Some("failure"),
            Some(881),
        );

        let timeout_ann = vec![CheckAnnotation {
            path: ".github".into(),
            annotation_level: "failure".into(),
            title: String::new(),
            message: "The job has exceeded the maximum execution time of 45m0s".into(),
        }];
        let gate_ann = vec![CheckAnnotation {
            path: ".github".into(),
            annotation_level: "failure".into(),
            title: String::new(),
            message: "Process completed with exit code 1.".into(),
        }];
        let mut anns = BTreeMap::new();
        anns.insert(timed_out_job.ext_id.clone(), timeout_ann.clone());
        anns.insert(gate_fail.ext_id.clone(), gate_ann.clone());

        let mut steps = BTreeMap::new();
        steps.insert(web_ok.ext_id.clone(), true);
        steps.insert(timed_out_job.ext_id.clone(), true);
        steps.insert(gate_fail.ext_id.clone(), true);

        let mut live_failed = BTreeMap::new();
        live_failed.insert(
            881,
            LiveRunState {
                status: Some("completed".into()),
                conclusion: Some("failure".into()),
                run_attempt: Some(1),
            },
        );
        let mut run_jobs = BTreeMap::new();
        run_jobs.insert(
            881,
            vec![web_ok.clone(), timed_out_job.clone(), gate_fail.clone()],
        );

        let ctx = RunTriageContext {
            annotations: Some(&anns),
            job_has_steps: Some(&steps),
            live_runs: Some(&live_failed),
            run_jobs: Some(&run_jobs),
            ..Default::default()
        };

        // 1) #881 exact scenario: `rust-test (ubuntu-22.04, 4/4)` (cancelled at 45m0s) + `CI gate`
        //    (failure) -> both are in `failing` in canonical `(kind, name)` order, classified as Timeout + Investigate!
        let rows = [web_ok.clone(), timed_out_job.clone(), gate_fail.clone()];
        let SignalCheckOutcome::Failed { failing } =
            evaluate_checks_for_signal_with_context(&rows, Some(&req), Some(&ctx))
        else {
            panic!("expected Failed outcome for #881 timeout-minutes run");
        };
        let names: Vec<&str> = failing.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, vec!["CI gate", "rust-test (ubuntu-22.04, 4/4)"]);

        let evidence: Vec<CheckEvidence<'_>> = failing
            .iter()
            .map(|c| CheckEvidence {
                check: c,
                output_title: None,
                output_summary: None,
                annotations: anns.get(&c.ext_id).map(Vec::as_slice).unwrap_or(&[]),
            })
            .collect();
        let classified = classify_ci_failure(&evidence);
        assert_eq!(classified.category, CiFailureCategory::Timeout);
        assert_eq!(classified.suggested_action, CiSuggestedAction::Investigate);
        assert!(classified.infra_reasons.is_empty());

        // 2) Out-of-order `check_run` for `CI gate` ONLY in stored rows while `ctx.run_jobs` has
        //    the timed-out sibling -> STILL surfaces both `CI gate` and `rust-test (ubuntu-22.04, 4/4)`!
        let gate_only = [gate_fail.clone()];
        let SignalCheckOutcome::Failed { failing: ooo } =
            evaluate_checks_for_signal_with_context(&gate_only, Some(&req), Some(&ctx))
        else {
            panic!("expected Failed for out-of-order CI gate check_run");
        };
        let ooo_names: Vec<&str> = ooo.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(ooo_names, vec!["CI gate", "rust-test (ubuntu-22.04, 4/4)"]);

        // 3) Workflow WITHOUT `CI gate` where `rust-test` hit `timeout-minutes` and GitHub marked
        //    `workflow_run.conclusion = "cancelled"` -> still surfaces Timeout + Investigate!
        let mut live_cancelled = BTreeMap::new();
        live_cancelled.insert(
            881,
            LiveRunState {
                status: Some("completed".into()),
                conclusion: Some("cancelled".into()),
                run_attempt: Some(1),
            },
        );
        let mut run_jobs_no_gate = BTreeMap::new();
        run_jobs_no_gate.insert(881, vec![web_ok.clone(), timed_out_job.clone()]);
        let ctx_no_gate = RunTriageContext {
            annotations: Some(&anns),
            job_has_steps: Some(&steps),
            live_runs: Some(&live_cancelled),
            run_jobs: Some(&run_jobs_no_gate),
            ..Default::default()
        };
        let no_gate_rows = [web_ok.clone(), timed_out_job.clone()];
        let SignalCheckOutcome::Failed {
            failing: no_gate_failing,
        } = evaluate_checks_for_signal_with_context(&no_gate_rows, None, Some(&ctx_no_gate))
        else {
            panic!("expected Failed for single-job timeout-minutes run without CI gate");
        };
        assert_eq!(
            no_gate_failing
                .iter()
                .map(|c| c.name.as_str())
                .collect::<Vec<_>>(),
            vec!["rust-test (ubuntu-22.04, 4/4)"]
        );

        // 4) Manual cancel (`workflow_run.conclusion = "cancelled"`, NO timeout annotation) stays suppressed!
        let empty_anns: BTreeMap<String, Vec<CheckAnnotation>> = BTreeMap::new();
        let ctx_manual_cancel = RunTriageContext {
            annotations: Some(&empty_anns),
            job_has_steps: Some(&steps),
            live_runs: Some(&live_cancelled),
            run_jobs: Some(&run_jobs),
            ..Default::default()
        };
        assert_eq!(
            evaluate_checks_for_signal_with_context(&rows, Some(&req), Some(&ctx_manual_cancel)),
            SignalCheckOutcome::CancelledOrNeutral
        );

        // 5) Source-file failure annotation containing the timeout phrase is NOT misclassified as Timeout!
        let code_row = check("unit-test", "99", "completed", Some("failure"), Some(881));
        let code_ann = [CheckAnnotation {
            path: "src/ci_triage.rs".into(),
            annotation_level: "failure".into(),
            title: "assertion failed".into(),
            message: "expected \"has exceeded the maximum execution time of 45m0s\"".into(),
        }];
        let code_cls = classify_ci_failure(&[CheckEvidence {
            check: &code_row,
            output_title: None,
            output_summary: None,
            annotations: &code_ann,
        }]);
        assert_eq!(code_cls.category, CiFailureCategory::CodeFailure);
        assert_eq!(code_cls.suggested_action, CiSuggestedAction::FixCode);

        // 6) Mixed real code failure + timeout-cancelled job -> CodeFailure + FixCode wins!
        let mixed_cls = classify_ci_failure(&[
            CheckEvidence {
                check: &code_row,
                output_title: None,
                output_summary: None,
                annotations: &code_ann,
            },
            CheckEvidence {
                check: &timed_out_job,
                output_title: None,
                output_summary: None,
                annotations: &timeout_ann,
            },
            CheckEvidence {
                check: &gate_fail,
                output_title: None,
                output_summary: None,
                annotations: &gate_ann,
            },
        ]);
        assert_eq!(mixed_cls.category, CiFailureCategory::CodeFailure);
        assert_eq!(mixed_cls.suggested_action, CiSuggestedAction::FixCode);

        // 7) Explicit `conclusion = "timed_out"` also classifies as Timeout + Investigate!
        let explicit_timeout = check("e2e", "100", "completed", Some("timed_out"), Some(881));
        let explicit_cls = classify_ci_failure(&[CheckEvidence {
            check: &explicit_timeout,
            output_title: None,
            output_summary: None,
            annotations: &[],
        }]);
        assert_eq!(explicit_cls.category, CiFailureCategory::Timeout);
        assert_eq!(
            explicit_cls.suggested_action,
            CiSuggestedAction::Investigate
        );
    }

    #[test]
    fn pr_ci_owner_notice_dedupes_across_order_resets_on_clear_and_suppresses_assigned_and_draft() {
        let mut pr = sample_pr(1015, "me", None, false);
        let mut st = json!({});

        // Run 1: fails {A} -> Post and persist sorted failing check names + timestamp.
        let a_run1 = check(
            "PR description",
            "10",
            "completed",
            Some("failure"),
            Some(1),
        );
        assert_eq!(
            decide_pr_ci_owner_notice(&mut st, &pr, &[&a_run1], 100),
            (OwnerNoticeDecision::Post, true)
        );
        assert_eq!(
            st[PR_CI_NOTICES_KEY][&pr.id],
            json!({ "checks": ["PR description"], "updated_at": 100 })
        );

        // Run 2 (new check_run ext_id, new head SHA, same check-name set) -> SuppressedDuplicate.
        let a_run2 = check(
            "PR description",
            "20",
            "completed",
            Some("failure"),
            Some(2),
        );
        assert_eq!(
            decide_pr_ci_owner_notice(&mut st, &pr, &[&a_run2], 200),
            (OwnerNoticeDecision::SuppressedDuplicate, false)
        );

        // Run 3: failing set expands to {B, A} -> Post and store sorted union.
        let b_run3 = check("rust-test", "21", "completed", Some("failure"), Some(2));
        assert_eq!(
            decide_pr_ci_owner_notice(&mut st, &pr, &[&b_run3, &a_run2], 300),
            (OwnerNoticeDecision::Post, true)
        );
        assert_eq!(
            st[PR_CI_NOTICES_KEY][&pr.id],
            json!({ "checks": ["PR description", "rust-test"], "updated_at": 300 })
        );

        // Run 4: same {A, B} set in opposite order -> SuppressedDuplicate.
        let a_run4 = check(
            "PR description",
            "30",
            "completed",
            Some("failure"),
            Some(3),
        );
        let b_run4 = check("rust-test", "31", "completed", Some("failure"), Some(3));
        assert_eq!(
            decide_pr_ci_owner_notice(&mut st, &pr, &[&a_run4, &b_run4], 400),
            (OwnerNoticeDecision::SuppressedDuplicate, false)
        );

        // Run 5 (SF1): failing set shrinks to {A} -> SuppressedDuplicate AND union remains {A, B}.
        assert_eq!(
            decide_pr_ci_owner_notice(&mut st, &pr, &[&a_run4], 500),
            (OwnerNoticeDecision::SuppressedDuplicate, false)
        );
        assert_eq!(
            st[PR_CI_NOTICES_KEY][&pr.id]["checks"],
            json!(["PR description", "rust-test"])
        );

        // Run 5b (SF1): new check {C} arrives alone -> Post and persist union {A, C, B}.
        let c_run5 = check("lint", "32", "completed", Some("failure"), Some(4));
        assert_eq!(
            decide_pr_ci_owner_notice(&mut st, &pr, &[&c_run5], 550),
            (OwnerNoticeDecision::Post, true)
        );
        assert_eq!(
            st[PR_CI_NOTICES_KEY][&pr.id],
            json!({ "checks": ["PR description", "lint", "rust-test"], "updated_at": 550 })
        );

        // Another PR in the same repo is tracked independently.
        let pr2 = sample_pr(1016, "me", None, false);
        assert_eq!(
            decide_pr_ci_owner_notice(&mut st, &pr2, &[&a_run4], 600),
            (OwnerNoticeDecision::Post, true)
        );

        // Clearing PR 1 keeps PR 2 intact; clearing both cleans up the empty object.
        assert!(clear_pr_ci_notice(&mut st, &pr.id));
        assert!(!clear_pr_ci_notice(&mut st, &pr.id));
        assert!(st[PR_CI_NOTICES_KEY].get(&pr2.id).is_some());
        assert!(clear_pr_ci_notice(&mut st, &pr2.id));
        assert!(st.get(PR_CI_NOTICES_KEY).is_none());

        // Same {A} failing after a pass/clear re-announces once.
        assert_eq!(
            decide_pr_ci_owner_notice(&mut st, &pr, &[&a_run4], 700),
            (OwnerNoticeDecision::Post, true)
        );
        assert!(clear_pr_ci_notice(&mut st, &pr.id));

        // Draft WIP PR is suppressed without recording a notice entry; ready_for_review announces once.
        pr.draft = true;
        assert_eq!(
            decide_pr_ci_owner_notice(&mut st, &pr, &[&a_run4], 800),
            (OwnerNoticeDecision::SuppressedDraft, false)
        );
        assert!(st.get(PR_CI_NOTICES_KEY).is_none());
        pr.draft = false;
        assert_eq!(
            decide_pr_ci_owner_notice(&mut st, &pr, &[&a_run4], 900),
            (OwnerNoticeDecision::Post, true)
        );
        assert!(clear_pr_ci_notice(&mut st, &pr.id));

        // Explicitly assigned PR is suppressed without recording a notice entry; unassign announces once.
        assert!(update_pr_assignees_in_poll_state(
            &mut st,
            &pr.id,
            true,
            &["dev".into()]
        ));
        assert_eq!(
            decide_pr_ci_owner_notice(&mut st, &pr, &[&a_run4], 1000),
            (OwnerNoticeDecision::SuppressedAssigned, false)
        );
        assert!(st.get(PR_CI_NOTICES_KEY).is_none());
        assert!(update_pr_assignees_in_poll_state(
            &mut st,
            &pr.id,
            true,
            &[]
        ));
        assert_eq!(
            decide_pr_ci_owner_notice(&mut st, &pr, &[&a_run4], 1100),
            (OwnerNoticeDecision::Post, true)
        );

        // Malformed poll_state["pr_ci_notices"] recovers cleanly.
        let mut malformed = json!({ PR_CI_NOTICES_KEY: "corrupt" });
        assert_eq!(
            decide_pr_ci_owner_notice(&mut malformed, &pr, &[&a_run4], 1200),
            (OwnerNoticeDecision::Post, true)
        );
        assert_eq!(
            malformed[PR_CI_NOTICES_KEY][&pr.id],
            json!({ "checks": ["PR description"], "updated_at": 1200 })
        );
    }

    #[test]
    fn pr_ci_owner_notice_reconciles_per_check_passes_and_requires_all_declared_gate_checks() {
        let pr = sample_pr(1017, "me", None, false);
        let mut st = json!({});
        let desc_fail = check("PR description", "1", "completed", Some("failure"), Some(1));
        let rust_fail = check("rust-test", "2", "completed", Some("failure"), Some(2));
        assert_eq!(
            decide_pr_ci_owner_notice(&mut st, &pr, &[&desc_fail, &rust_fail], 100),
            (OwnerNoticeDecision::Post, true)
        );

        // Fast workflow passing alone clears only "PR description", NOT unstarted "rust-test",
        // regardless of whether required checks are declared or empty.
        let desc_ok = check("PR description", "3", "completed", Some("success"), Some(3));
        let req_both: BTreeSet<String> = ["PR description", "CI gate"]
            .into_iter()
            .map(String::from)
            .collect();
        assert!(reconcile_pr_ci_notice_passes(
            &mut st,
            &pr.id,
            &[desc_ok.clone()],
            &req_both,
            true,
            200,
        ));
        assert_eq!(
            st[PR_CI_NOTICES_KEY][&pr.id],
            json!({ "checks": ["rust-test"], "updated_at": 200 })
        );

        // Repeated fast pass with still no rows for "rust-test" does not wipe it.
        assert!(!reconcile_pr_ci_notice_passes(
            &mut st,
            &pr.id,
            &[desc_ok.clone()],
            &BTreeSet::new(),
            true,
            250,
        ));
        assert_eq!(
            st[PR_CI_NOTICES_KEY][&pr.id]["checks"],
            json!(["rust-test"])
        );

        // Pending and cancelled rows never clear an announced failure.
        let rust_pending = check("rust-test", "4", "in_progress", None, Some(4));
        let rust_cancelled = check("rust-test", "5", "completed", Some("cancelled"), Some(5));
        assert!(!reconcile_pr_ci_notice_passes(
            &mut st,
            &pr.id,
            &[rust_pending],
            &BTreeSet::new(),
            false,
            300,
        ));
        assert!(!reconcile_pr_ci_notice_passes(
            &mut st,
            &pr.id,
            &[rust_cancelled],
            &BTreeSet::new(),
            false,
            310,
        ));

        // Same check name passing as check_run while failing as commit status stays failing.
        let mut status_fail = check("rust-test", "6", "completed", Some("failure"), None);
        status_fail.kind = "status".into();
        let rust_ok = check("rust-test", "7", "completed", Some("success"), Some(6));
        assert!(!reconcile_pr_ci_notice_passes(
            &mut st,
            &pr.id,
            &[rust_ok.clone(), status_fail],
            &BTreeSet::new(),
            false,
            320,
        ));

        // Downstream skipped job during a failing run (`all_settled_passed = false`) keeps state,
        // while `skipped` on a settled passing run clears it and removes the empty root object.
        let rust_skipped = check("rust-test", "8", "completed", Some("skipped"), Some(7));
        assert!(!reconcile_pr_ci_notice_passes(
            &mut st,
            &pr.id,
            &[rust_skipped.clone()],
            &BTreeSet::new(),
            false,
            330,
        ));
        assert!(reconcile_pr_ci_notice_passes(
            &mut st,
            &pr.id,
            &[rust_skipped],
            &BTreeSet::new(),
            true,
            340,
        ));
        assert!(st.get(PR_CI_NOTICES_KEY).is_none());

        // With required checks present & green (case-insensitive), even renamed checks clear.
        let gate_fail = check("CI gate", "9", "completed", Some("failure"), Some(8));
        let old_job_fail = check("renamed-job", "10", "completed", Some("failure"), Some(8));
        assert_eq!(
            decide_pr_ci_owner_notice(&mut st, &pr, &[&gate_fail, &old_job_fail], 400),
            (OwnerNoticeDecision::Post, true)
        );
        let gate_ok = check("ci gate", "11", "completed", Some("success"), Some(9));
        assert!(reconcile_pr_ci_notice_passes(
            &mut st,
            &pr.id,
            &[desc_ok, gate_ok],
            &req_both,
            true,
            500,
        ));
        assert!(st.get(PR_CI_NOTICES_KEY).is_none());
    }

    #[test]
    fn pr_ci_owner_notice_enforces_max_cap_and_prunes_closed_and_orphans() {
        let (_dir, store) = temp_store();
        store.ensure_workspace().expect("ensure default workspace");
        let mut st = json!({});
        let fail = check("rust-test", "1", "completed", Some("failure"), Some(1));

        for i in 1..=(MAX_PR_CI_NOTICES as i64) {
            let pr = sample_pr(i, "me", None, false);
            assert_eq!(
                decide_pr_ci_owner_notice(&mut st, &pr, &[&fail], 1_000 + i),
                (OwnerNoticeDecision::Post, true)
            );
        }
        assert_eq!(
            st[PR_CI_NOTICES_KEY].as_object().map(Map::len),
            Some(MAX_PR_CI_NOTICES)
        );

        // Inject a malformed entry alongside the capped map, then insert 5 more PRs (one reusing tie ts).
        st[PR_CI_NOTICES_KEY]["ghp_corrupt"] = json!("not-an-object");
        for offset in 1..=5_i64 {
            let pr = sample_pr(MAX_PR_CI_NOTICES as i64 + offset, "me", None, false);
            let ts = if offset == 5 { 1_001 } else { 2_000 + offset };
            assert_eq!(
                decide_pr_ci_owner_notice(&mut st, &pr, &[&fail], ts),
                (OwnerNoticeDecision::Post, true)
            );
        }
        let map = st[PR_CI_NOTICES_KEY].as_object().expect("notices object");
        assert_eq!(map.len(), MAX_PR_CI_NOTICES);
        assert!(!map.contains_key("ghp_corrupt"));
        for evicted_id in 1..=5 {
            assert!(
                !map.contains_key(&format!("ghp_{evicted_id}")),
                "oldest ghp_{evicted_id} should be evicted"
            );
        }
        assert!(
            map.contains_key(&format!("ghp_{}", MAX_PR_CI_NOTICES + 5)),
            "newly inserted PR must be kept even on timestamp tie"
        );

        // Orphan prune against SQLite: keep live open PR of `ghr_1`, drop closed, other-repo,
        // nonexistent, and empty-checks entries.
        let mut open_pr = sample_pr(9001, "me", None, false);
        open_pr.state = "open".into();
        let mut closed_pr = sample_pr(9002, "me", None, false);
        closed_pr.state = "closed".into();
        let mut other_repo_pr = sample_pr(9003, "me", None, false);
        other_repo_pr.repo_id = "ghr_other".into();
        let repo1 = sample_repo();
        let mut repo2 = sample_repo();
        repo2.id = "ghr_other".into();
        repo2.gh_id = 2;
        repo2.name = "other".into();
        repo2.full_name = "acme/other".into();
        store
            .write::<_, steve_store::StoreError>(|w| {
                let party = w.contacts().insert(
                    "default",
                    &steve_store::NewParty::new("org", "Org", "usr_dev"),
                )?;
                let account = steve_store::Accounts(w).insert(
                    "default",
                    &steve_store::account_rows::NewAccount {
                        system_id: "github".into(),
                        family: "github".into(),
                        party_id: party.id,
                        kind: "app_bot".into(),
                        handle: "steve-test[bot]".into(),
                        handle_display: "steve-test[bot]".into(),
                        display_name: "steve-test[bot]".into(),
                        verified: true,
                        confidence: 1.0,
                        source: "connect".into(),
                        source_label: String::new(),
                    },
                )?;
                steve_store::Connections(w).insert(&steve_store::ConnRow {
                    id: repo1.connection_id.clone(),
                    workspace_id: "default".into(),
                    account_id: account.id,
                    adapter: crate::adapters::github_app::ID.into(),
                    auth: "none".into(),
                    granted_scopes: vec![],
                    caps: vec![],
                    disabled_caps: vec![],
                    credential_item: None,
                    status: "ok".into(),
                    health: Default::default(),
                    config: json!({}),
                    last_sync: None,
                    created_by: "usr_dev".into(),
                    revision: 1,
                    created: 1,
                    updated: 1,
                })?;
                steve_store::github::insert_repo(w, &repo1)?;
                steve_store::github::insert_repo(w, &repo2)?;
                steve_store::github::upsert_pr(w, &open_pr)?;
                steve_store::github::upsert_pr(w, &closed_pr)?;
                steve_store::github::upsert_pr(w, &other_repo_pr)?;
                let mut prune_st = json!({
                    PR_CI_NOTICES_KEY: {
                        open_pr.id.clone(): { "checks": ["rust-test"], "updated_at": 10 },
                        closed_pr.id.clone(): { "checks": ["rust-test"], "updated_at": 10 },
                        other_repo_pr.id.clone(): { "checks": ["rust-test"], "updated_at": 10 },
                        "ghp_missing": { "checks": ["rust-test"], "updated_at": 10 },
                        "ghp_empty_checks": { "checks": [], "updated_at": 10 },
                    }
                });
                let changed = prune_closed_pr_ci_notices(w, "ghr_1", &mut prune_st)?;
                assert!(changed);
                let kept = prune_st[PR_CI_NOTICES_KEY].as_object().expect("kept map");
                assert_eq!(kept.len(), 1);
                assert!(kept.contains_key(&open_pr.id));
                Ok(())
            })
            .expect("orphan prune");
    }
}
