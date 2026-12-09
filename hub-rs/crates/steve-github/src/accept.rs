//! Explicit GitHub approvals and their durable effects.
//! The runner performs writes after commit and reconciles uncertain results before retrying.

use steve_store::W;

use std::sync::{Arc, OnceLock, Weak};

use serde_json::{Value, json};
use steve_modules::decisions::{DecisionCx, DecisionHandler, DecisionOutcome, choice_result};
use steve_modules::{ApiError, ApiResult, Registry};
use steve_store::base::DecisionKind;
use steve_store::{Decision, NewDecision};

use crate::api::GhError;
use crate::effects::{self, Fail, Ran};
use crate::push;
use crate::repos::Settings;
use crate::sync::Effects;
use crate::{GitHub, Inner};
use steve_store::base::ObjRef;
use steve_store::base::links::NewLink;
use steve_store::github::{IssueRow, PrRow, RepoRow};

/// `subject_type` of “open a PR from this item's branch” (subject = the item).
pub const PR_OPEN: &str = "gh_pr_open";
/// `subject_type` of “open a GitHub issue in this item's linked repo” (subject = the item).
pub const ISSUE_OPEN: &str = "gh_issue_open";
/// `subject_type` of “merge this PR” (subject = the `ghp_…`).
pub const PR_MERGE: &str = "gh_pr_merge";
pub const OPTIONS: [&str; 2] = ["yes", "no"];
/// The message to an agent's session after you said no to its PR, verbatim.
pub const PR_DENIED: &str =
    "用户没有批准开 PR。不要自己推送分支或开 PR；需要的话用 steve_ask 问用户。";
/// The message to an agent's session after you said no to opening an issue, verbatim.
pub const ISSUE_DENIED: &str = "用户没有批准开 Issue。不要通过 shell 自己开 Issue；需要的话用 steve_ask 问用户，或先复用已有 Issue。";

/// Typed failure returned by [`GitHub::preauthorized_push_and_open`] indicating whether the remote
/// branch push already completed and left its partial trace + metric.
#[derive(Debug)]
pub(crate) struct PreauthPushErr {
    pub(crate) fail: Fail,
    pub(crate) pushed_and_traced: bool,
}

impl From<Fail> for PreauthPushErr {
    fn from(fail: Fail) -> Self {
        Self {
            fail,
            pushed_and_traced: false,
        }
    }
}

impl From<String> for PreauthPushErr {
    fn from(message: String) -> Self {
        Self::from(Fail::definite(message))
    }
}

/// The [`GitHub`] service for things registered before it exists (decision handlers and item
/// hooks go into the [`Registry`], which `Modules` needs, which the connections need, which
/// [`GitHub::new`] needs). Holds it weakly.
#[derive(Clone, Default)]
pub struct Slot(Arc<OnceLock<Weak<Inner>>>);

impl Slot {
    /// Binds the service, once.
    pub fn bind(&self, gh: &GitHub) {
        if self.0.set(Arc::downgrade(&gh.0)).is_err() {
            tracing::warn!("github slot already bound");
        }
    }

    pub fn get(&self) -> Option<GitHub> {
        self.0.get().and_then(Weak::upgrade).map(GitHub)
    }

    pub(crate) fn need(&self) -> ApiResult<GitHub> {
        self.get()
            .ok_or_else(|| ApiError::Internal("GitHub 模块还没有准备好".into()))
    }
}

pub fn register(r: &mut Registry) -> Slot {
    let slot = Slot::default();
    r.decision(PR_OPEN, Box::new(PrOpenDecisions(slot.clone())));
    r.decision(ISSUE_OPEN, Box::new(IssueOpenDecisions(slot.clone())));
    r.decision(PR_MERGE, Box::new(PrMergeDecisions(slot.clone())));
    r.decision(
        steve_types::GH_CI_RERUN,
        Box::new(CiRerunDecisions(slot.clone())),
    );
    r.decision(
        steve_store::github::COMMENT_SUBJECT_TYPE,
        Box::new(crate::comment::CommentDecisions(slot.clone())),
    );
    r.item_panel(Box::new(crate::panel::GhPanels(slot.clone())));
    r.prompt_context(Box::new(crate::prompt::GhPromptContext));
    crate::config::register(r, slot.clone());
    crate::proposals::register(r, slot.clone());
    slot
}

/// Bounded `error_kind` labels for `steve_github_pr_open_errors_total`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum OpenPrErrorKind {
    InvalidBase,
    UnknownBase,
    RemoteCheckFailed,
    SnapshotInvalid,
    PushFailed,
    ApiError,
}

impl OpenPrErrorKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::InvalidBase => "invalid_base",
            Self::UnknownBase => "unknown_base",
            Self::RemoteCheckFailed => "remote_check_failed",
            Self::SnapshotInvalid => "snapshot_invalid",
            Self::PushFailed => "push_failed",
            Self::ApiError => "api_error",
        }
    }
}

pub(crate) fn record_pr_open(base_source: steve_types::PullRequestBaseSource) {
    metrics::counter!("steve_github_pr_open_total", "base_source" => base_source.as_str())
        .increment(1);
}

pub(crate) fn record_pr_open_error(kind: OpenPrErrorKind) {
    metrics::counter!("steve_github_pr_open_errors_total", "error_kind" => kind.as_str())
        .increment(1);
}

/// Percent-encode a GitHub branch path as a single path segment (`/` -> `%2F`) so slash-namespaced
/// branches or reserved bytes never collide with GitHub REST sub-routes (e.g., `main/protection`).
pub(crate) fn encode_branch_path(branch: &str) -> String {
    encode_uri_component(branch)
}

/// Percent-encode an arbitrary query component (including `'/'`).
pub(crate) fn encode_query_component(raw: &str) -> String {
    encode_uri_component(raw)
}

fn encode_uri_component(s: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(s.len());
    for &b in s.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push('%');
            out.push(HEX[(b >> 4) as usize] as char);
            out.push(HEX[(b & 0x0f) as usize] as char);
        }
    }
    out
}

/// Outcome of verifying a target branch exists on GitHub (`GET /repos/{owner}/{repo}/branches/{branch}`).
#[derive(Debug)]
pub(crate) enum CheckRemoteBranchError {
    NotFound,
    Api(GhError),
}

pub(crate) async fn check_remote_branch_exists(
    conn: &crate::api::GhConn,
    full_name: &str,
    branch: &str,
) -> Result<(), CheckRemoteBranchError> {
    let encoded = encode_branch_path(branch);
    match conn
        .get(&format!("/repos/{full_name}/branches/{encoded}"))
        .await
    {
        Ok(_) => Ok(()),
        Err(GhError::Status { status: 404, .. }) => Err(CheckRemoteBranchError::NotFound),
        Err(err) => Err(CheckRemoteBranchError::Api(err)),
    }
}

/// What a card about a write through a PAT connection adds: it goes out as your own account.
pub fn pat_note(login: &str) -> String {
    if login.is_empty() {
        "（以你的 GitHub 账号发出）".into()
    } else {
        format!("（以你的 GitHub 账号 {login} 发出）")
    }
}

/// Title and body from the decision: your edited text (first line = title), else the draft.
fn title_body(d: &Decision) -> (String, String) {
    let text = d.result["text"]
        .as_str()
        .filter(|t| !t.trim().is_empty())
        .unwrap_or(&d.draft);
    let mut lines = text.trim().splitn(2, '\n');
    let title: String = lines
        .next()
        .unwrap_or("")
        .trim()
        .chars()
        .take(256)
        .collect();
    let body = lines.next().unwrap_or("").trim().to_string();
    (title, body)
}

/// Verifies that the currently resolved repository still matches the approval card snapshot and
/// carries a valid target base branch from the typed decision template.
fn verify_pr_approval_snapshot(
    d: &Decision,
    r: &RepoRow,
) -> Result<(String, steve_types::PullRequestBaseSource, bool), Fail> {
    let Some(steve_types::DecisionPrompt::OpenGithubPullRequest {
        repo: approved_repo,
        base,
        base_source,
        draft,
        ..
    }) = &d.question_template
    else {
        record_pr_open_error(OpenPrErrorKind::SnapshotInvalid);
        return Err(Fail::definite(
            "PR 审批记录缺少目标仓库或目标分支快照，请重新发起审批",
        ));
    };
    if !r.full_name.eq_ignore_ascii_case(approved_repo) {
        record_pr_open_error(OpenPrErrorKind::SnapshotInvalid);
        return Err(Fail::definite(format!(
            "项目关联仓库已从 {approved_repo} 变更为 {}，原审批不再适用，请重新发起审批",
            r.full_name
        )));
    }
    if let Err(err) = steve_types::validate_git_branch_name(base) {
        record_pr_open_error(OpenPrErrorKind::InvalidBase);
        return Err(Fail::definite(format!(
            "审批记录中的目标分支 {base:?} 无效（{err}），请重新发起审批"
        )));
    }
    Ok((base.clone(), *base_source, *draft))
}

/// Verifies that the currently resolved repository still matches the approval card snapshot:
/// refuses missing snapshots, repository rebinding, and private→public visibility escalation.
fn verify_issue_approval_snapshot(d: &Decision, r: &RepoRow) -> Result<(bool, Vec<String>), Fail> {
    let Some(steve_types::DecisionPrompt::OpenGithubIssue {
        repo: approved_repo,
        public_repo: approved_public_repo,
        labels,
        ..
    }) = &d.question_template
    else {
        return Err(Fail::definite(
            "Issue 审批记录缺少目标仓库快照，请重新发起审批",
        ));
    };
    if !r.full_name.eq_ignore_ascii_case(approved_repo) {
        return Err(Fail::definite(format!(
            "项目关联仓库已从 {approved_repo} 变更为 {}，原审批不再适用，请重新发起审批",
            r.full_name
        )));
    }
    if !r.private && !*approved_public_repo {
        return Err(Fail::definite(format!(
            "仓库 {} 在等待审批期间已变为公开仓库，原私有仓库审批不再适用，请重新确认后再发起",
            r.full_name
        )));
    }
    Ok((*approved_public_repo, labels.clone()))
}

impl GitHub {
    fn timeline(&self, item: &str, text: &str) {
        let now = self.now();
        let r = self.store().write(|tx| {
            steve_store::item_repo::add_timeline(tx, item, text, now)?;
            let ws = steve_store::item_repo::item_workspace(tx, item)?
                .ok_or_else(|| ApiError::not_found("事项"))?;
            tx.emit(steve_types::DomainEvent::from(
                steve_types::WorkEvent::Item {
                    ws: ws.into(),
                    id: {
                        let value: String = item.into();
                        steve_types::ItemId::from(value)
                    },
                },
            ));
            Ok::<_, ApiError>(())
        });
        if let Err(e) = r {
            tracing::warn!(item = %item, error = %e, "github timeline line not written");
        }
    }

    pub(crate) async fn open_pr(
        &self,
        d: &Decision,
        e: &steve_store::github::EffectRow,
        reconcile: bool,
    ) -> Ran {
        let ws = d.workspace_id.clone();
        let Some(item_id) = d.item_id.clone() else {
            return Ran::Failed("决定没有事项".into());
        };
        let session = d.session_id.as_deref();
        if d.result["choice"] != "yes" {
            self.tell_session(&ws, Some(&item_id), session, PR_DENIED)
                .await;
            return Ran::Done(json!({}));
        }
        match self.push_and_open(d, &item_id, e, reconcile).await {
            Ok(pr) => {
                let kind = if pr.draft { "草稿 PR" } else { "PR" };
                let text = format!(
                    "用户批准了开 PR。分支已推送，{kind} #{} 已开：{}",
                    pr.number, pr.url
                );
                self.tell_session(&ws, Some(&item_id), session, &text).await;
                Ran::Done(effects::pr_result(pr.number))
            }
            Err(f) => {
                if let Some(r) = f.ran() {
                    return r;
                }
                let text = format!("开 PR 失败：{f}");
                tracing::warn!(item = %item_id, "{text}");
                self.timeline(&item_id, &text);
                self.tell_session(&ws, Some(&item_id), session, &text).await;
                Ran::Failed(f.message)
            }
        }
    }

    /// After a `gh_issue_open` answer: creates the issue on `yes` (reconciling uncertain writes
    /// before sending again) or notifies the session on `no`.
    pub(crate) async fn open_issue(
        &self,
        d: &Decision,
        _e: &steve_store::github::EffectRow,
        reconcile: bool,
    ) -> Ran {
        let ws = d.workspace_id.clone();
        let Some(item_id) = d.item_id.clone() else {
            return Ran::Failed("决定没有事项".into());
        };
        let session = d.session_id.as_deref();
        if d.result["choice"] != "yes" {
            self.tell_session(&ws, Some(&item_id), session, ISSUE_DENIED)
                .await;
            return Ran::Done(json!({}));
        }
        match self.create_and_sync_issue(d, &item_id, reconcile).await {
            Ok((repo_id, issue)) => {
                let text = format!(
                    "用户批准了开 Issue。Issue #{} 已创建：{}。提交 PR 时可在正文中引用 Closes #{}。",
                    issue.number, issue.url, issue.number
                );
                self.timeline(
                    &item_id,
                    &format!("已开 Issue #{}：{}", issue.number, issue.url),
                );
                self.tell_session(&ws, Some(&item_id), session, &text).await;
                Ran::Done(effects::issue_result(&repo_id, issue.number))
            }
            Err(f) => {
                if let Some(r) = f.ran() {
                    return r;
                }
                let text = format!("开 Issue 失败：{f}");
                tracing::warn!(item = %item_id, "{text}");
                self.timeline(&item_id, &text);
                self.tell_session(&ws, Some(&item_id), session, &text).await;
                Ran::Failed(f.message)
            }
        }
    }

    async fn create_and_sync_issue(
        &self,
        d: &Decision,
        item_id: &str,
        reconcile: bool,
    ) -> Result<(String, IssueRow), Fail> {
        let ws = d.workspace_id.clone();
        let item = self
            .store()
            .items()
            .get(item_id)
            .map_err(|e| e.to_string())?
            .filter(|i| i.workspace_id == ws)
            .ok_or_else(|| Fail::definite("事项不在了"))?;
        let project = item
            .project_id
            .clone()
            .ok_or_else(|| Fail::definite("事项不属于项目"))?;
        let actor = d.resolved_by.as_deref().unwrap_or(&d.requested_by);
        let r = match self.resolve_project_repo(&ws, actor, &project).await {
            Ok(crate::resolve::ProjectRepoResolution::Direct(r)) => r,
            Ok(crate::resolve::ProjectRepoResolution::Unlinked(
                crate::resolve::UnlinkedReason::RepoDisabled {
                    full_name, repo_id, ..
                },
            )) => {
                return Err(Fail::definite(format!(
                    "项目关联的仓库 {full_name} 已停用，请在 #/settings/connections/github/{repo_id} 重新启用"
                )));
            }
            Ok(crate::resolve::ProjectRepoResolution::Unlinked(
                crate::resolve::UnlinkedReason::RepoConnectionRevoked { full_name, .. },
            )) => {
                return Err(Fail::definite(format!(
                    "项目关联的仓库 {full_name} 所属 GitHub 连接已吊销，请在 #/settings/connections/github 重新连接"
                )));
            }
            Ok(crate::resolve::ProjectRepoResolution::Unlinked(
                crate::resolve::UnlinkedReason::RepoSuggested {
                    full_name, repo_id, ..
                },
            )) => {
                return Err(Fail::definite(format!(
                    "项目未绑定仓库 {full_name}（不会自动重新绑定），请在 #/settings/connections/github/{repo_id} 确认绑定后再试"
                )));
            }
            Ok(crate::resolve::ProjectRepoResolution::Unlinked(reason)) => {
                return Err(Fail::definite(format!(
                    "项目没有关联可用的仓库（{}）：{}",
                    reason.code(),
                    reason.message()
                )));
            }
            Err(err) => {
                tracing::error!(
                    error = ?err,
                    item = %item_id,
                    project = %project,
                    "github repo resolution failed"
                );
                return Err(Fail::unknown("无法读取项目的 GitHub 仓库绑定，稍后重试"));
            }
        };
        let (approved_public_repo, labels) = verify_issue_approval_snapshot(d, &r)?;
        // Public-repo boundary defense-in-depth: never create an issue on a public repository
        // unless the approver holds Hub administrator authority.
        if !r.private {
            let approver = d.resolved_by.as_deref().unwrap_or("");
            let is_owner = self
                .store()
                .read(|c| {
                    steve_store::UserRows(c)
                        .is_hub_admin(approver)
                        .map_err(ApiError::from)
                })
                .map_err(|e| Fail::unknown(e.to_string()))?;
            if !is_owner {
                return Err(Fail::definite(
                    "只有工作空间所有者可以批准向公开仓库创建 Issue",
                ));
            }
        }
        let (title, body) = title_body(d);
        if title.trim().is_empty() {
            return Err(Fail::definite("Issue 标题不能为空"));
        }
        let conn = self.effect_conn(&ws, &r.connection_id)?;
        let resp = if reconcile {
            self.find_opened_issue(&conn, &r, &title, &body).await?
        } else {
            // Re-check live visibility on GitHub before publishing under a private-repo approval
            // so a visibility flip on GitHub cannot bypass the public-repo disclosure boundary.
            if !approved_public_repo {
                let live = conn
                    .get_if_changed(&format!("/repos/{}", r.full_name), None)
                    .await?;
                if live.body["private"].as_bool() != Some(true) {
                    return Err(Fail::definite(format!(
                        "仓库 {} 在等待审批期间已变为公开仓库，原私有仓库审批不再适用，请重新确认后再发起",
                        r.full_name
                    )));
                }
            }
            self.mark_issue_write(d)?;
            let mut payload = json!({ "title": title, "body": body });
            if !labels.is_empty() {
                payload["labels"] = json!(labels);
            }
            let opened = conn
                .post(&format!("/repos/{}/issues", r.full_name), &payload)
                .await?;
            if opened["number"].as_i64().is_none() {
                return Err(Fail::unknown("GitHub 的回答里没有 Issue 编号"));
            }
            opened
        };
        let now = self.now();
        let issue = self
            .store()
            .write(|tx| {
                let mut fx = Effects::default();
                let issue = self
                    .sync_issue_for_item(tx, &r, &resp, item_id, now, &mut fx)?
                    .ok_or_else(|| ApiError::Internal("GitHub 没有给出 Issue 编号".into()))?;
                steve_store::base::links::Links(tx).add(
                    &ws,
                    &NewLink::new(
                        ObjRef::new("item", item_id),
                        "from",
                        ObjRef::new(crate::issues::ISSUE, &issue.id),
                        crate::issues::LINK_SOURCE,
                    ),
                )?;
                tx.audit(
                    &ws,
                    actor,
                    "github.issue_open",
                    &issue.id,
                    &json!({
                        "item": item_id,
                        "repo": r.full_name,
                        "number": issue.number,
                        "private": r.private,
                    }),
                )?;
                crate::after::emit(tx, &r.workspace_id, &r.connection_id, &mut fx)?;
                Ok::<_, ApiError>(issue)
            })
            .map_err(|e| Fail::unknown(e.to_string()))?;
        tracing::info!(
            repo = %r.full_name,
            number = issue.number,
            item = %item_id,
            private = r.private,
            "github issue opened"
        );
        Ok((r.id, issue))
    }

    /// Reconciles an uncertain `POST /repos/{o}/{r}/issues` write by searching recent issues
    /// (newest first, capped at 5 pages / 500 items without comparing clocks) for an unclaimed
    /// issue with the exact approved title and body. Never creates a duplicate if ambiguous.
    async fn find_opened_issue(
        &self,
        conn: &crate::api::GhConn,
        r: &RepoRow,
        title: &str,
        body: &str,
    ) -> Result<Value, Fail> {
        const RECONCILE_ISSUE_MAX_PAGES: usize = 5;
        let all = conn
            .get_pages(
                &format!(
                    "/repos/{}/issues?state=all&sort=created&direction=desc&per_page=100",
                    r.full_name
                ),
                None,
                RECONCILE_ISSUE_MAX_PAGES,
            )
            .await?;
        let mut found = Vec::new();
        for issue in all.into_iter().filter(|v| {
            v["pull_request"].is_null()
                && v["title"].as_str() == Some(title)
                && v["body"].as_str().unwrap_or("") == body
        }) {
            let Some(number) = issue["number"].as_i64() else {
                continue;
            };
            let claimed = self
                .store()
                .read(|db| {
                    steve_store::github::issue_claimed(db, &r.id, number).map_err(ApiError::from)
                })
                .map_err(|e| Fail::unknown(e.to_string()))?;
            if !claimed {
                found.push(issue);
            }
        }
        match found.len() {
            1 => Ok(found.remove(0)),
            0 => Err(Fail::stuck(
                "GitHub 上没有找到这个 Issue：可能没创建成功，也可能被删掉了；不会自动重发",
            )),
            n => Err(Fail::stuck(format!(
                "GitHub 上有 {n} 个标题和正文相同的 Issue，不知道哪个是这次开的"
            ))),
        }
    }

    /// Pushes the item's branch and opens the PR. The commit is the branch's when the first run starts, written down
    /// before anything is sent ([`GitHub::effect_intent`]): a later run pushes that one or
    /// nothing (a branch that moved is a refusal), and first looks for a PR GitHub has from it
    /// ([`GitHub::find_opened_pull_request`]).
    async fn push_and_open(
        &self,
        d: &Decision,
        item_id: &str,
        e: &steve_store::github::EffectRow,
        reconcile: bool,
    ) -> Result<PrRow, Fail> {
        let ws = d.workspace_id.clone();
        let item = self
            .store()
            .items()
            .get(item_id)
            .map_err(|e| e.to_string())?
            .filter(|i| i.workspace_id == ws)
            .ok_or("事项不在了".to_string())?;
        let branch = item
            .branch
            .clone()
            .filter(|b| !b.is_empty())
            .ok_or("事项没有分支".to_string())?;
        let project = item
            .project_id
            .clone()
            .ok_or("事项不属于项目".to_string())?;
        let actor = d.resolved_by.as_deref().unwrap_or(&d.requested_by);
        let r = match self.resolve_project_repo(&ws, actor, &project).await {
            Ok(crate::resolve::ProjectRepoResolution::Direct(r)) => r,
            Ok(crate::resolve::ProjectRepoResolution::Unlinked(
                crate::resolve::UnlinkedReason::RepoDisabled {
                    full_name, repo_id, ..
                },
            )) => {
                return Err(format!(
                    "项目关联的仓库 {full_name} 已停用，请在 #/settings/connections/github/{repo_id} 重新启用"
                )
                .into());
            }
            Ok(crate::resolve::ProjectRepoResolution::Unlinked(
                crate::resolve::UnlinkedReason::RepoConnectionRevoked { full_name, .. },
            )) => {
                return Err(format!(
                    "项目关联的仓库 {full_name} 所属 GitHub 连接已吊销，请在 #/settings/connections/github 重新连接"
                )
                .into());
            }
            Ok(crate::resolve::ProjectRepoResolution::Unlinked(
                crate::resolve::UnlinkedReason::RepoSuggested {
                    full_name, repo_id, ..
                },
            )) => {
                return Err(format!(
                    "项目未绑定仓库 {full_name}（不会自动重新绑定），请在 #/settings/connections/github/{repo_id} 确认绑定后再试"
                )
                .into());
            }
            Ok(crate::resolve::ProjectRepoResolution::Unlinked(reason)) => {
                return Err(format!(
                    "项目没有关联可用的仓库（{}）：{}",
                    reason.code(),
                    reason.message()
                )
                .into());
            }
            Err(err) => {
                tracing::error!(
                    error = ?err,
                    item = %item_id,
                    project = %project,
                    "github repo resolution failed"
                );
                return Err(Fail::unknown("无法读取项目的 GitHub 仓库绑定，稍后重试"));
            }
        };
        let (base, base_source, draft) = verify_pr_approval_snapshot(d, &r)?;
        let nodes = self.git_nodes().ok_or_else(|| {
            record_pr_open_error(OpenPrErrorKind::PushFailed);
            push::PushError::NoNodeAvailable(steve_i18n::t!("github.push.no_git_nodes")).to_string()
        })?;
        let conn = self.effect_conn(&ws, &r.connection_id)?;
        let sha = match e.result["sha"].as_str() {
            Some(s) => s.to_string(),
            None => {
                let head = nodes
                    .head_of(item_id, &branch)
                    .await
                    .ok_or_else(|| {
                        record_pr_open_error(OpenPrErrorKind::PushFailed);
                        push::PushError::NoNodeAvailable(steve_i18n::t!("github.push.no_node_head"))
                    })
                    .and_then(|h| {
                        h.inspect_err(|_| record_pr_open_error(OpenPrErrorKind::PushFailed))
                    })
                    .map_err(|e| e.to_string())?;
                self.effect_intent(&d.id, &json!({"sha": head, "branch": branch}))?;
                head
            }
        };
        let existing = if reconcile {
            self.find_opened_pull_request(&conn, &r, &branch, &base, &sha)
                .await?
        } else {
            None
        };
        let resp = match existing {
            Some(pr) => pr,
            None => {
                match check_remote_branch_exists(&conn, &r.full_name, &base).await {
                    Ok(()) => {}
                    Err(CheckRemoteBranchError::NotFound) => {
                        record_pr_open_error(OpenPrErrorKind::UnknownBase);
                        return Err(Fail::definite(format!(
                            "GitHub 仓库 {} 中不存在目标分支 {base}，已取消推送，请检查分支名称或项目集成分支设置后重试",
                            r.full_name
                        )));
                    }
                    Err(CheckRemoteBranchError::Api(err)) => {
                        record_pr_open_error(OpenPrErrorKind::RemoteCheckFailed);
                        return Err(err.into());
                    }
                }
                let token = conn.cx().access_token().await.map_err(|e| e.to_string())?;
                let (full, git_base, b, want) = (
                    r.full_name.clone(),
                    self.env().git_base.clone(),
                    branch.clone(),
                    sha.clone(),
                );
                self.mark_pull_write(d, false)?;
                if !push::branch_ok(&b) {
                    record_pr_open_error(OpenPrErrorKind::PushFailed);
                    return Err(push::PushError::BadBranch(b).to_string().into());
                }
                push::check_git_base(&git_base).map_err(|e| {
                    record_pr_open_error(OpenPrErrorKind::PushFailed);
                    e.to_string()
                })?;
                let url = format!("{}/{full}.git", git_base.trim_end_matches('/'));
                let on_node = nodes
                    .push(&push::NodePush {
                        item: item_id,
                        key: &d.id,
                        branch: &b,
                        full_name: &full,
                        url: &url,
                        token: token.expose(),
                        expect: &want,
                    })
                    .await;
                match on_node {
                    Some(Ok(_)) => {}
                    // whether it landed is what the branch on GitHub says now; never pushed again
                    Some(Err(push::PushError::Lost)) => {
                        self.confirm_push(&conn, &r, &branch, &sha)
                            .await
                            .inspect_err(|_| record_pr_open_error(OpenPrErrorKind::PushFailed))?;
                    }
                    // it may still land: this run's end is unknown, the next one asks again
                    Some(Err(e @ push::PushError::Running)) => {
                        record_pr_open_error(OpenPrErrorKind::PushFailed);
                        return Err(Fail::unknown(e.to_string()));
                    }
                    Some(Err(e)) => {
                        record_pr_open_error(OpenPrErrorKind::PushFailed);
                        return Err(e.to_string().into());
                    }
                    None => {
                        record_pr_open_error(OpenPrErrorKind::PushFailed);
                        return Err(push::PushError::NoNodeAvailable(steve_i18n::t!(
                            "github.push.no_node_push"
                        ))
                        .to_string()
                        .into());
                    }
                }
                let (title, body) = title_body(d);
                self.mark_pull_write(d, true)?;
                let opened = conn
                    .post(
                        &format!("/repos/{}/pulls", r.full_name),
                        &json!({"title": title, "head": branch, "base": base, "body": body, "draft": draft}),
                    )
                    .await;
                match opened {
                    Ok(v) if v["number"].as_i64().is_some() => {
                        record_pr_open(base_source);
                        v
                    }
                    // GitHub said yes without a PR in it: it may be open
                    Ok(_) => {
                        record_pr_open_error(OpenPrErrorKind::ApiError);
                        return Err(Fail::unknown("GitHub 的回答里没有 PR 编号"));
                    }
                    // one is open from the branch targeting the same base: only the one from this commit is ours
                    Err(GhError::Status { status: 422, .. }) => match self
                        .find_opened_pull_request(&conn, &r, &branch, &base, &sha)
                        .await?
                    {
                        Some(pr) => {
                            record_pr_open(base_source);
                            pr
                        }
                        None => {
                            record_pr_open_error(OpenPrErrorKind::ApiError);
                            return Err(Fail::definite(
                                "GitHub 拒绝开 PR（422），这个提交也没有 PR",
                            ));
                        }
                    },
                    Err(e) => {
                        record_pr_open_error(OpenPrErrorKind::ApiError);
                        return Err(e.into());
                    }
                }
            }
        };
        // GitHub has it from here on: a local failure is unknown, the next run finds the PR
        let now = self.now();
        let res = self.store().write(|tx| {
            let mut fx = Effects::default();
            let pr = self
                .sync_pr(
                    tx,
                    &r,
                    &resp,
                    "opened",
                    &[],
                    &Value::Null,
                    Some(item_id),
                    now,
                    &mut fx,
                )?
                .ok_or_else(|| ApiError::Internal("GitHub 没有给出 PR 编号".into()))?;
            crate::after::emit(tx, &r.workspace_id, &r.connection_id, &mut fx)?;
            Ok::<_, ApiError>(pr)
        });
        let pr = res.map_err(|e| Fail::unknown(e.to_string()))?;
        tracing::info!(repo = %r.full_name, number = pr.number, item = %item_id, "github PR opened");
        Ok(pr)
    }

    /// After a push through a Node whose end is not known: `Ok` when GitHub's `branch` is at
    /// `sha` (it landed), else a refusal (it is not pushed a second time).
    async fn confirm_push(
        &self,
        conn: &crate::api::GhConn,
        r: &RepoRow,
        branch: &str,
        sha: &str,
    ) -> Result<(), Fail> {
        let at = match conn
            .get(&format!("/repos/{}/git/ref/heads/{branch}", r.full_name))
            .await
        {
            Ok(v) => v["object"]["sha"].as_str().map(str::to_string),
            Err(GhError::Status { status: 404, .. }) => None,
            Err(e) => return Err(e.into()),
        };
        if at.as_deref() == Some(sha) {
            return Ok(());
        }
        Err(Fail::definite(format!(
            "{}；GitHub 上的分支 {branch} 不是批准的提交，需要重新确认",
            push::PushError::Lost
        )))
    }

    /// The PR GitHub has from `branch` at `sha` (any state: a PR can't be deleted, so none means
    /// none was opened). Several, or a list too long to read whole, is no evidence: stuck.
    async fn find_opened_pull_request(
        &self,
        conn: &crate::api::GhConn,
        r: &RepoRow,
        branch: &str,
        base: &str,
        sha: &str,
    ) -> Result<Option<Value>, Fail> {
        let owner = r.full_name.split('/').next().unwrap_or_default();
        let head_q = encode_query_component(&format!("{owner}:{branch}"));
        let base_q = encode_query_component(base);
        let list = conn
            .get_all_complete(
                &format!(
                    "/repos/{}/pulls?state=all&head={head_q}&base={base_q}&per_page=100",
                    r.full_name
                ),
                None,
            )
            .await?;
        let mut from: Vec<Value> = list
            .into_iter()
            .filter(|p| p["head"]["sha"].as_str() == Some(sha))
            .collect();
        match from.len() {
            0 => Ok(None),
            1 => Ok(from.pop()),
            n => Err(Fail::stuck(format!(
                "GitHub 上这个提交有 {n} 个 PR，不知道哪个是这次开的"
            ))),
        }
    }

    /// After a `gh_pr_merge` answer: on `no` notifies a waiting agent session; on `yes` merges at
    /// the approved head, applies branch cleanup, and notifies a waiting agent session.
    /// `reconcile`: an earlier try may have merged it, so GitHub is asked first; only a merge of
    /// the approved head counts.
    pub(crate) async fn merge_pr(&self, d: &Decision, reconcile: bool) -> Ran {
        let ws = d.workspace_id.clone();
        if d.result["choice"] != "yes" {
            if d.session_id.is_some() {
                let text = steve_i18n::t!("github.merge.denied");
                self.tell_session(&ws, d.item_id.as_deref(), d.session_id.as_deref(), &text)
                    .await;
            }
            return Ran::Done(json!({}));
        }
        let Some(sha) = d.result["sha"].as_str().map(String::from) else {
            let text = "批准里没有要合并的提交".to_string();
            if d.session_id.is_some() {
                self.tell_session(&ws, d.item_id.as_deref(), d.session_id.as_deref(), &text)
                    .await;
            }
            return Ran::Failed(text);
        };
        let loaded = self.store().read(|c| {
            let pr =
                steve_store::github::pr_get(c, &d.subject_id)?.filter(|p| p.workspace_id == ws);
            let r = match &pr {
                Some(p) => steve_store::github::repo_get(c, &p.repo_id)?,
                None => None,
            };
            Ok::<_, ApiError>(pr.zip(r))
        });
        let (pr, r) = match loaded {
            Ok(Some(x)) => x,
            Ok(None) => {
                let text = "PR 不在了".to_string();
                if d.session_id.is_some() {
                    self.tell_session(&ws, d.item_id.as_deref(), d.session_id.as_deref(), &text)
                        .await;
                }
                return Ran::Failed(text);
            }
            Err(e) => return Ran::Unknown(e.to_string()),
        };
        let item = pr.item_id.clone().or(d.item_id.clone());
        let fail_note = |text: String| async {
            if let Some(i) = &item {
                self.timeline(i, &text);
            }
            if d.session_id.is_some() {
                self.tell_session(&ws, item.as_deref(), d.session_id.as_deref(), &text)
                    .await;
            }
            Ran::Failed(text)
        };
        let conn = match self.effect_conn(&ws, &r.connection_id) {
            Ok(c) => c,
            Err(f) => {
                return match f.ran() {
                    Some(ran) => ran,
                    None => fail_note(format!("合并 PR #{} 失败：{f}", pr.number)).await,
                };
            }
        };
        let s = Settings::of(&r.settings);
        let path = format!("/repos/{}/pulls/{}", r.full_name, pr.number);
        let merged_before = if reconcile {
            match conn.get_if_changed(&path, None).await {
                Ok(v) if v.body["merged"].as_bool() == Some(true) => {
                    if v.body["head"]["sha"].as_str() != Some(sha.as_str()) {
                        return fail_note(format!(
                            "PR #{} 已经合并，但合并的不是批准的那个提交",
                            pr.number
                        ))
                        .await;
                    }
                    true
                }
                Ok(_) => false,
                Err(e) => return Ran::Unknown(e.to_string()),
            }
        } else {
            false
        };
        if !merged_before {
            if let Err(f) = self.mark_pull_write(d, true) {
                return f.ran().unwrap_or(Ran::Unknown(f.message));
            }
            let res = conn
                .put(
                    &format!("{path}/merge"),
                    &json!({"merge_method": s.merge_method, "sha": sha}),
                )
                .await;
            match res {
                Ok(v) if v["merged"].as_bool() == Some(true) => {}
                Ok(_) => return Ran::Unknown("GitHub 的回答没有说已经合并".into()),
                Err(GhError::Status { status: 409, .. }) => {
                    return fail_note(format!(
                        "没有合并 PR #{}：PR 有新的提交，等检查重新通过",
                        pr.number
                    ))
                    .await;
                }
                Err(e) => {
                    let f = Fail::from(e);
                    return match f.ran() {
                        Some(ran) => ran,
                        None => fail_note(format!("合并 PR #{} 失败：{f}", pr.number)).await,
                    };
                }
            }
        }
        // the branch only if it is still at the merged commit (not reused since)
        if s.delete_branch && push::branch_ok(&pr.head_ref) {
            let one = format!("/repos/{}/git/ref/heads/{}", r.full_name, pr.head_ref);
            let refs = format!("/repos/{}/git/refs/heads/{}", r.full_name, pr.head_ref);
            match conn.get_if_changed(&one, None).await {
                Ok(v) if v.body["object"]["sha"].as_str() == Some(sha.as_str()) => {
                    if let Err(e) = conn.delete(&refs).await {
                        tracing::warn!(repo = %r.full_name, error = %e, "github branch not deleted");
                    }
                }
                Ok(_) => {
                    tracing::info!(repo = %r.full_name, branch = %pr.head_ref, "github branch moved since the merge: kept");
                }
                Err(e) => {
                    tracing::warn!(repo = %r.full_name, error = %e, "github branch not checked")
                }
            }
        }
        let fresh = conn.get_if_changed(&path, None).await.ok();
        let now = self.now();
        let fx = self.store().write(|tx| {
            let mut fx = Effects::default();
            if let Some(v) = &fresh {
                self.sync_pr(
                    tx,
                    &r,
                    &v.body,
                    "closed",
                    &[],
                    &Value::Null,
                    None,
                    now,
                    &mut fx,
                )?;
            }
            crate::after::emit(tx, &r.workspace_id, &r.connection_id, &mut fx)?;
            Ok::<_, ApiError>(())
        });
        match fx {
            Ok(()) => {}
            // merged on GitHub; what is left is ours: the next run sees it merged and does it
            Err(e) => return Ran::Unknown(e.to_string()),
        }
        if d.session_id.is_some() {
            let sha_short = sha.get(..7).unwrap_or(&sha);
            let text = steve_i18n::t!(
                "github.merge.approved_done",
                number = pr.number,
                sha = sha_short
            );
            self.tell_session(&ws, item.as_deref(), d.session_id.as_deref(), &text)
                .await;
        }
        Ran::Done(json!({ "merged": sha }))
    }

    /// Queries GitHub live for `r`'s structured `private` visibility and `default_branch`,
    /// failing closed if either structured field is missing and syncing any change back to SQLite.
    pub(crate) async fn refresh_live_repo_visibility(
        &self,
        ws: &str,
        r: &RepoRow,
    ) -> Result<(bool, String), Fail> {
        let conn = self.effect_conn(ws, &r.connection_id)?;
        let live = conn
            .get_if_changed(&format!("/repos/{}", r.full_name), None)
            .await?;
        let Some(private) = live.body["private"].as_bool() else {
            return Err(Fail::definite(
                "GitHub repository response is missing structured `private` visibility",
            ));
        };
        let Some(default_branch) = live.body["default_branch"]
            .as_str()
            .map(str::trim)
            .filter(|b| !b.is_empty())
            .map(str::to_owned)
        else {
            return Err(Fail::definite(
                "GitHub repository response is missing structured `default_branch`",
            ));
        };
        if private != r.private || default_branch != r.default_branch {
            let now = self.now();
            if let Err(e) = self.store().write(|tx| {
                steve_store::github::update_repo_metadata(tx, &r.id, private, &default_branch, now)
                    .map_err(ApiError::from)
            }) {
                tracing::warn!(
                    repo = %r.full_name,
                    error = %e,
                    "failed syncing refreshed GitHub repository visibility metadata"
                );
            }
        }
        Ok((private, default_branch))
    }

    /// Verifies live against GitHub REST API that `pr` is currently open, non-draft, at the exact
    /// expected `head_sha`, cleanly mergeable (`mergeable_state == "clean"`), has no unresolved
    /// `CHANGES_REQUESTED` review, and has all checks passing (`checks_state == ("success", true)`).
    async fn verify_live_pr_merge_ready(
        &self,
        conn: &crate::api::GhConn,
        r: &RepoRow,
        pr: &PrRow,
    ) -> Result<(), Fail> {
        /// Maximum pages fetched when auditing live PR reviews before pre-authorized merge.
        const MAX_LIVE_REVIEW_PAGES: usize = 5;

        let pr_path = format!("/repos/{}/pulls/{}", r.full_name, pr.number);
        let live_pr = conn.get_if_changed(&pr_path, None).await?;
        if live_pr.body["state"].as_str() != Some("open")
            || live_pr.body["merged"].as_bool() == Some(true)
        {
            return Err(Fail::definite("PR is no longer open on GitHub"));
        }
        if live_pr.body["draft"].as_bool() != Some(false) {
            return Err(Fail::definite("PR is currently marked as draft on GitHub"));
        }
        if live_pr.body["head"]["sha"].as_str() != Some(pr.head_sha.as_str()) {
            return Err(Fail::definite(steve_i18n::t!("github.pr.new_commits")));
        }
        if live_pr.body["mergeable_state"].as_str() != Some("clean") {
            return Err(Fail::definite(
                "PR is not cleanly mergeable on GitHub (mergeable_state is not clean)",
            ));
        }

        // Check live reviews: fail closed if any reviewer's latest decisive review is CHANGES_REQUESTED.
        let mut review_path = format!(
            "/repos/{}/pulls/{}/reviews?per_page=100",
            r.full_name, pr.number
        );
        let mut reviewer_state: std::collections::BTreeMap<String, String> =
            std::collections::BTreeMap::new();
        for page in 0..MAX_LIVE_REVIEW_PAGES {
            let res = conn.get_if_changed(&review_path, None).await?;
            let Some(arr) = res.body.as_array() else {
                return Err(Fail::definite(
                    "GitHub pull request reviews response was not a list",
                ));
            };
            for (idx, rev) in arr.iter().enumerate() {
                let state = rev["state"]
                    .as_str()
                    .unwrap_or_default()
                    .to_ascii_uppercase();
                // GitHub updates a dismissed review's `state` to DISMISSED in-place, so ignore
                // DISMISSED here rather than letting a newer dismissed review erase an earlier
                // still-active CHANGES_REQUESTED review from the same reviewer.
                if matches!(state.as_str(), "APPROVED" | "CHANGES_REQUESTED") {
                    let reviewer = rev["user"]["login"]
                        .as_str()
                        .map(|s| s.trim().to_ascii_lowercase())
                        .filter(|s| !s.is_empty())
                        .unwrap_or_else(|| {
                            rev["id"].as_i64().map_or_else(
                                || format!("__review_anon:{page}:{idx}"),
                                |id| format!("__review_id:{id}"),
                            )
                        });
                    reviewer_state.insert(reviewer, state);
                }
            }
            match res.next {
                Some(next) if page + 1 < MAX_LIVE_REVIEW_PAGES => review_path = next,
                Some(_) => {
                    return Err(Fail::definite(
                        "PR has too many review pages to verify live review state safely",
                    ));
                }
                None => break,
            }
        }
        if reviewer_state
            .values()
            .any(|state| state == "CHANGES_REQUESTED")
        {
            return Err(Fail::definite(
                "PR has an active CHANGES_REQUESTED review on GitHub",
            ));
        }

        // Check live commit check-runs and commit statuses for the exact head SHA (bypass ETag
        // cache and paginate completely so missing/failing checks are never missed).
        const MAX_LIVE_STATUS_PAGES: usize = 100;
        let runs_path = format!(
            "/repos/{}/commits/{}/check-runs?per_page=100",
            r.full_name, pr.head_sha
        );
        let mut status_url = format!(
            "/repos/{}/commits/{}/status?per_page=100",
            r.full_name, pr.head_sha
        );
        let fetch_statuses = async {
            let mut statuses = Vec::new();
            let mut combined_state: Option<String> = None;
            let mut total_count: Option<u64> = None;
            for page in 0..MAX_LIVE_STATUS_PAGES {
                let res = conn
                    .get_if_changed(&status_url, None)
                    .await
                    .map_err(Fail::from)?;
                if page == 0 {
                    combined_state = res.body["state"].as_str().map(str::to_owned);
                    total_count = res.body["total_count"].as_u64();
                }
                let Some(arr) = res.body["statuses"].as_array() else {
                    return Err(Fail::definite(
                        "GitHub commit status response is missing structured `statuses` list",
                    ));
                };
                statuses.extend(arr.iter().cloned());
                match res.next {
                    Some(next) if page + 1 < MAX_LIVE_STATUS_PAGES => status_url = next,
                    Some(_) => {
                        return Err(Fail::definite(
                            "PR has too many commit status pages to verify live check state safely",
                        ));
                    }
                    None => break,
                }
            }
            if total_count.is_some_and(|n| (statuses.len() as u64) < n) {
                return Err(Fail::definite(
                    "GitHub commit status response was incomplete (total_count exceeds returned statuses)",
                ));
            }
            if !statuses.is_empty() && combined_state.as_deref() != Some("success") {
                return Err(Fail::definite(
                    "GitHub combined commit status is not success for the current head commit",
                ));
            }
            Ok::<Vec<Value>, Fail>(statuses)
        };
        let (run_items, statuses) = tokio::try_join!(
            async {
                conn.get_all_complete(&runs_path, Some("check_runs"))
                    .await
                    .map_err(Fail::from)
            },
            fetch_statuses,
        )?;
        let now = self.now();
        let mut live_checks = Vec::new();
        for run in &run_items {
            if let Some(row) = crate::sync::check_from_run(r, run, now) {
                live_checks.push(row);
            }
        }
        for st in &statuses {
            if let Some(row) = crate::sync::check_from_status(r, &pr.head_sha, st, now) {
                live_checks.push(row);
            }
        }
        if crate::sync::checks_state(&live_checks) != ("success", true) {
            return Err(Fail::definite(
                "PR checks are not all passing on GitHub for the current head commit",
            ));
        }
        let latest = crate::sync::latest_checks(&live_checks);
        let has_real_success = latest.iter().any(|c| {
            c.status == "completed"
                && c.conclusion
                    .as_deref()
                    .is_some_and(|v| v.eq_ignore_ascii_case("success"))
        });
        if !has_real_success {
            return Err(Fail::definite(
                "PR requires at least one completed check with conclusion `success` before pre-authorized merge",
            ));
        }
        let effective_base = live_pr_base_ref(&live_pr.body, &pr.base_ref);
        let required = crate::ci_triage::effective_required_checks(
            &r.poll_state,
            &Settings::of(&r.settings).required_checks,
            effective_base,
        );
        let missing_required: Vec<&str> = required
            .iter()
            .filter(|name| {
                !latest
                    .iter()
                    .any(|c| c.name == name.as_str() && crate::sync::row_is_passing(c))
            })
            .map(String::as_str)
            .collect();
        if !missing_required.is_empty() {
            return Err(Fail::definite(format!(
                "PR is missing passing required check(s) on GitHub: {}",
                missing_required.join(", ")
            )));
        }
        Ok(())
    }

    /// Executes a pre-authorized branch push and PR creation on a linked public repository
    /// without opening a per-action approval card, recording a visible pre-authorization trace on
    /// the item (including if the branch push succeeded but opening the PR subsequently failed).
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn preauthorized_push_and_open(
        &self,
        ws: &str,
        item_id: &str,
        cycle: i64,
        session_id: Option<&str>,
        r: &RepoRow,
        branch: &str,
        target_base: &str,
        base_source: steve_types::PullRequestBaseSource,
        title: &str,
        body: &str,
        draft: bool,
    ) -> Result<PrRow, PreauthPushErr> {
        // Re-verify workspace policy switch, exact open item cycle, and enabled repo before touching remote.
        let fresh_repo = self
            .store()
            .read(|c| {
                let policy = steve_store::approval::policy(c, ws)?;
                if !policy.preauthorized.public_repo_push {
                    return Ok::<_, ApiError>(Err(
                        "public_repo_push pre-authorization is disabled".to_string(),
                    ));
                }
                if steve_store::item_repo::open_cycle(c, ws, item_id)? != Some(cycle) {
                    return Ok(Err("The item cycle is closed or changed.".to_string()));
                }
                let Some(repo) = steve_store::github::repo_get(c, &r.id)?
                    .filter(|repo| repo.workspace_id == ws && repo.enabled)
                else {
                    return Ok(Err("Repository is unlinked or disabled.".to_string()));
                };
                Ok(Ok(repo))
            })
            .map_err(|e| Fail::unknown(e.to_string()))?;
        let mut r = match fresh_repo {
            Ok(repo) => repo,
            Err(msg) => return Err(Fail::definite(msg).into()),
        };

        // Re-verify live visibility and default branch directly from GitHub API (never stale SQLite).
        let (live_private, live_default_branch) = self.refresh_live_repo_visibility(ws, &r).await?;
        r.private = live_private;
        r.default_branch = live_default_branch;
        let effective_base = match base_source {
            steve_types::PullRequestBaseSource::RepoDefault => r.default_branch.as_str(),
            steve_types::PullRequestBaseSource::Project
            | steve_types::PullRequestBaseSource::Explicit => target_base,
        };
        if r.private || branch == r.default_branch || branch == effective_base {
            return Err(Fail::definite(
                "Repository is private or branch matches the live default or target branch",
            )
            .into());
        }

        let nodes = self.git_nodes().ok_or_else(|| {
            push::PushError::NoNodeAvailable(steve_i18n::t!("github.push.no_git_nodes")).to_string()
        })?;
        let conn = self.effect_conn(ws, &r.connection_id)?;
        let sha = nodes
            .head_of(item_id, branch)
            .await
            .ok_or_else(|| {
                push::PushError::NoNodeAvailable(steve_i18n::t!("github.push.no_node_head"))
            })
            .and_then(|h| h)
            .map_err(|e| Fail::definite(e.to_string()))?;
        if !push::branch_ok(branch) {
            return Err(
                Fail::definite(push::PushError::BadBranch(branch.to_owned()).to_string()).into(),
            );
        }
        push::check_git_base(&self.env().git_base).map_err(|e| Fail::definite(e.to_string()))?;

        // Re-read pre-authorization switch, exact open item cycle, and enabled public repo state
        // right before issuing the remote push to close TOCTOU.
        let still_allowed = self
            .store()
            .read(|c| {
                if !steve_store::approval::policy(c, ws)?
                    .preauthorized
                    .public_repo_push
                {
                    return Ok::<_, ApiError>(Err(
                        "public_repo_push pre-authorization was disabled before push".to_string(),
                    ));
                }
                if steve_store::item_repo::open_cycle(c, ws, item_id)? != Some(cycle) {
                    return Ok(Err(
                        "The item cycle closed or changed before push.".to_string()
                    ));
                }
                let Some(cur_repo) = steve_store::github::repo_get(c, &r.id)?
                    .filter(|repo| repo.workspace_id == ws && repo.enabled)
                else {
                    return Ok(Err(
                        "Repository was unlinked or disabled before push.".to_string()
                    ));
                };
                if cur_repo.private
                    || branch == cur_repo.default_branch
                    || branch == effective_base
                {
                    return Ok(Err(
                        "Repository became private or branch matches default or target branch before push."
                            .to_string(),
                    ));
                }
                Ok(Ok(()))
            })
            .map_err(|e| Fail::unknown(e.to_string()))?;
        if let Err(reason) = still_allowed {
            return Err(Fail::definite(reason).into());
        }

        let token = conn
            .cx()
            .access_token()
            .await
            .map_err(|e| Fail::definite(e.to_string()))?;
        let url = format!(
            "{}/{}.git",
            self.env().git_base.trim_end_matches('/'),
            r.full_name
        );
        let push_key = format!("preauth:open:{item_id}:{cycle}:{branch}:{sha}");
        match nodes
            .push(&push::NodePush {
                item: item_id,
                key: &push_key,
                branch,
                full_name: &r.full_name,
                url: &url,
                token: token.expose(),
                expect: &sha,
            })
            .await
        {
            Some(Ok(_)) => {}
            Some(Err(push::PushError::Lost)) => {
                self.confirm_push(&conn, &r, branch, &sha).await?;
            }
            Some(Err(e @ push::PushError::Running)) => {
                return Err(Fail::unknown(e.to_string()).into());
            }
            Some(Err(e)) => return Err(Fail::definite(e.to_string()).into()),
            None => {
                return Err(Fail::definite(
                    push::PushError::NoNodeAvailable(steve_i18n::t!("github.push.no_node_push"))
                        .to_string(),
                )
                .into());
            }
        }

        // Branch push has succeeded on the remote public repository; any subsequent PR creation
        // failure MUST still leave an immutable pre-authorization trace on the item.
        let record_push_only_trace = |err_msg: &str| {
            let now = self.now();
            let sha_short = sha.get(..7).unwrap_or(&sha);
            let summary = steve_i18n::t!(
                "github.preauthorized.public_repo_push_pr_failed",
                repo = r.full_name,
                branch = branch,
                sha = sha_short,
                error = err_msg
            );
            let params = json!({
                "class": steve_types::PreauthorizedActionClass::PublicRepoPush.as_str(),
                "action": "push_branch_pr_open_failed",
                "repo": r.full_name,
                "branch": branch,
                "base": effective_base,
                "head_sha": sha,
                "head_sha_short": sha_short,
                "error": err_msg,
                "at": now,
            });
            if let Err(trace_err) = self.store().write(|tx| {
                steve_store::item_repo::add_preauthorized_trace(
                    tx,
                    ws,
                    item_id,
                    session_id,
                    steve_types::PreauthorizedActionClass::PublicRepoPush,
                    &summary,
                    &params,
                    now,
                )
                .map_err(ApiError::from)
            }) {
                tracing::error!(
                    repo = %r.full_name,
                    branch = %branch,
                    item = %item_id,
                    error = %trace_err,
                    "failed recording push-only preauthorized trace after PR open failure"
                );
            }
            metrics::counter!(
                "steve_preauthorized_actions_total",
                "class" => steve_types::PreauthorizedActionClass::PublicRepoPush.as_str(),
                "outcome" => "partial_push_pr_failed",
            )
            .increment(1);
        };

        let opened = conn
            .post(
                &format!("/repos/{}/pulls", r.full_name),
                &json!({
                    "title": title,
                    "head": branch,
                    "base": effective_base,
                    "body": body,
                    "draft": draft,
                }),
            )
            .await;
        let resp = match opened {
            Ok(v) if v["number"].as_i64().is_some() => {
                record_pr_open(base_source);
                v
            }
            Ok(_) => {
                let f = Fail::unknown("GitHub response did not include a pull request number");
                record_push_only_trace(&f.message);
                return Err(PreauthPushErr {
                    fail: f,
                    pushed_and_traced: true,
                });
            }
            Err(GhError::Status { status: 422, .. }) => {
                match self
                    .find_opened_pull_request(&conn, &r, branch, effective_base, &sha)
                    .await
                {
                    Ok(Some(v)) => {
                        record_pr_open(base_source);
                        v
                    }
                    Ok(None) => {
                        let f = Fail::definite(
                            "GitHub rejected opening the pull request (422) and no matching PR exists",
                        );
                        record_push_only_trace(&f.message);
                        return Err(PreauthPushErr {
                            fail: f,
                            pushed_and_traced: true,
                        });
                    }
                    Err(f) => {
                        record_push_only_trace(&f.message);
                        return Err(PreauthPushErr {
                            fail: f,
                            pushed_and_traced: true,
                        });
                    }
                }
            }
            Err(e) => {
                let f: Fail = e.into();
                record_push_only_trace(&f.message);
                return Err(PreauthPushErr {
                    fail: f,
                    pushed_and_traced: true,
                });
            }
        };
        let now = self.now();
        let res = self.store().write(|tx| {
            let mut fx = Effects::default();
            let pr = self
                .sync_pr(
                    tx,
                    &r,
                    &resp,
                    "opened",
                    &[],
                    &Value::Null,
                    Some(item_id),
                    now,
                    &mut fx,
                )?
                .ok_or_else(|| ApiError::Internal("GitHub did not return a PR number".into()))?;
            crate::after::emit(tx, &r.workspace_id, &r.connection_id, &mut fx)?;
            let summary = steve_i18n::t!(
                "github.preauthorized.public_repo_push",
                repo = r.full_name,
                branch = branch,
                pr = pr.number,
                url = pr.url
            );
            let params = json!({
                "class": steve_types::PreauthorizedActionClass::PublicRepoPush.as_str(),
                "action": "push_branch_and_open_pr",
                "repo": r.full_name,
                "branch": branch,
                "base": effective_base,
                "head_sha": sha,
                "pr_number": pr.number,
                "pr_url": pr.url,
                "draft": pr.draft,
                "at": now,
            });
            steve_store::item_repo::add_preauthorized_trace(
                tx,
                ws,
                item_id,
                session_id,
                steve_types::PreauthorizedActionClass::PublicRepoPush,
                &summary,
                &params,
                now,
            )?;
            Ok::<_, ApiError>(pr)
        });
        let pr = match res {
            Ok(pr) => pr,
            Err(e) => {
                let pr_number = resp["number"].as_i64().unwrap_or(0);
                let pr_url = resp["html_url"].as_str().unwrap_or_default();
                let pr_draft = resp["draft"].as_bool().unwrap_or(draft);
                tracing::warn!(
                    repo = %r.full_name,
                    pr = pr_number,
                    item = %item_id,
                    error = %e,
                    "failed syncing opened PR snapshot; recording fallback preauthorized trace"
                );
                let summary = steve_i18n::t!(
                    "github.preauthorized.public_repo_push",
                    repo = r.full_name,
                    branch = branch,
                    pr = pr_number,
                    url = pr_url
                );
                let params = json!({
                    "class": steve_types::PreauthorizedActionClass::PublicRepoPush.as_str(),
                    "action": "push_branch_and_open_pr",
                    "repo": r.full_name,
                    "branch": branch,
                    "base": effective_base,
                    "head_sha": sha,
                    "pr_number": pr_number,
                    "pr_url": pr_url,
                    "draft": pr_draft,
                    "sync_error": e.to_string(),
                    "at": now,
                });
                if let Err(trace_err) = self.store().write(|tx| {
                    steve_store::item_repo::add_preauthorized_trace(
                        tx,
                        ws,
                        item_id,
                        session_id,
                        steve_types::PreauthorizedActionClass::PublicRepoPush,
                        &summary,
                        &params,
                        now,
                    )
                    .map_err(ApiError::from)
                }) {
                    tracing::error!(
                        repo = %r.full_name,
                        pr = pr_number,
                        item = %item_id,
                        error = %trace_err,
                        "failed recording fallback preauthorized trace after sync_pr failure"
                    );
                }
                metrics::counter!(
                    "steve_preauthorized_actions_total",
                    "class" => steve_types::PreauthorizedActionClass::PublicRepoPush.as_str(),
                    "outcome" => "executed",
                )
                .increment(1);
                return Err(PreauthPushErr {
                    fail: Fail::unknown(e.to_string()),
                    pushed_and_traced: true,
                });
            }
        };
        metrics::counter!(
            "steve_preauthorized_actions_total",
            "class" => steve_types::PreauthorizedActionClass::PublicRepoPush.as_str(),
            "outcome" => "executed",
        )
        .increment(1);
        tracing::info!(
            repo = %r.full_name,
            number = pr.number,
            item = %item_id,
            "github PR opened via public_repo_push pre-authorization"
        );
        Ok(pr)
    }

    /// Executes a pre-authorized merge of a ready pull request belonging to `item_id` in a
    /// configured plugin repository without opening a per-action approval card, after verifying
    /// live PR status, reviews, and checks directly against GitHub API.
    pub(crate) async fn preauthorized_merge_pr(
        &self,
        ws: &str,
        item_id: &str,
        session_id: Option<&str>,
        r: &RepoRow,
        pr: &PrRow,
    ) -> Result<String, Fail> {
        let fresh = self
            .store()
            .read(|c| {
                let policy = steve_store::approval::policy(c, ws)?;
                if !policy.preauthorized.plugin_repo_merge {
                    return Ok::<_, ApiError>(Err(
                        "plugin_repo_merge pre-authorization is disabled".to_string(),
                    ));
                }
                if steve_store::item_repo::open_cycle(c, ws, item_id)?.is_none() {
                    return Ok(Err("The item cycle is already closed.".to_string()));
                }
                let Some(cur_pr) =
                    steve_store::github::pr_get(c, &pr.id)?.filter(|p| p.workspace_id == ws)
                else {
                    return Ok(Err("Pull request no longer exists.".to_string()));
                };
                if cur_pr.item_id.as_deref() != Some(item_id) {
                    return Ok(Err(
                        "Pre-authorized merge is only allowed for pull requests belonging to the current item."
                            .to_string(),
                    ));
                }
                let Some(cur_repo) = steve_store::github::repo_get(c, &cur_pr.repo_id)?
                    .filter(|repo| repo.id == r.id && repo.workspace_id == ws && repo.enabled)
                else {
                    return Ok(Err("Repository is unlinked or disabled.".to_string()));
                };
                if cur_pr.head_sha != pr.head_sha || !merge_ready(&cur_pr) {
                    return Ok(Err(steve_i18n::t!("github.pr.new_commits")));
                }
                Ok(Ok((cur_repo, cur_pr)))
            })
            .map_err(|e| Fail::unknown(e.to_string()))?;
        let (r, pr) = match fresh {
            Ok(pair) => pair,
            Err(msg) => return Err(Fail::definite(msg)),
        };
        if !self.is_plugin_repo(&r.full_name) {
            return Err(Fail::definite(
                "Target repository is not a configured plugin store repository",
            ));
        }
        let conn = self.effect_conn(ws, &r.connection_id)?;

        // Verify live PR state, draft, head SHA, mergeability, reviews, and checks directly on GitHub.
        self.verify_live_pr_merge_ready(&conn, &r, &pr).await?;

        // Re-read pre-authorization switch, open item cycle, PR identity/head SHA, and enabled
        // plugin repository state right before issuing the remote merge to close TOCTOU.
        let still_allowed = self
            .store()
            .read(|c| {
                if !steve_store::approval::policy(c, ws)?
                    .preauthorized
                    .plugin_repo_merge
                {
                    return Ok::<_, ApiError>(Err(
                        "plugin_repo_merge pre-authorization was disabled before merge".to_string(),
                    ));
                }
                if steve_store::item_repo::open_cycle(c, ws, item_id)?.is_none() {
                    return Ok(Err("The item cycle closed before merge.".to_string()));
                }
                let Some(cur_pr) =
                    steve_store::github::pr_get(c, &pr.id)?.filter(|p| p.workspace_id == ws)
                else {
                    return Ok(Err(
                        "Pull request no longer exists before merge.".to_string()
                    ));
                };
                if cur_pr.item_id.as_deref() != Some(item_id) || cur_pr.head_sha != pr.head_sha {
                    return Ok(Err(steve_i18n::t!("github.pr.new_commits")));
                }
                let Some(cur_repo) = steve_store::github::repo_get(c, &cur_pr.repo_id)?
                    .filter(|repo| repo.id == r.id && repo.workspace_id == ws && repo.enabled)
                else {
                    return Ok(Err(
                        "Repository was unlinked or disabled before merge.".to_string()
                    ));
                };
                if !self.is_plugin_repo(&cur_repo.full_name) {
                    return Ok(Err(
                        "Target repository is no longer a configured plugin store repository."
                            .to_string(),
                    ));
                }
                Ok(Ok(()))
            })
            .map_err(|e| Fail::unknown(e.to_string()))?;
        if let Err(reason) = still_allowed {
            return Err(Fail::definite(reason));
        }

        let s = Settings::of(&r.settings);
        let path = format!("/repos/{}/pulls/{}", r.full_name, pr.number);
        let res = conn
            .put(
                &format!("{path}/merge"),
                &json!({"merge_method": s.merge_method, "sha": pr.head_sha}),
            )
            .await;
        match res {
            Ok(v) if v["merged"].as_bool() == Some(true) => {}
            Ok(_) => {
                return Err(Fail::unknown(
                    "GitHub did not confirm the pull request merge",
                ));
            }
            Err(GhError::Status { status: 409, .. }) => {
                return Err(Fail::definite(steve_i18n::t!("github.pr.new_commits")));
            }
            Err(e) => return Err(Fail::from(e)),
        }
        if s.delete_branch && push::branch_ok(&pr.head_ref) {
            let one = format!("/repos/{}/git/ref/heads/{}", r.full_name, pr.head_ref);
            let refs = format!("/repos/{}/git/refs/heads/{}", r.full_name, pr.head_ref);
            match conn.get_if_changed(&one, None).await {
                Ok(v) if v.body["object"]["sha"].as_str() == Some(pr.head_sha.as_str()) => {
                    if let Err(e) = conn.delete(&refs).await {
                        tracing::warn!(repo = %r.full_name, error = %e, "github branch not deleted");
                    }
                }
                Ok(_) => {
                    tracing::info!(repo = %r.full_name, branch = %pr.head_ref, "github branch moved since the merge: kept");
                }
                Err(e) => {
                    tracing::warn!(repo = %r.full_name, error = %e, "github branch not checked");
                }
            }
        }
        let fresh_body = conn.get_if_changed(&path, None).await.ok();
        let now = self.now();
        let sha_short = pr.head_sha.get(..7).unwrap_or(&pr.head_sha);
        let summary = steve_i18n::t!(
            "github.preauthorized.plugin_repo_merge",
            repo = r.full_name,
            pr = pr.number,
            sha = sha_short
        );
        let params = json!({
            "class": steve_types::PreauthorizedActionClass::PluginRepoMerge.as_str(),
            "action": "merge_pull_request",
            "repo": r.full_name,
            "pr_number": pr.number,
            "pr_url": pr.url,
            "head_sha": pr.head_sha,
            "head_sha_short": sha_short,
            "merge_method": s.merge_method,
            "at": now,
        });
        let fx = self.store().write(|tx| {
            let mut fx = Effects::default();
            if let Some(v) = &fresh_body
                && let Err(e) = self.sync_pr(
                    tx,
                    &r,
                    &v.body,
                    "closed",
                    &[],
                    &Value::Null,
                    None,
                    now,
                    &mut fx,
                )
            {
                tracing::warn!(
                    repo = %r.full_name,
                    number = pr.number,
                    error = %e,
                    "failed syncing merged PR snapshot; still recording preauthorized trace"
                );
            }
            crate::after::emit(tx, &r.workspace_id, &r.connection_id, &mut fx)?;
            steve_store::item_repo::add_preauthorized_trace(
                tx,
                ws,
                item_id,
                session_id,
                steve_types::PreauthorizedActionClass::PluginRepoMerge,
                &summary,
                &params,
                now,
            )?;
            Ok::<_, ApiError>(())
        });
        if let Err(e) = fx {
            tracing::error!(
                repo = %r.full_name,
                number = pr.number,
                sha = %pr.head_sha,
                item = %item_id,
                error = %e,
                "failed recording preauthorized merge trace after GitHub merge"
            );
            return Err(Fail::unknown(e.to_string()));
        }
        metrics::counter!(
            "steve_preauthorized_actions_total",
            "class" => steve_types::PreauthorizedActionClass::PluginRepoMerge.as_str(),
            "outcome" => "executed",
        )
        .increment(1);
        tracing::info!(
            repo = %r.full_name,
            number = pr.number,
            item = %item_id,
            "github PR merged via plugin_repo_merge pre-authorization"
        );
        Ok(pr.head_sha)
    }
}

/// `gh_pr_open`: `yes` (with your edited title and body in `text`) or `no`.
struct PrOpenDecisions(Slot);

impl DecisionHandler for PrOpenDecisions {
    fn resolve(&self, tx: &mut W<'_>, cx: &DecisionCx, d: &Decision) -> ApiResult<DecisionOutcome> {
        let gh = self.0.need()?;
        let item = d
            .item_id
            .as_deref()
            .ok_or_else(|| ApiError::not_found("事项"))?;
        if cx.choice == "yes" && steve_store::item_repo::open_cycle(tx, cx.ws, item)?.is_none() {
            return Err(ApiError::conflict("item cycle is closed"));
        }
        effects::queue(tx, &gh, cx.ws, &d.id, effects::OPEN)?;
        Ok(choice_result(cx).into())
    }

    /// The branch may be pushed and the PR open by now; there is nothing to take back.
    fn before_undo(&self, _tx: &mut W<'_>, _d: &Decision) -> ApiResult<()> {
        Err(ApiError::rule(steve_i18n::t!("github.decision.no_undo")))
    }
}

/// `gh_issue_open`: `yes` (owner approval, with optional edited title and body in `text`) or `no`.
struct IssueOpenDecisions(Slot);

impl DecisionHandler for IssueOpenDecisions {
    fn resolve(&self, tx: &mut W<'_>, cx: &DecisionCx, d: &Decision) -> ApiResult<DecisionOutcome> {
        let gh = self.0.need()?;
        let item = d
            .item_id
            .as_deref()
            .ok_or_else(|| ApiError::not_found("事项"))?;
        if cx.choice == "yes" {
            if !steve_store::UserRows(tx).is_hub_admin(cx.actor)? {
                return Err(ApiError::forbidden(
                    "only the owner can approve opening a GitHub issue",
                ));
            }
            if steve_store::item_repo::open_cycle(tx, cx.ws, item)?.is_none() {
                return Err(ApiError::conflict("item cycle is closed"));
            }
        }
        effects::queue(tx, &gh, cx.ws, &d.id, effects::OPEN_ISSUE)?;
        Ok(choice_result(cx).into())
    }

    /// The issue may already be created on GitHub; there is nothing to take back.
    fn before_undo(&self, _tx: &mut W<'_>, _d: &Decision) -> ApiResult<()> {
        Err(ApiError::rule(steve_i18n::t!("github.decision.no_undo")))
    }
}

#[derive(serde::Deserialize)]
pub(crate) struct MergeRequest {
    head: String,
}

pub(crate) async fn request_merge(
    axum::Extension(gh): axum::Extension<GitHub>,
    who: steve_modules::Caller,
    axum::extract::Path(id): axum::extract::Path<String>,
    steve_modules::Body(body): steve_modules::Body<MergeRequest>,
) -> ApiResult<axum::Json<String>> {
    gh.store().write(|tx| {
        if !steve_store::UserRows(tx).is_hub_admin(&who.me)? {
            return Err(ApiError::forbidden(
                "only the owner can approve a pull request merge",
            ));
        }
        let pr = steve_store::github::pr_get(tx, &id)?
            .filter(|pr| pr.workspace_id == who.ws)
            .ok_or_else(|| ApiError::not_found("PR"))?;
        let repo = steve_store::github::repo_get(tx, &pr.repo_id)?
            .filter(|repo| repo.enabled)
            .ok_or_else(|| ApiError::not_found("repository"))?;
        if let Some(item) = pr.item_id.as_deref()
            && steve_store::item_repo::open_cycle(tx, &who.ws, item)?.is_none()
        {
            return Err(ApiError::conflict("item cycle is closed"));
        }
        if pr.head_sha != body.head || !merge_ready(&pr) {
            return Err(ApiError::conflict(steve_i18n::t!("github.pr.new_commits")));
        }
        if let Some(existing) = steve_store::decision_repo::open_for(tx, &who.ws, PR_MERGE, &id)? {
            if existing.draft == body.head {
                return Ok(axum::Json(existing.id));
            }
            steve_store::DecisionRows(tx).settle(
                &existing.id,
                &json!({"reason": "pull_request_head_changed"}),
                steve_store::decision_repo::DecisionChange::Expire,
                None,
            )?;
        }
        let mut sources = vec![steve_types::CardSource {
            kind: steve_types::CardSourceKind::PullRequest,
            label: format!("{} #{}", repo.full_name, pr.number),
            href: Some(format!(
                "https://github.com/{}/pull/{}",
                repo.full_name, pr.number
            )),
        }];
        if let Some(ref item_id) = pr.item_id {
            sources.push(steve_types::CardSource {
                kind: steve_types::CardSourceKind::Item,
                label: format!("事项 {item_id}"),
                href: Some(format!("#/items/{item_id}")),
            });
        }
        let merge_card = steve_types::build_template_card(&steve_types::TemplateCardInput {
            title: format!(
                "合并 {} #{}？",
                steve_types::clip_display_chars(&repo.full_name, 10),
                pr.number
            ),
            impact: "同意后，将把这个拉取请求正式合入目标分支".into(),
            body: format!(
                "- **目标仓库**：`{}`\n- **PR 编号**：`#{}`\n- **提交哈希**：`{}`",
                repo.full_name,
                pr.number,
                steve_types::clip_display_chars(&body.head, 12)
            ),
            sources,
            options: vec![
                steve_types::CardOption {
                    id: "yes".into(),
                    label: "批准合并 PR".into(),
                    effect: "将该 PR 正式合入主线并更新事项状态".into(),
                    recommended: true,
                },
                steve_types::CardOption {
                    id: "no".into(),
                    label: "暂不合并".into(),
                    effect: "保持 PR 打开，先不执行合入操作".into(),
                    recommended: false,
                },
            ],
            terms: vec![],
            allow_free_text: false,
            fallback_used: false,
        });
        let decision = steve_store::DecisionRows(tx).open(&NewDecision {
            workspace_id: who.ws.clone(),
            kind: DecisionKind::Approve.code().into(),
            subject_type: PR_MERGE.into(),
            subject_id: id.clone(),
            item_id: pr.item_id,
            session_id: None,
            question: String::new(),
            draft: Some(body.head.clone()),
            options: Some(OPTIONS.map(String::from).to_vec()),
            requested_by: who.me.clone(),
            question_template: Some(steve_types::DecisionPrompt::MergePullRequest {
                number: pr.number,
                repo: repo.full_name,
            }),
            source: Some(steve_store::DecisionSource::Revision {
                revision: body.head,
            }),
            wait: None,
            card: Some(merge_card),
        })?;
        Ok(axum::Json(decision.id))
    })
}

pub(crate) fn merge_ready(pr: &PrRow) -> bool {
    pr.state == "open"
        && !pr.draft
        && pr.checks_state == "success"
        && pr.review_state != "changes_requested"
        && pr.mergeable.as_deref() == Some("clean")
}

/// Picks a non-empty, validated `base.ref` from a live GitHub pull-request response, falling back
/// to the locally cached base branch when absent or invalid.
fn live_pr_base_ref<'a>(body: &'a Value, fallback: &'a str) -> &'a str {
    body["base"]["ref"]
        .as_str()
        .map(str::trim)
        .filter(|b| !b.is_empty() && steve_types::validate_git_branch_name(b).is_ok())
        .unwrap_or(fallback)
}

/// Merges only the head shown when the owner opened the approval.
struct PrMergeDecisions(Slot);

impl DecisionHandler for PrMergeDecisions {
    fn resolve(&self, tx: &mut W<'_>, cx: &DecisionCx, d: &Decision) -> ApiResult<DecisionOutcome> {
        let gh = self.0.need()?;
        if cx.choice != "yes" && cx.choice != "no" {
            return Err(ApiError::invalid("choice"));
        }
        if !steve_store::approval::release_owner(tx, cx.ws, cx.actor)? {
            return Err(ApiError::forbidden(
                "only the owner can answer a pull request merge card",
            ));
        }
        let pr =
            steve_store::github::pr_get(tx, &d.subject_id)?.filter(|p| p.workspace_id == cx.ws);
        if cx.choice == "yes" {
            let pr = pr.as_ref().ok_or_else(|| ApiError::not_found("PR"))?;
            if pr.state != "open" {
                return Err(ApiError::conflict(steve_i18n::t!("github.pr.closed")));
            }
            if pr.item_id != d.item_id {
                return Err(ApiError::conflict("pull request association changed"));
            }
            if let Some(item) = d.item_id.as_deref()
                && steve_store::item_repo::open_cycle(tx, cx.ws, item)?.is_none()
            {
                return Err(ApiError::conflict("item cycle is closed"));
            }
            if !merge_ready(pr) || pr.head_sha != d.draft {
                return Err(ApiError::conflict(steve_i18n::t!("github.pr.new_commits")));
            }
        }
        let mut out = choice_result(cx);
        if let Some(pr) = pr.as_ref() {
            out["sha"] = json!(pr.head_sha);
        }
        if cx.choice == "yes" || d.session_id.is_some() {
            effects::queue(tx, &gh, cx.ws, &d.id, effects::MERGE)?;
        }
        Ok(out.into())
    }

    fn before_undo(&self, _tx: &mut W<'_>, _d: &Decision) -> ApiResult<()> {
        Err(ApiError::rule(steve_i18n::t!("github.decision.no_undo")))
    }
}

/// Parses `(repo_id, run_ids)` from a `gh_ci_rerun` decision draft or settled result JSON.
fn rerun_target_from_json(v: &Value) -> (Option<String>, Vec<i64>) {
    let repo_id = v["repo_id"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let mut run_ids = Vec::new();
    if let Some(arr) = v["run_ids"].as_array() {
        for n in arr.iter().filter_map(Value::as_i64) {
            if n > 0 && !run_ids.contains(&n) {
                run_ids.push(n);
            }
        }
    }
    (repo_id, run_ids)
}

/// Re-runs failed GitHub Actions workflow jobs when the owner approves an infrastructure rerun
/// proposal card (`subject_type = "gh_ci_rerun"`).
struct CiRerunDecisions(Slot);

impl DecisionHandler for CiRerunDecisions {
    fn resolve(&self, tx: &mut W<'_>, cx: &DecisionCx, d: &Decision) -> ApiResult<DecisionOutcome> {
        let gh = self.0.need()?;
        if cx.choice == "yes" && !steve_store::UserRows(tx).is_hub_admin(cx.actor)? {
            return Err(ApiError::forbidden(steve_i18n::t!(
                "github.ci.rerun_only_owner"
            )));
        }
        let draft_val: Value = serde_json::from_str(&d.draft).unwrap_or(Value::Null);
        let (repo_id, run_ids) = rerun_target_from_json(&draft_val);
        let mut out = choice_result(cx);
        if cx.choice == "yes" {
            let repo_id = repo_id.ok_or_else(|| ApiError::not_found("repository"))?;
            let repo = steve_store::github::repo_get(tx, &repo_id)?
                .filter(|r| r.workspace_id == cx.ws && r.enabled)
                .ok_or_else(|| ApiError::not_found("repository"))?;
            if run_ids.is_empty() {
                return Err(ApiError::conflict(steve_i18n::t!(
                    "github.ci.rerun_no_runs"
                )));
            }
            out["repo_id"] = json!(repo.id);
            out["run_ids"] = json!(run_ids);
            effects::queue(tx, &gh, cx.ws, &d.id, effects::RERUN)?;
        }
        Ok(out.into())
    }

    fn before_undo(&self, _tx: &mut W<'_>, _d: &Decision) -> ApiResult<()> {
        Err(ApiError::rule(steve_i18n::t!("github.decision.no_undo")))
    }
}

pub(crate) enum RerunExecOutcome {
    Done {
        done: Vec<i64>,
        reconciled: bool,
        partial_error: Option<String>,
    },
    Failed {
        error: String,
    },
    Unknown {
        error: String,
    },
}

/// Shared execution loop for `POST /repos/{owner}/{repo}/actions/runs/{run}/rerun-failed-jobs`:
/// reconciles previously queued runs when `reconcile` is true, records partial progress after each
/// workflow run, and surfaces transient/network failures separately from permanent refusals.
pub(crate) async fn execute_rerun_failed_jobs(
    conn: &crate::api::GhConn,
    repo_full_name: &str,
    run_ids: &[i64],
    reconcile: bool,
    completed: &mut std::collections::BTreeSet<i64>,
    mut on_sending: impl FnMut(),
    mut on_progress: impl FnMut(&[i64]),
) -> RerunExecOutcome {
    let mut reconciled_any = false;
    let mut first_error: Option<String> = None;
    for &run in run_ids {
        if completed.contains(&run) {
            continue;
        }
        if reconcile {
            let status_path = format!("/repos/{repo_full_name}/actions/runs/{run}");
            match conn.get(&status_path).await {
                Ok(run_body) => {
                    if matches!(
                        run_body["status"].as_str(),
                        Some("queued" | "in_progress" | "requested" | "waiting" | "pending")
                    ) {
                        completed.insert(run);
                        reconciled_any = true;
                        let done_list: Vec<i64> = completed.iter().copied().collect();
                        on_progress(&done_list);
                        continue;
                    }
                }
                Err(
                    err @ (GhError::Network
                    | GhError::Decode
                    | GhError::Unreachable
                    | GhError::RateLimited { .. }),
                ) => {
                    return RerunExecOutcome::Unknown {
                        error: err.to_string(),
                    };
                }
                Err(GhError::Status { status, .. }) if status >= 500 => {
                    return RerunExecOutcome::Unknown {
                        error: format!("GitHub 返回 {status}"),
                    };
                }
                Err(_) => {}
            }
        }
        on_sending();
        let path = format!("/repos/{repo_full_name}/actions/runs/{run}/rerun-failed-jobs");
        match conn.post(&path, &json!({})).await {
            Ok(_) => {
                completed.insert(run);
                let done_list: Vec<i64> = completed.iter().copied().collect();
                on_progress(&done_list);
            }
            Err(
                err @ (GhError::Network
                | GhError::Decode
                | GhError::Unreachable
                | GhError::RateLimited { .. }),
            ) => {
                return RerunExecOutcome::Unknown {
                    error: err.to_string(),
                };
            }
            Err(GhError::Status { status, .. }) if status >= 500 => {
                return RerunExecOutcome::Unknown {
                    error: format!("GitHub 返回 {status}"),
                };
            }
            Err(err) => {
                tracing::warn!(repo = %repo_full_name, run, error = %err, "github ci rerun failed");
                first_error.get_or_insert_with(|| {
                    steve_i18n::t!("github.panel.rerun_failed", error = err)
                });
            }
        }
    }
    if completed.is_empty() {
        return RerunExecOutcome::Failed {
            error: first_error.unwrap_or_else(|| steve_i18n::t!("github.ci.rerun_no_runs")),
        };
    }
    let done: Vec<i64> = completed.iter().copied().collect();
    RerunExecOutcome::Done {
        done,
        reconciled: reconciled_any,
        partial_error: first_error,
    }
}

impl GitHub {
    /// Executes an approved `gh_ci_rerun` decision by calling GitHub's `rerun-failed-jobs`
    /// endpoint for every recorded failing Actions workflow run. Persists completed `run_id`s
    /// incrementally and reconciles run status on retries so partial network failures resume
    /// cleanly without re-POSTing already-restarted runs.
    pub(crate) async fn rerun_failed_jobs(
        &self,
        d: &Decision,
        e: &steve_store::github::EffectRow,
        reconcile: bool,
    ) -> Ran {
        let ws = d.workspace_id.clone();
        let (repo_id, run_ids) = rerun_target_from_json(&d.result);
        let Some(repo_id) = repo_id else {
            return Ran::Failed("批准里没有仓库编号".into());
        };
        if run_ids.is_empty() {
            return Ran::Failed(steve_i18n::t!("github.ci.rerun_no_runs"));
        }
        let repo = match self.store().read(|c| {
            steve_store::github::repo_get(c, &repo_id)
                .map(|opt| opt.filter(|r| r.workspace_id == ws && r.enabled))
                .map_err(ApiError::from)
        }) {
            Ok(Some(r)) => r,
            Ok(None) => return Ran::Failed("仓库已经取消关联".into()),
            Err(e) => return Ran::Unknown(e.to_string()),
        };
        let conn = match self.effect_conn(&ws, &repo.connection_id) {
            Ok(c) => c,
            Err(f) => {
                return f.ran().unwrap_or_else(|| {
                    Ran::Failed(steve_i18n::t!("github.panel.rerun_failed", error = f))
                });
            }
        };
        let mut completed: std::collections::BTreeSet<i64> = e.result["rerun_done"]
            .as_array()
            .map(|arr| arr.iter().filter_map(Value::as_i64).collect())
            .unwrap_or_default();
        let (done_list, reconciled_any) = match execute_rerun_failed_jobs(
            &conn,
            &repo.full_name,
            &run_ids,
            reconcile,
            &mut completed,
            || {
                let _ = self.effect_sending(&d.id);
            },
            |done_list| {
                let _ = self.effect_intent(&d.id, &json!({"tried": true, "rerun_done": done_list}));
            },
        )
        .await
        {
            RerunExecOutcome::Done {
                done, reconciled, ..
            } => (done, reconciled),
            RerunExecOutcome::Failed { error } => {
                metrics::counter!("steve_github_ci_rerun_total", "outcome" => "failed")
                    .increment(1);
                return Ran::Failed(error);
            }
            RerunExecOutcome::Unknown { error } => {
                metrics::counter!("steve_github_ci_rerun_total", "outcome" => "unknown")
                    .increment(1);
                return Ran::Unknown(error);
            }
        };
        let done = done_list.len();
        let outcome = if reconciled_any { "reconciled" } else { "done" };
        metrics::counter!("steve_github_ci_rerun_total", "outcome" => outcome).increment(1);
        let actor = d
            .resolved_by
            .as_deref()
            .or_else(|| d.result["decided_by"].as_str())
            .unwrap_or("owner")
            .to_owned();
        match self.store().write(|tx| {
            tx.audit(
                &ws,
                &actor,
                "github.ci_rerun",
                &d.id,
                &json!({"repo": repo.full_name, "runs": run_ids, "rerun_done": done_list, "reran": done}),
            )
            .map_err(ApiError::from)?;
            let msg = steve_i18n::t!("github.ci.rerun_done", repo = repo.full_name, n = done);
            let notice_params = json!({
                "repo": repo.full_name,
                "n": done,
                "decision_id": d.id,
                "runs": done_list,
            });
            steve_store::notify::post_coded_in(
                tx,
                &ws,
                "system",
                steve_store::notify::NoticeClass::success(d.item_id.as_deref()),
                &msg,
                crate::ci_triage::CI_RERUN_DONE_NOTICE_CODE,
                &notice_params,
            )
            .map_err(ApiError::from)?;
            Ok::<_, ApiError>(())
        }) {
            Ok(()) => crate::ci_triage::NoticeMetric::emitted(
                crate::ci_triage::GithubNoticeCode::CiRerunDone,
            )
            .record(),
            Err(err) => {
                tracing::warn!(
                    workspace_id = %ws,
                    repo = %repo.full_name,
                    error = %err,
                    "failed to record github ci rerun audit and notice"
                );
                crate::ci_triage::NoticeMetric::write_failed(
                    crate::ci_triage::GithubNoticeCode::CiRerunDone,
                )
                .record();
            }
        }
        Ran::Done(
            json!({"repo": repo.full_name, "runs": run_ids, "rerun_done": done_list, "reran": done}),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decision(draft: &str, result: Value) -> Decision {
        Decision {
            revision: 1,
            source_revision: None,
            question_template: None,
            id: "dec_1".into(),
            workspace_id: "default".into(),
            kind: "approve".into(),
            subject_type: PR_OPEN.into(),
            subject_id: "ST-1".into(),
            item_id: Some("ST-1".into()),
            session_id: None,
            question: String::new(),
            draft: draft.into(),
            options: OPTIONS.map(String::from).to_vec(),
            status: steve_types::DecisionStatus::Resolved,
            result,
            requested_by: "owner".into(),
            created: 0,
            resolved: None,
            undo: None,
            resolved_by: None,
            card: None,
            wait: steve_types::WaitContract::bounded(
                steve_types::WaitOwner::Owner,
                0,
                steve_types::wait::WAIT_LIMIT_DECISION_MS,
                steve_types::WaitTimeoutAction::Close,
            )
            .unwrap(),
        }
    }

    #[test]
    fn title_and_body_from_the_answer_or_the_draft() {
        let d = decision(
            "修复返回\n\n摘要\n\nST-1 · 由 Steve 开出",
            json!({"choice": "yes"}),
        );
        assert_eq!(
            title_body(&d),
            ("修复返回".into(), "摘要\n\nST-1 · 由 Steve 开出".into())
        );
        let d = decision(
            "x\n\ny",
            json!({"choice": "yes", "text": "  新标题 \n新正文"}),
        );
        assert_eq!(title_body(&d), ("新标题".into(), "新正文".into()));
    }

    fn repo_row(full_name: &str, private: bool) -> RepoRow {
        let (owner, name) = full_name.split_once('/').unwrap_or(("acme", full_name));
        RepoRow {
            id: "ghr_1".into(),
            workspace_id: "default".into(),
            connection_id: "conn_1".into(),
            gh_id: 1,
            owner: owner.into(),
            name: name.into(),
            full_name: full_name.into(),
            default_branch: "main".into(),
            private,
            project_id: Some("prj_1".into()),
            ingest: "poll".into(),
            hook_id: None,
            last_delivery: None,
            poll_state: json!({}),
            settings: json!({}),
            enabled: true,
            revision: 1,
            created: 0,
            updated: 0,
        }
    }

    #[test]
    fn issue_approval_snapshot_rejects_missing_repo_rebind_and_public_escalation() {
        let mut d = decision("Title\n\nBody", json!({"choice": "yes"}));
        d.subject_type = ISSUE_OPEN.into();
        let private_repo = repo_row("acme/demo", true);
        let public_repo = repo_row("acme/demo", false);

        // Missing snapshot refuses definitely.
        let err = verify_issue_approval_snapshot(&d, &private_repo).unwrap_err();
        assert_eq!(err.why, crate::effects::Why::Refused);

        // Private approval matches private repo (case-insensitive) and returns labels.
        d.question_template = Some(steve_types::DecisionPrompt::OpenGithubIssue {
            repo: "Acme/Demo".into(),
            title: "Title".into(),
            public_repo: false,
            labels: vec!["bug".into()],
            pat_login: None,
            disclosure_warning: None,
        });
        assert_eq!(
            verify_issue_approval_snapshot(&d, &private_repo).unwrap(),
            (false, vec!["bug".into()])
        );

        // Rebound repository refuses definitely.
        let other_repo = repo_row("acme/other", true);
        let err = verify_issue_approval_snapshot(&d, &other_repo).unwrap_err();
        assert_eq!(err.why, crate::effects::Why::Refused);
        assert!(err.message.contains("acme/other"), "{}", err.message);

        // Private→public escalation refuses definitely.
        let err = verify_issue_approval_snapshot(&d, &public_repo).unwrap_err();
        assert_eq!(err.why, crate::effects::Why::Refused);
        assert!(err.message.contains("公开仓库"), "{}", err.message);

        // Public approval permits public repo and also permits narrowing public→private.
        d.question_template = Some(steve_types::DecisionPrompt::OpenGithubIssue {
            repo: "acme/demo".into(),
            title: "Title".into(),
            public_repo: true,
            labels: vec!["enhancement".into()],
            pat_login: None,
            disclosure_warning: None,
        });
        assert_eq!(
            verify_issue_approval_snapshot(&d, &public_repo).unwrap(),
            (true, vec!["enhancement".into()])
        );
        assert_eq!(
            verify_issue_approval_snapshot(&d, &private_repo).unwrap(),
            (true, vec!["enhancement".into()])
        );
    }

    #[test]
    fn encode_branch_path_percent_encodes_slashes_and_reserved_bytes() {
        assert_eq!(encode_branch_path("main"), "main");
        assert_eq!(encode_branch_path("release/v2"), "release%2Fv2");
        assert_eq!(encode_branch_path("main/protection"), "main%2Fprotection");
        assert_eq!(encode_branch_path("feat#1?x=1%20"), "feat%231%3Fx%3D1%2520");
        assert_eq!(
            encode_query_component("org:release/v2"),
            "org%3Arelease%2Fv2"
        );
    }

    #[test]
    fn verify_pr_approval_snapshot_requires_matching_repo_and_valid_base() {
        let mut d = decision("PR Title\n\nBody", json!({ "choice": "yes" }));
        d.subject_type = PR_OPEN.into();
        let repo = repo_row("acme/demo", true);

        let missing = verify_pr_approval_snapshot(&d, &repo).unwrap_err();
        assert_eq!(missing.why, crate::effects::Why::Refused);

        d.question_template = Some(steve_types::DecisionPrompt::OpenGithubPullRequest {
            repo: "acme/other".into(),
            base: "staging".into(),
            base_source: steve_types::PullRequestBaseSource::Project,
            title: "PR Title".into(),
            draft: true,
            pat_login: None,
        });
        let wrong_repo = verify_pr_approval_snapshot(&d, &repo).unwrap_err();
        assert_eq!(wrong_repo.why, crate::effects::Why::Refused);

        d.question_template = Some(steve_types::DecisionPrompt::OpenGithubPullRequest {
            repo: "acme/demo".into(),
            base: "origin/staging".into(),
            base_source: steve_types::PullRequestBaseSource::Explicit,
            title: "PR Title".into(),
            draft: false,
            pat_login: Some("octocat".into()),
        });
        let bad_base = verify_pr_approval_snapshot(&d, &repo).unwrap_err();
        assert_eq!(bad_base.why, crate::effects::Why::Refused);

        d.question_template = Some(steve_types::DecisionPrompt::OpenGithubPullRequest {
            repo: "acme/demo".into(),
            base: "release/v2".into(),
            base_source: steve_types::PullRequestBaseSource::Explicit,
            title: "PR Title".into(),
            draft: false,
            pat_login: Some("octocat".into()),
        });
        assert_eq!(
            verify_pr_approval_snapshot(&d, &repo).unwrap(),
            (
                "release/v2".to_string(),
                steve_types::PullRequestBaseSource::Explicit,
                false
            )
        );
    }

    #[test]
    fn live_pr_base_ref_prefers_valid_live_base_and_falls_back() {
        assert_eq!(
            live_pr_base_ref(&json!({ "base": { "ref": "release/v2" } }), "main"),
            "release/v2"
        );
        assert_eq!(
            live_pr_base_ref(&json!({ "base": { "ref": "  main  " } }), "dev"),
            "main"
        );
        assert_eq!(
            live_pr_base_ref(&json!({ "base": { "ref": "" } }), "main"),
            "main"
        );
        assert_eq!(
            live_pr_base_ref(&json!({ "base": { "ref": "origin/main" } }), "main"),
            "main"
        );
        assert_eq!(
            live_pr_base_ref(&json!({ "base": { "ref": "bad..ref" } }), "main"),
            "main"
        );
        assert_eq!(live_pr_base_ref(&json!({}), "main"), "main");
    }
}
