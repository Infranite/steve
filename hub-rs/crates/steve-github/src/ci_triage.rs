//! Deterministic CI failure triage (B-46):
//! 1. Deduplicate per `(repo, head_sha, sorted failed job set)` and merge subsequent updates into
//!    the same card.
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

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use steve_store::github::{CheckRow, PrRow, RepoRow};
use steve_store::{DecisionRows, NewDecision, Read, Result as StoreResult, W};
use steve_types::{
    CiFailedCheck, CiFailureCategory, CiFailureTarget, CiSuggestedAction, DecisionPrompt,
    DecisionStatus,
};

use crate::sync::{CheckConclusion, latest_checks, row_is_failure};

/// Cache TTL for repository-declared required status checks stored in `gh_repos.poll_state`.
pub const REQUIRED_CHECKS_TTL_MS: i64 = 10 * 60_000;
/// Maximum number of owner-configured `settings.required_checks` entries.
pub const REQUIRED_CHECKS_MAX_COUNT: usize = 64;
/// Maximum character length of one configured required check name.
pub const REQUIRED_CHECK_NAME_MAX_CHARS: usize = 200;
/// Maximum failing/cancelled check runs whose annotations are fetched during a single sync event
/// (covers typical multi-shard CI workflows so active timed-out/failing jobs are never starved).
pub const MAX_ANNOTATIONS_FETCH_PER_SYNC: usize = 20;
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
    JobTimeout,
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
            Self::JobTimeout => "job_timeout",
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
    /// `true` when structured workflow topology (`needs` or required-check execution order) marks
    /// this check as a downstream aggregator/gate for failing/cancelled siblings in the same run.
    pub is_aggregator: bool,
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

fn platform_infra_reason(
    check: &CheckRow,
    output_title: Option<&str>,
    output_summary: Option<&str>,
    annotations: &[CheckAnnotation],
) -> Option<InfraReason> {
    for ann in annotations {
        if ann.is_platform_path()
            && let Some(reason) =
                match_infra_text(&ann.title).or_else(|| match_infra_text(&ann.message))
        {
            return Some(reason);
        }
    }
    match_infra_text(&check.summary)
        .or_else(|| output_title.and_then(match_infra_text))
        .or_else(|| output_summary.and_then(match_infra_text))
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
        return PerCheckClass::Infrastructure(InfraReason::JobTimeout);
    }
    if let Some(reason) =
        platform_infra_reason(ev.check, ev.output_title, ev.output_summary, ev.annotations)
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
/// - All non-aggregator checks matched as infrastructure or execution timeout (`timed_out` or
///   cancelled at `timeout-minutes` with [`MAX_EXECUTION_TIME_ANNOTATION`]) ->
///   `Infrastructure` + `RerunFailedJobs` (if Actions `run_id` exists, else `Investigate`).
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

    let mut evidence_platforms = BTreeSet::new();
    for ev in evidence {
        if let Some(platform) = platform_of_job(&ev.check.name, "rust-build")
            .or_else(|| platform_of_job(&ev.check.name, "rust-test"))
        {
            evidence_platforms.insert(platform);
        }
    }

    let mut classes = Vec::with_capacity(evidence.len());
    let mut non_gate_classes = Vec::with_capacity(evidence.len());
    let mut infra_set = BTreeSet::new();
    for ev in evidence {
        let c = classify_one(ev);
        if let PerCheckClass::Infrastructure(reason) = c {
            infra_set.insert(reason);
        }
        let pure_aggregator = (ev.is_aggregator
            || is_gate_aggregator(&ev.check.name)
            || platform_of_job(&ev.check.name, "rust")
                .is_some_and(|p| evidence_platforms.contains(p)))
            && !ev
                .annotations
                .iter()
                .any(CheckAnnotation::is_source_code_failure);
        if !pure_aggregator {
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

/// Structured step-conclusion facts extracted from `GET /repos/{o}/{r}/actions/runs/{id}/jobs`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct JobStepFacts {
    pub has_steps: bool,
    pub has_failed_step: bool,
    pub has_cancelled_step: bool,
}

/// Supplementary per-sync run metadata used to suppress non-failure runs:
/// - superseded earlier attempts when a newer attempt of the same run is queued, running, or passed,
/// - manually or concurrency-cancelled workflow runs (or manually-cancelled upstream jobs) whose
///   `if: always()` gate check failed, and
/// - unacquired hosted-runner runs matching `scripts/rerun-unacquired.py` (no step ran +
///   `"not acquired by Runner"` annotation, with every other failed/cancelled job being a gate
///   or starved `rust (RUNNER)` aggregator).
#[derive(Debug, Default)]
pub struct RunTriageContext<'a> {
    pub annotations: Option<&'a BTreeMap<String, Vec<CheckAnnotation>>>,
    pub output_text: Option<&'a BTreeMap<String, (Option<String>, Option<String>)>>,
    /// Structured per-job step facts keyed by check-run `ext_id`.
    pub job_steps: Option<&'a BTreeMap<String, JobStepFacts>>,
    /// Live latest-attempt workflow run state (`status`, `conclusion`, `run_attempt`) keyed by
    /// Actions `run_id`.
    pub live_runs: Option<&'a BTreeMap<i64, LiveRunState>>,
    /// `workflow_run.run_attempt` from the incoming webhook payload (if any), used to detect
    /// delayed webhooks from an earlier attempt superseded by a newer `live_runs[rid].run_attempt`.
    pub webhook_run_attempts: Option<&'a BTreeMap<i64, u64>>,
    /// Complete latest-attempt Actions job rows fetched from `/actions/runs/{run_id}/jobs` for
    /// failing workflow runs.
    pub run_jobs: Option<&'a BTreeMap<i64, Vec<CheckRow>>>,
    /// Optional structured GitHub Actions `needs` DAG keyed by `run_id` -> job name -> upstream
    /// job names, used to propagate upstream cancellations/failures through custom gate jobs.
    pub job_needs: Option<&'a BTreeMap<i64, BTreeMap<String, Vec<String>>>>,
}

fn contains_unacquired_phrase(text: &str) -> bool {
    text.to_ascii_lowercase()
        .contains(&UNACQUIRED_ANNOTATION.to_ascii_lowercase())
}

fn check_context_evidence<'a>(
    c: &CheckRow,
    cx: &'a RunTriageContext<'_>,
) -> (&'a [CheckAnnotation], Option<&'a str>, Option<&'a str>) {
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
    (anns, title, summary)
}

fn has_platform_infra_evidence(c: &CheckRow, ctx: Option<&RunTriageContext<'_>>) -> bool {
    if is_unacquired_job(c, ctx) {
        return true;
    }
    let Some(cx) = ctx else {
        return false;
    };
    let (anns, title, summary) = check_context_evidence(c, cx);
    platform_infra_reason(c, title, summary, anns).is_some()
}

fn has_failed_step(c: &CheckRow, ctx: Option<&RunTriageContext<'_>>) -> bool {
    ctx.and_then(|cx| cx.job_steps)
        .and_then(|m| m.get(&c.ext_id))
        .is_some_and(|s| s.has_failed_step)
}

fn has_source_code_failure(c: &CheckRow, ctx: Option<&RunTriageContext<'_>>) -> bool {
    ctx.and_then(|cx| cx.annotations)
        .and_then(|m| m.get(&c.ext_id))
        .is_some_and(|anns| anns.iter().any(CheckAnnotation::is_source_code_failure))
}

fn normalized_name(name: &str) -> String {
    name.trim().to_ascii_lowercase()
}

fn normalize_required_set(
    required_contexts: Option<&BTreeSet<String>>,
) -> Option<BTreeSet<String>> {
    let required = required_contexts.filter(|s| !s.is_empty())?;
    let required_lower: BTreeSet<String> = required
        .iter()
        .map(|s| normalized_name(s))
        .filter(|s| !s.is_empty())
        .collect();
    (!required_lower.is_empty()).then_some(required_lower)
}

fn lookup_job_needs<'a>(
    needs_map: &'a BTreeMap<String, Vec<String>>,
    job_norm: &str,
) -> Option<&'a Vec<String>> {
    needs_map.get(job_norm).or_else(|| {
        needs_map
            .iter()
            .find(|(k, _)| k.trim().eq_ignore_ascii_case(job_norm))
            .map(|(_, v)| v)
    })
}

fn transitively_needs(
    needs_map: &BTreeMap<String, Vec<String>>,
    job_norm: &str,
    targets_lower: &BTreeSet<String>,
) -> bool {
    let mut visited = BTreeSet::new();
    let mut queue = VecDeque::new();
    if let Some(deps) = lookup_job_needs(needs_map, job_norm) {
        for dep in deps {
            let dep_norm = normalized_name(dep);
            if !dep_norm.is_empty() && visited.insert(dep_norm.clone()) {
                queue.push_back(dep_norm);
            }
        }
    }
    while let Some(cur) = queue.pop_front() {
        if targets_lower.contains(&cur) {
            return true;
        }
        if let Some(deps) = lookup_job_needs(needs_map, &cur) {
            for dep in deps {
                let dep_norm = normalized_name(dep);
                if !dep_norm.is_empty() && visited.insert(dep_norm.clone()) {
                    queue.push_back(dep_norm);
                }
            }
        }
    }
    false
}

fn is_dependent_aggregator_of(
    candidate: &CheckRow,
    upstream: &[&CheckRow],
    required_lower: Option<&BTreeSet<String>>,
    ctx: Option<&RunTriageContext<'_>>,
) -> bool {
    if upstream.is_empty()
        || upstream.iter().any(|u| u.ext_id == candidate.ext_id)
        || has_source_code_failure(candidate, ctx)
    {
        return false;
    }
    let candidate_lower = normalized_name(&candidate.name);
    if let Some(needs_map) = candidate
        .run_id
        .and_then(|rid| ctx.and_then(|cx| cx.job_needs).and_then(|m| m.get(&rid)))
        && lookup_job_needs(needs_map, &candidate_lower).is_some()
    {
        let targets_lower: BTreeSet<String> = upstream
            .iter()
            .filter(|u| u.run_id == candidate.run_id)
            .map(|u| normalized_name(&u.name))
            .collect();
        return transitively_needs(needs_map, &candidate_lower, &targets_lower);
    }
    if is_gate_aggregator(&candidate.name) {
        return true;
    }
    let upstream_platforms: BTreeSet<&str> = upstream
        .iter()
        .filter(|u| u.run_id == candidate.run_id)
        .filter_map(|u| {
            platform_of_job(&u.name, "rust-build").or_else(|| platform_of_job(&u.name, "rust-test"))
        })
        .collect();
    if platform_of_job(&candidate.name, "rust").is_some_and(|p| upstream_platforms.contains(p)) {
        return true;
    }
    if let Some(req) = required_lower
        && req.contains(&candidate_lower)
    {
        return upstream.iter().any(|u| {
            u.run_id == candidate.run_id
                && !req.contains(&normalized_name(&u.name))
                && matches!(
                    (candidate.started, u.started, u.completed),
                    (Some(g_start), Some(u_start), Some(u_end))
                        if g_start >= u_end && g_start > u_start
                )
        });
    }
    false
}

/// Returns the `ext_id`s of checks in `failing` that act as downstream aggregators/gates for at
/// least one failing or cancelled sibling job in the same workflow run.
pub fn dependent_aggregator_ext_ids(
    failing: &[&CheckRow],
    required_contexts: Option<&BTreeSet<String>>,
    ctx: Option<&RunTriageContext<'_>>,
) -> BTreeSet<String> {
    let required_lower = normalize_required_set(required_contexts);
    let mut by_run: BTreeMap<i64, Vec<&CheckRow>> = BTreeMap::new();
    for c in failing {
        if let Some(rid) = c.run_id {
            by_run.entry(rid).or_default().push(c);
        }
    }
    let mut out = BTreeSet::new();
    for checks in by_run.into_values() {
        for candidate in &checks {
            let upstream: Vec<&CheckRow> = checks
                .iter()
                .copied()
                .filter(|u| u.ext_id != candidate.ext_id && !is_gate_aggregator(&u.name))
                .collect();
            if is_dependent_aggregator_of(candidate, &upstream, required_lower.as_ref(), ctx) {
                out.insert(candidate.ext_id.clone());
            }
        }
    }
    out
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
    // `/actions/runs/{id}/jobs`; if `/jobs` was unavailable (`None`) or any step ran, NEVER treat
    // the job as unacquired.
    if cx
        .job_steps
        .and_then(|m| m.get(&c.ext_id))
        .map(|s| s.has_steps)
        != Some(false)
    {
        return false;
    }
    let (anns, title, summary) = check_context_evidence(c, cx);
    let ann_hit = anns.iter().any(|a| {
        a.is_platform_path()
            && (contains_unacquired_phrase(&a.message) || contains_unacquired_phrase(&a.title))
    });
    if ann_hit {
        return true;
    }
    if contains_unacquired_phrase(&c.summary) {
        return true;
    }
    title.is_some_and(contains_unacquired_phrase) || summary.is_some_and(contains_unacquired_phrase)
}

/// True when `c` is a GitHub Actions job that was marked `conclusion = "cancelled"` because it
/// exceeded its execution time limit (`timeout-minutes` / [`MAX_EXECUTION_TIME_ANNOTATION`]),
/// distinct from unacquired runners, failed steps, and manually cancelled jobs.
pub fn is_timeout_cancelled_job(c: &CheckRow, ctx: Option<&RunTriageContext<'_>>) -> bool {
    if c.status != "completed" || c.run_id.is_none() || c.conclusion.as_deref() != Some("cancelled")
    {
        return false;
    }
    let Some(cx) = ctx else {
        return false;
    };
    if is_unacquired_job(c, ctx) || has_failed_step(c, ctx) {
        return false;
    }
    let (anns, title, summary) = check_context_evidence(c, cx);
    has_max_execution_time_evidence(c, title, summary, anns)
}

/// True when `c` is a GitHub Actions job marked `conclusion = "cancelled"` with structured platform
/// infrastructure evidence (such as `RunnerShutdown` or `RunnerLostCommunication`) and without any
/// failed step or unacquired-runner match.
pub fn is_infra_cancelled_job(c: &CheckRow, ctx: Option<&RunTriageContext<'_>>) -> bool {
    if c.status != "completed"
        || c.run_id.is_none()
        || c.conclusion.as_deref() != Some("cancelled")
        || ctx.is_none()
        || is_unacquired_job(c, ctx)
        || has_failed_step(c, ctx)
    {
        return false;
    }
    has_platform_infra_evidence(c, ctx)
}

fn is_actionable_cancelled_job(c: &CheckRow, ctx: Option<&RunTriageContext<'_>>) -> bool {
    is_timeout_cancelled_job(c, ctx) || is_infra_cancelled_job(c, ctx)
}

enum RunVerdict<'a> {
    /// A newer attempt of this workflow run is currently queued or running on GitHub.
    Pending,
    /// This run's latest attempt is not an actionable failure (superseded by a newer attempt,
    /// manually cancelled, or unacquired runner matching `scripts/rerun-unacquired.py`).
    Suppressed,
    /// This run's latest attempt genuinely failed; `stale_ext_ids` lists failing check-run IDs
    /// belonging to an earlier attempt that are absent from the latest attempt's jobs, and
    /// `extra_failing_jobs` lists latest-attempt failing, timeout-cancelled, or infra-cancelled
    /// sibling jobs so out-of-order gate webhooks always include the real upstream jobs in `failed`.
    Active {
        stale_ext_ids: BTreeSet<String>,
        extra_failing_jobs: Vec<&'a CheckRow>,
    },
}

fn inspect_failing_run<'a>(
    rid: i64,
    latest: &[&'a CheckRow],
    required_contexts: Option<&BTreeSet<String>>,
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
            c.run_id == Some(rid)
                && (is_actionable_failure(c) || is_actionable_cancelled_job(c, ctx))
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

    let actionable_cancelled_jobs: Vec<&'a CheckRow> = run_checks
        .iter()
        .copied()
        .filter(|c| is_actionable_cancelled_job(c, ctx))
        .collect();
    let unacquired_ids: BTreeSet<&str> = run_checks
        .iter()
        .filter(|c| is_unacquired_job(c, ctx))
        .map(|c| c.ext_id.as_str())
        .collect();
    let cancelled_with_failed_step: Vec<&'a CheckRow> = run_checks
        .iter()
        .copied()
        .filter(|c| {
            c.status == "completed"
                && c.conclusion.as_deref() == Some("cancelled")
                && has_failed_step(c, ctx)
                && !unacquired_ids.contains(c.ext_id.as_str())
        })
        .collect();
    if has_fetched_jobs
        && !run_checks.iter().any(|c| is_actionable_failure(c))
        && actionable_cancelled_jobs.is_empty()
        && cancelled_with_failed_step.is_empty()
    {
        return RunVerdict::Suppressed;
    }
    if live_completed_cancelled && actionable_cancelled_jobs.is_empty() {
        return RunVerdict::Suppressed;
    }

    if is_run_suppressed_non_failure(&run_checks, ctx) {
        return RunVerdict::Suppressed;
    }

    // 3. When only gate/aggregator job(s) ended `failure` because an upstream job in the same
    //    workflow was manually cancelled (no timeout-minutes or runner/infra annotation, no failed
    //    step inside the cancelled job, and no other non-gate job failed), suppress cleanly rather
    //    than proposing a code fix or rerun.
    let required_lower = normalize_required_set(required_contexts);
    let cancelled_jobs: Vec<&'a CheckRow> = run_checks
        .iter()
        .copied()
        .filter(|c| {
            c.status == "completed"
                && c.conclusion.as_deref() == Some("cancelled")
                && !has_failed_step(c, ctx)
        })
        .collect();
    let has_non_gate_actionable_failure = !cancelled_with_failed_step.is_empty()
        || run_checks.iter().copied().any(|c| {
            is_actionable_failure(c)
                && !unacquired_ids.contains(c.ext_id.as_str())
                && !is_dependent_aggregator_of(c, &cancelled_jobs, required_lower.as_ref(), ctx)
        });
    let upstream_cancelled: Vec<&'a CheckRow> = cancelled_jobs
        .iter()
        .copied()
        .filter(|c| !is_dependent_aggregator_of(c, &cancelled_jobs, required_lower.as_ref(), ctx))
        .collect();
    if (live.is_some() || has_fetched_jobs)
        && !has_non_gate_actionable_failure
        && actionable_cancelled_jobs.is_empty()
        && !upstream_cancelled.is_empty()
        && !upstream_cancelled
            .iter()
            .any(|c| has_platform_infra_evidence(c, ctx))
    {
        return RunVerdict::Suppressed;
    }

    let extra_failing_jobs: Vec<&'a CheckRow> = if has_fetched_jobs {
        run_checks
            .into_iter()
            .filter(|c| {
                is_actionable_cancelled_job(c, ctx)
                    || (is_actionable_failure(c) && !unacquired_ids.contains(c.ext_id.as_str()))
                    || (c.status == "completed"
                        && c.conclusion.as_deref() == Some("cancelled")
                        && has_failed_step(c, ctx)
                        && !unacquired_ids.contains(c.ext_id.as_str()))
            })
            .collect()
    } else {
        actionable_cancelled_jobs
    };

    RunVerdict::Active {
        stale_ext_ids,
        extra_failing_jobs,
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
    let Some(required_lower) = normalize_required_set(required_contexts) else {
        return latest.to_vec();
    };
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
        .filter(|c| is_actionable_failure(c) || is_actionable_cancelled_job(c, ctx))
        .collect();
    if !failing.is_empty() {
        let failing_run_ids: BTreeSet<i64> = failing.iter().filter_map(|c| c.run_id).collect();
        let mut pending_runs: BTreeSet<i64> = BTreeSet::new();
        let mut suppressed_runs: BTreeSet<i64> = BTreeSet::new();
        let mut stale_attempt_ext_ids: BTreeSet<String> = BTreeSet::new();
        let mut extra_failing_jobs: Vec<&'a CheckRow> = Vec::new();
        for rid in failing_run_ids {
            match inspect_failing_run(rid, &latest, required_contexts, ctx) {
                RunVerdict::Pending => {
                    pending_runs.insert(rid);
                }
                RunVerdict::Suppressed => {
                    suppressed_runs.insert(rid);
                }
                RunVerdict::Active {
                    stale_ext_ids,
                    extra_failing_jobs: run_extra,
                } => {
                    stale_attempt_ext_ids.extend(stale_ext_ids);
                    extra_failing_jobs.extend(run_extra);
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
        for job in extra_failing_jobs {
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

/// Merges an incoming code-fix CI failure update into an already-open `"item"` proposal card
/// matching the exact structured [`steve_types::CiFailureIdentity`] (`(repo, head_sha, sorted
/// failed job set)`) inside the caller's write transaction, returning the merged item ID when
/// found so callers avoid creating a duplicate card.
pub fn merge_open_ci_item_proposal(
    tx: &mut W<'_>,
    ws: &str,
    prompt: &DecisionPrompt,
    draft_payload: &Value,
) -> StoreResult<Option<String>> {
    let Some(identity) = prompt.ci_failure_identity() else {
        return Ok(None);
    };
    let open_items = steve_store::decision_repo::recent_templated_proposals(tx, ws, "item", 0)?;
    let Some(open_item) = open_items.into_iter().find(|d| {
        d.status == DecisionStatus::Open
            && d.question_template
                .as_ref()
                .and_then(DecisionPrompt::ci_failure_identity)
                .as_ref()
                == Some(&identity)
    }) else {
        return Ok(None);
    };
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
    Ok(Some(open_item.item_id.unwrap_or(open_item.id)))
}

/// Opens or merges an infrastructure rerun proposal card (`subject_type = "gh_ci_rerun"`)
/// keyed by [`steve_types::CiFailureIdentity`] (`(repo, head_sha, sorted failed job set)`).
///
/// - If an open card already exists for the exact same `(repo, head_sha, failed_jobs)`, merges the
///   updated check metadata and `run_ids` into it in place.
/// - If the owner already rejected (`no`) or dismissed the card for this exact identity,
///   suppresses re-opening.
/// - A different failed job set on the same `head_sha` receives a distinct identity and card.
pub fn open_or_merge_ci_rerun_decision(
    tx: &mut W<'_>,
    repo: &RepoRow,
    prompt: &DecisionPrompt,
    draft_payload: &Value,
    fail_key: &str,
) -> StoreResult<Option<String>> {
    let Some(identity) = prompt.ci_failure_identity() else {
        return Ok(None);
    };
    let dedupe_key = identity.to_key();
    // Cross-category dedupe: if a code-fix `item` proposal already exists for this exact
    // `(repo, head_sha, failed_jobs)`, merge into the open item proposal (preserving higher
    // severity) or suppress after an already-settled item proposal instead of opening a
    // conflicting rerun card.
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
                .and_then(DecisionPrompt::ci_failure_identity)
                .as_ref()
                == Some(&identity)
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
                    .and_then(DecisionPrompt::ci_failure_identity)
                    .as_ref()
                    == Some(&identity)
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

    // If the owner explicitly rejected or dismissed a rerun card for this exact identity, do not
    // spam another card for the same identity.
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
            is_aggregator: false,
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
            is_aggregator: false,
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
            is_aggregator: false,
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
                is_aggregator: false,
            },
            CheckEvidence {
                check: &unknown_row,
                output_title: None,
                output_summary: None,
                annotations: &[],
                is_aggregator: false,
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
            is_aggregator: false,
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
            failed: vec![
                CiFailedCheck {
                    name: "CI gate".into(),
                    conclusion: Some("failure".into()),
                    url: None,
                },
                CiFailedCheck {
                    name: "macos-1".into(),
                    conclusion: Some("cancelled".into()),
                    url: None,
                },
            ],
            category: CiFailureCategory::Infrastructure,
            suggested_action: CiSuggestedAction::RerunFailedJobs,
            configured_goal: None,
        };
        let payload_1 = json!({
            "repo_id": "ghr_1",
            "run_ids": [501],
            "infra_reasons": ["job_timeout"],
            "failed": [
                {"name": "CI gate", "conclusion": "failure", "run_id": 501},
                {"name": "macos-1", "conclusion": "cancelled", "run_id": 501}
            ]
        });

        let id1 = store
            .write(|tx| open_or_merge_ci_rerun_decision(tx, &repo, &prompt_1, &payload_1, "10"))
            .unwrap()
            .expect("first rerun card");

        // Second evaluation on the SAME (repo, aaa111, {CI gate, macos-1}) in reversed order merges into the SAME card.
        let prompt_same_set = DecisionPrompt::CiFailureProposal {
            repo: "ACME/WIDGET".into(),
            target: CiFailureTarget::Branch {
                name: "main".into(),
            },
            head_sha: Some("AAA111".into()),
            url: Some("https://github.com/acme/widget/commit/aaa111".into()),
            failed: vec![
                CiFailedCheck {
                    name: "macos-1".into(),
                    conclusion: Some("cancelled".into()),
                    url: Some("https://github.com/acme/widget/actions/runs/502/job/11".into()),
                },
                CiFailedCheck {
                    name: "ci gate".into(),
                    conclusion: Some("failure".into()),
                    url: None,
                },
            ],
            category: CiFailureCategory::Infrastructure,
            suggested_action: CiSuggestedAction::RerunFailedJobs,
            configured_goal: None,
        };
        let payload_same_set = json!({
            "repo_id": "ghr_1",
            "run_ids": [502],
            "infra_reasons": ["job_timeout"],
            "failed": [
                {"name": "macos-1", "conclusion": "cancelled", "run_id": 502},
                {"name": "CI gate", "conclusion": "failure", "run_id": 502}
            ]
        });
        let id2 = store
            .write(|tx| {
                open_or_merge_ci_rerun_decision(
                    tx,
                    &repo,
                    &prompt_same_set,
                    &payload_same_set,
                    "10,11",
                )
            })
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

        // Distinct failed job set on the SAME head_sha MUST open a separate card (never conflated).
        let prompt_diff_set = DecisionPrompt::CiFailureProposal {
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
        let payload_diff_set = json!({
            "repo_id": "ghr_1",
            "run_ids": [503],
            "infra_reasons": ["job_timeout"],
            "failed": [{"name": "macos-2", "conclusion": "timed_out", "run_id": 503}]
        });
        let id_diff = store
            .write(|tx| {
                open_or_merge_ci_rerun_decision(
                    tx,
                    &repo,
                    &prompt_diff_set,
                    &payload_diff_set,
                    "20",
                )
            })
            .unwrap()
            .expect("distinct failed-set rerun card");
        assert_ne!(id_diff, id1);

        // Rejecting card 1 suppresses ONLY that exact (repo, head_sha, failed_jobs) identity.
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
                open_or_merge_ci_rerun_decision(
                    tx,
                    &repo,
                    &prompt_same_set,
                    &payload_same_set,
                    "10,11,12",
                )
            })
            .unwrap();
        assert_eq!(id3, None, "rejected exact identity must stay suppressed");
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

    fn step_facts(
        has_steps: bool,
        has_failed_step: bool,
        has_cancelled_step: bool,
    ) -> JobStepFacts {
        JobStepFacts {
            has_steps,
            has_failed_step,
            has_cancelled_step,
        }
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
        steps.insert("1".to_owned(), step_facts(true, false, false));
        steps.insert("2".to_owned(), step_facts(false, false, false));
        steps.insert("4".to_owned(), step_facts(true, true, false));
        let ctx = RunTriageContext {
            annotations: Some(&anns),
            job_steps: Some(&steps),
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

        // 3) Job RAN steps (`has_steps == true`) -> NEVER suppressed as unacquired!
        let mut ran_steps = steps.clone();
        ran_steps.insert("2".to_owned(), step_facts(true, true, false));
        let ctx_ran = RunTriageContext {
            annotations: Some(&anns),
            job_steps: Some(&ran_steps),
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
        //     (`conclusion = "cancelled"`, `has_steps = true`, `"maximum execution time"`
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
        timeout_steps.insert("1".to_owned(), step_facts(true, false, false));
        timeout_steps.insert("60".to_owned(), step_facts(true, false, true));
        timeout_steps.insert("4".to_owned(), step_facts(true, true, false));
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
            job_steps: Some(&timeout_steps),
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

        // 6b) Mixed run: unacquired macOS job (`has_steps = false`) + step-running timed-out/cancelled
        //     Linux job (`has_steps = true`) + `CI gate` failure MUST surface as Failed (matches
        //     `scripts/rerun-unacquired.py`).
        let mut mixed_anns = anns.clone();
        mixed_anns.extend(timeout_anns);
        let mut mixed_steps = steps.clone();
        mixed_steps.insert("60".to_owned(), step_facts(true, false, true));
        let ctx_mixed = RunTriageContext {
            annotations: Some(&mixed_anns),
            job_steps: Some(&mixed_steps),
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
        //     (`has_steps = false`) AND `run_id.is_some()`. Missing `/jobs` (`job_steps = None`) or
        //     non-Actions check (`run_id = None`) must NOT suppress as unacquired!
        let ctx_no_jobs = RunTriageContext {
            annotations: Some(&anns),
            job_steps: None,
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
                is_aggregator: false,
            },
            CheckEvidence {
                check: &gate_fail,
                output_title: None,
                output_summary: None,
                annotations: &[],
                is_aggregator: false,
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
    fn timeout_cancelled_jobs_classify_as_infrastructure_rerun_while_manual_cancel_suppresses() {
        let mut req = BTreeSet::new();
        req.insert("CI gate".to_owned());

        let web_ok = check("web", "1", "completed", Some("success"), Some(881));
        let timed_out_job = check(
            "rust-build (macos-15)",
            "143716803912",
            "completed",
            Some("cancelled"),
            Some(881),
        );
        let starved_platform = check(
            "rust (macos-15)",
            "143740000001",
            "completed",
            Some("failure"),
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
            message: "The job has exceeded the maximum execution time of 1h0m0s".into(),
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
        steps.insert(web_ok.ext_id.clone(), step_facts(true, false, false));
        steps.insert(timed_out_job.ext_id.clone(), step_facts(true, false, true));
        steps.insert(
            starved_platform.ext_id.clone(),
            step_facts(true, true, false),
        );
        steps.insert(gate_fail.ext_id.clone(), step_facts(true, true, false));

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
            vec![
                web_ok.clone(),
                timed_out_job.clone(),
                starved_platform.clone(),
                gate_fail.clone(),
            ],
        );

        let ctx = RunTriageContext {
            annotations: Some(&anns),
            job_steps: Some(&steps),
            live_runs: Some(&live_failed),
            run_jobs: Some(&run_jobs),
            ..Default::default()
        };

        // 1) #962 exact scenario: `rust-build (macos-15)` (cancelled at 60m timeout) + `rust (macos-15)`
        //    + `CI gate` (`failure`) -> all failing/timeout-cancelled jobs appear in `failing` and
        //    classify as `Infrastructure` + `RerunFailedJobs` (`InfraReason::JobTimeout`).
        let rows = [
            web_ok.clone(),
            timed_out_job.clone(),
            starved_platform.clone(),
            gate_fail.clone(),
        ];
        let SignalCheckOutcome::Failed { failing } =
            evaluate_checks_for_signal_with_context(&rows, Some(&req), Some(&ctx))
        else {
            panic!("expected Failed outcome for #962 timeout-minutes run");
        };
        let names: Vec<&str> = failing.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(
            names,
            vec!["CI gate", "rust (macos-15)", "rust-build (macos-15)"]
        );

        let evidence: Vec<CheckEvidence<'_>> = failing
            .iter()
            .map(|c| CheckEvidence {
                check: c,
                output_title: None,
                output_summary: None,
                annotations: anns.get(&c.ext_id).map(Vec::as_slice).unwrap_or(&[]),
                is_aggregator: false,
            })
            .collect();
        let classified = classify_ci_failure(&evidence);
        assert_eq!(classified.category, CiFailureCategory::Infrastructure);
        assert_eq!(
            classified.suggested_action,
            CiSuggestedAction::RerunFailedJobs
        );
        assert_eq!(classified.infra_reasons, vec![InfraReason::JobTimeout]);

        // 2) Out-of-order `check_run` for `CI gate` ONLY in stored rows while `ctx.run_jobs` has
        //    the timed-out sibling -> surfaces upstream timeout job alongside aggregators!
        let gate_only = [gate_fail.clone()];
        let SignalCheckOutcome::Failed { failing: ooo } =
            evaluate_checks_for_signal_with_context(&gate_only, Some(&req), Some(&ctx))
        else {
            panic!("expected Failed for out-of-order CI gate check_run");
        };
        let ooo_names: Vec<&str> = ooo.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(
            ooo_names,
            vec!["CI gate", "rust (macos-15)", "rust-build (macos-15)"]
        );

        // 2b) Out-of-order `CI gate` ONLY when upstream failed with a real code error -> `failed`
        //     MUST include the upstream failing job (`rust-test`), never just `CI gate`!
        let code_upstream = check(
            "rust-test",
            "143716809999",
            "completed",
            Some("failure"),
            Some(882),
        );
        let gate_882 = check(
            "CI gate",
            "143748859999",
            "completed",
            Some("failure"),
            Some(882),
        );
        let mut live_882 = BTreeMap::new();
        live_882.insert(
            882,
            LiveRunState {
                status: Some("completed".into()),
                conclusion: Some("failure".into()),
                run_attempt: Some(1),
            },
        );
        let mut run_jobs_882 = BTreeMap::new();
        run_jobs_882.insert(
            882,
            vec![web_ok.clone(), code_upstream.clone(), gate_882.clone()],
        );
        let ctx_882 = RunTriageContext {
            live_runs: Some(&live_882),
            run_jobs: Some(&run_jobs_882),
            ..Default::default()
        };
        let gate_882_rows = [gate_882];
        let SignalCheckOutcome::Failed { failing: ooo_code } =
            evaluate_checks_for_signal_with_context(&gate_882_rows, Some(&req), Some(&ctx_882))
        else {
            panic!("expected Failed for out-of-order code-failure CI gate check_run");
        };
        assert_eq!(
            ooo_code.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(),
            vec!["CI gate", "rust-test"]
        );

        // 3) Workflow WITHOUT `CI gate` where `rust-build` hit `timeout-minutes` and GitHub marked
        //    `workflow_run.conclusion = "cancelled"` -> still surfaces Infrastructure + RerunFailedJobs!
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
            job_steps: Some(&steps),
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
            vec!["rust-build (macos-15)"]
        );

        // 4) Manual cancel (`workflow_run.conclusion = "cancelled"` OR `"failure"` when `CI gate` ran
        //    `if: always()`, upstream job `cancelled` with NO timeout or infra annotation) MUST suppress!
        let mut manual_anns = BTreeMap::new();
        manual_anns.insert(
            timed_out_job.ext_id.clone(),
            vec![CheckAnnotation {
                path: ".github".into(),
                annotation_level: "failure".into(),
                title: String::new(),
                message: "The run was canceled by @maintainer.".into(),
            }],
        );
        for (label, live_map) in [
            ("run=cancelled", &live_cancelled),
            ("run=failure(gate)", &live_failed),
        ] {
            let ctx_manual_cancel = RunTriageContext {
                annotations: Some(&manual_anns),
                job_steps: Some(&steps),
                live_runs: Some(live_map),
                run_jobs: Some(&run_jobs),
                ..Default::default()
            };
            assert_eq!(
                evaluate_checks_for_signal_with_context(
                    &rows,
                    Some(&req),
                    Some(&ctx_manual_cancel)
                ),
                SignalCheckOutcome::CancelledOrNeutral,
                "manual cancel must suppress proposal when {label}"
            );
        }

        // 5) Source-file failure annotation containing the timeout phrase is NOT misclassified!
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
            is_aggregator: false,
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
                is_aggregator: false,
            },
            CheckEvidence {
                check: &timed_out_job,
                output_title: None,
                output_summary: None,
                annotations: &timeout_ann,
                is_aggregator: false,
            },
            CheckEvidence {
                check: &gate_fail,
                output_title: None,
                output_summary: None,
                annotations: &gate_ann,
                is_aggregator: false,
            },
        ]);
        assert_eq!(mixed_cls.category, CiFailureCategory::CodeFailure);
        assert_eq!(mixed_cls.suggested_action, CiSuggestedAction::FixCode);

        // 7) Explicit `conclusion = "timed_out"` also classifies as Infrastructure + RerunFailedJobs!
        let explicit_timeout = check("e2e", "100", "completed", Some("timed_out"), Some(881));
        let explicit_cls = classify_ci_failure(&[CheckEvidence {
            check: &explicit_timeout,
            output_title: None,
            output_summary: None,
            annotations: &[],
            is_aggregator: false,
        }]);
        assert_eq!(explicit_cls.category, CiFailureCategory::Infrastructure);
        assert_eq!(
            explicit_cls.suggested_action,
            CiSuggestedAction::RerunFailedJobs
        );
        assert_eq!(explicit_cls.infra_reasons, vec![InfraReason::JobTimeout]);

        // 8) Job whose step ITSELF had `conclusion == "failure"` is NOT treated as timeout-cancelled
        //    even if the job ended `cancelled`.
        let mut failed_step_map = steps.clone();
        failed_step_map.insert(timed_out_job.ext_id.clone(), step_facts(true, true, true));
        let ctx_step_failed = RunTriageContext {
            annotations: Some(&anns),
            job_steps: Some(&failed_step_map),
            live_runs: Some(&live_failed),
            run_jobs: Some(&run_jobs),
            ..Default::default()
        };
        assert!(!is_timeout_cancelled_job(
            &timed_out_job,
            Some(&ctx_step_failed)
        ));
    }

    #[test]
    fn custom_gate_via_needs_and_required_timestamps_handles_timeout_manual_cancel_and_fail_fast() {
        let mut build = check(
            "build-macos",
            "10",
            "completed",
            Some("cancelled"),
            Some(901),
        );
        build.started = Some(100);
        build.completed = Some(3700);
        let mut gate = check(
            "All checks passed",
            "11",
            "completed",
            Some("failure"),
            Some(901),
        );
        gate.started = Some(3703);
        gate.completed = Some(3705);

        let mut timeout_anns = BTreeMap::new();
        timeout_anns.insert(
            build.ext_id.clone(),
            vec![CheckAnnotation {
                path: ".github".into(),
                annotation_level: "failure".into(),
                title: String::new(),
                message: "The job has exceeded the maximum execution time of 1h0m0s".into(),
            }],
        );
        let mut manual_anns = BTreeMap::new();
        manual_anns.insert(
            build.ext_id.clone(),
            vec![CheckAnnotation {
                path: ".github".into(),
                annotation_level: "failure".into(),
                title: String::new(),
                message: "The run was canceled by @maintainer.".into(),
            }],
        );
        let mut steps = BTreeMap::new();
        steps.insert(build.ext_id.clone(), step_facts(true, false, true));
        steps.insert(gate.ext_id.clone(), step_facts(true, true, false));
        let mut live_failed = BTreeMap::new();
        live_failed.insert(
            901,
            LiveRunState {
                status: Some("completed".into()),
                conclusion: Some("failure".into()),
                run_attempt: Some(1),
            },
        );
        let mut run_jobs = BTreeMap::new();
        run_jobs.insert(901, vec![build.clone(), gate.clone()]);

        // 1) Explicit multi-hop `job_needs` graph with a custom gate name `"All checks passed"`.
        let mut per_run_needs = BTreeMap::new();
        per_run_needs.insert("build-macos".to_owned(), vec![]);
        per_run_needs.insert("summary-rust".to_owned(), vec!["build-macos".to_owned()]);
        per_run_needs.insert(
            "all checks passed".to_owned(),
            vec!["summary-rust".to_owned()],
        );
        let mut job_needs = BTreeMap::new();
        job_needs.insert(901, per_run_needs);

        let rows = [build.clone(), gate.clone()];
        let ctx_needs_timeout = RunTriageContext {
            annotations: Some(&timeout_anns),
            job_steps: Some(&steps),
            live_runs: Some(&live_failed),
            run_jobs: Some(&run_jobs),
            job_needs: Some(&job_needs),
            ..Default::default()
        };
        let SignalCheckOutcome::Failed { failing } =
            evaluate_checks_for_signal_with_context(&rows, None, Some(&ctx_needs_timeout))
        else {
            panic!("expected Failed for timeout under custom needs gate");
        };
        assert_eq!(
            failing.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(),
            vec!["All checks passed", "build-macos"]
        );
        let aggs = dependent_aggregator_ext_ids(&failing, None, Some(&ctx_needs_timeout));
        assert!(aggs.contains(&gate.ext_id));
        assert!(!aggs.contains(&build.ext_id));
        let ev: Vec<CheckEvidence<'_>> = failing
            .iter()
            .map(|c| CheckEvidence {
                check: c,
                output_title: None,
                output_summary: None,
                annotations: timeout_anns
                    .get(&c.ext_id)
                    .map(Vec::as_slice)
                    .unwrap_or(&[]),
                is_aggregator: aggs.contains(&c.ext_id),
            })
            .collect();
        let cls = classify_ci_failure(&ev);
        assert_eq!(cls.category, CiFailureCategory::Infrastructure);
        assert_eq!(cls.suggested_action, CiSuggestedAction::RerunFailedJobs);
        assert_eq!(cls.infra_reasons, vec![InfraReason::JobTimeout]);

        let ctx_needs_manual = RunTriageContext {
            annotations: Some(&manual_anns),
            job_steps: Some(&steps),
            live_runs: Some(&live_failed),
            run_jobs: Some(&run_jobs),
            job_needs: Some(&job_needs),
            ..Default::default()
        };
        assert_eq!(
            evaluate_checks_for_signal_with_context(&rows, None, Some(&ctx_needs_manual)),
            SignalCheckOutcome::CancelledOrNeutral,
            "manual cancel must suppress when custom gate needs upstream cancelled job"
        );

        // 2) Repository-declared `required_contexts` without `job_needs`, using execution timestamps.
        let mut req = BTreeSet::new();
        req.insert("All checks passed".to_owned());
        let ctx_req_timeout = RunTriageContext {
            annotations: Some(&timeout_anns),
            job_steps: Some(&steps),
            live_runs: Some(&live_failed),
            run_jobs: Some(&run_jobs),
            ..Default::default()
        };
        let SignalCheckOutcome::Failed { failing: req_fail } =
            evaluate_checks_for_signal_with_context(&rows, Some(&req), Some(&ctx_req_timeout))
        else {
            panic!("expected Failed for timeout under required_contexts gate");
        };
        let req_aggs = dependent_aggregator_ext_ids(&req_fail, Some(&req), Some(&ctx_req_timeout));
        let req_ev: Vec<CheckEvidence<'_>> = req_fail
            .iter()
            .map(|c| CheckEvidence {
                check: c,
                output_title: None,
                output_summary: None,
                annotations: timeout_anns
                    .get(&c.ext_id)
                    .map(Vec::as_slice)
                    .unwrap_or(&[]),
                is_aggregator: req_aggs.contains(&c.ext_id),
            })
            .collect();
        let req_cls = classify_ci_failure(&req_ev);
        assert_eq!(req_cls.category, CiFailureCategory::Infrastructure);
        assert_eq!(req_cls.suggested_action, CiSuggestedAction::RerunFailedJobs);
        assert_eq!(req_cls.infra_reasons, vec![InfraReason::JobTimeout]);

        let ctx_req_manual = RunTriageContext {
            annotations: Some(&manual_anns),
            job_steps: Some(&steps),
            live_runs: Some(&live_failed),
            run_jobs: Some(&run_jobs),
            ..Default::default()
        };
        assert_eq!(
            evaluate_checks_for_signal_with_context(&rows, Some(&req), Some(&ctx_req_manual)),
            SignalCheckOutcome::CancelledOrNeutral,
            "manual cancel must suppress when required gate started after upstream cancelled job"
        );

        // 3) Negative guard: parallel `fail-fast` peer (`lint` cancelled after starting alongside
        //    required `unit-tests` which failed) MUST NOT be suppressed or marked aggregator!
        let mut unit_tests = check("unit-tests", "20", "completed", Some("failure"), Some(902));
        unit_tests.started = Some(100);
        unit_tests.completed = Some(200);
        let mut parallel_lint = check("lint", "21", "completed", Some("cancelled"), Some(902));
        parallel_lint.started = Some(100);
        parallel_lint.completed = Some(201);
        let mut peer_req = BTreeSet::new();
        peer_req.insert("unit-tests".to_owned());
        let mut peer_steps = BTreeMap::new();
        peer_steps.insert("20".to_owned(), step_facts(true, true, false));
        peer_steps.insert("21".to_owned(), step_facts(true, false, true));
        let mut peer_live = BTreeMap::new();
        peer_live.insert(
            902,
            LiveRunState {
                status: Some("completed".into()),
                conclusion: Some("failure".into()),
                run_attempt: Some(1),
            },
        );
        let mut peer_jobs = BTreeMap::new();
        peer_jobs.insert(902, vec![unit_tests.clone(), parallel_lint.clone()]);
        let ctx_peer = RunTriageContext {
            job_steps: Some(&peer_steps),
            live_runs: Some(&peer_live),
            run_jobs: Some(&peer_jobs),
            ..Default::default()
        };
        let peer_rows = [unit_tests.clone(), parallel_lint];
        let SignalCheckOutcome::Failed {
            failing: peer_failing,
        } = evaluate_checks_for_signal_with_context(&peer_rows, Some(&peer_req), Some(&ctx_peer))
        else {
            panic!("parallel fail-fast peer must NOT suppress real failing required check");
        };
        let peer_aggs =
            dependent_aggregator_ext_ids(&peer_failing, Some(&peer_req), Some(&ctx_peer));
        assert!(peer_aggs.is_empty(), "{peer_aggs:?}");
        let peer_ev: Vec<CheckEvidence<'_>> = peer_failing
            .iter()
            .map(|c| CheckEvidence {
                check: c,
                output_title: None,
                output_summary: None,
                annotations: &[],
                is_aggregator: peer_aggs.contains(&c.ext_id),
            })
            .collect();
        let peer_cls = classify_ci_failure(&peer_ev);
        assert_eq!(peer_cls.category, CiFailureCategory::Unknown);
        assert_eq!(peer_cls.suggested_action, CiSuggestedAction::FixCode);
    }

    #[test]
    fn infra_cancelled_upstream_and_failed_step_cancelled_upstream_surface_real_jobs() {
        let mut req = BTreeSet::new();
        req.insert("CI gate".to_owned());

        // 1) Upstream job ended `cancelled` with `RunnerShutdown` + failing `CI gate` ->
        //    must surface BOTH jobs and classify as Infrastructure + RerunFailedJobs!
        let upstream_shutdown = check(
            "rust-build (macos-15)",
            "50",
            "completed",
            Some("cancelled"),
            Some(950),
        );
        let gate = check("CI gate", "51", "completed", Some("failure"), Some(950));
        let mut shutdown_anns = BTreeMap::new();
        shutdown_anns.insert(
            upstream_shutdown.ext_id.clone(),
            vec![CheckAnnotation {
                path: ".github".into(),
                annotation_level: "failure".into(),
                title: String::new(),
                message: "The runner has received a shutdown signal.".into(),
            }],
        );
        let mut steps = BTreeMap::new();
        steps.insert(
            upstream_shutdown.ext_id.clone(),
            step_facts(true, false, true),
        );
        steps.insert(gate.ext_id.clone(), step_facts(true, true, false));
        let mut live_failed = BTreeMap::new();
        live_failed.insert(
            950,
            LiveRunState {
                status: Some("completed".into()),
                conclusion: Some("failure".into()),
                run_attempt: Some(1),
            },
        );
        let mut run_jobs = BTreeMap::new();
        run_jobs.insert(950, vec![upstream_shutdown.clone(), gate.clone()]);
        let ctx_shutdown = RunTriageContext {
            annotations: Some(&shutdown_anns),
            job_steps: Some(&steps),
            live_runs: Some(&live_failed),
            run_jobs: Some(&run_jobs),
            ..Default::default()
        };
        let gate_rows = [gate];
        let SignalCheckOutcome::Failed { failing } =
            evaluate_checks_for_signal_with_context(&gate_rows, Some(&req), Some(&ctx_shutdown))
        else {
            panic!("expected Failed for infra-cancelled upstream job");
        };
        assert_eq!(
            failing.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(),
            vec!["CI gate", "rust-build (macos-15)"]
        );
        let aggs = dependent_aggregator_ext_ids(&failing, Some(&req), Some(&ctx_shutdown));
        let ev: Vec<CheckEvidence<'_>> = failing
            .iter()
            .map(|c| CheckEvidence {
                check: c,
                output_title: None,
                output_summary: None,
                annotations: shutdown_anns
                    .get(&c.ext_id)
                    .map(Vec::as_slice)
                    .unwrap_or(&[]),
                is_aggregator: aggs.contains(&c.ext_id),
            })
            .collect();
        let cls = classify_ci_failure(&ev);
        assert_eq!(cls.category, CiFailureCategory::Infrastructure);
        assert_eq!(cls.suggested_action, CiSuggestedAction::RerunFailedJobs);
        assert_eq!(cls.infra_reasons, vec![InfraReason::RunnerShutdown]);

        // 2) Upstream job ended `cancelled` AFTER a step failed (`has_failed_step == true`) while
        //    `workflow_run.conclusion == "failure"` -> MUST NOT suppress as manual cancel, and MUST
        //    surface upstream job in `failed`!
        let mut failed_step_steps = steps.clone();
        failed_step_steps.insert(
            upstream_shutdown.ext_id.clone(),
            step_facts(true, true, true),
        );
        let empty_anns = BTreeMap::new();
        let ctx_failed_step = RunTriageContext {
            annotations: Some(&empty_anns),
            job_steps: Some(&failed_step_steps),
            live_runs: Some(&live_failed),
            run_jobs: Some(&run_jobs),
            ..Default::default()
        };
        let SignalCheckOutcome::Failed {
            failing: fs_failing,
        } = evaluate_checks_for_signal_with_context(&gate_rows, Some(&req), Some(&ctx_failed_step))
        else {
            panic!(
                "cancelled upstream job with failed step must NOT be suppressed as manual cancel"
            );
        };
        assert_eq!(
            fs_failing
                .iter()
                .map(|c| c.name.as_str())
                .collect::<Vec<_>>(),
            vec!["CI gate", "rust-build (macos-15)"]
        );
    }

    #[test]
    fn concurrent_rerun_decision_dedupes_atomically_and_distinguishes_job_sets() {
        use std::sync::Barrier;

        let (_dir, store) = temp_store();
        let repo = sample_repo();
        let sha = "7777888899990000111122223333444455556666";

        let prompt_a = DecisionPrompt::CiFailureProposal {
            repo: "Infranite/steve".into(),
            target: CiFailureTarget::Branch {
                name: "main".into(),
            },
            head_sha: Some(sha.into()),
            url: None,
            failed: vec![
                CiFailedCheck {
                    name: "CI gate".into(),
                    conclusion: Some("failure".into()),
                    url: None,
                },
                CiFailedCheck {
                    name: "rust-build (macos-15)".into(),
                    conclusion: Some("cancelled".into()),
                    url: None,
                },
            ],
            category: CiFailureCategory::Infrastructure,
            suggested_action: CiSuggestedAction::RerunFailedJobs,
            configured_goal: None,
        };
        let payload_a = json!({
            "repo_id": "ghr_1",
            "run_ids": [501],
            "infra_reasons": ["job_timeout"],
            "failed": [
                {"name": "CI gate", "conclusion": "failure", "run_id": 501},
                {"name": "rust-build (macos-15)", "conclusion": "cancelled", "run_id": 501}
            ]
        });

        let prompt_b = DecisionPrompt::CiFailureProposal {
            repo: "infranite/steve".into(),
            target: CiFailureTarget::Branch {
                name: "main".into(),
            },
            head_sha: Some(sha.to_ascii_uppercase()),
            url: None,
            failed: vec![
                CiFailedCheck {
                    name: "rust-build (macos-15)".into(),
                    conclusion: Some("cancelled".into()),
                    url: None,
                },
                CiFailedCheck {
                    name: "ci gate".into(),
                    conclusion: Some("failure".into()),
                    url: None,
                },
            ],
            category: CiFailureCategory::Infrastructure,
            suggested_action: CiSuggestedAction::RerunFailedJobs,
            configured_goal: None,
        };
        let payload_b = json!({
            "repo_id": "ghr_1",
            "run_ids": [502],
            "infra_reasons": ["job_timeout"],
            "failed": [
                {"name": "rust-build (macos-15)", "conclusion": "cancelled", "run_id": 502},
                {"name": "CI gate", "conclusion": "failure", "run_id": 502}
            ]
        });

        let barrier = Barrier::new(2);
        let (id_a, id_b) = std::thread::scope(|s| {
            let h1 = s.spawn(|| {
                barrier.wait();
                store
                    .write(|tx| {
                        open_or_merge_ci_rerun_decision(tx, &repo, &prompt_a, &payload_a, "10,11")
                    })
                    .unwrap()
                    .expect("card a")
            });
            let h2 = s.spawn(|| {
                barrier.wait();
                store
                    .write(|tx| {
                        open_or_merge_ci_rerun_decision(tx, &repo, &prompt_b, &payload_b, "12,13")
                    })
                    .unwrap()
                    .expect("card b")
            });
            (h1.join().unwrap(), h2.join().unwrap())
        });
        assert_eq!(
            id_a, id_b,
            "concurrent rerun proposals must dedupe atomically"
        );

        let open = store.decisions().open("default").unwrap();
        assert_eq!(open.len(), 1);
        assert_eq!(open[0].revision, 2);

        // Distinct failed job set on the exact same SHA opens a separate card.
        let prompt_diff = DecisionPrompt::CiFailureProposal {
            repo: "Infranite/steve".into(),
            target: CiFailureTarget::Branch {
                name: "main".into(),
            },
            head_sha: Some(sha.into()),
            url: None,
            failed: vec![
                CiFailedCheck {
                    name: "CI gate".into(),
                    conclusion: Some("failure".into()),
                    url: None,
                },
                CiFailedCheck {
                    name: "rust-test (macos-15, 1/1)".into(),
                    conclusion: Some("cancelled".into()),
                    url: None,
                },
            ],
            category: CiFailureCategory::Infrastructure,
            suggested_action: CiSuggestedAction::RerunFailedJobs,
            configured_goal: None,
        };
        let payload_diff = json!({
            "repo_id": "ghr_1",
            "run_ids": [503],
            "infra_reasons": ["job_timeout"],
            "failed": [
                {"name": "CI gate", "conclusion": "failure", "run_id": 503},
                {"name": "rust-test (macos-15, 1/1)", "conclusion": "cancelled", "run_id": 503}
            ]
        });
        let id_diff = store
            .write(|tx| {
                open_or_merge_ci_rerun_decision(tx, &repo, &prompt_diff, &payload_diff, "14")
            })
            .unwrap()
            .expect("distinct job set card");
        assert_ne!(id_diff, id_a);
        assert_eq!(store.decisions().open("default").unwrap().len(), 2);
    }
}
