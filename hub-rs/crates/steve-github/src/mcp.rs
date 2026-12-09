//! MCP tools for agents: `steve_github_status`, `steve_github_ci_log`,
//! `steve_github_comment`, `steve_github_open_pr`, `steve_github_open_issue`.
//!
//! The tools are always listed; each call first checks that the session's item belongs to a
//! project linked to a repository, or has a linked PR — otherwise [`NOT_LINKED`]. Status and logs
//! read only; a comment posts directly only under a `github.comment` grant, otherwise it (and every
//! PR request) opens a decision and ends the turn.
//!
//! Serving them is the integrator's (like the vault tools): list [`tools`] after the Steve tools,
//! route names for which [`handles`] is true to [`call`] with the session's
//! [`McpCx`]; when the result has `awaiting_approval`, mark the session pending=approval and set
//! the item's `now` exactly as for `steve_request_approval` (the text already ends with END).

use std::collections::HashSet;
use std::sync::LazyLock;

use serde_json::{Value, json};
use steve_modules::ApiError;
use steve_modules::contacts::mcp::McpCx;
use steve_modules::outbound::{self, Audience, CheckCx, Verdict};
use steve_modules::vault::mcp::ToolOut;
use steve_modules::vault::r#use::END;
use steve_store::base::DecisionKind;
use steve_store::{Item, NewDecision};
use steve_types::{DecisionPrompt, OutboundDisclosureWarning};

use crate::GitHub;
use crate::accept::{self, ISSUE_OPEN, OPTIONS, PR_MERGE, PR_OPEN};
use crate::adapters::{github_app, github_pat};
use crate::comment::{self, BODY_MAX, Target};
use crate::repos::check_state;
use crate::resolve::{ProjectRepoResolution, UnlinkedReason};
use crate::sync::latest_checks;
use steve_store::github::CheckRow;
use steve_store::github::PrRow;
use steve_store::github::RepoRow;
use steve_types::{BotActionKind, PreauthorizationVerdict, PreauthorizedActionClass};

pub const STATUS: &str = "steve_github_status";
pub const CI_LOG: &str = "steve_github_ci_log";
pub const COMMENT: &str = "steve_github_comment";
pub const OPEN_PR: &str = "steve_github_open_pr";
pub const MERGE_PR: &str = "steve_github_merge_pr";
pub const OPEN_ISSUE: &str = "steve_github_open_issue";

/// The answer when the session's item has nothing to do with GitHub, verbatim.
pub const NOT_LINKED: &str = "This item is not linked to a GitHub repository.";
/// Characters of one log answer.
pub const LOG_MAX: usize = 20_000;
/// Lines kept around each error line, and at the end.
pub const LOG_CONTEXT: usize = 20;
pub const LOG_TAIL: usize = 200;
/// Bytes of a log downloaded (the end is kept).
const LOG_DOWNLOAD: usize = 8 << 20;
const TITLE_MAX: usize = 256;
const MAX_ISSUE_LABELS: usize = 20;
const MAX_LABEL_LEN: usize = 64;
const STATUS_OPEN_ISSUES_LIMIT: usize = 10;
const INTERNAL: &str = "Steve could not do this right now. Try again later.";

static TOOLS: LazyLock<Vec<Value>> = LazyLock::new(|| {
    let schema = |props: Value, required: &[&str]| {
        json!({
            "$schema": "http://json-schema.org/draft-07/schema#",
            "type": "object",
            "properties": props,
            "required": required,
        })
    };
    vec![
        json!({
            "name": STATUS,
            "description": "Show the pull requests and CI checks linked to this item.",
            "inputSchema": {
                "$schema": "http://json-schema.org/draft-07/schema#",
                "type": "object",
                "properties": {}
            }
        }),
        json!({
            "name": CI_LOG,
            "description": "Read the log of a failed CI job on this item's pull request.",
            "inputSchema": schema(
                json!({"job": {"type": "string", "description": "a check name or job ID from the status action of steve_github_read"}}),
                &["job"],
            )
        }),
        json!({
            "name": COMMENT,
            "description": "Post a comment on this item's pull request or issue. The user approves it first unless they granted you permission.",
            "inputSchema": schema(
                json!({
                    "body": {"type": "string"},
                    "target": {"type": "string", "enum": ["pr", "issue"]},
                    "number": {"type": "number"}
                }),
                &["body"],
            )
        }),
        json!({
            "name": OPEN_PR,
            "description": "Push this item's branch and open a pull request. Public repositories run directly when workspace pre-authorization allows `public_repo_push`; otherwise requests owner approval.",
            "inputSchema": schema(
                json!({
                    "title": {"type": "string"},
                    "body": {"type": "string"},
                    "draft": {"type": "boolean", "description": "default true"},
                    "base": {"type": "string", "description": "target base branch on GitHub; defaults to the project integration branch or repository default branch"}
                }),
                &["title", "body"],
            )
        }),
        json!({
            "name": MERGE_PR,
            "description": "Merge a ready pull request linked to this item (requires passing checks, clean mergeable state, and no requested changes). Configured plugin repositories run directly when workspace pre-authorization allows `plugin_repo_merge`; otherwise requests owner approval.",
            "inputSchema": schema(
                json!({
                    "number": {"type": "number", "description": "Optional pull request number; defaults to this item's open pull request"}
                }),
                &[],
            )
        }),
        json!({
            "name": OPEN_ISSUE,
            "description": "Ask the user to open a GitHub issue in this item's linked repository (for example when the repository requires `Closes #N` before opening a pull request). Inspect linked or open issues via `steve_github_read` first and reuse an existing issue when possible; the user approves the draft before Steve creates it.",
            "inputSchema": schema(
                json!({
                    "title": {"type": "string", "description": "One-line issue title"},
                    "body": {"type": "string", "description": "Issue body (Markdown)"},
                    "labels": {
                        "type": "array",
                        "items": {"type": "string"},
                        "description": "Optional repository labels to attach"
                    }
                }),
                &["title", "body"],
            )
        }),
    ]
});

/// The tool definitions, `[{name, description, inputSchema}]`, in listing order.
pub fn tools() -> &'static [Value] {
    &TOOLS
}

/// Is `name` one of this module's tools?
pub fn handles(name: &str) -> bool {
    matches!(
        name,
        STATUS | CI_LOG | COMMENT | OPEN_PR | MERGE_PR | OPEN_ISSUE
    )
}

/// Tools that only read (safe to auto-allow in the harness, like steve-acp's `OWN_TOOLS`). The
/// other two have outward effects only after your approval (or grant), and end the turn.
pub const READ_ONLY: [&str; 2] = [STATUS, CI_LOG];

fn received(v: Option<&Value>) -> &'static str {
    match v {
        None => "undefined",
        Some(Value::Null) => "null",
        Some(Value::Bool(_)) => "boolean",
        Some(Value::Number(_)) => "number",
        Some(Value::String(_)) => "string",
        Some(Value::Array(_)) => "array",
        Some(Value::Object(_)) => "object",
    }
}

/// zod-style argument errors, like the other tools.
fn validate(tool: &str, args: &Value, fields: &[(&str, bool, &str)]) -> Result<(), String> {
    let mut issues = Vec::new();
    for (k, required, ty) in fields {
        let v = args.get(*k);
        let ok = match (v, *ty) {
            (None, _) => !required,
            (Some(Value::String(_)), "string") => true,
            (Some(Value::Number(_)), "number") => true,
            (Some(Value::Bool(_)), "boolean") => true,
            (Some(Value::Array(arr)), "string_array") => arr.iter().all(Value::is_string),
            _ => false,
        };
        if !ok {
            issues.push(format!(
                "Invalid input: expected {ty}, received {} at {k}",
                received(v)
            ));
        }
    }
    if let Some(t) = args.get("target").and_then(Value::as_str)
        && tool == COMMENT
        && t != "pr"
        && t != "issue"
    {
        issues.push(format!(
            "Invalid option: expected one of \"pr\"|\"issue\" at target (received \"{t}\")"
        ));
    }
    if issues.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "MCP error -32602: Input validation error: Invalid arguments for tool {tool}: {}",
            issues.join("\n")
        ))
    }
}

fn s<'a>(args: &'a Value, k: &str) -> &'a str {
    args.get(k).and_then(Value::as_str).unwrap_or_default()
}

fn internal(e: impl std::fmt::Display) -> String {
    tracing::error!(error = %e, "github tool failed");
    INTERNAL.into()
}

fn resolve_err(e: crate::resolve::ResolveError) -> String {
    tracing::error!(error = ?e, "github repo resolution failed");
    INTERNAL.into()
}

fn out(text: impl Into<String>) -> ToolOut {
    ToolOut {
        text: text.into(),
        awaiting_approval: false,
    }
}

/// What the session's item has on GitHub.
struct Linked {
    item: Item,
    /// The repo of the item's project, when linked and enabled.
    project_repo: Option<RepoRow>,
    /// Why `project_repo` could not be resolved when existing PRs keep reads partially usable.
    unlinked_reason: Option<UnlinkedReason>,
    /// The item's PRs with their repos: open first, then the newest.
    prs: Vec<(RepoRow, PrRow)>,
}

enum LinkedOutcome {
    Found(Linked),
    Unlinked(UnlinkedReason),
}

fn unlinked_message(reason: Option<&UnlinkedReason>) -> String {
    reason.map_or_else(|| NOT_LINKED.to_string(), UnlinkedReason::message)
}

impl Linked {
    /// Every repo involved: the project's, then those of the PRs.
    fn repos(&self) -> Vec<&RepoRow> {
        let mut v: Vec<&RepoRow> = self.project_repo.iter().collect();
        for (r, _) in &self.prs {
            if !v.iter().any(|x| x.id == r.id) {
                v.push(r);
            }
        }
        v
    }
}

fn active_github_conn_ids(
    c: &mut impl steve_store::Read,
    ws: &str,
) -> steve_store::Result<HashSet<String>> {
    Ok(steve_store::connections::Connections::new(c)
        .sources_in_workspace_for_adapters(ws, &[github_app::ID, github_pat::ID])?
        .into_iter()
        .map(|conn| conn.id)
        .collect())
}

async fn linked(gh: &GitHub, cx: &McpCx) -> Result<LinkedOutcome, String> {
    let (item_opt, resolution) = gh
        .resolve_item_repo(&cx.ws, &cx.user, cx.item_id.as_deref())
        .await
        .map_err(resolve_err)?;
    let (project_repo, unlinked_reason) = match resolution {
        ProjectRepoResolution::Direct(r) => (Some(r), None),
        ProjectRepoResolution::Unlinked(reason) => (None, Some(reason)),
    };
    let Some(item) = item_opt else {
        return Ok(LinkedOutcome::Unlinked(
            unlinked_reason.unwrap_or(UnlinkedReason::ItemNotFound),
        ));
    };
    let ws = cx.ws.clone();
    let item_id = item.id.clone();
    let prs = gh
        .store()
        .read(move |c| {
            let active_conn_ids = active_github_conn_ids(c, &ws)?;
            let mut prs = Vec::new();
            for p in crate::link::prs_for_item(c, &ws, &item_id)? {
                if let Some(r) = steve_store::github::repo_get(c, &p.repo_id)?
                    && active_conn_ids.contains(&r.connection_id)
                {
                    prs.push((r, p));
                }
            }
            prs.sort_by_key(|(_, p)| (p.state != "open", -p.updated));
            Ok::<_, ApiError>(prs)
        })
        .map_err(internal)?;
    if project_repo.is_none() && prs.is_empty() {
        return Ok(LinkedOutcome::Unlinked(
            unlinked_reason.unwrap_or(UnlinkedReason::NoProject),
        ));
    }
    Ok(LinkedOutcome::Found(Linked {
        item,
        project_repo,
        unlinked_reason,
        prs,
    }))
}

/// Runs one tool. `Err` is the `isError` text (steve-mcp's convention).
pub async fn call(gh: &GitHub, cx: &McpCx, name: &str, args: &Value) -> Result<ToolOut, String> {
    let fields: &[(&str, bool, &str)] = match name {
        STATUS => &[],
        CI_LOG => &[("job", true, "string")],
        COMMENT => &[
            ("body", true, "string"),
            ("target", false, "string"),
            ("number", false, "number"),
        ],
        OPEN_PR => &[
            ("title", true, "string"),
            ("body", true, "string"),
            ("draft", false, "boolean"),
            ("base", false, "string"),
        ],
        MERGE_PR => &[("number", false, "number")],
        OPEN_ISSUE => &[
            ("title", true, "string"),
            ("body", true, "string"),
            ("labels", false, "string_array"),
        ],
        _ => return Err(format!("MCP error -32602: Tool {name} not found")),
    };
    validate(name, args, fields)?;
    let l = match linked(gh, cx).await? {
        LinkedOutcome::Found(l) => l,
        LinkedOutcome::Unlinked(reason) => {
            return match name {
                STATUS => Ok(out(&reason.message())),
                _ => Err(reason.message()),
            };
        }
    };
    let r = match name {
        STATUS => status(gh, &l).map(out),
        CI_LOG => ci_log(gh, cx, &l, s(args, "job")).await.map(out),
        COMMENT => {
            let number = args.get("number").and_then(Value::as_f64);
            let issue = s(args, "target") == "issue";
            comment_tool(gh, cx, &l, s(args, "body"), issue, number).await
        }
        OPEN_ISSUE => {
            let labels: Vec<String> = args
                .get("labels")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default();
            open_issue(gh, cx, &l, s(args, "title"), s(args, "body"), labels).await
        }
        MERGE_PR => merge_pr(gh, cx, &l, args.get("number")).await,
        _ => {
            let draft = args.get("draft").and_then(Value::as_bool).unwrap_or(true);
            let base = args.get("base").and_then(Value::as_str);
            open_pr(gh, cx, &l, s(args, "title"), s(args, "body"), draft, base).await
        }
    };
    if let Err(e) = &r {
        tracing::info!(tool = name, error = %e, "github tool refused");
    }
    r
}

fn icon(k: &CheckRow) -> &'static str {
    match check_state(k) {
        "ok" => "✓",
        "fail" => "✗",
        "skipped" => "–",
        _ => "…",
    }
}

fn sha7(sha: &str) -> &str {
    sha.get(..7).unwrap_or(sha)
}

/// `steve_github_status`.
fn status(gh: &GitHub, l: &Linked) -> Result<String, String> {
    let ws = &l.item.workspace_id;
    let (linked_issues, open_repo_issues) = gh
        .store()
        .read(|c| {
            let active_conn_ids = active_github_conn_ids(c, ws)?;
            let mut linked_issues = Vec::new();
            for i in steve_store::github::issues_of_item(c, ws, &l.item.id)? {
                if let Some(r) = steve_store::github::repo_get(c, &i.repo_id)?
                    && active_conn_ids.contains(&r.connection_id)
                {
                    linked_issues.push((r, i));
                }
            }
            let open_repo_issues = match &l.project_repo {
                Some(r) => steve_store::github::issues(c, ws, Some(&r.id), Some("open"))?
                    .into_iter()
                    .filter(|i| !linked_issues.iter().any(|(_, li)| li.id == i.id))
                    .take(STATUS_OPEN_ISSUES_LIMIT)
                    .collect(),
                None => Vec::new(),
            };
            Ok::<_, ApiError>((linked_issues, open_repo_issues))
        })
        .map_err(internal)?;

    let mut issue_sections = Vec::new();
    if !linked_issues.is_empty() {
        let mut lines = vec!["Linked issues:".to_string()];
        for (r, i) in &linked_issues {
            lines.push(format!(
                "- {}#{} {} · {} · {}",
                r.full_name, i.number, i.title, i.state, i.url
            ));
        }
        issue_sections.push(lines.join("\n"));
    }
    if let Some(r) = &l.project_repo
        && !open_repo_issues.is_empty()
    {
        let mut lines = vec![format!(
            "Open issues in {} (reuse `Closes #N` when applicable):",
            r.full_name
        )];
        for i in &open_repo_issues {
            lines.push(format!("- #{} {} · {}", i.number, i.title, i.url));
        }
        issue_sections.push(lines.join("\n"));
    }

    if l.prs.is_empty() {
        let r = l
            .project_repo
            .as_ref()
            .ok_or_else(|| unlinked_message(l.unlinked_reason.as_ref()))?;
        let integration_branch = gh
            .store()
            .read(|c| match l.item.project_id.as_deref() {
                Some(pid) => Ok(steve_store::projects::project(c, ws, pid)?
                    .and_then(|p| p.default_branch)
                    .map(|b| b.trim().to_string())
                    .filter(|b| !b.is_empty())),
                None => Ok::<_, ApiError>(None),
            })
            .map_err(internal)?;
        let branch_summary = match integration_branch.as_deref() {
            Some(integration) if integration != r.default_branch => format!(
                "integration branch {integration}, repository default branch {}",
                r.default_branch
            ),
            Some(integration) => format!("integration branch {integration}"),
            None => format!("default branch {}", r.default_branch),
        };
        let mut s = format!(
            "No pull request is linked to this item yet. Repository {} ({branch_summary}).",
            r.full_name
        );
        if let Some(b) = l.item.branch.as_deref().filter(|b| !b.is_empty()) {
            s.push_str(&format!(" This item's branch: {b}."));
        }
        if !issue_sections.is_empty() {
            s.push_str("\n\n");
            s.push_str(&issue_sections.join("\n\n"));
        }
        return Ok(s);
    }
    let mut blocks = Vec::new();
    for (r, p) in &l.prs {
        let rows = gh
            .store()
            .read(|c| {
                steve_store::github::checks_for_sha(c, &r.id, &p.head_sha).map_err(ApiError::from)
            })
            .map_err(internal)?;
        let state = if p.draft && p.state == "open" {
            "open (draft)"
        } else {
            p.state.as_str()
        };
        let mut lines = vec![format!(
            "#{} {} · {state} · head {}@{} · checks: {}",
            p.number,
            p.title,
            p.head_ref,
            sha7(&p.head_sha),
            p.checks_state
        )];
        if l.repos().len() > 1 {
            lines.push(format!("repository: {}", r.full_name));
        }
        for k in latest_checks(&rows) {
            match k.job_id {
                Some(j) => lines.push(format!("{} {} (job {j})", icon(k), k.name)),
                None => lines.push(format!("{} {}", icon(k), k.name)),
            }
        }
        lines.push(format!("review: {}", p.review_state));
        if let Some(m) = &p.mergeable {
            lines.push(format!("mergeable: {m}"));
        }
        blocks.push(lines.join("\n"));
    }
    blocks.extend(issue_sections);
    Ok(blocks.join("\n\n"))
}

/// The check `job` names among the item's PRs (job id, check run id, or name), failed ones first.
fn find_check(
    gh: &GitHub,
    l: &Linked,
    job: &str,
) -> Result<Option<(RepoRow, PrRow, CheckRow)>, String> {
    let job = job.trim().trim_start_matches('#');
    let mut found: Option<(RepoRow, PrRow, CheckRow)> = None;
    for (r, p) in &l.prs {
        let rows = gh
            .store()
            .read(|c| {
                steve_store::github::checks_for_sha(c, &r.id, &p.head_sha).map_err(ApiError::from)
            })
            .map_err(internal)?;
        for k in latest_checks(&rows) {
            let hit = k.job_id.is_some_and(|j| j.to_string() == job)
                || k.ext_id == job
                || k.name.eq_ignore_ascii_case(job);
            if !hit {
                continue;
            }
            let better = match &found {
                None => true,
                Some((_, _, f)) => check_state(f) != "fail" && check_state(k) == "fail",
            };
            if better {
                found = Some((r.clone(), p.clone(), k.clone()));
            }
        }
    }
    Ok(found)
}

fn is_error_line(l: &str) -> bool {
    l.contains("##[error]")
        || l.contains("FAIL")
        || l.contains("panicked")
        || l.to_lowercase().contains("error")
}

/// The part of a log worth reading: every error line with [`LOG_CONTEXT`] lines around it,
/// plus the last [`LOG_TAIL`] lines; gaps shown as `…`; at most [`LOG_MAX`] characters (the end
/// wins).
pub fn excerpt(log: &str) -> String {
    let lines: Vec<&str> = log.lines().collect();
    let n = lines.len();
    let mut keep = vec![false; n];
    for (i, l) in lines.iter().enumerate() {
        if is_error_line(l) {
            for k in &mut keep[i.saturating_sub(LOG_CONTEXT)..(i + LOG_CONTEXT + 1).min(n)] {
                *k = true;
            }
        }
    }
    for k in &mut keep[n.saturating_sub(LOG_TAIL)..] {
        *k = true;
    }
    let mut out = String::new();
    let mut gap = false;
    for (i, l) in lines.iter().enumerate() {
        if keep[i] {
            if gap {
                out.push_str("…\n");
            }
            out.push_str(l);
            out.push('\n');
            gap = false;
        } else {
            gap = true;
        }
    }
    let count = out.chars().count();
    if count > LOG_MAX {
        let tail: String = out.chars().skip(count - (LOG_MAX - 2)).collect();
        out = format!("…\n{tail}");
    }
    out
}

/// `steve_github_ci_log`: the job's log, cut to what matters.
async fn ci_log(gh: &GitHub, cx: &McpCx, l: &Linked, job: &str) -> Result<String, String> {
    if job.trim().is_empty() {
        return Err(
            "Give a check name or job ID from the status action of steve_github_read.".into(),
        );
    }
    let Some((r, p, k)) = find_check(gh, l, job)? else {
        return Err(format!(
            "No check \"{}\" on this item's pull requests. Call steve_github_status.",
            job.trim()
        ));
    };
    let Some(job_id) = k.job_id else {
        return Ok(format!(
            "This check is not from GitHub Actions; open {}.",
            k.url
        ));
    };
    let conn = gh.conn(&cx.ws, &r.connection_id).map_err(internal)?;
    let text = conn
        .get_text(
            &format!("/repos/{}/actions/jobs/{job_id}/logs", r.full_name),
            LOG_DOWNLOAD,
        )
        .await
        .map_err(|e| format!("Could not read the log: {e}"))?;
    Ok(format!(
        "Log of {} (job {job_id}) on PR #{}:\n{}",
        k.name,
        p.number,
        excerpt(&text).trim_end()
    ))
}

/// The PR or issue a comment goes on.
fn comment_target(
    gh: &GitHub,
    l: &Linked,
    issue: bool,
    number: Option<f64>,
) -> Result<Target, String> {
    let ws = &l.item.workspace_id;
    let repos = l.repos();
    let names = repos
        .iter()
        .map(|r| r.full_name.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    let number = number.map(|n| n as i64).filter(|n| *n > 0);
    let subject = gh
        .store()
        .read(|c| {
            Ok::<_, ApiError>(match (issue, number) {
                (false, None) => l.prs.first().map(|(_, p)| p.id.clone()),
                (true, None) => {
                    let active_conn_ids = active_github_conn_ids(c, ws)?;
                    let mut hit = None;
                    for i in steve_store::github::issues_of_item(c, ws, &l.item.id)? {
                        if let Some(r) = steve_store::github::repo_get(c, &i.repo_id)?
                            && active_conn_ids.contains(&r.connection_id)
                        {
                            hit = Some(i.id);
                            break;
                        }
                    }
                    hit
                }
                (false, Some(n)) => {
                    let mut hit = None;
                    for r in &repos {
                        if let Some(p) = steve_store::github::pr_by_number(c, &r.id, n)? {
                            hit = Some(p.id);
                            break;
                        }
                    }
                    hit
                }
                (true, Some(n)) => {
                    let mut hit = None;
                    for r in &repos {
                        if let Some(i) = steve_store::github::issue_by_number(c, &r.id, n)? {
                            hit = Some(i.id);
                            break;
                        }
                    }
                    hit
                }
            })
        })
        .map_err(internal)?;
    let Some(subject) = subject else {
        return Err(match (issue, number) {
            (false, None) => {
                "This item has no pull request yet. Ask for one with steve_github_open_pr.".into()
            }
            (true, None) => format!("No issue is linked to this item. Give its number in {names}."),
            (false, Some(n)) => format!("No pull request #{n} in {names}."),
            (true, Some(n)) => format!("No issue #{n} in {names}."),
        });
    };
    gh.store()
        .read(|c| comment::target(c, ws, &subject))
        .map_err(internal)?
        .ok_or_else(|| INTERNAL.to_string())
}

/// `steve_github_comment`.
async fn comment_tool(
    gh: &GitHub,
    cx: &McpCx,
    l: &Linked,
    body: &str,
    issue: bool,
    number: Option<f64>,
) -> Result<ToolOut, String> {
    if body.trim().is_empty() {
        return Err("The comment is empty.".into());
    }
    if body.chars().count() > BODY_MAX {
        return Err(format!("The comment is longer than {BODY_MAX} characters."));
    }
    let t = comment_target(gh, l, issue, number)?;
    let m = gh.connections().modules().clone();
    gh.agent_comment(&m, cx, t, body).await
}

/// `steve_github_open_pr`: pushes a non-default branch and opens a PR directly when workspace
/// pre-authorization allows `public_repo_push` on a public repository; otherwise opens a
/// `gh_pr_open` owner approval card.
async fn open_pr(
    gh: &GitHub,
    cx: &McpCx,
    l: &Linked,
    title: &str,
    body: &str,
    draft: bool,
    explicit_base: Option<&str>,
) -> Result<ToolOut, String> {
    let r = l
        .project_repo
        .as_ref()
        .ok_or_else(|| unlinked_message(l.unlinked_reason.as_ref()))?;
    let Some(branch) = l.item.branch.as_deref().filter(|b| !b.is_empty()) else {
        return Err("This item has no branch to open a pull request from.".into());
    };
    let title: String = title.trim().chars().take(TITLE_MAX).collect();
    if title.trim().is_empty() || title.contains('\n') {
        return Err("Give a one-line title.".into());
    }
    let project_default_branch = gh
        .store()
        .read(|c| match l.item.project_id.as_deref() {
            Some(pid) => Ok(steve_store::projects::project(c, &cx.ws, pid)?
                .and_then(|p| p.default_branch)
                .map(|b| b.trim().to_string())
                .filter(|b| !b.is_empty())),
            None => Ok::<_, ApiError>(None),
        })
        .map_err(internal)?;
    const NO_SHELL_PR_BYPASS_HINT: &str = "Do not push branches or create PRs via shell (git push / gh pr create); retry steve_github_open_pr with an existing branch or ask the user.";
    let (target_base, base_source) = match explicit_base {
        Some(raw) => {
            let candidate = raw.trim();
            if let Err(err) = steve_types::validate_git_branch_name(candidate) {
                accept::record_pr_open_error(accept::OpenPrErrorKind::InvalidBase);
                return Err(format!(
                    "Invalid base branch {raw:?}: {err} (error: invalid_base). Pass a bare branch name without origin/ or refs/ prefixes. {NO_SHELL_PR_BYPASS_HINT}"
                ));
            }
            (
                candidate.to_string(),
                steve_types::PullRequestBaseSource::Explicit,
            )
        }
        None => match project_default_branch.as_deref() {
            Some(project_branch) => {
                if let Err(err) = steve_types::validate_git_branch_name(project_branch) {
                    accept::record_pr_open_error(accept::OpenPrErrorKind::InvalidBase);
                    return Err(format!(
                        "Project integration branch {project_branch:?} is invalid ({err}) (error: invalid_base). Update project settings or pass an explicit valid `base`. {NO_SHELL_PR_BYPASS_HINT}"
                    ));
                }
                (
                    project_branch.to_string(),
                    steve_types::PullRequestBaseSource::Project,
                )
            }
            None => {
                let default_branch = r.default_branch.trim();
                if let Err(err) = steve_types::validate_git_branch_name(default_branch) {
                    accept::record_pr_open_error(accept::OpenPrErrorKind::InvalidBase);
                    return Err(format!(
                        "Linked repository default branch {default_branch:?} is invalid ({err}) (error: invalid_base). {NO_SHELL_PR_BYPASS_HINT}"
                    ));
                }
                (
                    default_branch.to_string(),
                    steve_types::PullRequestBaseSource::RepoDefault,
                )
            }
        },
    };
    if let Some((_, p)) = l.prs.iter().find(|(x, p)| {
        x.id == r.id && p.state == "open" && p.head_ref == branch && p.base_ref == target_base
    }) {
        return Err(format!(
            "A pull request from {branch} is already open (base {target_base}): {}",
            p.url
        ));
    }
    if base_source != steve_types::PullRequestBaseSource::RepoDefault {
        let conn = gh.conn(&cx.ws, &r.connection_id).map_err(|e| {
            accept::record_pr_open_error(accept::OpenPrErrorKind::RemoteCheckFailed);
            format!(
                "GitHub connection for {} is unavailable: {e} (error: remote_check_failed). {NO_SHELL_PR_BYPASS_HINT}",
                r.full_name
            )
        })?;
        match accept::check_remote_branch_exists(&conn, &r.full_name, &target_base).await {
            Ok(()) => {}
            Err(accept::CheckRemoteBranchError::NotFound) => {
                accept::record_pr_open_error(accept::OpenPrErrorKind::UnknownBase);
                return Err(format!(
                    "Base branch '{target_base}' does not exist in {} on GitHub (error: unknown_base). Choose an existing branch (or update the project's integration branch setting). {NO_SHELL_PR_BYPASS_HINT}",
                    r.full_name
                ));
            }
            Err(accept::CheckRemoteBranchError::Api(err)) => {
                accept::record_pr_open_error(accept::OpenPrErrorKind::RemoteCheckFailed);
                return Err(format!(
                    "Could not verify base branch '{target_base}' in {}: {err} (error: remote_check_failed). {NO_SHELL_PR_BYPASS_HINT}",
                    r.full_name
                ));
            }
        }
    }
    let body = body.trim();
    let ws = cx.ws.clone();
    let policy = gh
        .store()
        .read(|c| steve_store::approval::policy(c, &ws))
        .map_err(internal)?;
    // Verify live repository visibility and default branch directly from GitHub API before
    // considering public-repo pre-authorization (fail closed to the approval card if unavailable,
    // private, or pushing to the live default/target branch).
    let mut effective_base = target_base.clone();
    let public_repo = if policy.preauthorized.public_repo_push {
        match gh.refresh_live_repo_visibility(&ws, r).await {
            Ok((live_private, live_default_branch)) => {
                let live_default = live_default_branch.trim();
                if let Err(err) = steve_types::validate_git_branch_name(live_default) {
                    tracing::warn!(
                        repo = %r.full_name,
                        branch = %live_default_branch,
                        error = %err,
                        "live repo default branch is invalid; falling back to gh_pr_open approval card"
                    );
                    false
                } else {
                    if base_source == steve_types::PullRequestBaseSource::RepoDefault {
                        effective_base = live_default.to_string();
                    }
                    !live_private
                        && branch != live_default
                        && branch != effective_base
                        && project_default_branch.as_deref() != Some(branch)
                }
            }
            Err(err) => {
                tracing::warn!(
                    repo = %r.full_name,
                    error = %err,
                    "live repo visibility check failed; falling back to gh_pr_open approval card"
                );
                false
            }
        }
    } else {
        false
    };
    let verdict = policy
        .preauthorized
        .evaluate(BotActionKind::PushBranch { public_repo });
    if verdict == PreauthorizationVerdict::Preauthorized(PreauthorizedActionClass::PublicRepoPush) {
        let ready = gh
            .store()
            .read(|c| {
                if steve_store::item_repo::open_cycle(c, &ws, &l.item.id)?.is_none() {
                    return Ok::<_, ApiError>(Err("The item cycle is already closed.".to_string()));
                }
                if steve_store::github::has_open_pr_from(c, &r.id, branch, &effective_base)? {
                    return Ok(Err(format!(
                        "A pull request from {branch} is already open (base {effective_base})."
                    )));
                }
                if steve_store::decision_repo::open_for(c, &ws, PR_OPEN, &l.item.id)?.is_some() {
                    return Ok(Err(
                        "The user has not answered the earlier request to open a pull request yet."
                            .to_string(),
                    ));
                }
                Ok(Ok(()))
            })
            .map_err(internal)?;
        ready?;
        match gh
            .preauthorized_push_and_open(
                &ws,
                &l.item.id,
                l.item.cycle,
                cx.session_id.as_deref(),
                r,
                branch,
                &effective_base,
                base_source,
                &title,
                body,
                draft,
            )
            .await
        {
            Ok(pr) => {
                let kind = if pr.draft { "draft PR" } else { "PR" };
                return Ok(ToolOut {
                    text: format!(
                        "Pre-authorized (public_repo_push): pushed branch {branch} to {} and opened {kind} #{}: {}",
                        r.full_name, pr.number, pr.url
                    ),
                    awaiting_approval: false,
                });
            }
            Err(err) => {
                if !err.pushed_and_traced {
                    metrics::counter!(
                        "steve_preauthorized_actions_total",
                        "class" => PreauthorizedActionClass::PublicRepoPush.as_str(),
                        "outcome" => "failed",
                    )
                    .increment(1);
                }
                return Err(format!("Failed to push branch and open PR: {}", err.fail));
            }
        }
    }
    let draft_text = format!("{title}\n\n{body}");
    let digest = hex::encode(<sha2::Sha256 as sha2::Digest>::digest(
        draft_text.as_bytes(),
    ));
    let card = steve_types::build_template_card(&steve_types::TemplateCardInput {
        title: format!(
            "提交 PR「{}」？",
            steve_types::clip_display_chars(&title, 10)
        ),
        impact: format!(
            "同意后，将在 {} 为分支 `{branch}` 公开创建拉取请求",
            r.full_name
        ),
        body: format!(
            "- **目标仓库**：`{}`\n- **源分支**：`{branch}`\n- **PR 标题**：{title}\n\n{}",
            r.full_name, body
        ),
        sources: vec![steve_types::CardSource {
            kind: steve_types::CardSourceKind::Item,
            label: format!("事项 {}", l.item.id),
            href: Some(format!("#/items/{}", l.item.id)),
        }],
        options: vec![
            steve_types::CardOption {
                id: "yes".into(),
                label: "批准创建 PR".into(),
                effect: "公开推送并在 GitHub 上打开这个拉取请求".into(),
                recommended: true,
            },
            steve_types::CardOption {
                id: "no".into(),
                label: "暂不创建".into(),
                effect: "先不在 GitHub 提交 PR，退回修改或补充".into(),
                recommended: false,
            },
        ],
        terms: vec![],
        allow_free_text: true,
        fallback_used: false,
    });
    let mut d = NewDecision {
        workspace_id: ws.clone(),
        kind: DecisionKind::Approve.code().into(),
        subject_type: PR_OPEN.into(),
        subject_id: l.item.id.clone(),
        item_id: Some(l.item.id.clone()),
        session_id: cx.session_id.clone(),
        question: String::new(),
        draft: Some(draft_text),
        options: Some(OPTIONS.map(String::from).to_vec()),
        requested_by: if cx.bot_id.is_empty() {
            "bot".into()
        } else {
            cx.bot_id.clone()
        },
        question_template: None,
        source: None,
        wait: None,
        card: Some(card),
    };
    let opened = gh
        .store()
        .write(|tx| {
            if steve_store::item_repo::open_cycle(tx, &ws, &l.item.id)?.is_none() {
                return Ok(Err("The item cycle is already closed.".to_string()));
            }
            if steve_store::github::has_open_pr_from(tx, &r.id, branch, &effective_base)? {
                return Ok(Err(format!(
                    "A pull request from {branch} is already open (base {effective_base})."
                )));
            }
            if steve_store::decision_repo::open_for(tx, &ws, PR_OPEN, &l.item.id)?.is_some() {
                return Ok(Err(
                    "The user has not answered the earlier request to open a pull request yet."
                        .to_string(),
                ));
            }
            let settled = steve_store::decision_repo::settled_count(
                tx,
                &ws,
                PR_OPEN,
                &l.item.id,
                DecisionKind::Approve.code(),
            )?;
            let (adapter, account, _) =
                steve_store::connections::connection_label(tx, &r.connection_id)?
                    .unwrap_or_default();
            let pat_login = (adapter == crate::adapters::github_pat::ID)
                .then_some(account)
                .filter(|login| !login.is_empty());
            d.question_template = Some(DecisionPrompt::OpenGithubPullRequest {
                repo: r.full_name.clone(),
                base: effective_base.clone(),
                base_source,
                title: title.clone(),
                draft,
                pat_login,
            });
            d.source = Some(steve_store::DecisionSource::Revision {
                revision: format!(
                    "pr_open:{}:{branch}:{effective_base}:{digest}:{settled}",
                    l.item.cycle
                ),
            });
            steve_store::DecisionRows(tx).open(&d)?;
            Ok::<_, ApiError>(Ok(()))
        })
        .map_err(internal)?;
    opened?;
    metrics::counter!(
        "steve_preauthorized_actions_total",
        "class" => PreauthorizedActionClass::PublicRepoPush.as_str(),
        "outcome" => "approval_card",
    )
    .increment(1);
    Ok(ToolOut {
        text: format!("Approval requested. {END}"),
        awaiting_approval: true,
    })
}

/// `steve_github_merge_pr`: merges a ready pull request belonging to this item directly when its
/// repository is a configured plugin store repository and workspace pre-authorization allows
/// `plugin_repo_merge`; otherwise opens a `gh_pr_merge` owner approval card.
async fn merge_pr(
    gh: &GitHub,
    cx: &McpCx,
    l: &Linked,
    number: Option<&Value>,
) -> Result<ToolOut, String> {
    let ws = cx.ws.clone();
    let requested: Option<i64> = match number {
        None | Some(Value::Null) => None,
        Some(Value::Number(n)) => {
            if let Some(i) = n.as_i64() {
                if i >= 1 {
                    Some(i)
                } else {
                    return Err("MCP error -32602: expected positive integer at number".into());
                }
            } else if let Some(u) = n.as_u64() {
                match i64::try_from(u) {
                    Ok(i) if i >= 1 => Some(i),
                    _ => {
                        return Err("MCP error -32602: expected positive integer at number".into());
                    }
                }
            } else {
                return Err("MCP error -32602: expected positive integer at number".into());
            }
        }
        Some(_) => {
            return Err("MCP error -32602: expected positive integer at number".into());
        }
    };
    // Strictly scope to pull requests belonging to the current item (never merge unrelated PRs).
    let target: Option<(RepoRow, PrRow)> = match requested {
        Some(n) => l
            .prs
            .iter()
            .find(|(_, p)| p.number == n && p.item_id.as_deref() == Some(l.item.id.as_str()))
            .map(|(r, p)| (r.clone(), p.clone())),
        None => l
            .prs
            .iter()
            .find(|(_, p)| p.state == "open" && p.item_id.as_deref() == Some(l.item.id.as_str()))
            .map(|(r, p)| (r.clone(), p.clone())),
    };
    let Some((r, pr)) = target else {
        return Err(match requested {
            Some(n) => format!("No pull request #{n} is associated with this item."),
            None => "This item has no open pull request to merge.".into(),
        });
    };
    if !r.enabled {
        return Err(format!(
            "Repository {} is disabled; re-enable it before merging.",
            r.full_name
        ));
    }
    if !accept::merge_ready(&pr) {
        return Err(format!(
            "PR #{} ({}) is not ready to merge (must be open, non-draft, passing checks, no requested changes, and cleanly mergeable).",
            pr.number, r.full_name
        ));
    }
    let policy = gh
        .store()
        .read(|c| steve_store::approval::policy(c, &ws))
        .map_err(internal)?;
    let plugin_repo = gh.is_plugin_repo(&r.full_name);
    let verdict = policy
        .preauthorized
        .evaluate(BotActionKind::MergePullRequest { plugin_repo });
    if verdict == PreauthorizationVerdict::Preauthorized(PreauthorizedActionClass::PluginRepoMerge)
    {
        match gh
            .preauthorized_merge_pr(&ws, &l.item.id, cx.session_id.as_deref(), &r, &pr)
            .await
        {
            Ok(sha) => {
                return Ok(ToolOut {
                    text: format!(
                        "Pre-authorized (plugin_repo_merge): merged {} PR #{} ({})",
                        r.full_name,
                        pr.number,
                        sha7(&sha)
                    ),
                    awaiting_approval: false,
                });
            }
            Err(f) => {
                metrics::counter!(
                    "steve_preauthorized_actions_total",
                    "class" => PreauthorizedActionClass::PluginRepoMerge.as_str(),
                    "outcome" => "failed",
                )
                .increment(1);
                return Err(format!("Failed to merge PR #{}: {f}", pr.number));
            }
        }
    }
    let requested_by = if cx.bot_id.is_empty() {
        "bot".to_owned()
    } else {
        cx.bot_id.clone()
    };
    let opened = gh
        .store()
        .write(|tx| {
            if steve_store::item_repo::open_cycle(tx, &ws, &l.item.id)?.is_none() {
                return Ok(Err("The item cycle is already closed.".to_string()));
            }
            let Some(cur_pr) =
                steve_store::github::pr_get(tx, &pr.id)?.filter(|p| p.workspace_id == ws)
            else {
                return Ok(Err("Pull request no longer exists.".to_string()));
            };
            if cur_pr.item_id.as_deref() != Some(l.item.id.as_str()) {
                return Ok(Err(
                    "Pull request is no longer associated with this item.".to_string(),
                ));
            }
            if cur_pr.head_sha != pr.head_sha || !accept::merge_ready(&cur_pr) {
                return Ok(Err(steve_i18n::t!("github.pr.new_commits")));
            }
            if let Some(existing) = steve_store::decision_repo::open_for(tx, &ws, PR_MERGE, &pr.id)?
            {
                if existing.draft == cur_pr.head_sha {
                    return Ok(Err(
                        "The user has not answered the earlier request to merge this pull request yet."
                            .to_string(),
                    ));
                }
                steve_store::DecisionRows(tx).settle(
                    &existing.id,
                    &json!({"reason": "pull_request_head_changed"}),
                    steve_store::decision_repo::DecisionChange::Expire,
                    None,
                )?;
            }
            let settled = steve_store::decision_repo::settled_count(
                tx,
                &ws,
                PR_MERGE,
                &pr.id,
                DecisionKind::Approve.code(),
            )?;
            steve_store::DecisionRows(tx).open(&NewDecision {
                workspace_id: ws.clone(),
                kind: DecisionKind::Approve.code().into(),
                subject_type: PR_MERGE.into(),
                subject_id: pr.id.clone(),
                item_id: cur_pr.item_id.clone(),
                session_id: cx.session_id.clone(),
                question: String::new(),
                draft: Some(cur_pr.head_sha.clone()),
                options: Some(OPTIONS.map(String::from).to_vec()),
                requested_by: requested_by.clone(),
                question_template: Some(DecisionPrompt::MergePullRequest {
                    number: cur_pr.number,
                    repo: r.full_name.clone(),
                }),
                source: Some(steve_store::DecisionSource::Revision {
                    revision: format!("pr_merge:{}:{}:{settled}", pr.id, cur_pr.head_sha),
                }),
                wait: None,
                card: None,
            })?;
            Ok::<_, ApiError>(Ok(()))
        })
        .map_err(internal)?;
    opened?;
    metrics::counter!(
        "steve_preauthorized_actions_total",
        "class" => PreauthorizedActionClass::PluginRepoMerge.as_str(),
        "outcome" => "approval_card",
    )
    .increment(1);
    Ok(ToolOut {
        text: format!("Approval requested. {END}"),
        awaiting_approval: true,
    })
}

/// Validates optional GitHub issue labels (deduplicated, bounded, single-line, no control chars).
fn sanitize_labels(raw: Vec<String>) -> Result<Vec<String>, String> {
    if raw.len() > MAX_ISSUE_LABELS {
        return Err(format!(
            "At most {MAX_ISSUE_LABELS} labels may be attached."
        ));
    }
    let mut out = Vec::with_capacity(raw.len());
    for label in raw {
        let trimmed = label.trim();
        if trimmed.is_empty() {
            return Err("Labels must not be empty.".into());
        }
        if trimmed.chars().count() > MAX_LABEL_LEN
            || trimmed
                .chars()
                .any(|c| c.is_control() || c == '\n' || c == '\r')
        {
            return Err(format!(
                "Invalid label \"{trimmed}\": must be a single line of at most {MAX_LABEL_LEN} characters."
            ));
        }
        if !out
            .iter()
            .any(|existing: &String| existing.eq_ignore_ascii_case(trimmed))
        {
            out.push(trimmed.to_owned());
        }
    }
    Ok(out)
}

/// `steve_github_open_issue`: opens a `gh_issue_open` owner approval card after checking existing
/// linked/open issues (reuse before creating duplicates) and running the public-repo / outbound
/// disclosure boundary check.
async fn open_issue(
    gh: &GitHub,
    cx: &McpCx,
    l: &Linked,
    title: &str,
    body: &str,
    labels: Vec<String>,
) -> Result<ToolOut, String> {
    let r = l
        .project_repo
        .as_ref()
        .ok_or_else(|| unlinked_message(l.unlinked_reason.as_ref()))?;
    let title: String = title.trim().chars().take(TITLE_MAX).collect();
    if title.trim().is_empty() || title.contains('\n') || title.contains('\r') {
        return Err("Give a one-line title.".into());
    }
    let body = body.trim();
    if body.is_empty() {
        return Err("Give a non-empty issue body.".into());
    }
    if body.chars().count() > BODY_MAX {
        return Err(format!(
            "Issue body is too long (at most {BODY_MAX} characters)."
        ));
    }
    let labels = sanitize_labels(labels)?;
    let ws = cx.ws.clone();
    let title_norm = title.trim().to_ascii_lowercase();

    // Reuse existing linked or matching open issues before creating a duplicate.
    let existing = gh
        .store()
        .read(|c| {
            if let Some(linked_open) = steve_store::github::issues_of_item(c, &ws, &l.item.id)?
                .into_iter()
                .find(|i| i.repo_id == r.id && i.state == "open")
            {
                return Ok::<_, ApiError>(Some((true, linked_open)));
            }
            if let Some(same_title) =
                steve_store::github::issues(c, &ws, Some(&r.id), Some("open"))?
                    .into_iter()
                    .find(|i| i.title.trim().to_ascii_lowercase() == title_norm)
            {
                return Ok(Some((false, same_title)));
            }
            Ok(None)
        })
        .map_err(internal)?;
    if let Some((already_linked, issue)) = existing {
        return Err(if already_linked {
            format!(
                "This item already has an open linked issue in {}: #{} ({}) — {}. Reuse `Closes #{}` in your PR instead of opening a duplicate issue.",
                r.full_name, issue.number, issue.title, issue.url, issue.number
            )
        } else {
            format!(
                "An open issue with this title already exists in {}: #{} ({}) — {}. Reuse `Closes #{}` in your PR or choose a distinct title.",
                r.full_name, issue.number, issue.title, issue.url, issue.number
            )
        });
    }

    let draft_text = format!("{title}\n\n{body}");
    // Public-repo & external-audience outbound disclosure check (never auto-masks the draft).
    let modules = gh.connections().modules().clone();
    let check = outbound::check(
        &modules,
        &CheckCx {
            ws: ws.clone(),
            actor: cx.bot_id.clone(),
            draft_model: None,
            audience_said: None,
            skip_model: false,
            internal_skip: false,
            ..Default::default()
        },
        &Audience {
            external: true,
            description: if r.private {
                format!("GitHub 私有仓库 {} 的协作者，外部", r.full_name)
            } else {
                format!("GitHub 公开仓库 {} 的公开读者，任何人可见", r.full_name)
            },
            ..Default::default()
        },
        &draft_text,
        &[],
    )
    .await;
    let disclosure_warning = match check.verdict {
        Verdict::Leak => Some(OutboundDisclosureWarning::Leak),
        Verdict::Unchecked if !check.spans.is_empty() => Some(OutboundDisclosureWarning::Unchecked),
        _ => None,
    };

    let digest = hex::encode(<sha2::Sha256 as sha2::Digest>::digest(
        format!("{draft_text}\nlabels:{}", labels.join(",")).as_bytes(),
    ));
    let opened = gh
        .store()
        .write(|tx| {
            if steve_store::item_repo::open_cycle(tx, &ws, &l.item.id)?.is_none() {
                return Ok(Err("The item cycle is already closed.".to_string()));
            }
            if let Some(linked_open) = steve_store::github::issues_of_item(tx, &ws, &l.item.id)?
                .into_iter()
                .find(|i| i.repo_id == r.id && i.state == "open")
            {
                return Ok(Err(format!(
                    "This item already has an open linked issue in {}: #{} ({}) — {}. Reuse `Closes #{}` in your PR instead of opening a duplicate issue.",
                    r.full_name, linked_open.number, linked_open.title, linked_open.url, linked_open.number
                )));
            }
            if steve_store::decision_repo::open_for(tx, &ws, ISSUE_OPEN, &l.item.id)?.is_some() {
                return Ok(Err(
                    "The user has not answered the earlier request to open an issue yet."
                        .to_string(),
                ));
            }
            let settled = steve_store::decision_repo::settled_count(
                tx,
                &ws,
                ISSUE_OPEN,
                &l.item.id,
                DecisionKind::Approve.code(),
            )?;
            let (adapter, account, _) =
                steve_store::connections::connection_label(tx, &r.connection_id)?
                    .unwrap_or_default();
            let pat_login = (adapter == crate::adapters::github_pat::ID)
                .then_some(account)
                .filter(|login| !login.is_empty());
            let d = NewDecision {
                workspace_id: ws.clone(),
                kind: DecisionKind::Approve.code().into(),
                subject_type: ISSUE_OPEN.into(),
                subject_id: l.item.id.clone(),
                item_id: Some(l.item.id.clone()),
                session_id: cx.session_id.clone(),
                question: String::new(),
                draft: Some(draft_text.clone()),
                options: Some(OPTIONS.map(String::from).to_vec()),
                requested_by: if cx.bot_id.is_empty() {
                    "bot".into()
                } else {
                    cx.bot_id.clone()
                },
                question_template: Some(DecisionPrompt::OpenGithubIssue {
                    repo: r.full_name.clone(),
                    title: title.clone(),
                    public_repo: !r.private,
                    labels: labels.clone(),
                    pat_login,
                    disclosure_warning,
                }),
                source: Some(steve_store::DecisionSource::Revision {
                    revision: format!("issue_open:{}:{digest}:{settled}", l.item.cycle),
                }),
                wait: None,
                card: None,
            };
            steve_store::DecisionRows(tx).open(&d)?;
            Ok::<_, ApiError>(Ok(()))
        })
        .map_err(internal)?;
    opened?;
    Ok(ToolOut {
        text: format!("Approval requested. {END}"),
        awaiting_approval: true,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn excerpt_keeps_errors_with_context_and_the_tail() {
        let mut log: Vec<String> = (0..1000).map(|i| format!("line {i}")).collect();
        log[100] = "##[error]Process completed with exit code 1.".into();
        let e = excerpt(&log.join("\n"));
        assert!(e.contains("line 80\n") && e.contains("line 120\n"));
        assert!(!e.contains("line 79\n") && !e.contains("line 121\n"));
        assert!(e.contains("line 800\n") && e.contains("line 999\n"));
        assert!(!e.contains("line 799\n"));
        assert!(e.starts_with("…\nline 80\n"), "{}", &e[..40]);
        assert!(e.contains("line 120\n…\nline 800\n"));
    }

    #[test]
    fn excerpt_is_capped() {
        let log: String = (0..5000)
            .map(|i| format!("error {i} {}\n", "x".repeat(50)))
            .collect();
        let e = excerpt(&log);
        assert!(e.chars().count() <= LOG_MAX);
        assert!(e.contains("error 4999"));
    }

    #[test]
    fn all_six_tools_are_listed() {
        let names: Vec<&str> = tools().iter().filter_map(|t| t["name"].as_str()).collect();
        assert_eq!(
            names,
            [STATUS, CI_LOG, COMMENT, OPEN_PR, MERGE_PR, OPEN_ISSUE]
        );
        assert!(names.iter().all(|n| handles(n)));
        assert!(!handles("steve_update"));
        assert!(!READ_ONLY.contains(&MERGE_PR));
        assert!(!READ_ONLY.contains(&OPEN_ISSUE));
    }
}
