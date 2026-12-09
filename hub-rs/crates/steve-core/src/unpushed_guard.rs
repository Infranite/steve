//! Deterministic unpushed-commit & PR verification guard for delivery / acceptance.
//!
//! Blocks automatic acceptance (`accept_mode = auto`) and delegated acceptance whenever an item's
//! git branch has local commits not reachable from any remote branch and not covered by a synced
//! PR at the same head SHA (nor already landed on the default branch).

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use steve_store::github::PrRow;
use steve_store::{Decision, Item, NewDecision};
use steve_types::{DecisionPrompt, DecisionStatus, UNPUSHED_COMMITS, UnpushedCommitsChoice};

use crate::error::Result;
use crate::node_git::{BranchUnpushedFacts, Seen};
use crate::{Core, CoreError, Tx};

const SHORT_SHA_LEN: usize = 7;
const CARD_COMMITS_PREVIEW_LIMIT: usize = 5;
const CARD_FILES_PREVIEW_LIMIT: usize = 10;

/// Summary of unpushed commits on an item's git branch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnpushedBranchSummary {
    pub branch: String,
    pub head_sha: String,
    pub unpushed_commits: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_branch: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub commits: Vec<steve_node_api::CommitInfo>,
    pub files_changed: u32,
    pub insertions: u64,
    pub deletions: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub changed_files: Vec<String>,
}

impl UnpushedBranchSummary {
    fn from_facts(branch: &str, f: &BranchUnpushedFacts) -> Self {
        Self {
            branch: branch.to_string(),
            head_sha: f.head_sha.clone().unwrap_or_default(),
            unpushed_commits: f.unpushed_commits,
            default_branch: f.default_branch.clone(),
            commits: f.commits.clone(),
            files_changed: f.files_changed,
            insertions: f.insertions,
            deletions: f.deletions,
            changed_files: f.changed_files.clone(),
        }
    }
}

/// Deterministic outcome of checking an item's git branch push and PR state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BranchDeliveryGuard {
    /// Item is not attached to a git project branch (or tests ran without a Node git port).
    NotApplicable,
    /// Verified clear: pushed to a remote, landed on default branch, no remotes, or covered by PR.
    Clear,
    /// Local branch has commits not on any remote branch and no synced open/merged PR covers it.
    UnpushedWithoutPr(UnpushedBranchSummary),
    /// An open PR exists for this branch, but local head has commits beyond the PR's head SHA.
    UnpushedAheadOfPr {
        summary: UnpushedBranchSummary,
        pr_number: i64,
        pr_url: String,
        pr_state: String,
    },
    /// Branch verification failed when `NodeGit` is active (fail closed for automatic acceptance).
    VerificationUnavailable { branch: String, reason: String },
}

impl BranchDeliveryGuard {
    pub fn is_blocked(&self) -> bool {
        !matches!(self, Self::NotApplicable | Self::Clear)
    }

    pub fn reason_label(&self) -> &'static str {
        match self {
            Self::NotApplicable => "not_applicable",
            Self::Clear => "clear",
            Self::UnpushedWithoutPr(_) => "unpushed_without_pr",
            Self::UnpushedAheadOfPr { .. } => "unpushed_ahead_of_pr",
            Self::VerificationUnavailable { .. } => "verification_unavailable",
        }
    }

    pub fn summary(&self) -> Option<&UnpushedBranchSummary> {
        match self {
            Self::UnpushedWithoutPr(s) | Self::UnpushedAheadOfPr { summary: s, .. } => Some(s),
            Self::NotApplicable | Self::Clear | Self::VerificationUnavailable { .. } => None,
        }
    }

    pub fn pr_info(&self) -> Option<(i64, &str)> {
        match self {
            Self::UnpushedAheadOfPr {
                pr_number, pr_url, ..
            } => Some((*pr_number, pr_url.as_str())),
            _ => None,
        }
    }

    pub fn blocked_reason(&self) -> Option<String> {
        match self {
            Self::NotApplicable | Self::Clear => None,
            Self::UnpushedWithoutPr(s) => Some(format!(
                "branch `{}` has {} unpushed commit(s) and no corresponding PR",
                s.branch, s.unpushed_commits
            )),
            Self::UnpushedAheadOfPr {
                summary: s,
                pr_number,
                ..
            } => Some(format!(
                "branch `{}` has {} unpushed commit(s) ahead of PR #{pr_number}",
                s.branch, s.unpushed_commits
            )),
            Self::VerificationUnavailable { branch, reason } => Some(format!(
                "branch `{branch}` push/PR verification failed ({reason})"
            )),
        }
    }
}

impl Core {
    /// Gathers fresh Node git facts (when a Node git port is connected) and deterministically
    /// evaluates whether `item_id` has unpushed commits without a covering PR.
    pub fn branch_delivery_guard(&self, item_id: &str) -> Result<BranchDeliveryGuard> {
        self.git_before(item_id);
        let mut t = self.tx();
        let Some(item) = t.db().item(item_id)? else {
            return Ok(BranchDeliveryGuard::NotApplicable);
        };
        t.branch_delivery_guard(&item)
    }

    /// Native async counterpart to [`Self::branch_delivery_guard`] for async Hub workers.
    pub async fn branch_delivery_guard_async(&self, item_id: &str) -> Result<BranchDeliveryGuard> {
        self.git_before_async(item_id).await;
        let core = self.clone();
        let item_id = item_id.to_string();
        tokio::task::spawn_blocking(steve_i18n::carry(move || {
            let mut t = core.tx();
            let Some(item) = t.db().item(&item_id)? else {
                return Ok(BranchDeliveryGuard::NotApplicable);
            };
            t.branch_delivery_guard(&item)
        }))
        .await
        .map_err(|e| CoreError::Msg(format!("branch delivery guard task: {e}")))?
    }
}

impl Tx<'_> {
    pub(crate) fn branch_delivery_guard(&mut self, item: &Item) -> Result<BranchDeliveryGuard> {
        self.branch_delivery_guard_with_seen(item, None)
    }

    pub(crate) fn branch_delivery_guard_with_seen(
        &mut self,
        item: &Item,
        seen: Option<&Seen>,
    ) -> Result<BranchDeliveryGuard> {
        let Some(pid) = item.project_id.as_deref() else {
            return Ok(BranchDeliveryGuard::NotApplicable);
        };
        let Some(proj) = self.db().project(Some(pid))? else {
            return Ok(BranchDeliveryGuard::NotApplicable);
        };
        if proj.kind != "git" {
            return Ok(BranchDeliveryGuard::NotApplicable);
        }
        let Some(branch) = item
            .branch
            .as_deref()
            .map(str::trim)
            .filter(|b| !b.is_empty())
        else {
            return Ok(BranchDeliveryGuard::NotApplicable);
        };
        // Isolated unit tests without a wired NodeGit follow `node_git.rs` (`git_before` no-op);
        // whenever `NodeGit` is wired (all production Hubs and git-wired tests), verification fails closed.
        if self.c.node_git().is_none() {
            return Ok(BranchDeliveryGuard::NotApplicable);
        }

        let facts = match self.branch_unpushed_seen(item, seen) {
            None => {
                return Ok(BranchDeliveryGuard::VerificationUnavailable {
                    branch: branch.to_string(),
                    reason: "git branch facts unavailable".to_string(),
                });
            }
            Some(Err(err)) => {
                return Ok(BranchDeliveryGuard::VerificationUnavailable {
                    branch: branch.to_string(),
                    reason: err,
                });
            }
            Some(Ok(facts)) => facts,
        };

        if !facts.branch_exists
            || !facts.has_remotes
            || facts.unpushed_commits == 0
            || facts.landed_on_default
        {
            return Ok(BranchDeliveryGuard::Clear);
        }

        let summary = UnpushedBranchSummary::from_facts(branch, &facts);
        let head_sha = summary.head_sha.clone();
        let prs = self.prs_for_item_branch(item, &proj.id, branch)?;

        if !head_sha.is_empty()
            && prs.iter().any(|pr| {
                matches!(pr.state.as_str(), "open" | "merged")
                    && sha_matches(&pr.head_sha, &head_sha)
            })
        {
            return Ok(BranchDeliveryGuard::Clear);
        }
        if let Some(open_pr) = prs.iter().find(|pr| pr.state == "open") {
            return Ok(BranchDeliveryGuard::UnpushedAheadOfPr {
                summary,
                pr_number: open_pr.number,
                pr_url: open_pr.url.clone(),
                pr_state: open_pr.state.clone(),
            });
        }

        Ok(BranchDeliveryGuard::UnpushedWithoutPr(summary))
    }

    pub(crate) fn project_target_branch(&self, ws: &str, project_id: &str) -> Option<String> {
        if let Ok(Some(proj)) = self.db().project(Some(project_id))
            && proj.workspace_id == ws
            && let Some(raw) = proj.default_branch.as_deref()
        {
            let trimmed = raw.trim();
            if steve_types::validate_git_branch_name(trimmed).is_ok() {
                return Some(trimmed.to_string());
            }
        }
        self.db()
            .store()
            .read::<_, steve_store::StoreError>(|r| {
                Ok(steve_store::github::repo_of_project(r, ws, project_id)?
                    .map(|repo| repo.default_branch.trim().to_string())
                    .filter(|b| steve_types::validate_git_branch_name(b).is_ok()))
            })
            .ok()
            .flatten()
    }

    pub(crate) fn prs_for_item_branch(
        &self,
        item: &Item,
        project_id: &str,
        branch: &str,
    ) -> Result<Vec<PrRow>> {
        Ok(self.db().store().read::<_, steve_store::StoreError>(|r| {
            let repo_id = steve_store::github::repo_of_project(r, &item.workspace_id, project_id)?
                .map(|repo| repo.id);
            let prs = steve_store::github::prs_for_branch(
                r,
                &item.workspace_id,
                repo_id.as_deref(),
                branch,
            )?;
            if repo_id.is_some() {
                Ok(prs)
            } else {
                Ok(prs
                    .into_iter()
                    .filter(|pr| pr.item_id.as_deref() == Some(item.id.as_str()))
                    .collect())
            }
        })?)
    }

    pub(crate) fn has_open_gh_pr_open_decision(&self, item: &Item) -> Result<bool> {
        Ok(self
            .db()
            .decisions_open(&item.workspace_id)?
            .into_iter()
            .any(|d| {
                d.status == DecisionStatus::Open
                    && d.item_id.as_deref() == Some(item.id.as_str())
                    && d.subject_type == "gh_pr_open"
            }))
    }

    pub(crate) fn has_open_unpushed_commits_decision(&self, item: &Item) -> Result<bool> {
        Ok(self
            .db()
            .decisions_open(&item.workspace_id)?
            .into_iter()
            .any(|d| {
                d.status == DecisionStatus::Open
                    && d.item_id.as_deref() == Some(item.id.as_str())
                    && d.subject_type == UNPUSHED_COMMITS
            }))
    }

    /// Returns the non-empty discard reason if the owner resolved an `unpushed_commits` card with
    /// `"discard"` for the exact `head_sha`.
    pub(crate) fn waived_unpushed_reason(
        &self,
        item_id: &str,
        head_sha: &str,
    ) -> Result<Option<String>> {
        if head_sha.is_empty() {
            return Ok(None);
        }
        let decisions = self.db().decisions_of_item(item_id)?;
        for d in decisions.into_iter().rev() {
            if d.status != DecisionStatus::Resolved || d.subject_type != UNPUSHED_COMMITS {
                continue;
            }
            let choice = d
                .result
                .get("choice")
                .or_else(|| d.result.get("answer"))
                .and_then(Value::as_str);
            let recorded_sha = d.result.get("head_sha").and_then(Value::as_str);
            let text = d
                .result
                .get("text")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|t| !t.is_empty());
            if choice == Some(UnpushedCommitsChoice::Discard.as_str())
                && recorded_sha.is_some_and(|s| sha_matches(s, head_sha))
                && let Some(reason) = text
            {
                return Ok(Some(reason.to_string()));
            }
        }
        Ok(None)
    }

    pub(crate) fn open_unpushed_commits_decision(
        &self,
        item: &Item,
        session_id: Option<&str>,
        requested_by: &str,
        summary_text: &str,
        guard: &BranchDeliveryGuard,
    ) -> Result<Decision> {
        let Some(summary) = guard.summary() else {
            return Err(CoreError::Msg(
                "unpushed_commits decision requires branch summary".into(),
            ));
        };
        let draft = format_unpushed_card_draft(summary, summary_text, guard.pr_info());
        self.db().decision_create(NewDecision {
            workspace_id: item.workspace_id.clone(),
            kind: "ask".into(),
            subject_type: UNPUSHED_COMMITS.into(),
            subject_id: item.id.clone(),
            item_id: Some(item.id.clone()),
            session_id: session_id.map(str::to_string),
            question: String::new(),
            question_template: Some(DecisionPrompt::UnpushedCommits {
                branch: summary.branch.clone(),
                head_sha: summary.head_sha.clone(),
                unpushed_commits: summary.unpushed_commits,
                files_changed: summary.files_changed,
                insertions: summary.insertions,
                deletions: summary.deletions,
            }),
            draft: Some(draft),
            options: Some(
                UnpushedCommitsChoice::OPTIONS
                    .iter()
                    .map(|o| (*o).to_string())
                    .collect(),
            ),
            requested_by: requested_by.to_string(),
            source: None,
            wait: None,
            card: None,
        })
    }
}

/// Returns whether two commit SHA strings refer to the same commit (exact match or matching prefix >= 7 hex chars).
pub(crate) fn sha_matches(a: &str, b: &str) -> bool {
    let (a, b) = (a.trim(), b.trim());
    if a.is_empty() || b.is_empty() {
        return false;
    }
    if a == b {
        return true;
    }
    let min_len = a.len().min(b.len());
    min_len >= SHORT_SHA_LEN && (a.starts_with(b) || b.starts_with(a))
}

pub(crate) fn short_sha(sha: &str) -> &str {
    let end = sha
        .char_indices()
        .nth(SHORT_SHA_LEN)
        .map(|(i, _)| i)
        .unwrap_or(sha.len());
    &sha[..end]
}

pub(crate) fn format_unpushed_card_draft(
    summary: &UnpushedBranchSummary,
    delivery_summary: &str,
    existing_pr: Option<(i64, &str)>,
) -> String {
    let mut lines = Vec::new();
    let head = if summary.head_sha.is_empty() {
        "(unknown)".to_string()
    } else {
        short_sha(&summary.head_sha).to_string()
    };
    lines.push(format!("分支：{}（{}）", summary.branch, head));
    if let Some((num, url)) = existing_pr {
        lines.push(format!(
            "关联 PR：#{num}（{url}，本地还有 {} 个新提交未推送到 PR）",
            summary.unpushed_commits
        ));
    } else {
        lines.push(format!(
            "未推送提交数：{}（不在任何远程分支上，且无对应 PR）",
            summary.unpushed_commits
        ));
    }
    if summary.files_changed > 0 || summary.insertions > 0 || summary.deletions > 0 {
        lines.push(format!(
            "改动统计：{} 个文件，+{} / -{} 行",
            summary.files_changed, summary.insertions, summary.deletions
        ));
    }
    if !summary.commits.is_empty() {
        lines.push("提交列表：".to_string());
        for c in summary.commits.iter().take(CARD_COMMITS_PREVIEW_LIMIT) {
            let abbr = c.abbrev.as_deref().unwrap_or_else(|| short_sha(&c.sha));
            lines.push(format!("- {abbr} {}", c.subject));
        }
        if summary.unpushed_commits as usize > summary.commits.len() {
            lines.push(format!(
                "- ……另有 {} 个提交",
                summary.unpushed_commits as usize - summary.commits.len()
            ));
        }
    }
    if !summary.changed_files.is_empty() {
        lines.push("主要改动文件：".to_string());
        for path in summary.changed_files.iter().take(CARD_FILES_PREVIEW_LIMIT) {
            lines.push(format!("- {path}"));
        }
        if summary.files_changed as usize
            > CARD_FILES_PREVIEW_LIMIT.min(summary.changed_files.len())
        {
            let shown = CARD_FILES_PREVIEW_LIMIT.min(summary.changed_files.len());
            if summary.files_changed as usize > shown {
                lines.push(format!("- ……共 {} 个文件", summary.files_changed));
            }
        }
    }
    let trimmed = delivery_summary.trim();
    if !trimmed.is_empty() {
        lines.push(String::new());
        lines.push("交付摘要：".to_string());
        lines.push(trimmed.to_string());
    }
    lines.join("\n")
}

pub(crate) fn format_manual_accept_warning(
    guard: &BranchDeliveryGuard,
    has_open_pr_card: bool,
) -> Option<String> {
    match guard {
        BranchDeliveryGuard::NotApplicable | BranchDeliveryGuard::Clear => None,
        BranchDeliveryGuard::UnpushedWithoutPr(s) => {
            let pr_note = if has_open_pr_card {
                "；已有待审批的开 PR 卡片"
            } else {
                ""
            };
            Some(format!(
                "\n\n[未推送代码提醒] 分支 `{}`（{}）仍有 {} 个未推送提交且无对应 PR（改动 {} 个文件，+{} / -{}）{}。",
                s.branch,
                short_sha(&s.head_sha),
                s.unpushed_commits,
                s.files_changed,
                s.insertions,
                s.deletions,
                pr_note
            ))
        }
        BranchDeliveryGuard::UnpushedAheadOfPr {
            summary: s,
            pr_number,
            ..
        } => {
            let pr_note = if has_open_pr_card {
                "（已有待审批的开 PR 卡片）"
            } else {
                ""
            };
            Some(format!(
                "\n\n[未推送代码提醒] 分支 `{}`（{}）在 PR #{} 之后仍有 {} 个本地新提交未推送（改动 {} 个文件，+{} / -{}）{}。",
                s.branch,
                short_sha(&s.head_sha),
                pr_number,
                s.unpushed_commits,
                s.files_changed,
                s.insertions,
                s.deletions,
                pr_note
            ))
        }
        BranchDeliveryGuard::VerificationUnavailable { branch, reason } => Some(format!(
            "\n\n[代码提交校验提示] 无法验证分支 `{}` 的远程推送/PR 状态（{}），请确认后再验收。",
            branch, reason
        )),
    }
}

pub(crate) fn extract_unpushed_binding(
    d: &Decision,
    fallback_branch: Option<&str>,
) -> (String, String) {
    if let Some(DecisionPrompt::UnpushedCommits {
        branch, head_sha, ..
    }) = &d.question_template
    {
        return (branch.clone(), head_sha.clone());
    }
    (
        fallback_branch.unwrap_or_default().to_string(),
        String::new(),
    )
}

pub(crate) fn resolved_payload(
    choice: UnpushedCommitsChoice,
    text: &str,
    branch: &str,
    head_sha: &str,
) -> Value {
    json!({
        "choice": choice.as_str(),
        "answer": choice.as_str(),
        "text": text,
        "branch": branch,
        "head_sha": head_sha,
    })
}
