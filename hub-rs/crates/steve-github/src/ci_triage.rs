//! Deterministic CI failure triage (B-46):
//! 1. Deduplicate per `(repo, head_sha, sorted failed job set)` and merge subsequent updates into
//!    the same card.
//! 2. Reuse [`crate::sync::CheckConclusion::is_failure`] as the single source of truth for
//!    actionable failures (`failure`, `timed_out`, `action_required`, `startup_failure`);
//!    `cancelled`, `skipped`, `stale`, `neutral`, and superseded commits never trigger proposals.
//! 3. Classify infrastructure failures from structured GitHub fields (explicit timeout conclusions,
//!    step conclusions, workflow `timeout-minutes` duration bounds, and platform annotations) using
//!    a typed rule table for non-cancelled failures, proposing `rerun_failed_jobs` (and alerting
//!    maintainers on consecutive default-branch infrastructure failures); when unsure, classify as
//!    `Unknown` and treat as real.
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
    DecisionStatus, GH_CI_RERUN,
};

use crate::sync::{CheckConclusion, latest_checks, row_is_failure};

/// Cache TTL for repository-declared required status checks stored in `gh_repos.poll_state`.
pub const REQUIRED_CHECKS_TTL_MS: i64 = 10 * 60_000;
/// Maximum number of owner-configured `settings.required_checks` entries.
pub const REQUIRED_CHECKS_MAX_COUNT: usize = 64;
/// Maximum character length of one configured required check name.
pub const REQUIRED_CHECK_NAME_MAX_CHARS: usize = 200;
/// Maximum failing/unacquired empty-step check runs whose annotations are fetched during a single
/// sync event.
pub const MAX_ANNOTATIONS_FETCH_PER_SYNC: usize = 10;
/// Maximum failing Actions workflow runs inspected per sync for run conclusion, job steps, and
/// workflow YAML metadata.
pub const MAX_RUNS_INSPECT_PER_SYNC: usize = 4;
/// Substring written by GitHub Actions on the platform annotation when a job waited out its queue
/// without acquiring a hosted runner (matches `scripts/rerun-unacquired.py::UNACQUIRED`, follow-up
/// F1 to replace with structured runner API signals).
pub const UNACQUIRED_ANNOTATION: &str = "not acquired by Runner";
/// Page size for GitHub check-run annotations requests.
pub const ANNOTATIONS_PER_PAGE: usize = 50;
/// Number of consecutive default-branch infrastructure failures before alerting the maintainer.
pub const CONSECUTIVE_INFRA_ALERT_THRESHOLD: u64 = 2;
/// Number of recent settled proposals inspected when deduplicating CI cards.
pub const CI_DEDUPE_SCAN_LIMIT: u64 = 200;
/// Maximum characters retained in the collapsible raw-JSON details of a CI proposal card.
pub const CI_RAW_DETAIL_MAX_CHARS: usize = 16_384;
/// Maximum recently emitted `github.check_failed` external IDs retained per repo in `poll_state`.
pub const MAX_EMITTED_CI_FAILURES: usize = 128;
/// Maximum automatic infrastructure CI reruns permitted per `(pr_id, head_sha)` on a workspace
/// user's pull request. Caps wasted CI compute during sustained platform outages; uses the same
/// limit as `scripts/rerun-unacquired.py::MAX_RERUNS` for consistency and combines with live
/// GitHub `run_attempt` counts before opening a manual decision card.
pub const OWNER_PR_AUTO_RERUN_BUDGET: u64 = 3;
/// Maximum open-PR entries retained per repo in `poll_state["owner_pr_auto_reruns"]` (matches
/// `MAX_EMITTED_CI_FAILURES` and bounds `poll_state` JSON size on active repositories).
pub const MAX_OWNER_PR_AUTO_RERUNS: usize = 128;
/// Maximum per-failure auto-rerun execution records kept on one PR entry in `poll_state`, leaving
/// headroom above `OWNER_PR_AUTO_RERUN_BUDGET` across concurrent workflows.
const MAX_OWNER_PR_AUTO_RERUN_EXECS_PER_PR: usize = 16;
/// `gh_repos.poll_state` key tracking per-commit auto-rerun budget and execution checkpoints.
const OWNER_PR_AUTO_RERUNS_KEY: &str = "owner_pr_auto_reruns";
/// Maximum transient `Unknown` attempts before auto-rerun stops blocking `github.after` and notifies.
pub const OWNER_PR_AUTO_RERUN_MAX_UNKNOWN_ATTEMPTS: u32 = steve_store::outbox::MAX_ATTEMPTS as u32;
/// Counter incremented when persisted `poll_state["owner_pr_auto_reruns"]` fails decoding.
pub const AUTO_RERUN_STATE_PARSE_ERRORS_METRIC: &str =
    "steve_github_ci_auto_rerun_state_parse_errors_total";
/// Metric recording typed GitHub thread notice lifecycle events.
pub const GITHUB_NOTICES_METRIC: &str = "steve_github_notices_total";

/// Bounded `code` label values for [`GITHUB_NOTICES_METRIC`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GithubNoticeCode {
    CiConsecutiveInfraAlert,
    CiRerunDone,
    CiAutoRerunUnknown,
    CiAutoRerunGaveUp,
    PrCommentNotDelivered,
}

impl GithubNoticeCode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::CiConsecutiveInfraAlert => "github.ci.consecutive_infra_alert",
            Self::CiRerunDone => "github.ci.rerun_done",
            Self::CiAutoRerunUnknown => "github.ci.auto_rerun_unknown",
            Self::CiAutoRerunGaveUp => "github.ci.auto_rerun_gave_up",
            Self::PrCommentNotDelivered => "github.pr.comment_not_delivered",
        }
    }
}

/// Bounded `action` label values for [`GITHUB_NOTICES_METRIC`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GithubNoticeAction {
    Emitted,
    Closed,
    WriteFailed,
}

impl GithubNoticeAction {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Emitted => "emitted",
            Self::Closed => "closed",
            Self::WriteFailed => "write_failed",
        }
    }
}

/// Bounded `closed_by` reasons when closing `github.ci.consecutive_infra_alert` notices.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InfraNoticeCloseReason {
    Recovered,
    Reset,
    RepoDisabled,
    RepoUnlinked,
}

impl InfraNoticeCloseReason {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Recovered => "recovered",
            Self::Reset => "reset",
            Self::RepoDisabled => "repo_disabled",
            Self::RepoUnlinked => "repo_unlinked",
        }
    }
}

/// Bounded `reason` label values for [`GITHUB_NOTICES_METRIC`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GithubNoticeReason {
    None,
    Recovered,
    Reset,
    RepoDisabled,
    RepoUnlinked,
    StorageError,
}

impl GithubNoticeReason {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Recovered => "recovered",
            Self::Reset => "reset",
            Self::RepoDisabled => "repo_disabled",
            Self::RepoUnlinked => "repo_unlinked",
            Self::StorageError => "storage_error",
        }
    }
}

impl From<InfraNoticeCloseReason> for GithubNoticeReason {
    fn from(reason: InfraNoticeCloseReason) -> Self {
        match reason {
            InfraNoticeCloseReason::Recovered => Self::Recovered,
            InfraNoticeCloseReason::Reset => Self::Reset,
            InfraNoticeCloseReason::RepoDisabled => Self::RepoDisabled,
            InfraNoticeCloseReason::RepoUnlinked => Self::RepoUnlinked,
        }
    }
}

impl From<InfraNoticeCloseReason> for steve_store::notify::NoticeCloseReason {
    fn from(reason: InfraNoticeCloseReason) -> Self {
        match reason {
            InfraNoticeCloseReason::Recovered => Self::Recovered,
            InfraNoticeCloseReason::Reset => Self::Reset,
            InfraNoticeCloseReason::RepoDisabled => Self::RepoDisabled,
            InfraNoticeCloseReason::RepoUnlinked => Self::RepoUnlinked,
        }
    }
}

/// Deferred typed notice metric entry recorded only after its store transaction commits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NoticeMetric {
    pub code: GithubNoticeCode,
    pub action: GithubNoticeAction,
    pub reason: GithubNoticeReason,
    pub count: u64,
}

impl NoticeMetric {
    pub const fn emitted(code: GithubNoticeCode) -> Self {
        Self {
            code,
            action: GithubNoticeAction::Emitted,
            reason: GithubNoticeReason::None,
            count: 1,
        }
    }

    pub fn closed_infra(reason: InfraNoticeCloseReason, count: u64) -> Self {
        Self::closed(
            GithubNoticeCode::CiConsecutiveInfraAlert,
            reason.into(),
            count,
        )
    }

    pub const fn closed(code: GithubNoticeCode, reason: GithubNoticeReason, count: u64) -> Self {
        Self {
            code,
            action: GithubNoticeAction::Closed,
            reason,
            count,
        }
    }

    pub const fn write_failed(code: GithubNoticeCode) -> Self {
        Self {
            code,
            action: GithubNoticeAction::WriteFailed,
            reason: GithubNoticeReason::StorageError,
            count: 1,
        }
    }

    /// Emits this metric sample when `count > 0`.
    pub fn record(self) {
        record_notice_metric(self.code, self.action, self.reason, self.count);
    }
}

/// Typed notice code emitted when default-branch CI hits consecutive infrastructure failures.
pub const CI_INFRA_STREAK_NOTICE_CODE: &str = GithubNoticeCode::CiConsecutiveInfraAlert.as_str();
/// Typed notice code emitted when a manual CI rerun action is dispatched.
pub const CI_RERUN_DONE_NOTICE_CODE: &str = GithubNoticeCode::CiRerunDone.as_str();
/// Typed notice code emitted when automatic PR CI rerun outcome is unknown (`Unknown`).
pub const CI_AUTO_RERUN_UNKNOWN_NOTICE_CODE: &str = GithubNoticeCode::CiAutoRerunUnknown.as_str();
/// Typed notice code emitted when automatic PR CI rerun stops retrying after repeated `Unknown` outcomes.
pub const CI_AUTO_RERUN_GAVE_UP_NOTICE_CODE: &str = GithubNoticeCode::CiAutoRerunGaveUp.as_str();
/// Typed notice code emitted when an automatic PR review/CI comment could not be delivered.
pub const PR_COMMENT_NOT_DELIVERED_NOTICE_CODE: &str =
    GithubNoticeCode::PrCommentNotDelivered.as_str();

/// Records typed GitHub thread-notice lifecycle telemetry at the module boundary.
pub fn record_notice_metric(
    code: GithubNoticeCode,
    action: GithubNoticeAction,
    reason: GithubNoticeReason,
    count: u64,
) {
    if count > 0 {
        metrics::counter!(
            GITHUB_NOTICES_METRIC,
            "code" => code.as_str(),
            "action" => action.as_str(),
            "reason" => reason.as_str()
        )
        .increment(count);
    }
}

/// Causal key scoping an open default-branch consecutive infrastructure failure notice to `repo_id`,
/// so recovery, code failure, disable, or unlink auto-closes it via exact key lookup.
pub fn default_branch_infra_streak_causal_key(repo_id: &str) -> String {
    format!("ci_infra_streak:{repo_id}")
}

/// Deterministic causal key for open automatic owner-PR CI rerun `Unknown` notices.
pub fn auto_rerun_unknown_causal_key(pr_id: &str, external_id: &str) -> String {
    format!("github.ci.auto_rerun_unknown:{pr_id}:{external_id}")
}

/// Closes open consecutive-infra notices for `repo_id` inside an active write transaction and
/// returns the count closed so callers record [`NoticeMetric`] strictly after commit.
pub fn close_repo_infra_streak_notices(
    tx: &mut W<'_>,
    ws: &str,
    repo_id: &str,
    reason: InfraNoticeCloseReason,
    now: i64,
) -> StoreResult<u64> {
    let causal_key = default_branch_infra_streak_causal_key(repo_id);
    steve_store::thread::close_open_notices_by_causal_key(tx, ws, &causal_key, reason.into(), now)
}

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
    /// Files inside `.github/` (such as `.github/workflows/ci.yml` lint errors) belong to the
    /// repository rather than the GitHub platform.
    pub fn is_platform_path(&self) -> bool {
        let p = self.path.trim();
        p.is_empty() || p == ".github"
    }

    /// True when this annotation explicitly identifies a code error on a repository file.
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

    /// True when this failure is attributable to GitHub Actions runner/platform infrastructure rather
    /// than a job/workflow timeout that may reflect user code or a hung test step.
    pub const fn is_platform_attributed(self) -> bool {
        match self {
            Self::RunnerNotAcquired
            | Self::RunnerLostCommunication
            | Self::RunnerShutdown
            | Self::ActionsServiceError
            | Self::ArtifactServiceError
            | Self::ActionDownloadError
            | Self::TokenExpired
            | Self::GitHubUpstreamHttpError => true,
            Self::JobTimeout => false,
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

/// Structured evidence collected for one actionable failing or timed-out check.
#[derive(Debug, Clone)]
pub struct CheckEvidence<'a> {
    pub check: &'a CheckRow,
    pub output_title: Option<&'a str>,
    pub output_summary: Option<&'a str>,
    pub annotations: &'a [CheckAnnotation],
    /// `true` when structured workflow topology (`needs`) marks this check as a downstream
    /// aggregator/gate for failing/cancelled siblings in the same run.
    pub is_aggregator: bool,
    /// `true` when structured GitHub API facts (`conclusion = "timed_out"`, step
    /// `conclusion = "timed_out"`, or `cancelled` job whose elapsed runtime reached workflow
    /// `timeout-minutes` with cancelled/timed-out steps and no failed step) identify a timeout.
    pub is_timed_out: bool,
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
    if ev.check.conclusion.as_deref() == Some("timed_out") || ev.is_timed_out {
        return PerCheckClass::Infrastructure(InfraReason::JobTimeout);
    }
    // Keep the `#870` `INFRA_RULES` phrase matching strictly scoped to non-cancelled failures
    // (follow-up F1).
    if ev.check.conclusion.as_deref() != Some("cancelled")
        && let Some(reason) =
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
/// - All non-aggregator checks matched as infrastructure or structured timeout (`timed_out`
///   job/step conclusion or `cancelled` at workflow `timeout-minutes`) -> `Infrastructure` +
///   `RerunFailedJobs` (if Actions `run_id` exists, else `Investigate`).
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
        let pure_aggregator = ev.is_aggregator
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
    pub has_timed_out_step: bool,
}

/// Supplementary per-sync run metadata used to suppress non-failure runs:
/// - superseded earlier attempts when a newer attempt of the same run is queued, running, or passed,
/// - manually or concurrency-cancelled workflow runs (or manually-cancelled upstream jobs) whose
///   downstream `needs` gate check failed, and
/// - unacquired hosted-runner runs matching `scripts/rerun-unacquired.py` (no step ran +
///   `"not acquired by Runner"` annotation, with every other failed/cancelled job being a
///   downstream dependent job in workflow `needs`).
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
    /// Structured GitHub Actions `needs` DAG keyed by `run_id` -> normalized job name -> upstream
    /// job names/IDs parsed from the workflow YAML at `head_sha`.
    pub job_needs: Option<&'a BTreeMap<i64, BTreeMap<String, Vec<String>>>>,
    /// Structured workflow `jobs.<id>.timeout-minutes` limits (ms) keyed by `run_id` -> normalized
    /// job name, parsed from the workflow YAML at `head_sha`.
    pub job_timeouts_ms: Option<&'a BTreeMap<i64, BTreeMap<String, i64>>>,
    /// Workflow `run_id`s whose Contents API workflow YAML fetch hit a transient error
    /// (HTTP 408/429/5xx, rate limit, unreachable, or network timeout). `job_needs` stays
    /// absent (fail-closed on failing gates), while `cancelled` jobs with executed steps and
    /// no failed step fall back to [`crate::workflow_yaml::DEFAULT_ACTIONS_JOB_TIMEOUT_MINUTES`]
    /// (360m) so a real hosted-runner hard timeout is not silently dropped as `Suppressed`.
    /// Note: if a self-hosted job declares `timeout-minutes > 360` and is manually cancelled after
    /// 360m during a simultaneous Contents API outage, this conservatively proposes `RerunFailedJobs`
    /// for owner confirmation rather than suppressing a potential 360m timeout.
    pub workflow_yaml_transient_errors: Option<&'a BTreeSet<i64>>,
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

fn has_failed_step(c: &CheckRow, ctx: Option<&RunTriageContext<'_>>) -> bool {
    ctx.and_then(|cx| cx.job_steps)
        .and_then(|m| m.get(&c.ext_id))
        .is_some_and(|s| s.has_failed_step)
}

fn has_timed_out_step(c: &CheckRow, ctx: Option<&RunTriageContext<'_>>) -> bool {
    ctx.and_then(|cx| cx.job_steps)
        .and_then(|m| m.get(&c.ext_id))
        .is_some_and(|s| s.has_timed_out_step)
}

fn lookup_job_timeout_ms(timeouts_map: &BTreeMap<String, i64>, job_norm: &str) -> Option<i64> {
    timeouts_map.get(job_norm).copied().or_else(|| {
        timeouts_map
            .iter()
            .find(|(k, _)| k.trim().eq_ignore_ascii_case(job_norm))
            .map(|(_, v)| *v)
    })
}

fn job_timestamps(c: &CheckRow, rid: i64, cx: &RunTriageContext<'_>) -> (Option<i64>, Option<i64>) {
    if let (Some(s), Some(e)) = (c.started, c.completed) {
        return (Some(s), Some(e));
    }
    let fallback = cx
        .run_jobs
        .and_then(|m| m.get(&rid))
        .and_then(|jobs| jobs.iter().find(|j| j.ext_id == c.ext_id));
    (
        c.started.or_else(|| fallback.and_then(|j| j.started)),
        c.completed.or_else(|| fallback.and_then(|j| j.completed)),
    )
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
    ctx: Option<&RunTriageContext<'_>>,
) -> bool {
    if upstream.is_empty()
        || upstream.iter().any(|u| u.ext_id == candidate.ext_id)
        || has_source_code_failure(candidate, ctx)
    {
        return false;
    }
    let candidate_lower = normalized_name(&candidate.name);
    let Some(needs_map) = candidate
        .run_id
        .and_then(|rid| ctx.and_then(|cx| cx.job_needs).and_then(|m| m.get(&rid)))
    else {
        return false;
    };
    if lookup_job_needs(needs_map, &candidate_lower).is_none() {
        return false;
    }
    let targets_lower: BTreeSet<String> = upstream
        .iter()
        .filter(|u| u.run_id == candidate.run_id)
        .map(|u| normalized_name(&u.name))
        .collect();
    transitively_needs(needs_map, &candidate_lower, &targets_lower)
}

/// Returns the `ext_id`s of checks in `failing` that act as downstream aggregators/gates for at
/// least one failing or cancelled sibling job in the same workflow run according to `job_needs`.
pub fn dependent_aggregator_ext_ids(
    failing: &[&CheckRow],
    ctx: Option<&RunTriageContext<'_>>,
) -> BTreeSet<String> {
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
                .filter(|u| u.ext_id != candidate.ext_id)
                .collect();
            if is_dependent_aggregator_of(candidate, &upstream, ctx) {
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

/// True when `c` is a GitHub Actions job marked `conclusion = "cancelled"` because it hit a
/// structured execution timeout:
/// 1. a step in `/actions/runs/{id}/jobs` ended with `conclusion = "timed_out"` (without any
///    failed step), OR
/// 2. the job executed steps, cancelled a step without failing any step, and its observed runtime
///    `completed_at - started_at` reached the workflow YAML's `timeout-minutes` limit (falling back
///    to [`crate::workflow_yaml::DEFAULT_ACTIONS_JOB_TIMEOUT_MINUTES`] when workflow YAML fetch
///    hit a transient error recorded in `workflow_yaml_transient_errors`) within
///    [`crate::workflow_yaml::JOB_TIMEOUT_CLOCK_TOLERANCE_MS`] (with `timeout_ms` strictly greater
///    than the tolerance so the threshold can never become non-positive).
pub fn is_timeout_cancelled_job(c: &CheckRow, ctx: Option<&RunTriageContext<'_>>) -> bool {
    let Some(rid) = c.run_id else {
        return false;
    };
    if c.status != "completed" || c.conclusion.as_deref() != Some("cancelled") {
        return false;
    }
    let Some(cx) = ctx else {
        return false;
    };
    if is_unacquired_job(c, ctx) {
        return false;
    }
    let Some(steps) = cx.job_steps.and_then(|m| m.get(&c.ext_id)) else {
        return false;
    };
    if !steps.has_steps || steps.has_failed_step {
        return false;
    }
    if steps.has_timed_out_step {
        return true;
    }
    if !steps.has_cancelled_step {
        return false;
    }
    let default_timeout_ms =
        (crate::workflow_yaml::DEFAULT_ACTIONS_JOB_TIMEOUT_MINUTES as i64) * 60_000;
    let Some(timeout_ms) = cx
        .job_timeouts_ms
        .and_then(|m| m.get(&rid))
        .and_then(|m| lookup_job_timeout_ms(m, &normalized_name(&c.name)))
        .or_else(|| {
            cx.workflow_yaml_transient_errors
                .is_some_and(|s| s.contains(&rid))
                .then_some(default_timeout_ms)
        })
        .filter(|ms| *ms > crate::workflow_yaml::JOB_TIMEOUT_CLOCK_TOLERANCE_MS)
    else {
        return false;
    };
    let (Some(started_ms), Some(completed_ms)) = job_timestamps(c, rid, cx) else {
        return false;
    };
    let threshold_ms = timeout_ms - crate::workflow_yaml::JOB_TIMEOUT_CLOCK_TOLERANCE_MS;
    completed_ms.saturating_sub(started_ms) >= threshold_ms
}

/// True when `c` timed out according to structured GitHub API facts (`job.conclusion == "timed_out"`,
/// `step.conclusion == "timed_out"` with no failed step, or [`is_timeout_cancelled_job`]).
pub fn is_structured_timeout_job(c: &CheckRow, ctx: Option<&RunTriageContext<'_>>) -> bool {
    if c.status != "completed" {
        return false;
    }
    if c.conclusion.as_deref() == Some("timed_out") {
        return true;
    }
    if has_timed_out_step(c, ctx) && !has_failed_step(c, ctx) {
        return true;
    }
    is_timeout_cancelled_job(c, ctx)
}

fn is_actionable_cancelled_job(c: &CheckRow, ctx: Option<&RunTriageContext<'_>>) -> bool {
    is_timeout_cancelled_job(c, ctx)
}

fn root_cancelled_jobs<'a>(
    cancelled_jobs: &[&'a CheckRow],
    ctx: Option<&RunTriageContext<'a>>,
) -> Vec<&'a CheckRow> {
    cancelled_jobs
        .iter()
        .copied()
        .filter(|c| {
            let other: Vec<&'a CheckRow> = cancelled_jobs
                .iter()
                .copied()
                .filter(|u| u.ext_id != c.ext_id)
                .collect();
            !is_dependent_aggregator_of(c, &other, ctx)
        })
        .collect()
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
    // Whole-run manual/concurrency cancellation (`workflow_run.conclusion == "cancelled"`) with no
    // structured timeout (`actionable_cancelled_jobs.is_empty()`) suppresses the entire run — even
    // if a job had a failing step interrupted right as the run was canceled — whereas a completed
    // run ending `"failure"` preserves `cancelled_with_failed_step` as an actionable failure.
    if live_completed_cancelled && actionable_cancelled_jobs.is_empty() {
        return RunVerdict::Suppressed;
    }

    if is_run_suppressed_non_failure(&run_checks, ctx) {
        return RunVerdict::Suppressed;
    }

    // 3. When only downstream `needs` gate/aggregator job(s) ended `failure` because a root upstream
    //    job in the same workflow was manually cancelled (not timeout-cancelled, and no failed step
    //    inside the cancelled job), suppress cleanly rather than proposing a code fix or rerun.
    let cancelled_jobs: Vec<&'a CheckRow> = run_checks
        .iter()
        .copied()
        .filter(|c| {
            c.status == "completed"
                && c.conclusion.as_deref() == Some("cancelled")
                && !has_failed_step(c, ctx)
        })
        .collect();
    let upstream_cancelled = root_cancelled_jobs(&cancelled_jobs, ctx);
    let has_non_gate_actionable_failure = !cancelled_with_failed_step.is_empty()
        || run_checks.iter().copied().any(|c| {
            is_actionable_failure(c)
                && !unacquired_ids.contains(c.ext_id.as_str())
                && !is_dependent_aggregator_of(c, &upstream_cancelled, ctx)
        });
    if (live.is_some() || has_fetched_jobs)
        && !has_non_gate_actionable_failure
        && actionable_cancelled_jobs.is_empty()
        && !upstream_cancelled.is_empty()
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
    // Exact `scripts/rerun-unacquired.py::decide` semantics driven by workflow YAML `needs`:
    // every failed/cancelled job in the run must be either an unacquired job (positively observed
    // `steps: []` + `"not acquired by Runner"` platform annotation) or a downstream dependent
    // aggregator/gate that transitively `needs` an unacquired job.
    let unacquired: Vec<&CheckRow> = run_checks
        .iter()
        .copied()
        .filter(|c| is_unacquired_job(c, ctx))
        .collect();
    if unacquired.is_empty() {
        return false;
    }
    let unacquired_ids: BTreeSet<&str> = unacquired.iter().map(|c| c.ext_id.as_str()).collect();
    run_checks
        .iter()
        .filter(|c| {
            is_actionable_failure(c)
                || (c.status == "completed" && c.conclusion.as_deref() == Some("cancelled"))
        })
        .all(|c| {
            unacquired_ids.contains(c.ext_id.as_str())
                || is_dependent_aggregator_of(c, &unacquired, ctx)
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
            match inspect_failing_run(rid, &latest, ctx) {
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

fn update_login_map_in_poll_state(
    poll_state: &mut Value,
    bucket: &str,
    entity_id: &str,
    is_open: bool,
    logins: &[String],
) -> bool {
    if !poll_state.is_object() {
        *poll_state = json!({});
    }
    let clean: Vec<String> = logins
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect();
    if !is_open || clean.is_empty() {
        return poll_state
            .get_mut(bucket)
            .and_then(Value::as_object_mut)
            .and_then(|m| m.remove(entity_id))
            .is_some();
    }
    if !poll_state[bucket].is_object() {
        poll_state[bucket] = json!({});
    }
    let next = json!(clean);
    if poll_state[bucket][entity_id] == next {
        return false;
    }
    poll_state[bucket][entity_id] = next;
    true
}

fn read_login_map_from_poll_state(
    poll_state: &Value,
    bucket: &str,
    entity_id: &str,
) -> Vec<String> {
    poll_state[bucket][entity_id]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(str::trim))
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

/// Stores or removes the latest known GitHub assignees for an open PR inside `gh_repos.poll_state`.
pub fn update_pr_assignees_in_poll_state(
    poll_state: &mut Value,
    pr_id: &str,
    is_open: bool,
    assignees: &[String],
) -> bool {
    update_login_map_in_poll_state(poll_state, "pr_assignees", pr_id, is_open, assignees)
}

/// Stores or removes the latest known requested reviewers for an open PR inside `gh_repos.poll_state`.
pub fn update_pr_requested_reviewers_in_poll_state(
    poll_state: &mut Value,
    pr_id: &str,
    is_open: bool,
    reviewers: &[String],
) -> bool {
    update_login_map_in_poll_state(
        poll_state,
        "pr_requested_reviewers",
        pr_id,
        is_open,
        reviewers,
    )
}

/// Reads stored requested reviewers for `pr_id` from `gh_repos.poll_state`.
pub fn pr_requested_reviewers_from_poll_state(poll_state: &Value, pr_id: &str) -> Vec<String> {
    read_login_map_from_poll_state(poll_state, "pr_requested_reviewers", pr_id)
}

/// Stores or removes the latest known GitHub assignees for an open issue inside `gh_repos.poll_state`.
pub fn update_issue_assignees_in_poll_state(
    poll_state: &mut Value,
    issue_id: &str,
    is_open: bool,
    assignees: &[String],
) -> bool {
    update_login_map_in_poll_state(poll_state, "issue_assignees", issue_id, is_open, assignees)
}

/// Reads stored GitHub assignees for `issue_id` from `gh_repos.poll_state`.
pub fn issue_assignees_from_poll_state(poll_state: &Value, issue_id: &str) -> Vec<String> {
    read_login_map_from_poll_state(poll_state, "issue_assignees", issue_id)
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

/// Resets `gh_repos.poll_state["default_branch_infra_streak"]` counter to 0 (e.g. when a repo is
/// disabled or loses installation access) so re-enabling requires a fresh consecutive streak.
pub fn clear_default_branch_infra_streak(poll_state: &mut Value, branch: &str) -> bool {
    record_default_branch_infra_streak(poll_state, branch, "", false, true).0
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

/// Deterministic suppression decision for a non-rerun CI failure on an owned PR.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OwnerNoticeDecision {
    /// PR already has a resolved owner — suppress chat notice.
    SuppressedOwned,
    /// PR already has one or more explicit GitHub assignees — suppress chat notice.
    SuppressedAssigned,
    /// PR is a draft WIP — suppress chat notice.
    SuppressedDraft,
}

impl OwnerNoticeDecision {
    /// Bounded Prometheus `outcome` label for `steve_github_ci_owner_notice_total`.
    pub const fn metric_label(self) -> &'static str {
        match self {
            Self::SuppressedOwned => "suppressed_owned",
            Self::SuppressedAssigned => "suppressed_assigned",
            Self::SuppressedDraft => "suppressed_draft",
        }
    }
}

/// Bounded outcome labels recorded for `steve_github_ci_auto_rerun_total` and persisted
/// checkpoints in `poll_state["owner_pr_auto_reruns"]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AutoRerunOutcome {
    Done,
    Reconciled,
    Partial,
    Failed,
    Unknown,
    SkippedStale,
    BudgetExhausted,
}

impl AutoRerunOutcome {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Done => "done",
            Self::Reconciled => "reconciled",
            Self::Partial => "partial",
            Self::Failed => "failed",
            Self::Unknown => "unknown",
            Self::SkippedStale => "skipped_stale",
            Self::BudgetExhausted => "budget_exhausted",
        }
    }

    pub fn record_metric(self) {
        metrics::counter!("steve_github_ci_auto_rerun_total", "outcome" => self.as_str())
            .increment(1);
    }
}

/// Whether the GitHub connection currently permits repository write operations (`repo.write`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteCapability {
    Available,
    Disabled,
}

/// Classifies why a non-rerun CI failure chat notice on an owned (`CiFailureOwner::External`)
/// PR is suppressed.
pub fn classify_owned_pr_ci_notice_suppression(
    poll_state: &Value,
    pr: &PrRow,
) -> OwnerNoticeDecision {
    if pr.draft {
        return OwnerNoticeDecision::SuppressedDraft;
    }
    if !pr_assignees_from_poll_state(poll_state, &pr.id).is_empty() {
        return OwnerNoticeDecision::SuppressedAssigned;
    }
    OwnerNoticeDecision::SuppressedOwned
}

/// Deterministic action when CI checks fail on a pull request resolved to [`CiFailureOwner::External`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OwnedPrCiAction {
    /// Platform-attributed infrastructure failure on a workspace user's own PR within
    /// [`OWNER_PR_AUTO_RERUN_BUDGET`] on a writable connection: re-run failed jobs automatically.
    AutoRerun,
    /// Requires explicit owner confirmation via `gh_ci_rerun` decision card.
    AskOwnerRerun,
    /// Do not open a decision card; evaluate notice suppression rules.
    SuppressNotice,
}

/// Typed facts used to deterministically choose [`OwnedPrCiAction`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OwnedPrCiFacts<'a> {
    /// True when `pr.opened_by == "me"` (authored by a workspace user's `github_user` handle).
    pub opened_by_workspace_user: bool,
    pub notify_owner: bool,
    pub category: CiFailureCategory,
    pub infra_reasons: &'a [InfraReason],
    pub wants_rerun: bool,
    pub write_capability: WriteCapability,
    pub effective_reruns_used: u64,
}

/// True when the classified failure is purely platform-attributed infrastructure (`JobTimeout` and
/// unclassified infrastructure failures still require owner confirmation).
pub fn is_auto_rerun_eligible_failure(
    category: CiFailureCategory,
    infra_reasons: &[InfraReason],
) -> bool {
    category == CiFailureCategory::Infrastructure
        && !infra_reasons.is_empty()
        && infra_reasons.iter().all(|r| r.is_platform_attributed())
}

/// Determines from already-resolved typed facts whether an owned PR failure should auto-rerun,
/// ask the owner via `gh_ci_rerun`, or suppress notice.
pub fn decide_owned_pr_ci_action(facts: &OwnedPrCiFacts<'_>) -> OwnedPrCiAction {
    if !facts.notify_owner || !facts.wants_rerun {
        return OwnedPrCiAction::SuppressNotice;
    }
    if facts.opened_by_workspace_user
        && is_auto_rerun_eligible_failure(facts.category, facts.infra_reasons)
        && facts.write_capability == WriteCapability::Available
        && facts.effective_reruns_used < OWNER_PR_AUTO_RERUN_BUDGET
    {
        OwnedPrCiAction::AutoRerun
    } else {
        OwnedPrCiAction::AskOwnerRerun
    }
}

/// Highest prior Actions rerun count already observed on `run_ids` (`run_attempt - 1`).
pub fn max_prior_run_reruns(
    run_ids: &[i64],
    live_runs: &BTreeMap<i64, LiveRunState>,
    webhook_run_attempts: &BTreeMap<i64, u64>,
) -> u64 {
    run_ids
        .iter()
        .filter_map(|rid| {
            let live = live_runs.get(rid).and_then(|r| r.run_attempt).unwrap_or(0);
            let hook = webhook_run_attempts.get(rid).copied().unwrap_or(0);
            let max_attempt = live.max(hook);
            (max_attempt > 0).then(|| max_attempt.saturating_sub(1))
        })
        .max()
        .unwrap_or(0)
}

/// Idempotent execution checkpoint for one reserved automatic owner-PR rerun in `poll_state`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OwnerPrAutoRerunExec {
    pub tried: bool,
    #[serde(default)]
    pub done: Vec<i64>,
    #[serde(default)]
    pub unknown_attempts: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_unknown_at: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome: Option<AutoRerunOutcome>,
    pub updated_at: i64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct OwnerPrAutoRerunState {
    head_sha: String,
    used: u64,
    updated_at: i64,
    #[serde(default)]
    execs: BTreeMap<String, OwnerPrAutoRerunExec>,
}

type OwnerPrAutoRerunMap = BTreeMap<String, OwnerPrAutoRerunState>;

fn load_owner_pr_auto_rerun_map(poll_state: &Value) -> OwnerPrAutoRerunMap {
    let Some(root) = poll_state.get(OWNER_PR_AUTO_RERUNS_KEY) else {
        return BTreeMap::new();
    };
    let Some(obj) = root.as_object() else {
        tracing::warn!(
            key = OWNER_PR_AUTO_RERUNS_KEY,
            "unexpected non-object owner_pr_auto_reruns in poll_state"
        );
        metrics::counter!(AUTO_RERUN_STATE_PARSE_ERRORS_METRIC).increment(1);
        return BTreeMap::new();
    };
    let mut out = BTreeMap::new();
    for (pr_id, val) in obj {
        match serde_json::from_value::<OwnerPrAutoRerunState>(val.clone()) {
            Ok(state) => {
                out.insert(pr_id.clone(), state);
            }
            Err(err) => {
                tracing::warn!(
                    pr_id = %pr_id,
                    error = %err,
                    "failed to decode persisted owner_pr_auto_reruns entry"
                );
                metrics::counter!(AUTO_RERUN_STATE_PARSE_ERRORS_METRIC).increment(1);
            }
        }
    }
    out
}

fn store_owner_pr_auto_rerun_map(poll_state: &mut Value, map: &OwnerPrAutoRerunMap) {
    if map.is_empty() {
        if let Some(root) = poll_state.as_object_mut() {
            root.remove(OWNER_PR_AUTO_RERUNS_KEY);
        }
        return;
    }
    if !poll_state.is_object() {
        *poll_state = json!({});
    }
    poll_state[OWNER_PR_AUTO_RERUNS_KEY] =
        serde_json::to_value(map).expect("OwnerPrAutoRerunMap serializes");
}

/// Number of automatic reruns recorded in `poll_state` for `(pr_id, head_sha)`.
pub fn owner_pr_auto_reruns_used(poll_state: &Value, pr_id: &str, head_sha: &str) -> u64 {
    load_owner_pr_auto_rerun_map(poll_state)
        .get(pr_id)
        .filter(|s| s.head_sha == head_sha)
        .map_or(0, |s| s.used)
}

/// Reserves one automatic rerun slot for `(pr_id, head_sha)` in `poll_state`, returning the
/// updated persisted `used` count (`effective_used + 1`). Resets when `head_sha` advances.
pub fn reserve_owner_pr_auto_rerun(
    poll_state: &mut Value,
    pr_id: &str,
    head_sha: &str,
    effective_used: u64,
    external_id: &str,
    now: i64,
) -> u64 {
    let mut map = load_owner_pr_auto_rerun_map(poll_state);
    let mut state = map
        .get(pr_id)
        .filter(|s| s.head_sha == head_sha)
        .cloned()
        .unwrap_or_else(|| OwnerPrAutoRerunState {
            head_sha: head_sha.to_owned(),
            used: 0,
            updated_at: now,
            execs: BTreeMap::new(),
        });
    state.used = effective_used.saturating_add(1);
    state.updated_at = now;
    state
        .execs
        .entry(external_id.to_owned())
        .or_insert_with(|| OwnerPrAutoRerunExec {
            updated_at: now,
            ..Default::default()
        });
    if state.execs.len() > MAX_OWNER_PR_AUTO_RERUN_EXECS_PER_PR {
        let excess = state.execs.len() - MAX_OWNER_PR_AUTO_RERUN_EXECS_PER_PR;
        let mut keys: Vec<(i64, String)> = state
            .execs
            .iter()
            .filter(|(k, _)| k.as_str() != external_id)
            .map(|(k, v)| (v.updated_at, k.clone()))
            .collect();
        keys.sort();
        for (_, k) in keys.into_iter().take(excess) {
            state.execs.remove(&k);
        }
    }
    let used = state.used;
    map.insert(pr_id.to_owned(), state);
    if map.len() > MAX_OWNER_PR_AUTO_RERUNS {
        let excess = map.len() - MAX_OWNER_PR_AUTO_RERUNS;
        let mut candidates: Vec<(i64, String)> = map
            .iter()
            .filter(|(k, _)| k.as_str() != pr_id)
            .map(|(k, v)| (v.updated_at, k.clone()))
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
                cap = MAX_OWNER_PR_AUTO_RERUNS,
                map = OWNER_PR_AUTO_RERUNS_KEY,
                "evicted oldest poll_state entries"
            );
        }
    }
    store_owner_pr_auto_rerun_map(poll_state, &map);
    used
}

/// Reads the persisted execution checkpoint for `(pr_id, external_id)`.
pub fn read_owner_pr_auto_rerun_exec(
    poll_state: &Value,
    pr_id: &str,
    external_id: &str,
) -> Option<OwnerPrAutoRerunExec> {
    load_owner_pr_auto_rerun_map(poll_state)
        .get(pr_id)
        .and_then(|s| s.execs.get(external_id).cloned())
}

/// Updates an existing `OwnerPrAutoRerunExec` checkpoint when `pr_id` still targets `head_sha`.
pub fn update_owner_pr_auto_rerun_exec(
    poll_state: &mut Value,
    pr_id: &str,
    head_sha: &str,
    external_id: &str,
    now: i64,
    f: impl FnOnce(&mut OwnerPrAutoRerunExec),
) -> bool {
    let mut map = load_owner_pr_auto_rerun_map(poll_state);
    let Some(state) = map.get_mut(pr_id).filter(|s| s.head_sha == head_sha) else {
        return false;
    };
    let exec = state
        .execs
        .entry(external_id.to_owned())
        .or_insert_with(|| OwnerPrAutoRerunExec {
            updated_at: now,
            ..Default::default()
        });
    exec.updated_at = now;
    f(exec);
    state.updated_at = now;
    store_owner_pr_auto_rerun_map(poll_state, &map);
    true
}

/// Clears any persisted owner-PR auto-rerun budget state once the PR closes or merges.
pub fn clear_pr_auto_rerun_state(poll_state: &mut Value, pr_id: &str) -> bool {
    let raw_had_key = poll_state
        .get(OWNER_PR_AUTO_RERUNS_KEY)
        .and_then(Value::as_object)
        .is_some_and(|m| m.contains_key(pr_id));
    let mut map = load_owner_pr_auto_rerun_map(poll_state);
    let removed = map.remove(pr_id).is_some() || raw_had_key;
    if removed {
        store_owner_pr_auto_rerun_map(poll_state, &map);
    }
    removed
}

/// Deterministic owner of a PR whose CI checks failed (Rule ④).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CiFailureOwner {
    /// PR is owned by a Steve item (`gh_prs.item_id` or active `item_delivery_refs`).
    Item { item_id: String },
    /// PR belongs to a workspace user (`opened_by_workspace_user`), external implementation lane,
    /// explicit PR assignees, or draft WIP author — never open a new proposal item.
    External {
        owner: String,
        notify_owner: bool,
        /// True when `pr.opened_by == "me"` (authored by any workspace user's `github_user` handle).
        opened_by_workspace_user: bool,
    },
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
            opened_by_workspace_user: true,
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
            opened_by_workspace_user: false,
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
            opened_by_workspace_user: false,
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
    if let Some(steve_types::CiFailureProposalData {
        category,
        suggested_action,
        ..
    }) = merged_prompt.ci_failure_data()
    {
        base.insert("category".into(), json!(category));
        base.insert("suggested_action".into(), json!(suggested_action));
    }
    let pretty = serde_json::to_string_pretty(&Value::Object(base))
        .unwrap_or_else(|_| incoming_draft.to_string());
    pretty.chars().take(CI_RAW_DETAIL_MAX_CHARS).collect()
}

/// Merges `prompt` into an open `item_proposal` decision matching `identity`.
fn try_merge_open_ci_proposal(
    tx: &mut W<'_>,
    ws: &str,
    open_item: &steve_store::Decision,
    prompt: &DecisionPrompt,
    draft_payload: &Value,
) -> StoreResult<Option<String>> {
    let merged_prompt = open_item
        .question_template
        .as_ref()
        .and_then(|prev| prev.merge_ci_failure(prompt))
        .unwrap_or_else(|| prompt.clone());
    let merged_draft = merge_ci_draft_json(&open_item.draft, draft_payload, &merged_prompt);
    let updated = DecisionRows(tx).update_template_and_draft(
        &open_item.id,
        &merged_prompt,
        &merged_draft,
        &open_item.options,
    )?;
    if !updated {
        tracing::warn!(
            decision_id = %open_item.id,
            ws,
            subject = steve_types::ITEM_PROPOSAL_SUBJECT_TYPE,
            "ci failure proposal merge skipped: decision no longer open"
        );
        metrics::counter!(
            "steve_github_ci_dedupe_total",
            "subject" => steve_types::ITEM_PROPOSAL_SUBJECT_TYPE,
            "outcome" => "skipped_not_open"
        )
        .increment(1);
        return Ok(None);
    }
    metrics::counter!(
        "steve_github_ci_dedupe_total",
        "subject" => steve_types::ITEM_PROPOSAL_SUBJECT_TYPE,
        "outcome" => "merged"
    )
    .increment(1);
    Ok(Some(
        open_item
            .item_id
            .clone()
            .unwrap_or_else(|| open_item.id.clone()),
    ))
}

/// Merges an incoming code-fix CI failure update into an already-open `item_proposal` card
/// keyed by [`steve_types::CiFailureIdentity`] (`(repo, head_sha, sorted failed job set)`)
/// inside the caller's write transaction, returning the decision or item ID when found.
pub fn merge_open_ci_item_proposal(
    tx: &mut W<'_>,
    ws: &str,
    prompt: &DecisionPrompt,
    draft_payload: &Value,
) -> StoreResult<Option<String>> {
    let Some(identity) = prompt.ci_failure_identity() else {
        return Ok(None);
    };
    let open_items = steve_store::decision_repo::recent_templated_proposals(
        tx,
        ws,
        steve_types::ITEM_PROPOSAL_SUBJECT_TYPE,
        0,
    )?;
    let Some(open_item) = open_items.into_iter().find(|d| {
        d.status == DecisionStatus::Open
            && d.result.get("expire_reason").is_none()
            && d.question_template
                .as_ref()
                .and_then(DecisionPrompt::ci_failure_identity)
                .as_ref()
                == Some(&identity)
    }) else {
        return Ok(None);
    };
    try_merge_open_ci_proposal(tx, ws, &open_item, prompt, draft_payload)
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
    // Cross-category dedupe: if a code-fix `item_proposal` already exists for this exact
    // `(repo, head_sha, failed_jobs)`, merge into the open proposal (preserving higher
    // severity) or suppress after an already-settled proposal instead of opening a
    // conflicting rerun card.
    let item_proposals = steve_store::decision_repo::recent_templated_proposals(
        tx,
        &repo.workspace_id,
        steve_types::ITEM_PROPOSAL_SUBJECT_TYPE,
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
        .find(|d| d.status == DecisionStatus::Open && d.result.get("expire_reason").is_none())
    {
        return try_merge_open_ci_proposal(
            tx,
            &repo.workspace_id,
            open_item,
            prompt,
            draft_payload,
        );
    }
    if matching_items.iter().any(|d| {
        matches!(
            d.status,
            DecisionStatus::Resolved | DecisionStatus::Dismissed
        )
    }) {
        metrics::counter!(
            "steve_github_ci_dedupe_total",
            "subject" => GH_CI_RERUN,
            "outcome" => "suppressed"
        )
        .increment(1);
        return Ok(None);
    }

    let existing_rows = steve_store::decision_repo::recent_templated_proposals(
        tx,
        &repo.workspace_id,
        GH_CI_RERUN,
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

    if let Some(open) = matching
        .iter()
        .find(|d| d.status == DecisionStatus::Open && d.result.get("expire_reason").is_none())
    {
        let merged_prompt = open
            .question_template
            .as_ref()
            .and_then(|prev| prev.merge_ci_failure(prompt))
            .unwrap_or_else(|| prompt.clone());
        let merged_draft = merge_ci_draft_json(&open.draft, draft_payload, &merged_prompt);
        let updated = DecisionRows(tx).update_template_and_draft(
            &open.id,
            &merged_prompt,
            &merged_draft,
            &open.options,
        )?;
        if !updated {
            tracing::warn!(
                decision_id = %open.id,
                ws = %repo.workspace_id,
                subject = GH_CI_RERUN,
                "ci failure proposal merge skipped: decision no longer open"
            );
            metrics::counter!(
                "steve_github_ci_dedupe_total",
                "subject" => GH_CI_RERUN,
                "outcome" => "skipped_not_open"
            )
            .increment(1);
            return Ok(None);
        }
        metrics::counter!(
            "steve_github_ci_dedupe_total",
            "subject" => GH_CI_RERUN,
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
            "subject" => GH_CI_RERUN,
            "outcome" => "suppressed"
        )
        .increment(1);
        return Ok(None);
    }

    let settled = steve_store::decision_repo::settled_count(
        tx,
        &repo.workspace_id,
        GH_CI_RERUN,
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
        subject_type: GH_CI_RERUN.into(),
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
        card: None,
    })?;
    metrics::counter!(
        "steve_github_ci_dedupe_total",
        "subject" => GH_CI_RERUN,
        "outcome" => "created"
    )
    .increment(1);
    Ok(Some(d.id))
}

/// Domain fact changes that invalidate an open CI failure / rerun decision card.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CiCardInvalidation<'a> {
    PrClosed {
        repo: &'a str,
        number: i64,
        merged: bool,
    },
    PrShaSuperseded {
        repo: &'a str,
        number: i64,
        stale_sha: &'a str,
    },
    PrChecksPassed {
        repo: &'a str,
        number: i64,
        sha: &'a str,
    },
    BranchShaSuperseded {
        repo: &'a str,
        branch: &'a str,
        stale_sha: &'a str,
    },
    BranchChecksPassed {
        repo: &'a str,
        branch: &'a str,
        sha: &'a str,
    },
}

impl<'a> CiCardInvalidation<'a> {
    const fn reason(self) -> &'static str {
        match self {
            Self::PrClosed { merged: true, .. } => "ci_pr_merged",
            Self::PrClosed { merged: false, .. } => "ci_pr_closed",
            Self::PrShaSuperseded { .. } => "ci_pr_head_superseded",
            Self::PrChecksPassed { .. } | Self::BranchChecksPassed { .. } => "ci_checks_passed",
            Self::BranchShaSuperseded { .. } => "ci_branch_head_superseded",
        }
    }

    fn matches_prompt(self, prompt: &DecisionPrompt) -> bool {
        let Some(steve_types::CiFailureProposalData {
            repo,
            target,
            head_sha,
            ..
        }) = prompt.ci_failure_data()
        else {
            return false;
        };
        let target = &target;
        match self {
            Self::PrClosed {
                repo: ev_repo,
                number: ev_number,
                ..
            } => {
                repo.eq_ignore_ascii_case(ev_repo)
                    && matches!(target, CiFailureTarget::PullRequest { number, .. } if *number == ev_number)
            }
            Self::PrShaSuperseded {
                repo: ev_repo,
                number: ev_number,
                stale_sha,
            } => {
                !stale_sha.is_empty()
                    && repo.eq_ignore_ascii_case(ev_repo)
                    && matches!(target, CiFailureTarget::PullRequest { number, .. } if *number == ev_number)
                    && head_sha.as_deref() == Some(stale_sha)
            }
            Self::PrChecksPassed {
                repo: ev_repo,
                number: ev_number,
                sha,
            } => {
                !sha.is_empty()
                    && repo.eq_ignore_ascii_case(ev_repo)
                    && matches!(target, CiFailureTarget::PullRequest { number, .. } if *number == ev_number)
                    && head_sha.as_deref() == Some(sha)
            }
            Self::BranchShaSuperseded {
                repo: ev_repo,
                branch,
                stale_sha,
            } => {
                !stale_sha.is_empty()
                    && repo.eq_ignore_ascii_case(ev_repo)
                    && matches!(target, CiFailureTarget::Branch { name } if name == branch)
                    && head_sha.as_deref() == Some(stale_sha)
            }
            Self::BranchChecksPassed {
                repo: ev_repo,
                branch,
                sha,
            } => {
                !sha.is_empty()
                    && repo.eq_ignore_ascii_case(ev_repo)
                    && matches!(target, CiFailureTarget::Branch { name } if name == branch)
                    && head_sha.as_deref() == Some(sha)
            }
        }
    }
}

/// Expires open `gh_ci_rerun` and `item_proposal` CI cards immediately so stale CI decisions
/// never linger after PR/branch updates.
pub fn expire_stale_ci_decisions(
    tx: &mut W<'_>,
    ws: &str,
    invalidation: CiCardInvalidation<'_>,
    now: i64,
) -> StoreResult<usize> {
    let reason = invalidation.reason();
    let mut expired = 0;
    for (subject, subject_label) in [
        (GH_CI_RERUN, GH_CI_RERUN),
        (
            steve_types::ITEM_PROPOSAL_SUBJECT_TYPE,
            steve_types::ITEM_PROPOSAL_SUBJECT_TYPE,
        ),
    ] {
        let open = steve_store::decision_repo::recent_templated_proposals(tx, ws, subject, 0)?;
        for d in open {
            if d.status != DecisionStatus::Open || d.result.get("expire_reason").is_some() {
                continue;
            }
            let Some(prompt) = d.question_template.as_ref() else {
                continue;
            };
            if !invalidation.matches_prompt(prompt) {
                continue;
            }
            let mut meta = match d.result.clone() {
                Value::Object(map) => map,
                _ => Map::new(),
            };
            meta.insert("expire_reason".into(), json!(reason));
            if let Some(identity) = prompt.ci_failure_identity() {
                meta.insert("ci_failure_identity".into(), json!(identity.to_key()));
            }
            let meta_value = Value::Object(meta);
            let changed = if d.subject_type == GH_CI_RERUN || d.item_id.is_none() {
                DecisionRows(tx).apply(
                    &d,
                    steve_store::decision_repo::DecisionChange::Expire,
                    &meta_value,
                    None,
                )?
            } else {
                steve_store::wait_repo::mark_decision_due_now(tx, &d, now, &meta_value)?
            };
            if changed {
                if d.subject_type == steve_types::ITEM_PROPOSAL_SUBJECT_TYPE
                    && let Some(row) = steve_store::item_proposal_repo::by_decision(tx, ws, &d.id)?
                {
                    steve_store::item_proposal_repo::mark_status(
                        tx,
                        ws,
                        &row.id,
                        steve_store::ProposalStatus::Expired,
                    )?;
                }
                metrics::counter!(
                    "steve_decision_fact_expired_total",
                    "subject_type" => subject_label,
                    "reason" => reason,
                )
                .increment(1);
                expired += 1;
            }
        }
    }
    Ok(expired)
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
            is_timed_out: false,
        }]);
        assert_eq!(res.category, CiFailureCategory::Infrastructure);
        assert_eq!(res.suggested_action, CiSuggestedAction::RerunFailedJobs);
        assert_eq!(res.infra_reasons, vec![InfraReason::RunnerNotAcquired]);
        assert_eq!(res.rerun_run_ids, vec![700]);

        // GitHub 618 download / artifact service error (platform annotation on `.github`)
        let dl_row = check("build", "11", "completed", Some("failure"), Some(701));
        let dl_ann = [CheckAnnotation {
            path: ".github".into(),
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
            is_timed_out: false,
        }]);
        assert_eq!(dl_res.category, CiFailureCategory::Infrastructure);
        assert_eq!(dl_res.suggested_action, CiSuggestedAction::RerunFailedJobs);

        // Workflow file lint error on `.github/workflows/ci.yml` is a repository file failure,
        // never a platform annotation (even if its message happens to mention "status code 618").
        let lint_ann = [CheckAnnotation {
            path: ".github/workflows/ci.yml".into(),
            annotation_level: "failure".into(),
            title: "workflow syntax error".into(),
            message: "unexpected status code 618 in lint fixture".into(),
        }];
        assert!(!lint_ann[0].is_platform_path());
        assert!(lint_ann[0].is_source_code_failure());
        let lint_res = classify_ci_failure(&[CheckEvidence {
            check: &dl_row,
            output_title: None,
            output_summary: None,
            annotations: &lint_ann,
            is_aggregator: false,
            is_timed_out: false,
        }]);
        assert_eq!(lint_res.category, CiFailureCategory::CodeFailure);
        assert_eq!(lint_res.suggested_action, CiSuggestedAction::FixCode);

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
            is_timed_out: false,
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
                is_timed_out: false,
            },
            CheckEvidence {
                check: &unknown_row,
                output_title: None,
                output_summary: None,
                annotations: &[],
                is_aggregator: false,
                is_timed_out: false,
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
            is_timed_out: false,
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
                    origin: steve_types::ItemOrigin::Requested {
                        by: steve_types::RequestedBy::Member { id: "me".into() },
                    },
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

        // 3. opened_by == "me" (workspace user's github_user) -> External(notify=true, opened_by_workspace_user=true)
        let pr_me = sample_pr(3, "me", None, false);
        assert_eq!(
            store.read(|r| resolve_pr_owner(r, &repo, &pr_me)).unwrap(),
            CiFailureOwner::External {
                owner: "alice".into(),
                notify_owner: true,
                opened_by_workspace_user: true,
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
                notify_owner: false,
                opened_by_workspace_user: false,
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
                notify_owner: false,
                opened_by_workspace_user: false,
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
            has_timed_out_step: false,
        }
    }

    fn step_facts_timed_out(has_failed_step: bool, has_cancelled_step: bool) -> JobStepFacts {
        JobStepFacts {
            has_steps: true,
            has_failed_step,
            has_cancelled_step,
            has_timed_out_step: true,
        }
    }

    #[test]
    fn unacquired_and_cancelled_runs_match_rerun_unacquired_script_contract() {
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

        let mut run_needs_500 = BTreeMap::new();
        run_needs_500.insert("web".to_owned(), vec![]);
        run_needs_500.insert("rust-build (macos-15)".to_owned(), vec![]);
        run_needs_500.insert(
            "rust-test (macos-15, 2/2)".to_owned(),
            vec!["rust-build (macos-15)".to_owned()],
        );
        run_needs_500.insert(
            "rust-test (ubuntu-22.04, 1/4)".to_owned(),
            vec!["rust-build (ubuntu-22.04)".to_owned()],
        );
        run_needs_500.insert(
            "rust (macos-15)".to_owned(),
            vec![
                "rust-build (macos-15)".to_owned(),
                "rust-test (macos-15, 2/2)".to_owned(),
            ],
        );
        run_needs_500.insert(
            "ci gate".to_owned(),
            vec![
                "web".to_owned(),
                "rust-build (macos-15)".to_owned(),
                "rust-test (macos-15, 2/2)".to_owned(),
                "rust-test (ubuntu-22.04, 1/4)".to_owned(),
                "rust (macos-15)".to_owned(),
            ],
        );
        let mut job_needs = BTreeMap::new();
        job_needs.insert(500, run_needs_500);

        let mut run_timeouts_500 = BTreeMap::new();
        run_timeouts_500.insert("rust-test (ubuntu-22.04, 1/4)".to_owned(), 45 * 60_000);
        run_timeouts_500.insert("rust-build (macos-15)".to_owned(), 60 * 60_000);
        let mut job_timeouts_ms = BTreeMap::new();
        job_timeouts_ms.insert(500, run_timeouts_500);

        let ctx = RunTriageContext {
            annotations: Some(&anns),
            job_steps: Some(&steps),
            job_needs: Some(&job_needs),
            job_timeouts_ms: Some(&job_timeouts_ms),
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
            job_needs: Some(&job_needs),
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

        // 6a) Blocker 2 guard: a job that ran steps and exceeded workflow `timeout-minutes`
        //     (`conclusion = "cancelled"`, `has_steps = true`, `has_cancelled_step = true`,
        //     `completed - started >= 45m`, even with empty annotations!) with `CI gate` failing
        //     and `workflow_run.conclusion = "failure"` MUST NEVER be suppressed as a non-failure!
        let mut timeout_cancelled = check(
            "rust-test (ubuntu-22.04, 1/4)",
            "60",
            "completed",
            Some("cancelled"),
            Some(500),
        );
        timeout_cancelled.started = Some(1_000_000);
        timeout_cancelled.completed = Some(1_000_000 + 45 * 60_000 + 10_000);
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
            job_steps: Some(&timeout_steps),
            live_runs: Some(&live_failed_run),
            job_needs: Some(&job_needs),
            job_timeouts_ms: Some(&job_timeouts_ms),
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
        let mut mixed_steps = steps.clone();
        mixed_steps.insert("60".to_owned(), step_facts(true, false, true));
        let ctx_mixed = RunTriageContext {
            annotations: Some(&anns),
            job_steps: Some(&mixed_steps),
            live_runs: Some(&live_failed_run),
            job_needs: Some(&job_needs),
            job_timeouts_ms: Some(&job_timeouts_ms),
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
            job_needs: Some(&job_needs),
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

        // 8) Runtime infra failure + companion downstream `needs` aggregator classifies as Infrastructure (not diluted to Unknown).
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
                is_timed_out: false,
            },
            CheckEvidence {
                check: &gate_fail,
                output_title: None,
                output_summary: None,
                annotations: &[],
                is_aggregator: true,
                is_timed_out: false,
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
        let mut timed_out_job = check(
            "rust-build (macos-15)",
            "143716803912",
            "completed",
            Some("cancelled"),
            Some(881),
        );
        // Real `#962` Attempt 1 elapsed: 60m 53s against 60m `timeout-minutes`.
        timed_out_job.started = Some(1_000_000);
        timed_out_job.completed = Some(1_000_000 + 60 * 60_000 + 53_000);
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

        let gate_ann = vec![CheckAnnotation {
            path: ".github".into(),
            annotation_level: "failure".into(),
            title: String::new(),
            message: "Process completed with exit code 1.".into(),
        }];
        let mut anns = BTreeMap::new();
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

        let mut run_needs = BTreeMap::new();
        run_needs.insert("web".to_owned(), vec![]);
        run_needs.insert("rust-build (macos-15)".to_owned(), vec![]);
        run_needs.insert(
            "rust (macos-15)".to_owned(),
            vec!["rust-build (macos-15)".to_owned()],
        );
        run_needs.insert(
            "ci gate".to_owned(),
            vec![
                "web".to_owned(),
                "rust-build (macos-15)".to_owned(),
                "rust (macos-15)".to_owned(),
            ],
        );
        let mut job_needs = BTreeMap::new();
        job_needs.insert(881, run_needs);

        let mut run_timeouts = BTreeMap::new();
        run_timeouts.insert("rust-build (macos-15)".to_owned(), 60 * 60_000);
        let mut job_timeouts_ms = BTreeMap::new();
        job_timeouts_ms.insert(881, run_timeouts);

        let ctx = RunTriageContext {
            annotations: Some(&anns),
            job_steps: Some(&steps),
            live_runs: Some(&live_failed),
            run_jobs: Some(&run_jobs),
            job_needs: Some(&job_needs),
            job_timeouts_ms: Some(&job_timeouts_ms),
            ..Default::default()
        };

        // 1) #962 exact scenario: `rust-build (macos-15)` (cancelled at 60m53s with empty annotations)
        //    + `rust (macos-15)` + `CI gate` (`failure`) -> all appear in `failing` and classify as
        //    `Infrastructure` + `RerunFailedJobs` (`InfraReason::JobTimeout`) using structured facts.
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

        let aggs = dependent_aggregator_ext_ids(&failing, Some(&ctx));
        let evidence: Vec<CheckEvidence<'_>> = failing
            .iter()
            .map(|c| CheckEvidence {
                check: c,
                output_title: None,
                output_summary: None,
                annotations: anns.get(&c.ext_id).map(Vec::as_slice).unwrap_or(&[]),
                is_aggregator: aggs.contains(&c.ext_id),
                is_timed_out: is_structured_timeout_job(c, Some(&ctx)),
            })
            .collect();
        let classified = classify_ci_failure(&evidence);
        assert_eq!(classified.category, CiFailureCategory::Infrastructure);
        assert_eq!(
            classified.suggested_action,
            CiSuggestedAction::RerunFailedJobs
        );
        assert_eq!(classified.infra_reasons, vec![InfraReason::JobTimeout]);

        // Clock-tolerance boundaries (`JOB_TIMEOUT_CLOCK_TOLERANCE_MS`) and step-presence guards.
        let mut at_tol = timed_out_job.clone();
        at_tol.completed =
            Some(1_000_000 + 60 * 60_000 - crate::workflow_yaml::JOB_TIMEOUT_CLOCK_TOLERANCE_MS);
        assert!(is_timeout_cancelled_job(&at_tol, Some(&ctx)));
        let mut below_tol = timed_out_job.clone();
        below_tol.completed = Some(
            1_000_000 + 60 * 60_000 - crate::workflow_yaml::JOB_TIMEOUT_CLOCK_TOLERANCE_MS - 1,
        );
        assert!(!is_timeout_cancelled_job(&below_tol, Some(&ctx)));

        let mut no_steps_map = steps.clone();
        no_steps_map.insert(
            timed_out_job.ext_id.clone(),
            step_facts(false, false, false),
        );
        let ctx_no_steps = RunTriageContext {
            job_steps: Some(&no_steps_map),
            live_runs: Some(&live_failed),
            run_jobs: Some(&run_jobs),
            job_needs: Some(&job_needs),
            job_timeouts_ms: Some(&job_timeouts_ms),
            ..Default::default()
        };
        assert!(!is_timeout_cancelled_job(
            &timed_out_job,
            Some(&ctx_no_steps)
        ));

        let mut no_cancelled_step_map = steps.clone();
        no_cancelled_step_map.insert(timed_out_job.ext_id.clone(), step_facts(true, false, false));
        let ctx_no_cancel_step = RunTriageContext {
            job_steps: Some(&no_cancelled_step_map),
            live_runs: Some(&live_failed),
            run_jobs: Some(&run_jobs),
            job_needs: Some(&job_needs),
            job_timeouts_ms: Some(&job_timeouts_ms),
            ..Default::default()
        };
        assert!(!is_timeout_cancelled_job(
            &timed_out_job,
            Some(&ctx_no_cancel_step)
        ));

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
            job_needs: Some(&job_needs),
            job_timeouts_ms: Some(&job_timeouts_ms),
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

        // 4) Manual cancel (`elapsed = 17m46s << 60m`), EVEN WITH a misleading timeout phrase in
        //    annotation & summary text, MUST suppress when `workflow_run.conclusion = "cancelled"`
        //    or `"failure"` with `CI gate` depending on it (B1: zero text matching)!
        let mut manual_job = timed_out_job.clone();
        manual_job.completed = Some(1_000_000 + 17 * 60_000 + 46_000);
        manual_job.summary = "The job has exceeded the maximum execution time of 1h0m0s".into();
        let mut manual_run_jobs = BTreeMap::new();
        manual_run_jobs.insert(
            881,
            vec![
                web_ok.clone(),
                manual_job.clone(),
                starved_platform.clone(),
                gate_fail.clone(),
            ],
        );
        let mut manual_anns = BTreeMap::new();
        manual_anns.insert(
            manual_job.ext_id.clone(),
            vec![CheckAnnotation {
                path: ".github".into(),
                annotation_level: "failure".into(),
                title: String::new(),
                message: "The job has exceeded the maximum execution time of 1h0m0s".into(),
            }],
        );
        let manual_rows = [
            web_ok.clone(),
            manual_job.clone(),
            starved_platform.clone(),
            gate_fail.clone(),
        ];
        for (label, live_map) in [
            ("run=cancelled", &live_cancelled),
            ("run=failure(gate)", &live_failed),
        ] {
            let ctx_manual_cancel = RunTriageContext {
                annotations: Some(&manual_anns),
                job_steps: Some(&steps),
                live_runs: Some(live_map),
                run_jobs: Some(&manual_run_jobs),
                job_needs: Some(&job_needs),
                job_timeouts_ms: Some(&job_timeouts_ms),
                ..Default::default()
            };
            assert_eq!(
                evaluate_checks_for_signal_with_context(
                    &manual_rows,
                    Some(&req),
                    Some(&ctx_manual_cancel)
                ),
                SignalCheckOutcome::CancelledOrNeutral,
                "manual cancel at 17m46s (<60m) must suppress even with timeout text when {label}"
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
            is_timed_out: false,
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
                is_timed_out: false,
            },
            CheckEvidence {
                check: &timed_out_job,
                output_title: None,
                output_summary: None,
                annotations: &[],
                is_aggregator: false,
                is_timed_out: is_structured_timeout_job(&timed_out_job, Some(&ctx)),
            },
            CheckEvidence {
                check: &gate_fail,
                output_title: None,
                output_summary: None,
                annotations: &gate_ann,
                is_aggregator: true,
                is_timed_out: false,
            },
        ]);
        assert_eq!(mixed_cls.category, CiFailureCategory::CodeFailure);
        assert_eq!(mixed_cls.suggested_action, CiSuggestedAction::FixCode);

        // 7) Explicit `conclusion = "timed_out"` also classifies as Infrastructure + RerunFailedJobs!
        let explicit_timeout = check("e2e", "100", "completed", Some("timed_out"), Some(881));
        assert!(is_structured_timeout_job(&explicit_timeout, None));
        let explicit_cls = classify_ci_failure(&[CheckEvidence {
            check: &explicit_timeout,
            output_title: None,
            output_summary: None,
            annotations: &[],
            is_aggregator: false,
            is_timed_out: true,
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
            job_needs: Some(&job_needs),
            job_timeouts_ms: Some(&job_timeouts_ms),
            ..Default::default()
        };
        assert!(!is_timeout_cancelled_job(
            &timed_out_job,
            Some(&ctx_step_failed)
        ));
    }

    #[test]
    fn custom_gate_via_needs_handles_timeout_manual_cancel_and_never_guesses_from_timestamps() {
        let mut build = check(
            "build-macos",
            "10",
            "completed",
            Some("cancelled"),
            Some(901),
        );
        build.started = Some(1_000_000);
        build.completed = Some(1_000_000 + 60 * 60_000);
        let mut build_manual = build.clone();
        build_manual.completed = Some(1_000_000 + 10 * 60_000);
        let mut gate = check(
            "All checks passed",
            "11",
            "completed",
            Some("failure"),
            Some(901),
        );
        gate.started = Some(1_000_000 + 60 * 60_000 + 3_000);
        gate.completed = Some(1_000_000 + 60 * 60_000 + 5_000);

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
        let mut manual_run_jobs = BTreeMap::new();
        manual_run_jobs.insert(901, vec![build_manual.clone(), gate.clone()]);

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

        let mut per_run_timeouts = BTreeMap::new();
        per_run_timeouts.insert("build-macos".to_owned(), 60 * 60_000);
        let mut job_timeouts_ms = BTreeMap::new();
        job_timeouts_ms.insert(901, per_run_timeouts);

        let rows = [build.clone(), gate.clone()];
        let ctx_needs_timeout = RunTriageContext {
            job_steps: Some(&steps),
            live_runs: Some(&live_failed),
            run_jobs: Some(&run_jobs),
            job_needs: Some(&job_needs),
            job_timeouts_ms: Some(&job_timeouts_ms),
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
        let aggs = dependent_aggregator_ext_ids(&failing, Some(&ctx_needs_timeout));
        assert!(aggs.contains(&gate.ext_id));
        assert!(!aggs.contains(&build.ext_id));
        let ev: Vec<CheckEvidence<'_>> = failing
            .iter()
            .map(|c| CheckEvidence {
                check: c,
                output_title: None,
                output_summary: None,
                annotations: &[],
                is_aggregator: aggs.contains(&c.ext_id),
                is_timed_out: is_structured_timeout_job(c, Some(&ctx_needs_timeout)),
            })
            .collect();
        let cls = classify_ci_failure(&ev);
        assert_eq!(cls.category, CiFailureCategory::Infrastructure);
        assert_eq!(cls.suggested_action, CiSuggestedAction::RerunFailedJobs);
        assert_eq!(cls.infra_reasons, vec![InfraReason::JobTimeout]);

        let manual_rows = [build_manual.clone(), gate.clone()];
        let ctx_needs_manual = RunTriageContext {
            annotations: Some(&manual_anns),
            job_steps: Some(&steps),
            live_runs: Some(&live_failed),
            run_jobs: Some(&manual_run_jobs),
            job_needs: Some(&job_needs),
            job_timeouts_ms: Some(&job_timeouts_ms),
            ..Default::default()
        };
        assert_eq!(
            evaluate_checks_for_signal_with_context(&manual_rows, None, Some(&ctx_needs_manual)),
            SignalCheckOutcome::CancelledOrNeutral,
            "manual cancel must suppress when custom gate needs upstream cancelled job"
        );

        // Even when the upstream manually-cancelled job ITSELF is listed in `required_contexts`
        // alongside the gate, real `job_needs` still suppresses the downstream gate.
        let mut both_req = BTreeSet::new();
        both_req.insert("build-macos".to_owned());
        both_req.insert("All checks passed".to_owned());
        assert_eq!(
            evaluate_checks_for_signal_with_context(
                &manual_rows,
                Some(&both_req),
                Some(&ctx_needs_manual),
            ),
            SignalCheckOutcome::CancelledOrNeutral,
            "manual cancel must suppress via job_needs even when upstream is also required"
        );

        // 2) B2 negative guard: execution timestamp order MUST NEVER imply dependency!
        //    Even when required `unit-tests` starts AFTER independent `optional-lint` finishes
        //    cancelled (both without `job_needs` AND with explicit `unit-tests: []` in `job_needs`),
        //    failing `unit-tests` MUST surface as a real failure and NOT be marked an aggregator!
        let mut optional_lint = check(
            "optional-lint",
            "20",
            "completed",
            Some("cancelled"),
            Some(902),
        );
        optional_lint.started = Some(100_000);
        optional_lint.completed = Some(200_000);
        let mut unit_tests = check("unit-tests", "21", "completed", Some("failure"), Some(902));
        unit_tests.started = Some(250_000);
        unit_tests.completed = Some(350_000);
        let mut peer_req = BTreeSet::new();
        peer_req.insert("unit-tests".to_owned());
        let mut peer_steps = BTreeMap::new();
        peer_steps.insert("20".to_owned(), step_facts(true, false, true));
        peer_steps.insert("21".to_owned(), step_facts(true, true, false));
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
        peer_jobs.insert(902, vec![optional_lint.clone(), unit_tests.clone()]);
        let mut indep_needs = BTreeMap::new();
        indep_needs.insert("optional-lint".to_owned(), vec![]);
        indep_needs.insert("unit-tests".to_owned(), vec![]);
        let mut peer_needs = BTreeMap::new();
        peer_needs.insert(902, indep_needs);

        for (label, needs_opt) in [
            ("without_job_needs", None),
            ("independent_job_needs", Some(&peer_needs)),
        ] {
            let ctx_peer = RunTriageContext {
                job_steps: Some(&peer_steps),
                live_runs: Some(&peer_live),
                run_jobs: Some(&peer_jobs),
                job_needs: needs_opt,
                ..Default::default()
            };
            let peer_rows = [optional_lint.clone(), unit_tests.clone()];
            let SignalCheckOutcome::Failed {
                failing: peer_failing,
            } = evaluate_checks_for_signal_with_context(
                &peer_rows,
                Some(&peer_req),
                Some(&ctx_peer),
            )
            else {
                panic!(
                    "scheduled-later independent required check must NEVER be suppressed ({label})"
                );
            };
            assert_eq!(
                peer_failing
                    .iter()
                    .map(|c| c.name.as_str())
                    .collect::<Vec<_>>(),
                vec!["unit-tests"],
                "{label}"
            );
            let peer_aggs = dependent_aggregator_ext_ids(&peer_failing, Some(&ctx_peer));
            assert!(peer_aggs.is_empty(), "{label}: {peer_aggs:?}");
            let peer_ev: Vec<CheckEvidence<'_>> = peer_failing
                .iter()
                .map(|c| CheckEvidence {
                    check: c,
                    output_title: None,
                    output_summary: None,
                    annotations: &[],
                    is_aggregator: peer_aggs.contains(&c.ext_id),
                    is_timed_out: false,
                })
                .collect();
            let peer_cls = classify_ci_failure(&peer_ev);
            assert_eq!(peer_cls.category, CiFailureCategory::Unknown);
            assert_eq!(peer_cls.suggested_action, CiSuggestedAction::FixCode);
        }
    }

    #[test]
    fn cancelled_jobs_honor_structured_step_timeout_no_infra_text_and_live_run_semantics() {
        let mut req = BTreeSet::new();
        req.insert("CI gate".to_owned());

        let mut upstream = check(
            "rust-build (macos-15)",
            "50",
            "completed",
            Some("cancelled"),
            Some(950),
        );
        upstream.started = Some(1_000_000);
        upstream.completed = Some(1_300_000); // 5m << 60m timeout
        let gate = check("CI gate", "51", "completed", Some("failure"), Some(950));
        let mut shutdown_anns = BTreeMap::new();
        shutdown_anns.insert(
            upstream.ext_id.clone(),
            vec![CheckAnnotation {
                path: ".github".into(),
                annotation_level: "failure".into(),
                title: String::new(),
                message: "The runner has received a shutdown signal.".into(),
            }],
        );
        let mut live_failed = BTreeMap::new();
        live_failed.insert(
            950,
            LiveRunState {
                status: Some("completed".into()),
                conclusion: Some("failure".into()),
                run_attempt: Some(1),
            },
        );
        let mut live_cancelled = BTreeMap::new();
        live_cancelled.insert(
            950,
            LiveRunState {
                status: Some("completed".into()),
                conclusion: Some("cancelled".into()),
                run_attempt: Some(1),
            },
        );
        let mut run_jobs = BTreeMap::new();
        run_jobs.insert(950, vec![upstream.clone(), gate.clone()]);

        let mut run_needs = BTreeMap::new();
        run_needs.insert("rust-build (macos-15)".to_owned(), vec![]);
        run_needs.insert(
            "ci gate".to_owned(),
            vec!["rust-build (macos-15)".to_owned()],
        );
        let mut job_needs = BTreeMap::new();
        job_needs.insert(950, run_needs);

        let mut run_timeouts = BTreeMap::new();
        run_timeouts.insert("rust-build (macos-15)".to_owned(), 60 * 60_000);
        let mut job_timeouts_ms = BTreeMap::new();
        job_timeouts_ms.insert(950, run_timeouts);

        // 1) B1 guard: `cancelled` job whose annotation contains an `INFRA_RULES` phrase (with
        //    elapsed 5m < 60m and no `timed_out` step) is NOT promoted via text matching.
        let mut cancel_steps = BTreeMap::new();
        cancel_steps.insert(upstream.ext_id.clone(), step_facts(true, false, true));
        cancel_steps.insert(gate.ext_id.clone(), step_facts(true, true, false));
        let ctx_infra_text_cancelled = RunTriageContext {
            annotations: Some(&shutdown_anns),
            job_steps: Some(&cancel_steps),
            live_runs: Some(&live_failed),
            run_jobs: Some(&run_jobs),
            job_needs: Some(&job_needs),
            job_timeouts_ms: Some(&job_timeouts_ms),
            ..Default::default()
        };
        assert!(!is_timeout_cancelled_job(
            &upstream,
            Some(&ctx_infra_text_cancelled)
        ));
        let gate_rows = [gate.clone()];
        assert_eq!(
            evaluate_checks_for_signal_with_context(
                &gate_rows,
                Some(&req),
                Some(&ctx_infra_text_cancelled),
            ),
            SignalCheckOutcome::CancelledOrNeutral,
            "cancelled job must NOT be promoted by INFRA_RULES text matching"
        );
        let direct_cancelled_cls = classify_ci_failure(&[CheckEvidence {
            check: &upstream,
            output_title: None,
            output_summary: None,
            annotations: shutdown_anns.get(&upstream.ext_id).unwrap(),
            is_aggregator: false,
            is_timed_out: false,
        }]);
        assert_eq!(direct_cancelled_cls.category, CiFailureCategory::Unknown);

        // 2) SF2 guard: structured `step.conclusion == "timed_out"` (even with 5m elapsed < 60m and
        //    zero annotations) promotes to `Infrastructure` + `RerunFailedJobs` (`JobTimeout`)!
        let mut timed_out_step_map = BTreeMap::new();
        timed_out_step_map.insert(upstream.ext_id.clone(), step_facts_timed_out(false, false));
        timed_out_step_map.insert(gate.ext_id.clone(), step_facts(true, true, false));
        let ctx_step_timeout = RunTriageContext {
            job_steps: Some(&timed_out_step_map),
            live_runs: Some(&live_failed),
            run_jobs: Some(&run_jobs),
            job_needs: Some(&job_needs),
            job_timeouts_ms: Some(&job_timeouts_ms),
            ..Default::default()
        };
        assert!(is_timeout_cancelled_job(&upstream, Some(&ctx_step_timeout)));
        let SignalCheckOutcome::Failed { failing } = evaluate_checks_for_signal_with_context(
            &gate_rows,
            Some(&req),
            Some(&ctx_step_timeout),
        ) else {
            panic!("expected Failed when step.conclusion == timed_out");
        };
        assert_eq!(
            failing.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(),
            vec!["CI gate", "rust-build (macos-15)"]
        );
        let aggs = dependent_aggregator_ext_ids(&failing, Some(&ctx_step_timeout));
        let ev: Vec<CheckEvidence<'_>> = failing
            .iter()
            .map(|c| CheckEvidence {
                check: c,
                output_title: None,
                output_summary: None,
                annotations: &[],
                is_aggregator: aggs.contains(&c.ext_id),
                is_timed_out: is_structured_timeout_job(c, Some(&ctx_step_timeout)),
            })
            .collect();
        let cls = classify_ci_failure(&ev);
        assert_eq!(cls.category, CiFailureCategory::Infrastructure);
        assert_eq!(cls.suggested_action, CiSuggestedAction::RerunFailedJobs);
        assert_eq!(cls.infra_reasons, vec![InfraReason::JobTimeout]);

        // 2b) A `failure` job whose step ended `timed_out` (without any `failure` step) also
        //     classifies cleanly via `is_structured_timeout_job`.
        let failed_step_timeout = check("step-to", "52", "completed", Some("failure"), Some(950));
        let mut map_with_52 = timed_out_step_map.clone();
        map_with_52.insert("52".to_owned(), step_facts_timed_out(false, false));
        let ctx_52 = RunTriageContext {
            job_steps: Some(&map_with_52),
            ..Default::default()
        };
        assert!(is_structured_timeout_job(
            &failed_step_timeout,
            Some(&ctx_52)
        ));

        // 3) SF3 (`live_completed_cancelled` + `has_failed_step`):
        //    - When `workflow_run.conclusion == "failure"`, a `cancelled` job with `has_failed_step`
        //      is NOT suppressed as manual cancel and surfaces alongside `CI gate`.
        //    - When `workflow_run.conclusion == "cancelled"`, whole-run cancellation suppresses even if
        //      a step failed while tearing down (`live_completed_cancelled == true && no timeout`).
        let mut failed_step_steps = BTreeMap::new();
        failed_step_steps.insert(upstream.ext_id.clone(), step_facts(true, true, true));
        failed_step_steps.insert(gate.ext_id.clone(), step_facts(true, true, false));
        let ctx_failed_step = RunTriageContext {
            job_steps: Some(&failed_step_steps),
            live_runs: Some(&live_failed),
            run_jobs: Some(&run_jobs),
            job_needs: Some(&job_needs),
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

        let ctx_live_cancelled = RunTriageContext {
            job_steps: Some(&failed_step_steps),
            live_runs: Some(&live_cancelled),
            run_jobs: Some(&run_jobs),
            job_needs: Some(&job_needs),
            ..Default::default()
        };
        assert_eq!(
            evaluate_checks_for_signal_with_context(
                &gate_rows,
                Some(&req),
                Some(&ctx_live_cancelled),
            ),
            SignalCheckOutcome::CancelledOrNeutral,
            "whole-run live conclusion=cancelled must suppress interrupted failed steps when no job timed out"
        );
    }

    #[test]
    fn root_cancelled_jobs_excludes_downstream_cancelled_aggregator_and_survives_cycles() {
        // B3 regression: `upstream_cancelled` must exclude downstream cancelled aggregators instead
        // of keeping them due to passing self-contained `&cancelled_jobs` to `is_dependent_aggregator_of`.
        let build = check("build", "1", "completed", Some("cancelled"), Some(960));
        let summary_cancelled = check(
            "rust-summary",
            "2",
            "completed",
            Some("cancelled"),
            Some(960),
        );
        let gate_fail = check("CI gate", "3", "completed", Some("failure"), Some(960));

        let mut run_needs = BTreeMap::new();
        run_needs.insert("build".to_owned(), vec![]);
        run_needs.insert("rust-summary".to_owned(), vec!["build".to_owned()]);
        run_needs.insert(
            "ci gate".to_owned(),
            vec!["build".to_owned(), "rust-summary".to_owned()],
        );
        let mut job_needs = BTreeMap::new();
        job_needs.insert(960, run_needs);

        let mut steps = BTreeMap::new();
        steps.insert("1".to_owned(), step_facts(true, false, true));
        steps.insert("2".to_owned(), step_facts(true, false, true));
        steps.insert("3".to_owned(), step_facts(true, true, false));

        let mut live_failed = BTreeMap::new();
        live_failed.insert(
            960,
            LiveRunState {
                status: Some("completed".into()),
                conclusion: Some("failure".into()),
                run_attempt: Some(1),
            },
        );
        let mut run_jobs = BTreeMap::new();
        run_jobs.insert(
            960,
            vec![build.clone(), summary_cancelled.clone(), gate_fail.clone()],
        );

        let ctx = RunTriageContext {
            job_steps: Some(&steps),
            live_runs: Some(&live_failed),
            run_jobs: Some(&run_jobs),
            job_needs: Some(&job_needs),
            ..Default::default()
        };

        let cancelled = [&build, &summary_cancelled];
        let roots = root_cancelled_jobs(&cancelled, Some(&ctx));
        assert_eq!(
            roots.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(),
            vec!["build"],
            "downstream cancelled `rust-summary` must be excluded from root cancelled jobs"
        );

        let mut req = BTreeSet::new();
        req.insert("CI gate".to_owned());
        let rows = [build.clone(), summary_cancelled.clone(), gate_fail.clone()];
        assert_eq!(
            evaluate_checks_for_signal_with_context(&rows, Some(&req), Some(&ctx)),
            SignalCheckOutcome::CancelledOrNeutral
        );

        // Malformed cyclic `needs` between cancelled nodes leaves `root_cancelled_jobs` empty so
        // manual-cancel suppression fails open rather than swallowing a failure.
        let mut cyc_needs = BTreeMap::new();
        cyc_needs.insert("build".to_owned(), vec!["rust-summary".to_owned()]);
        cyc_needs.insert("rust-summary".to_owned(), vec!["build".to_owned()]);
        cyc_needs.insert("ci gate".to_owned(), vec!["rust-summary".to_owned()]);
        let mut cyc_map = BTreeMap::new();
        cyc_map.insert(960, cyc_needs);
        let ctx_cyc = RunTriageContext {
            job_steps: Some(&steps),
            live_runs: Some(&live_failed),
            run_jobs: Some(&run_jobs),
            job_needs: Some(&cyc_map),
            ..Default::default()
        };
        assert!(root_cancelled_jobs(&cancelled, Some(&ctx_cyc)).is_empty());
        assert!(matches!(
            evaluate_checks_for_signal_with_context(&rows, Some(&req), Some(&ctx_cyc)),
            SignalCheckOutcome::Failed { .. }
        ));
    }

    #[test]
    fn transitively_needs_terminates_on_self_loops_and_cycles() {
        let mut needs_map = BTreeMap::new();
        needs_map.insert("a".to_owned(), vec!["a".to_owned(), "b".to_owned()]);
        needs_map.insert("b".to_owned(), vec!["c".to_owned()]);
        needs_map.insert("c".to_owned(), vec!["a".to_owned(), "d".to_owned()]);
        needs_map.insert("d".to_owned(), vec![]);

        let mut targets = BTreeSet::new();
        targets.insert("unreachable".to_owned());
        assert!(!transitively_needs(&needs_map, "a", &targets));

        let mut target_self = BTreeSet::new();
        target_self.insert("a".to_owned());
        assert!(transitively_needs(&needs_map, "a", &target_self));

        let mut target_tail = BTreeSet::new();
        target_tail.insert("d".to_owned());
        assert!(transitively_needs(&needs_map, "a", &target_tail));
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

    #[test]
    fn timeout_cancelled_rejects_tiny_timeouts_and_uses_360m_fallback_on_transient_yaml_error() {
        let mut job = check(
            "slow-job",
            "ghj_fallback_1",
            "completed",
            Some("cancelled"),
            Some(901),
        );
        job.started = Some(1_000_000);
        job.completed = Some(1_000_000);

        let mut steps = BTreeMap::new();
        steps.insert(job.ext_id.clone(), step_facts(true, false, true));

        // 1) Guard against non-positive threshold when timeout_ms <= JOB_TIMEOUT_CLOCK_TOLERANCE_MS.
        for tiny_ms in [
            0,
            1_000,
            crate::workflow_yaml::JOB_TIMEOUT_CLOCK_TOLERANCE_MS,
        ] {
            let mut timeouts = BTreeMap::new();
            timeouts.insert(901, BTreeMap::from([("slow-job".to_owned(), tiny_ms)]));
            let ctx = RunTriageContext {
                job_steps: Some(&steps),
                job_timeouts_ms: Some(&timeouts),
                ..Default::default()
            };
            assert!(
                !is_timeout_cancelled_job(&job, Some(&ctx)),
                "instant 0ms cancel with tiny timeout_ms={tiny_ms} must never trigger timeout"
            );
        }

        // 2) Missing timeout without transient YAML fetch error stays conservative (e.g. 404 or `${{ ... }}`).
        let mut long_job = job.clone();
        let default_ms =
            (crate::workflow_yaml::DEFAULT_ACTIONS_JOB_TIMEOUT_MINUTES as i64) * 60_000;
        long_job.completed = Some(1_000_000 + default_ms + 10_000);
        let ctx_no_err = RunTriageContext {
            job_steps: Some(&steps),
            ..Default::default()
        };
        assert!(!is_timeout_cancelled_job(&long_job, Some(&ctx_no_err)));

        // 3) Transient YAML fetch error activates the Actions 360m hard-cap boundary.
        let transient_rids = BTreeSet::from([901]);
        let ctx_transient = RunTriageContext {
            job_steps: Some(&steps),
            workflow_yaml_transient_errors: Some(&transient_rids),
            ..Default::default()
        };
        let mut at_360m_tol = job.clone();
        at_360m_tol.completed =
            Some(1_000_000 + default_ms - crate::workflow_yaml::JOB_TIMEOUT_CLOCK_TOLERANCE_MS);
        assert!(is_timeout_cancelled_job(&at_360m_tol, Some(&ctx_transient)));

        let mut below_360m_tol = job.clone();
        below_360m_tol.completed =
            Some(1_000_000 + default_ms - crate::workflow_yaml::JOB_TIMEOUT_CLOCK_TOLERANCE_MS - 1);
        assert!(!is_timeout_cancelled_job(
            &below_360m_tol,
            Some(&ctx_transient)
        ));

        let mut manual_12m = job.clone();
        manual_12m.completed = Some(1_000_000 + 12 * 60_000);
        assert!(!is_timeout_cancelled_job(&manual_12m, Some(&ctx_transient)));

        // 4) Explicit higher timeout-minutes (e.g. 720m self-hosted) takes precedence over 360m fallback.
        let timeouts_720 =
            BTreeMap::from([(901, BTreeMap::from([("slow-job".to_owned(), 720 * 60_000)]))]);
        let ctx_explicit_720 = RunTriageContext {
            job_steps: Some(&steps),
            job_timeouts_ms: Some(&timeouts_720),
            workflow_yaml_transient_errors: Some(&transient_rids),
            ..Default::default()
        };
        let mut at_400m = job;
        at_400m.completed = Some(1_000_000 + 400 * 60_000);
        assert!(!is_timeout_cancelled_job(&at_400m, Some(&ctx_explicit_720)));
    }

    #[test]
    fn classify_owned_pr_ci_notice_suppression_maps_draft_assigned_and_owned() {
        let mut st = json!({});
        let mut pr = sample_pr(1010, "me", None, false);
        assert_eq!(
            classify_owned_pr_ci_notice_suppression(&st, &pr),
            OwnerNoticeDecision::SuppressedOwned
        );
        assert_eq!(
            classify_owned_pr_ci_notice_suppression(&st, &pr).metric_label(),
            "suppressed_owned"
        );

        assert!(update_pr_assignees_in_poll_state(
            &mut st,
            &pr.id,
            true,
            &["owner-handle".into()]
        ));
        assert_eq!(
            classify_owned_pr_ci_notice_suppression(&st, &pr).metric_label(),
            "suppressed_assigned"
        );

        pr.draft = true;
        assert_eq!(
            classify_owned_pr_ci_notice_suppression(&st, &pr).metric_label(),
            "suppressed_draft"
        );
    }

    #[test]
    fn expire_stale_ci_decisions_handles_pr_and_branch_invalidations() {
        let dir = tempfile::tempdir().unwrap();
        let (tx, _rx) = tokio::sync::broadcast::channel::<steve_store::BusEvent>(16);
        let store = steve_store::Store::open(dir.path().join("steve.db"), tx).unwrap();
        store.ensure_workspace().unwrap();
        let now = 1_700_000_000_000;

        let prompt_pr = |number: i64, sha: &str, category: CiFailureCategory| {
            DecisionPrompt::CiFailureProposal {
                repo: "Acme/Widget".into(),
                target: CiFailureTarget::PullRequest {
                    number,
                    title: Some("fix".into()),
                    branch: Some("feat".into()),
                },
                head_sha: Some(sha.into()),
                url: Some("https://github.com/Acme/Widget/pull/1".into()),
                failed: vec![CiFailedCheck {
                    name: "build".into(),
                    conclusion: Some("failure".into()),
                    url: None,
                }],
                category,
                suggested_action: if category == CiFailureCategory::Infrastructure {
                    CiSuggestedAction::RerunFailedJobs
                } else {
                    CiSuggestedAction::FixCode
                },
                configured_goal: None,
            }
        };
        let prompt_branch = |branch: &str, sha: &str| DecisionPrompt::CiFailureProposal {
            repo: "acme/widget".into(),
            target: CiFailureTarget::Branch {
                name: branch.into(),
            },
            head_sha: Some(sha.into()),
            url: None,
            failed: vec![CiFailedCheck {
                name: "ci".into(),
                conclusion: Some("failure".into()),
                url: None,
            }],
            category: CiFailureCategory::Infrastructure,
            suggested_action: CiSuggestedAction::RerunFailedJobs,
            configured_goal: None,
        };

        let (rerun_closed, item_head, rerun_passed, rerun_live, branch_superseded, branch_passed) =
            store
                .write::<_, steve_store::StoreError>(|w| {
                    let open_rerun = |w: &mut W<'_>, p: DecisionPrompt, rev: &str| {
                        let key = p.ci_failure_dedupe_key().unwrap();
                        DecisionRows(w)
                            .open(&NewDecision {
                                workspace_id: "default".into(),
                                kind: "propose".into(),
                                subject_type: GH_CI_RERUN.into(),
                                subject_id: key,
                                question_template: Some(p),
                                options: Some(vec!["yes".into(), "no".into()]),
                                requested_by: "steve".into(),
                                source: Some(steve_store::DecisionSource::Revision {
                                    revision: rev.into(),
                                }),
                                ..Default::default()
                            })
                            .map(|d| d.id)
                    };
                    let rerun_closed = open_rerun(
                        w,
                        prompt_pr(10, "sha_pr10", CiFailureCategory::Infrastructure),
                        "r1",
                    )?;
                    let ci_item = steve_types::CiFailureProposalData {
                        repo: "Acme/Widget".into(),
                        target: CiFailureTarget::PullRequest {
                            number: 11,
                            title: Some("fix".into()),
                            branch: Some("feat".into()),
                        },
                        head_sha: Some("sha_pr11_old".into()),
                        url: Some("https://github.com/Acme/Widget/pull/1".into()),
                        failed: vec![CiFailedCheck {
                            name: "build".into(),
                            conclusion: Some("failure".into()),
                            url: None,
                        }],
                        category: CiFailureCategory::CodeFailure,
                        suggested_action: CiSuggestedAction::FixCode,
                        configured_goal: None,
                    };
                    let item_source_ref = steve_types::SourceRef::GithubRepo {
                        connection_id: "c_gh".into(),
                        repo_id: "r1".into(),
                        repo_full_name: "Acme/Widget".into(),
                        event_type: "github.check_failed".into(),
                    };
                    let p_item =
                        DecisionPrompt::ItemProposal(Box::new(steve_types::ItemProposalPrompt {
                            path: steve_types::ItemIntakePath::GithubTemplate,
                            source_ref: item_source_ref.clone(),
                            source_label: "GitHub Acme/Widget".into(),
                            sender_name: None,
                            space_id: None,
                            title: "Fix PR #11 CI".into(),
                            summary: "build failed".into(),
                            link_host: None,
                            recent: vec![],
                            total_count: 1,
                            first_at: now,
                            last_at: now,
                            tier_decide: false,
                            extra_options: vec![],
                            ci_failure: Some(ci_item),
                        }));
                    let item_head_row = DecisionRows(w).open(&NewDecision {
                        workspace_id: "default".into(),
                        kind: "propose".into(),
                        subject_type: steve_types::ITEM_PROPOSAL_SUBJECT_TYPE.into(),
                        subject_id: "prp_11".into(),
                        item_id: None,
                        question_template: Some(p_item.clone()),
                        options: Some(vec![
                            steve_types::ITEM_PROPOSAL_CHOICE_CREATE.into(),
                            steve_types::ITEM_PROPOSAL_CHOICE_DISMISS.into(),
                        ]),
                        requested_by: "steve".into(),
                        source: Some(steve_store::DecisionSource::Revision {
                            revision: "i11".into(),
                        }),
                        ..Default::default()
                    })?;
                    steve_store::item_proposal_repo::insert(
                        w,
                        &steve_store::NewItemProposal {
                            id: "prp_11",
                            workspace_id: "default",
                            fold_key: &item_source_ref.fold_key(),
                            scope_key: &item_source_ref.scope_key(),
                            source_ref: &item_source_ref,
                            path: steve_types::ItemIntakePath::GithubTemplate,
                            decision_id: &item_head_row.id,
                            candidate: &steve_store::StoredProposalCandidate {
                                title: "Fix PR #11 CI".into(),
                                goal: "Fix build".into(),
                                bot_id: None,
                                project_id: None,
                                explicit_no_project: false,
                                node: None,
                                node_tags: vec![],
                                placement_reason: None,
                                placement_why: None,
                                accept_auto: false,
                                requester: None,
                                deps: vec![],
                                opening: None,
                                files: vec![],
                                chat_origin: None,
                                kind: None,
                                tags: vec![],
                                source: ("GitHub".into(), steve_types::ItemSourceKind::Sig),
                                title_fallback: false,
                                links: vec![],
                            },
                            at: now,
                        },
                    )?;
                    let item_head = item_head_row.id;
                    let rerun_passed = open_rerun(
                        w,
                        prompt_pr(12, "sha_pr12", CiFailureCategory::Infrastructure),
                        "r2",
                    )?;
                    let rerun_live = open_rerun(
                        w,
                        prompt_pr(11, "sha_pr11_new", CiFailureCategory::Infrastructure),
                        "r3",
                    )?;
                    let branch_superseded =
                        open_rerun(w, prompt_branch("main", "sha_main_old"), "r4")?;
                    let branch_passed =
                        open_rerun(w, prompt_branch("main", "sha_main_live"), "r5")?;

                    expire_stale_ci_decisions(
                        w,
                        "default",
                        CiCardInvalidation::PrClosed {
                            repo: "acme/widget",
                            number: 10,
                            merged: true,
                        },
                        now,
                    )?;
                    expire_stale_ci_decisions(
                        w,
                        "default",
                        CiCardInvalidation::PrShaSuperseded {
                            repo: "acme/widget",
                            number: 11,
                            stale_sha: "sha_pr11_old",
                        },
                        now,
                    )?;
                    expire_stale_ci_decisions(
                        w,
                        "default",
                        CiCardInvalidation::PrChecksPassed {
                            repo: "acme/widget",
                            number: 12,
                            sha: "sha_pr12",
                        },
                        now,
                    )?;
                    expire_stale_ci_decisions(
                        w,
                        "default",
                        CiCardInvalidation::BranchShaSuperseded {
                            repo: "acme/widget",
                            branch: "main",
                            stale_sha: "sha_main_old",
                        },
                        now,
                    )?;
                    // Re-running invalidation on an already-marked item card is a no-op (0).
                    assert_eq!(
                        expire_stale_ci_decisions(
                            w,
                            "default",
                            CiCardInvalidation::PrClosed {
                                repo: "acme/widget",
                                number: 11,
                                merged: false,
                            },
                            now,
                        )?,
                        1
                    );
                    expire_stale_ci_decisions(
                        w,
                        "default",
                        CiCardInvalidation::BranchChecksPassed {
                            repo: "acme/widget",
                            branch: "main",
                            sha: "sha_main_live",
                        },
                        now,
                    )?;
                    // Marked-due item card must not absorb a subsequent identical failure update.
                    assert_eq!(
                        merge_open_ci_item_proposal(w, "default", &p_item, &json!({}))?,
                        None
                    );

                    Ok((
                        rerun_closed,
                        item_head,
                        rerun_passed,
                        rerun_live,
                        branch_superseded,
                        branch_passed,
                    ))
                })
                .unwrap();

        store
            .read::<_, steve_store::StoreError>(|r| {
                let d1 = steve_store::decision_repo::get(r, &rerun_closed)?.unwrap();
                assert_eq!(d1.status, DecisionStatus::Expired);
                assert_eq!(d1.result["expire_reason"], "ci_pr_merged");
                assert!(d1.result["ci_failure_identity"].is_string());

                let d2 = steve_store::decision_repo::get(r, &item_head)?.unwrap();
                assert_eq!(d2.status, DecisionStatus::Expired);
                assert_eq!(d2.result["expire_reason"], "ci_pr_head_superseded");
                let prp2 = steve_store::item_proposal_repo::get(r, "default", "prp_11")?.unwrap();
                assert_eq!(prp2.status, steve_store::ProposalStatus::Expired);

                let d3 = steve_store::decision_repo::get(r, &rerun_passed)?.unwrap();
                assert_eq!(d3.status, DecisionStatus::Expired);
                assert_eq!(d3.result["expire_reason"], "ci_checks_passed");

                // PR 11's rerun on live SHA was expired by the subsequent PrClosed(false) call above.
                let d4 = steve_store::decision_repo::get(r, &rerun_live)?.unwrap();
                assert_eq!(d4.status, DecisionStatus::Expired);
                assert_eq!(d4.result["expire_reason"], "ci_pr_closed");

                let d5 = steve_store::decision_repo::get(r, &branch_superseded)?.unwrap();
                assert_eq!(d5.status, DecisionStatus::Expired);
                assert_eq!(d5.result["expire_reason"], "ci_branch_head_superseded");

                let d6 = steve_store::decision_repo::get(r, &branch_passed)?.unwrap();
                assert_eq!(d6.status, DecisionStatus::Expired);
                assert_eq!(d6.result["expire_reason"], "ci_checks_passed");
                Ok(())
            })
            .unwrap();
    }

    #[test]
    fn owned_pr_ci_action_and_budget_tracking_follow_typed_rules() {
        for reason in [
            InfraReason::RunnerNotAcquired,
            InfraReason::RunnerLostCommunication,
            InfraReason::RunnerShutdown,
            InfraReason::ActionsServiceError,
            InfraReason::ArtifactServiceError,
            InfraReason::ActionDownloadError,
            InfraReason::TokenExpired,
            InfraReason::GitHubUpstreamHttpError,
        ] {
            assert!(reason.is_platform_attributed(), "{reason:?}");
        }
        assert!(!InfraReason::JobTimeout.is_platform_attributed());

        let platform = [InfraReason::RunnerLostCommunication];
        let timeout = [InfraReason::JobTimeout];
        let mixed = [
            InfraReason::RunnerLostCommunication,
            InfraReason::JobTimeout,
        ];
        let facts = |used, reasons, cap| OwnedPrCiFacts {
            opened_by_workspace_user: true,
            notify_owner: true,
            category: CiFailureCategory::Infrastructure,
            infra_reasons: reasons,
            wants_rerun: true,
            write_capability: cap,
            effective_reruns_used: used,
        };
        assert_eq!(
            decide_owned_pr_ci_action(&facts(0, &platform, WriteCapability::Available)),
            OwnedPrCiAction::AutoRerun
        );
        assert_eq!(
            decide_owned_pr_ci_action(&facts(
                OWNER_PR_AUTO_RERUN_BUDGET - 1,
                &platform,
                WriteCapability::Available,
            )),
            OwnedPrCiAction::AutoRerun
        );
        assert_eq!(
            decide_owned_pr_ci_action(&facts(
                OWNER_PR_AUTO_RERUN_BUDGET,
                &platform,
                WriteCapability::Available,
            )),
            OwnedPrCiAction::AskOwnerRerun
        );
        assert_eq!(
            decide_owned_pr_ci_action(&facts(0, &timeout, WriteCapability::Available)),
            OwnedPrCiAction::AskOwnerRerun
        );
        assert_eq!(
            decide_owned_pr_ci_action(&facts(0, &mixed, WriteCapability::Available)),
            OwnedPrCiAction::AskOwnerRerun
        );
        assert_eq!(
            decide_owned_pr_ci_action(&facts(0, &[], WriteCapability::Available)),
            OwnedPrCiAction::AskOwnerRerun
        );
        assert_eq!(
            decide_owned_pr_ci_action(&facts(0, &platform, WriteCapability::Disabled)),
            OwnedPrCiAction::AskOwnerRerun
        );
        // PR opened by someone else (merely assigned to owner) still asks instead of auto-rerunning.
        assert_eq!(
            decide_owned_pr_ci_action(&OwnedPrCiFacts {
                opened_by_workspace_user: false,
                ..facts(0, &platform, WriteCapability::Available)
            }),
            OwnedPrCiAction::AskOwnerRerun
        );
        assert_eq!(
            decide_owned_pr_ci_action(&OwnedPrCiFacts {
                category: CiFailureCategory::CodeFailure,
                wants_rerun: false,
                ..facts(0, &platform, WriteCapability::Available)
            }),
            OwnedPrCiAction::SuppressNotice
        );
        assert_eq!(
            decide_owned_pr_ci_action(&OwnedPrCiFacts {
                opened_by_workspace_user: false,
                notify_owner: false,
                ..facts(0, &platform, WriteCapability::Available)
            }),
            OwnedPrCiAction::SuppressNotice
        );

        let mut live_runs = BTreeMap::new();
        live_runs.insert(
            10,
            LiveRunState {
                status: Some("completed".into()),
                conclusion: Some("failure".into()),
                run_attempt: Some(2),
            },
        );
        let mut wh = BTreeMap::new();
        wh.insert(10, 1);
        wh.insert(11, 4);
        assert_eq!(max_prior_run_reruns(&[10], &live_runs, &wh), 1);
        assert_eq!(max_prior_run_reruns(&[10, 11], &live_runs, &wh), 3);
        assert_eq!(max_prior_run_reruns(&[99], &live_runs, &wh), 0);

        let mut st = json!({});
        assert_eq!(owner_pr_auto_reruns_used(&st, "pr_1", "sha1"), 0);
        assert_eq!(
            reserve_owner_pr_auto_rerun(&mut st, "pr_1", "sha1", 0, "ext1", 100),
            1
        );
        assert_eq!(owner_pr_auto_reruns_used(&st, "pr_1", "sha1"), 1);
        assert_eq!(owner_pr_auto_reruns_used(&st, "pr_1", "sha2"), 0);
        assert!(update_owner_pr_auto_rerun_exec(
            &mut st,
            "pr_1",
            "sha1",
            "ext1",
            110,
            |exec| {
                exec.tried = true;
                exec.done = vec![10];
                exec.outcome = Some(AutoRerunOutcome::Done);
            }
        ));
        let exec = read_owner_pr_auto_rerun_exec(&st, "pr_1", "ext1").expect("exec");
        assert!(
            exec.tried && exec.outcome == Some(AutoRerunOutcome::Done) && exec.done == vec![10]
        );

        // Corrupt sibling entry must warn & count without clobbering valid PR state.
        st[OWNER_PR_AUTO_RERUNS_KEY]["pr_bad"] = json!({"used": "not-a-number"});
        assert_eq!(owner_pr_auto_reruns_used(&st, "pr_bad", "sha1"), 0);
        assert_eq!(owner_pr_auto_reruns_used(&st, "pr_1", "sha1"), 1);

        // Head advance resets budget for the same PR and ignores updates for the old head.
        assert_eq!(
            reserve_owner_pr_auto_rerun(&mut st, "pr_1", "sha2", 0, "ext2", 200),
            1
        );
        assert_eq!(owner_pr_auto_reruns_used(&st, "pr_1", "sha2"), 1);
        assert!(!update_owner_pr_auto_rerun_exec(
            &mut st,
            "pr_1",
            "sha1",
            "ext1",
            210,
            |exec| exec.outcome = Some(AutoRerunOutcome::Failed),
        ));

        // Evicts oldest PR entries past MAX_OWNER_PR_AUTO_RERUNS while retaining the active PR.
        for i in 0..(MAX_OWNER_PR_AUTO_RERUNS + 5) {
            let pid = format!("pr_cap_{i}");
            reserve_owner_pr_auto_rerun(&mut st, &pid, "sha", 0, "ext", 300 + i as i64);
        }
        let map = st[OWNER_PR_AUTO_RERUNS_KEY].as_object().unwrap();
        assert_eq!(map.len(), MAX_OWNER_PR_AUTO_RERUNS);
        assert!(map.contains_key(&format!("pr_cap_{}", MAX_OWNER_PR_AUTO_RERUNS + 4)));
        assert!(!map.contains_key("pr_1"));

        // Clearing the final entry drops the root key cleanly.
        let keys: Vec<String> = map.keys().cloned().collect();
        for k in keys {
            assert!(clear_pr_auto_rerun_state(&mut st, &k));
        }
        assert!(st.get(OWNER_PR_AUTO_RERUNS_KEY).is_none());
    }
}
