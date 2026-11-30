//! Deterministic workspace project inference for conversation-created items (#671).
//!
//! Matches named projects, repository slugs/names, registered GitHub issue/PR numbers,
//! and sole connected GitHub repositories without regex heuristics or `\p{Han}` string literals.

use crate::Core;
use crate::error::Result;
use crate::repo::Project;
use std::collections::{HashMap, HashSet};
use std::path::Path;
use steve_store::github::{RepoRow, issue_by_number, pr_by_number, repos as github_repos};

/// Short ASCII technical terms that must not accidentally match an identically named project
/// unless matched via an explicit `owner/repo` slug or exact `project_id`.
const ASCII_NAME_STOPWORDS: &[&str] = &[
    "pr", "ui", "ux", "ci", "cd", "qa", "id", "ai", "im", "os", "db", "go", "js", "ts", "rs",
];

/// Minimum character count for matching a project or repository alias by name.
const MIN_PROJECT_ALIAS_CHARS: usize = 2;

/// Maximum digit count accepted for a GitHub issue or PR number (`1..=9_999_999`).
const MAX_GITHUB_NUMBER_DIGITS: usize = 7;

/// Minimum active workspace projects before an unmatched GitHub reference is considered ambiguous.
const MIN_AMBIGUOUS_PROJECTS: usize = 2;

/// Lowercase GitHub host prefix used when scanning pasted GitHub issue/PR/repository URLs.
const GITHUB_HOST_PREFIX: &str = "github.com/";

/// Exact ASCII words preceding `#N` (or separator + `N`) that identify a GitHub issue/PR reference.
const GITHUB_REF_PREFIXES: &[&str] = &[
    "github", "gh", "issue", "issues", "pr", "prs", "closes", "fixes", "refs",
];

/// Two-word lowercase ASCII phrases preceding `#N` (or separator + `N`) that identify a GitHub PR reference.
const GITHUB_REF_TWO_WORD_PREFIXES: &[&str] = &["pull request", "pull requests"];

/// Canonical short reply tokens that explicitly choose "no project / scratch" on a `project_needed` card.
const EXPLICIT_SCRATCH_REPLIES: &[&str] = &["scratch", "none"];

/// Project option presented on an OFFER card when deterministic inference is ambiguous.
pub type ProjectCandidate = steve_types::OfferProjectCandidate;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProjectMatchReason {
    ProjectId,
    ProjectName,
    RepoSlug,
    RepoName,
    GithubIssueOrPr,
    SteveSelf,
    SoleRepoProject,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AmbiguityReason {
    MultipleCandidates,
    ProjectWorkWithoutMatch,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProjectMatch {
    Matched {
        project_id: String,
        reason: ProjectMatchReason,
    },
    Ambiguous {
        candidates: Vec<ProjectCandidate>,
        reason: AmbiguityReason,
    },
    ExplicitNone,
    None,
}

impl ProjectMatchReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ProjectId => "project_id",
            Self::ProjectName => "project_name",
            Self::RepoSlug => "repo_slug",
            Self::RepoName => "repo_name",
            Self::GithubIssueOrPr => "github_issue_or_pr",
            Self::SteveSelf => "steve_self",
            Self::SoleRepoProject => "sole_repo_project",
        }
    }
}

/// Workspace catalog inputs used by deterministic project inference.
pub struct ProjectCatalog {
    pub projects: Vec<Project>,
    pub repos: Vec<RepoRow>,
    pub steve_project: Option<String>,
    pub steve_repo_name: Option<String>,
    pub existing_item_nos: HashSet<i64>,
}

fn is_ascii_ident_boundary_blocked(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '/')
}

fn is_repo_ident_char(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || matches!(ch, '_' | '.' | '-')
}

/// Case-insensitive ASCII token match preventing partial identifier hits like `design` inside
/// `design/im-chat` or `steve` inside `steve-store`, while allowing adjacent Han characters.
pub(crate) fn contains_ascii_token(haystack: &str, needle: &str) -> bool {
    let needle = needle.trim();
    if needle.is_empty() {
        return false;
    }
    let hay_lower = haystack.to_ascii_lowercase();
    let needle_lower = needle.to_ascii_lowercase();
    let mut start = 0usize;
    while let Some(rel) = hay_lower[start..].find(&needle_lower) {
        let abs = start + rel;
        let end = abs + needle_lower.len();
        let before = hay_lower[..abs].chars().next_back();
        let after = hay_lower[end..].chars().next();
        if !before.is_some_and(is_ascii_ident_boundary_blocked)
            && !after.is_some_and(is_ascii_ident_boundary_blocked)
        {
            return true;
        }
        start = abs + hay_lower[abs..].chars().next().map_or(1, char::len_utf8);
    }
    false
}

fn contains_alias(haystack: &str, alias: &str, allow_short: bool) -> bool {
    let trimmed = alias.trim();
    if trimmed.is_empty() {
        return false;
    }
    if trimmed.is_ascii() {
        let lower = trimmed.to_ascii_lowercase();
        if !allow_short
            && (lower.len() < MIN_PROJECT_ALIAS_CHARS
                || ASCII_NAME_STOPWORDS.contains(&lower.as_str()))
        {
            return false;
        }
        contains_ascii_token(haystack, trimmed)
    } else {
        trimmed.chars().count() >= MIN_PROJECT_ALIAS_CHARS && haystack.contains(trimmed)
    }
}

fn scan_repo_ident(s: &str) -> Option<(&str, &str)> {
    let end = s
        .char_indices()
        .find(|(_, c)| !is_repo_ident_char(*c))
        .map_or(s.len(), |(i, _)| i);
    if end == 0 {
        None
    } else {
        Some((&s[..end], &s[end..]))
    }
}

fn scan_bounded_digits(s: &str) -> Option<(i64, &str)> {
    let end = s
        .char_indices()
        .find(|(_, c)| !c.is_ascii_digit())
        .map_or(s.len(), |(i, _)| i);
    if end == 0 || end > MAX_GITHUB_NUMBER_DIGITS {
        return None;
    }
    let after = &s[end..];
    if after
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_alphanumeric())
    {
        return None;
    }
    let num = s[..end].parse::<i64>().ok()?;
    Some((num, after))
}

/// Extracts `(owner/repo, optional issue/PR number)` from pasted `github.com/<owner>/<repo>` URLs.
fn extract_github_urls(text: &str) -> Vec<(String, Option<i64>)> {
    let lower = text.to_ascii_lowercase();
    let mut out = Vec::new();
    let mut start = 0usize;
    while let Some(rel) = lower[start..].find(GITHUB_HOST_PREFIX) {
        let abs = start + rel;
        let before = text[..abs].chars().next_back();
        if !before.is_some_and(is_repo_ident_char) {
            let after_host = &text[abs + GITHUB_HOST_PREFIX.len()..];
            if let Some((owner, rest1)) = scan_repo_ident(after_host)
                && let Some(rest1) = rest1.strip_prefix('/')
                && let Some((repo, rest2)) = scan_repo_ident(rest1)
            {
                let rest2_lower = rest2.to_ascii_lowercase();
                let num = rest2_lower
                    .strip_prefix("/issues/")
                    .map(|_| &rest2["/issues/".len()..])
                    .or_else(|| {
                        rest2_lower
                            .strip_prefix("/pull/")
                            .map(|_| &rest2["/pull/".len()..])
                    })
                    .and_then(scan_bounded_digits)
                    .map(|(n, _)| n);
                out.push((format!("{owner}/{repo}"), num));
            }
        }
        start = abs + GITHUB_HOST_PREFIX.len();
    }
    out
}

/// Extracts `(owner/repo, number)` from `<owner>/<repo>#<N>` qualifiers.
fn extract_qualified_refs(text: &str) -> Vec<(String, i64)> {
    let mut out = Vec::new();
    for (hash_idx, ch) in text.char_indices() {
        if ch != '#' {
            continue;
        }
        let Some((num, _)) = scan_bounded_digits(&text[hash_idx + 1..]) else {
            continue;
        };
        let before = &text[..hash_idx];
        let Some((slash_idx, _)) = before.char_indices().rfind(|(_, c)| *c == '/') else {
            continue;
        };
        let repo = &before[slash_idx + 1..];
        if repo.is_empty() || !repo.chars().all(is_repo_ident_char) {
            continue;
        }
        let owner_part = &before[..slash_idx];
        let owner_start = owner_part
            .char_indices()
            .rfind(|(_, c)| !is_repo_ident_char(*c))
            .map_or(0, |(i, c)| i + c.len_utf8());
        let owner = &owner_part[owner_start..];
        if owner.is_empty() || owner_part[..owner_start].ends_with('/') {
            continue;
        }
        out.push((format!("{owner}/{repo}"), num));
    }
    out
}

fn is_bare_hash_boundary_before(ch: char) -> bool {
    ch.is_whitespace() || matches!(ch, '(' | '（' | ':' | '：' | ',' | '，')
}

fn is_bare_hash_boundary_after(ch: char) -> bool {
    ch.is_whitespace()
        || matches!(
            ch,
            ')' | '）'
                | ','
                | '，'
                | '。'
                | '.'
                | '!'
                | '?'
                | '！'
                | '？'
                | ':'
                | '：'
                | ';'
                | '；'
        )
}

/// Extracts `(number, is_explicit_github_ref)` for GitHub issue/PR references and bare `#N` tokens.
fn extract_hash_numbers(text: &str, existing_item_nos: &HashSet<i64>) -> Vec<(i64, bool)> {
    let mut out = Vec::new();
    let mut idx = 0usize;
    let bytes = text.as_bytes();
    while idx < bytes.len() {
        if !bytes[idx].is_ascii_digit() {
            idx += 1;
            continue;
        }
        let prev_is_digit = idx > 0 && bytes[idx - 1].is_ascii_digit();
        if prev_is_digit {
            idx += 1;
            continue;
        }
        let Some((num, after)) = scan_bounded_digits(&text[idx..]) else {
            while idx < bytes.len() && bytes[idx].is_ascii_digit() {
                idx += 1;
            }
            continue;
        };
        let d_end = text.len() - after.len();
        let has_hash = idx > 0 && bytes[idx - 1] == b'#';
        let pre_start = if has_hash { idx - 1 } else { idx };
        let before = &text[..pre_start];
        let trimmed_before =
            before.trim_end_matches(|c: char| c.is_whitespace() || matches!(c, '-' | ':' | '：'));
        let had_separator = has_hash || trimmed_before.len() < before.len();
        let word_start = trimmed_before
            .char_indices()
            .rfind(|(_, c)| !c.is_ascii_alphanumeric())
            .map_or(0, |(i, c)| i + c.len_utf8());
        let word = &trimmed_before[word_start..];
        let trimmed_lower = trimmed_before.to_ascii_lowercase();
        let two_word_prefix = GITHUB_REF_TWO_WORD_PREFIXES.iter().any(|phrase| {
            trimmed_lower.strip_suffix(phrase).is_some_and(|prefix| {
                prefix
                    .chars()
                    .next_back()
                    .is_none_or(|c| !c.is_ascii_alphanumeric())
            })
        });
        let explicit_prefix = had_separator
            && (two_word_prefix
                || GITHUB_REF_PREFIXES
                    .iter()
                    .any(|p| word.eq_ignore_ascii_case(p)));
        if explicit_prefix {
            out.push((num, true));
        } else if has_hash && !existing_item_nos.contains(&num) {
            let ok_before = before
                .chars()
                .next_back()
                .is_none_or(is_bare_hash_boundary_before);
            let ok_after = after.chars().next().is_none_or(is_bare_hash_boundary_after);
            if ok_before && ok_after {
                out.push((num, false));
            }
        }
        idx = d_end;
    }
    out
}

fn candidates_for(projects: &[Project], ids: &[String]) -> Vec<ProjectCandidate> {
    let want: HashSet<&str> = ids.iter().map(String::as_str).collect();
    projects
        .iter()
        .filter(|p| want.contains(p.id.as_str()))
        .map(|p| ProjectCandidate {
            id: p.id.clone(),
            name: p.name.clone(),
        })
        .collect()
}

fn all_candidates(projects: &[Project]) -> Vec<ProjectCandidate> {
    projects
        .iter()
        .map(|p| ProjectCandidate {
            id: p.id.clone(),
            name: p.name.clone(),
        })
        .collect()
}

fn finish_hits(
    projects: &[Project],
    hits: Vec<(String, ProjectMatchReason)>,
) -> Option<ProjectMatch> {
    if hits.is_empty() {
        return None;
    }
    let mut ordered_ids: Vec<String> = Vec::new();
    let mut first_reason: Option<ProjectMatchReason> = None;
    for (pid, reason) in hits {
        if first_reason.is_none() {
            first_reason = Some(reason);
        }
        if !ordered_ids.iter().any(|existing| existing == &pid) {
            ordered_ids.push(pid);
        }
    }
    if ordered_ids.len() == 1 {
        Some(ProjectMatch::Matched {
            project_id: ordered_ids.remove(0),
            reason: first_reason.expect("non-empty"),
        })
    } else {
        Some(ProjectMatch::Ambiguous {
            candidates: candidates_for(projects, &ordered_ids),
            reason: AmbiguityReason::MultipleCandidates,
        })
    }
}

/// Pure deterministic project inference over active workspace projects and synced GitHub repos/issues/PRs.
pub fn infer_project_from_catalog(
    text: &str,
    catalog: &ProjectCatalog,
    mut gh_lookup: impl FnMut(&str, i64) -> bool,
) -> ProjectMatch {
    let active: Vec<Project> = catalog
        .projects
        .iter()
        .filter(|p| !p.archived)
        .cloned()
        .collect();
    if active.is_empty() {
        return ProjectMatch::None;
    }

    let active_ids: HashSet<&str> = active.iter().map(|p| p.id.as_str()).collect();
    let enabled_repos: Vec<&RepoRow> = catalog
        .repos
        .iter()
        .filter(|r| {
            r.enabled
                && r.project_id
                    .as_deref()
                    .is_some_and(|pid| active_ids.contains(pid))
        })
        .collect();

    // Signal 1: explicit GitHub URLs, owner/repo#N, or registered owner/repo slugs.
    let mut slug_hits: Vec<(String, ProjectMatchReason)> = Vec::new();
    let mut gh_numbers: Vec<(i64, bool)> = Vec::new();
    let mut seen_nums: HashSet<i64> = HashSet::new();
    for (slug, maybe_num) in extract_github_urls(text) {
        if let Some(num) = maybe_num
            && seen_nums.insert(num)
        {
            gh_numbers.push((num, true));
        }
        for repo in &enabled_repos {
            if repo.full_name.eq_ignore_ascii_case(&slug)
                && let Some(pid) = &repo.project_id
            {
                slug_hits.push((pid.clone(), ProjectMatchReason::RepoSlug));
            }
        }
    }
    for (slug, num) in extract_qualified_refs(text) {
        if seen_nums.insert(num) {
            gh_numbers.push((num, true));
        }
        for repo in &enabled_repos {
            if repo.full_name.eq_ignore_ascii_case(&slug)
                && let Some(pid) = &repo.project_id
            {
                slug_hits.push((pid.clone(), ProjectMatchReason::RepoSlug));
            }
        }
    }
    for repo in &enabled_repos {
        if let Some(pid) = &repo.project_id
            && contains_ascii_token(text, &repo.full_name)
        {
            slug_hits.push((pid.clone(), ProjectMatchReason::RepoSlug));
        }
    }
    if let Some(res) = finish_hits(&active, slug_hits) {
        return res;
    }

    // Signal 2: project IDs, active project names, directory basenames, linked repo names, and Steve's own repo name.
    let mut name_hits: Vec<(String, ProjectMatchReason)> = Vec::new();
    for p in &active {
        if contains_alias(text, &p.id, true) {
            name_hits.push((p.id.clone(), ProjectMatchReason::ProjectId));
            continue;
        }
        if contains_alias(text, &p.name, false) {
            name_hits.push((p.id.clone(), ProjectMatchReason::ProjectName));
            continue;
        }
        if let Some(base) = Path::new(&p.path).file_name().and_then(|n| n.to_str())
            && contains_alias(text, base, false)
        {
            name_hits.push((p.id.clone(), ProjectMatchReason::ProjectName));
            continue;
        }
    }
    for repo in &enabled_repos {
        if let Some(pid) = &repo.project_id
            && contains_alias(text, &repo.name, false)
        {
            name_hits.push((pid.clone(), ProjectMatchReason::RepoName));
        }
    }
    if let Some(steve_pid) = &catalog.steve_project
        && active_ids.contains(steve_pid.as_str())
        && let Some(steve_repo_name) = &catalog.steve_repo_name
        && contains_alias(text, steve_repo_name, false)
    {
        name_hits.push((steve_pid.clone(), ProjectMatchReason::SteveSelf));
    }
    if let Some(res) = finish_hits(&active, name_hits) {
        return res;
    }

    // Signal 3: GitHub issue / PR numbers against synced gh_issues & gh_prs, or sole linked repo.
    for (num, explicit) in extract_hash_numbers(text, &catalog.existing_item_nos) {
        if seen_nums.insert(num) {
            gh_numbers.push((num, explicit));
        }
    }

    let mut issue_hits: Vec<(String, ProjectMatchReason)> = Vec::new();
    for (num, _) in &gh_numbers {
        for repo in &enabled_repos {
            if let Some(pid) = &repo.project_id
                && gh_lookup(&repo.id, *num)
            {
                issue_hits.push((pid.clone(), ProjectMatchReason::GithubIssueOrPr));
            }
        }
    }
    if let Some(res) = finish_hits(&active, issue_hits) {
        return res;
    }

    let explicit_gh_num = gh_numbers.iter().any(|(_, explicit)| *explicit);
    let unique_repo_projects: Vec<String> = {
        let mut ids = Vec::new();
        for repo in &enabled_repos {
            if let Some(pid) = &repo.project_id
                && !ids.contains(pid)
            {
                ids.push(pid.clone());
            }
        }
        ids
    };
    if explicit_gh_num && unique_repo_projects.len() == 1 {
        return ProjectMatch::Matched {
            project_id: unique_repo_projects[0].clone(),
            reason: ProjectMatchReason::SoleRepoProject,
        };
    }

    // Signal 4: explicit GitHub issue/PR reference that did not match a sole repo when multiple projects exist.
    if explicit_gh_num && active.len() >= MIN_AMBIGUOUS_PROJECTS {
        return ProjectMatch::Ambiguous {
            candidates: all_candidates(&active),
            reason: AmbiguityReason::ProjectWorkWithoutMatch,
        };
    }

    ProjectMatch::None
}

/// Resolves a user's follow-up reply to an open `project_needed` OFFER card.
/// Returns `Some(Some(project_id))`, `Some(None)` for explicit scratch/none, or `None` if unclear.
pub fn match_project_reply(
    text: &str,
    candidates: &[ProjectCandidate],
    all_projects: &[Project],
) -> Option<Option<String>> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    if EXPLICIT_SCRATCH_REPLIES
        .iter()
        .any(|tok| trimmed.eq_ignore_ascii_case(tok))
    {
        return Some(None);
    }

    if let Ok(index) = trimmed.parse::<usize>()
        && index >= 1
        && index <= candidates.len()
    {
        return Some(Some(candidates[index - 1].id.clone()));
    }

    let pool: Vec<ProjectCandidate> = if candidates.is_empty() {
        all_projects
            .iter()
            .filter(|p| !p.archived)
            .map(|p| ProjectCandidate {
                id: p.id.clone(),
                name: p.name.clone(),
            })
            .collect()
    } else {
        candidates.to_vec()
    };

    for cand in &pool {
        if cand.id.eq_ignore_ascii_case(trimmed) || cand.name.eq_ignore_ascii_case(trimmed) {
            return Some(Some(cand.id.clone()));
        }
    }

    let mut hits: Vec<String> = Vec::new();
    for cand in &pool {
        if (contains_alias(trimmed, &cand.id, true) || contains_alias(trimmed, &cand.name, false))
            && !hits.contains(&cand.id)
        {
            hits.push(cand.id.clone());
        }
    }
    if hits.len() == 1 {
        return Some(Some(hits.remove(0)));
    }
    None
}

impl Core {
    /// Deterministic project inference for workspace `ws` over `text`, recording telemetry.
    pub(crate) fn infer_project(&self, ws: &str, text: &str) -> Result<ProjectMatch> {
        let db = self.store();
        let projects = db.projects(ws)?;
        let repo_cfg = &self.config().steve_repo;
        let steve_project = projects
            .iter()
            .find(|p| !p.archived && crate::config::is_steve_project(&p.path, repo_cfg))
            .map(|p| p.id.clone());
        let steve_repo_name = repo_cfg
            .file_name()
            .and_then(|n| n.to_str())
            .filter(|n| !n.is_empty())
            .map(str::to_string)
            .or_else(|| {
                steve_project
                    .as_ref()
                    .and_then(|pid| projects.iter().find(|p| &p.id == pid))
                    .and_then(|p| Path::new(&p.path).file_name().and_then(|n| n.to_str()))
                    .map(str::to_string)
            });
        let existing_item_nos: HashSet<i64> = db.items(ws)?.into_iter().map(|i| i.no).collect();

        let matched = db.store().read(|c| {
            let repos = github_repos(c, ws)?;
            let mut cache: HashMap<(String, i64), bool> = HashMap::new();
            let catalog = ProjectCatalog {
                projects,
                repos,
                steve_project,
                steve_repo_name,
                existing_item_nos,
            };
            Ok::<_, crate::CoreError>(infer_project_from_catalog(
                text,
                &catalog,
                |repo_id, num| {
                    let key = (repo_id.to_string(), num);
                    if let Some(&hit) = cache.get(&key) {
                        return hit;
                    }
                    let found = issue_by_number(c, repo_id, num).ok().flatten().is_some()
                        || pr_by_number(c, repo_id, num).ok().flatten().is_some();
                    cache.insert(key, found);
                    found
                },
            ))
        })?;

        let (outcome, reason) = match &matched {
            ProjectMatch::Matched { reason, .. } => ("matched", reason.as_str()),
            ProjectMatch::Ambiguous { reason, .. } => (
                "ambiguous",
                match reason {
                    AmbiguityReason::MultipleCandidates => "multiple_candidates",
                    AmbiguityReason::ProjectWorkWithoutMatch => "project_work_without_match",
                },
            ),
            ProjectMatch::ExplicitNone => ("explicit_none", "explicit_no_project"),
            ProjectMatch::None => ("none", "none"),
        };
        metrics::counter!(
            "steve_thread_project_infer_total",
            "outcome" => outcome,
            "reason" => reason
        )
        .increment(1);

        Ok(matched)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn project(id: &str, name: &str, path: &str) -> Project {
        Project {
            id: id.into(),
            workspace_id: "default".into(),
            name: name.into(),
            description: String::new(),
            device_id: "hub".into(),
            path: path.into(),
            kind: "git".into(),
            worktree: true,
            default_bot: None,
            release: None,
            archived: false,
            created: 0,
            updated: 0,
        }
    }

    fn repo(id: &str, full_name: &str, project_id: Option<&str>) -> RepoRow {
        let (owner, name) = full_name.split_once('/').unwrap_or(("", full_name));
        RepoRow {
            id: id.into(),
            workspace_id: "default".into(),
            connection_id: "conn_1".into(),
            gh_id: 1,
            owner: owner.into(),
            name: name.into(),
            full_name: full_name.into(),
            default_branch: "main".into(),
            private: false,
            project_id: project_id.map(str::to_string),
            ingest: "poll".into(),
            hook_id: None,
            last_delivery: None,
            poll_state: serde_json::json!({}),
            settings: serde_json::json!({}),
            enabled: true,
            revision: 1,
            created: 0,
            updated: 0,
        }
    }

    #[test]
    fn resolves_st_254_st_255_st_263_to_steve_even_with_multiple_projects() {
        let catalog = ProjectCatalog {
            projects: vec![
                project("prj_steve", "steve", "/code/steve"),
                project("prj_design", "design", "/code/design"),
                project("prj_other", "acme", "/code/acme"),
            ],
            repos: vec![
                repo("ghr_steve", "Infranite/steve", Some("prj_steve")),
                repo("ghr_acme", "Infranite/acme", Some("prj_other")),
            ],
            steve_project: Some("prj_steve".into()),
            steve_repo_name: Some("steve".into()),
            existing_item_nos: HashSet::from([1, 2]),
        };

        for msg in [
            "请为 steve 项目建一个事项接手 GitHub #706（对话页：平台标签、IM 式会话页），在已推送的分支 design/im-chat 上继续做，开一个 PR（Closes #706）。",
            "请为 steve 项目建一个事项、一个 PR：Web 主色从蓝改成墨黑（主人 11-30 拍板）。",
            "请为 steve 项目建一个事项、一个 PR（主人 11-30 早上的反馈）：0.18 的事项页和会话页降噪以后虽然简洁了，但有两个问题。",
        ] {
            // Even when `design` is a project name, `design/im-chat` must NOT conflict with `steve`.
            assert_eq!(
                infer_project_from_catalog(msg, &catalog, |_, _| false),
                ProjectMatch::Matched {
                    project_id: "prj_steve".into(),
                    reason: ProjectMatchReason::ProjectName,
                }
            );
        }
    }

    #[test]
    fn resolves_github_651_and_665_via_issue_lookup_or_sole_repo() {
        let catalog = ProjectCatalog {
            projects: vec![
                project("prj_steve", "steve", "/code/steve"),
                project("prj_notes", "notes", "/docs/notes"),
            ],
            repos: vec![repo("ghr_steve", "Infranite/steve", Some("prj_steve"))],
            steve_project: Some("prj_steve".into()),
            steve_repo_name: Some("steve".into()),
            existing_item_nos: HashSet::from([1]),
        };

        // Registered issue lookup matches ghr_steve for #651.
        let m651 = infer_project_from_catalog(
            "看看 GitHub #651 是不是又复现了",
            &catalog,
            |r, n| r == "ghr_steve" && n == 651,
        );
        assert_eq!(
            m651,
            ProjectMatch::Matched {
                project_id: "prj_steve".into(),
                reason: ProjectMatchReason::GithubIssueOrPr,
            }
        );

        // Even before local poll caches #665, the sole enabled GitHub repo resolves GitHub #665.
        let m665 = infer_project_from_catalog("把 GitHub #665 的报错修了", &catalog, |_, _| false);
        assert_eq!(
            m665,
            ProjectMatch::Matched {
                project_id: "prj_steve".into(),
                reason: ProjectMatchReason::SoleRepoProject,
            }
        );
    }

    #[test]
    fn resolves_github_urls_and_qualified_refs_without_regex() {
        let catalog = ProjectCatalog {
            projects: vec![
                project("prj_steve", "steve", "/code/steve"),
                project("prj_acme", "acme", "/code/acme"),
            ],
            repos: vec![
                repo("ghr_steve", "Infranite/steve", Some("prj_steve")),
                repo("ghr_acme", "Infranite/acme", Some("prj_acme")),
            ],
            steve_project: Some("prj_steve".into()),
            steve_repo_name: Some("steve".into()),
            existing_item_nos: HashSet::new(),
        };

        assert_eq!(
            infer_project_from_catalog(
                "https://github.com/Infranite/acme/issues/42",
                &catalog,
                |_, _| false
            ),
            ProjectMatch::Matched {
                project_id: "prj_acme".into(),
                reason: ProjectMatchReason::RepoSlug,
            }
        );
        assert_eq!(
            infer_project_from_catalog("Infranite/steve#725", &catalog, |_, _| false),
            ProjectMatch::Matched {
                project_id: "prj_steve".into(),
                reason: ProjectMatchReason::RepoSlug,
            }
        );
    }

    #[test]
    fn returns_ambiguous_when_project_work_matches_multiple_or_zero_projects() {
        let catalog = ProjectCatalog {
            projects: vec![
                project("prj_a", "alpha", "/code/alpha"),
                project("prj_b", "beta", "/code/beta"),
            ],
            repos: vec![
                repo("ghr_a", "org/alpha", Some("prj_a")),
                repo("ghr_b", "org/beta", Some("prj_b")),
            ],
            steve_project: None,
            steve_repo_name: None,
            existing_item_nos: HashSet::new(),
        };

        let multi =
            infer_project_from_catalog("同步 alpha 和 beta 的构建脚本", &catalog, |_, _| false);
        assert!(matches!(
            multi,
            ProjectMatch::Ambiguous {
                reason: AmbiguityReason::MultipleCandidates,
                ..
            }
        ));

        let unclear =
            infer_project_from_catalog("修复 GitHub #999 的 PR 冲突", &catalog, |_, _| false);
        assert!(matches!(
            unclear,
            ProjectMatch::Ambiguous {
                reason: AmbiguityReason::ProjectWorkWithoutMatch,
                ..
            }
        ));

        let cands = vec![
            ProjectCandidate {
                id: "prj_a".into(),
                name: "alpha".into(),
            },
            ProjectCandidate {
                id: "prj_b".into(),
                name: "beta".into(),
            },
        ];
        assert_eq!(
            match_project_reply("选 alpha", &cands, &catalog.projects),
            Some(Some("prj_a".into()))
        );
        assert_eq!(
            match_project_reply("2", &cands, &catalog.projects),
            Some(Some("prj_b".into()))
        );
        assert_eq!(
            match_project_reply("scratch", &cands, &catalog.projects),
            Some(None)
        );
    }
}
