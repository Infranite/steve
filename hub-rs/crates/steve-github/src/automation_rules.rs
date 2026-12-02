//! Pure, deterministic rules for GitHub PR review and Issue triage automation.
//!
//! No I/O, no model calls, no repo-specific hardcoding. Every rule here is unit-tested directly
//! and invoked by [`crate::automation`].

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use serde_json::Value;
use steve_store::github::PrRow;

/// Waiting window before running an Issue triage model call, giving the author time to open a
/// paired PR right after creating the issue (real-world gap is commonly 5–25 seconds).
pub const ISSUE_TRIAGE_SETTLE_DELAY: Duration = Duration::from_secs(45);

/// GitHub REST timestamps (`created_at`) have 1-second resolution (RFC 3339 without sub-seconds).
/// Subtracting one quantization step ensures we never under-wait a freshly opened issue.
const GITHUB_TIMESTAMP_QUANTIZATION_MS: i64 = 1_000;

/// GitHub Compare API caps `files` at 300 entries; a truncated diff cannot prove release-only files.
pub(crate) const GITHUB_COMPARE_MAX_FILES: usize = 300;

/// Official GitHub closing keywords (longest-first within each stem for deterministic prefix matching).
const CLOSING_KEYWORDS: [&str; 9] = [
    "resolves", "resolved", "resolve", "closes", "closed", "close", "fixes", "fixed", "fix",
];

const RELEASE_BRANCH_PREFIXES: [&str; 2] = ["release/", "releases/"];

const RELEASE_TITLE_PREFIXES: [&str; 4] =
    ["chore(release):", "chore(release) ", "release:", "release("];

const RELEASE_NOTE_DIRS: [&str; 2] = ["docs/releases/", "release-notes/"];

const RELEASE_METADATA_FILENAMES: [&str; 9] = [
    "changelog.md",
    "changelog",
    "changes.md",
    "history.md",
    "release_notes.md",
    "release-notes.md",
    "version",
    "version.txt",
    ".release-please-manifest.json",
];

/// When the target live check is performed, used to select precise diagnostic wording.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CheckPhase {
    BeforeModel,
    BeforeSave,
}

/// Exact reason a live GitHub PR or Issue no longer matches the admitted analysis target.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TargetMismatch {
    PrMerged,
    PrClosed,
    PrDraft,
    PrHeadChanged,
    PrBaseChanged,
    IssueClosed,
    WrongTarget,
}

impl TargetMismatch {
    pub(crate) fn reason_code(self) -> &'static str {
        match self {
            Self::PrMerged => "pr_merged",
            Self::PrClosed => "pr_closed",
            Self::PrDraft => "pr_draft",
            Self::PrHeadChanged => "pr_head_changed",
            Self::PrBaseChanged => "pr_base_changed",
            Self::IssueClosed => "issue_closed",
            Self::WrongTarget => "target_mismatch",
        }
    }

    pub(crate) fn message(self, phase: CheckPhase) -> String {
        match (phase, self) {
            (CheckPhase::BeforeModel, Self::PrMerged) => {
                steve_i18n::t!("github.automation.skip_pr_merged")
            }
            (CheckPhase::BeforeModel, Self::PrClosed) => {
                steve_i18n::t!("github.automation.skip_pr_closed")
            }
            (CheckPhase::BeforeModel, Self::PrDraft) => {
                steve_i18n::t!("github.automation.skip_pr_draft")
            }
            (CheckPhase::BeforeModel, Self::PrHeadChanged) => {
                steve_i18n::t!("github.automation.skip_pr_head_changed")
            }
            (CheckPhase::BeforeModel, Self::PrBaseChanged) => {
                steve_i18n::t!("github.automation.skip_pr_base_changed")
            }
            (CheckPhase::BeforeModel, Self::IssueClosed) => {
                steve_i18n::t!("github.automation.skip_issue_closed")
            }
            (CheckPhase::BeforeModel, Self::WrongTarget) => {
                steve_i18n::t!("github.automation.skip_target_mismatch")
            }
            (CheckPhase::BeforeSave, Self::PrMerged) => {
                steve_i18n::t!("github.automation.skip_during_pr_merged")
            }
            (CheckPhase::BeforeSave, Self::PrClosed) => {
                steve_i18n::t!("github.automation.skip_during_pr_closed")
            }
            (CheckPhase::BeforeSave, Self::PrDraft) => {
                steve_i18n::t!("github.automation.skip_during_pr_draft")
            }
            (CheckPhase::BeforeSave, Self::PrHeadChanged) => {
                steve_i18n::t!("github.automation.skip_during_pr_head_changed")
            }
            (CheckPhase::BeforeSave, Self::PrBaseChanged) => {
                steve_i18n::t!("github.automation.skip_during_pr_base_changed")
            }
            (CheckPhase::BeforeSave, Self::IssueClosed) => {
                steve_i18n::t!("github.automation.skip_during_issue_closed")
            }
            (CheckPhase::BeforeSave, Self::WrongTarget) => {
                steve_i18n::t!("github.automation.skip_during_target_mismatch")
            }
        }
    }
}

/// State of an in-flight or already-landed PR that references an Issue.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum LinkedPrState {
    Open,
    Merged,
}

impl LinkedPrState {
    pub(crate) fn reason_code(self) -> &'static str {
        match self {
            Self::Open => "issue_has_open_pr",
            Self::Merged => "issue_has_merged_pr",
        }
    }
}

/// A PR parsed from GitHub's Issue Timeline API `cross-referenced` events.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TimelinePrRef {
    pub(crate) number: i64,
    pub(crate) state: LinkedPrState,
}

/// Structured reason a PR is skipped due to the repository's `pr_review_scope` setting.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PrScopeSkip {
    LinkedToItem(String),
    NotExternal,
}

impl PrScopeSkip {
    pub(crate) fn reason_code(&self) -> &'static str {
        match self {
            Self::LinkedToItem(_) => "pr_linked_to_item",
            Self::NotExternal => "pr_not_external",
        }
    }

    pub(crate) fn message(&self) -> String {
        match self {
            Self::LinkedToItem(item) => {
                steve_i18n::t!("github.automation.skip_pr_linked_to_item", item = item)
            }
            Self::NotExternal => steve_i18n::t!("github.automation.skip_pr_not_external"),
        }
    }
}

/// Computes the remaining settle delay for an Issue given its `created_at` timestamp (ms) and
/// current wall-clock time (ms). Already-aged issues (e.g. polled) return `Duration::ZERO`.
pub(crate) fn remaining_settle_delay(
    settle: Duration,
    created_ms: Option<i64>,
    now_ms: i64,
) -> Duration {
    if settle.is_zero() {
        return Duration::ZERO;
    }
    let Some(created) = created_ms else {
        return settle;
    };
    let min_elapsed_ms = now_ms
        .saturating_sub(created.saturating_add(GITHUB_TIMESTAMP_QUANTIZATION_MS))
        .max(0) as u64;
    settle.saturating_sub(Duration::from_millis(min_elapsed_ms))
}

fn is_word_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

/// Replaces fenced code blocks and single-line inline code spans with spaces so closing keywords
/// quoted inside code examples do not trigger false matches.
fn mask_markdown_code(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut in_fence = false;
    let mut fence_len = 0usize;

    for chunk in text.split_inclusive('\n') {
        let line_no_nl = chunk.strip_suffix('\n').unwrap_or(chunk);
        let trimmed = line_no_nl.trim_start_matches([' ', '\t']);
        let ticks = trimmed.bytes().take_while(|&b| b == b'`').count();
        if !in_fence && ticks >= 3 {
            in_fence = true;
            fence_len = ticks;
            for ch in chunk.chars() {
                out.push(if ch == '\n' { '\n' } else { ' ' });
            }
            continue;
        }
        if in_fence {
            for ch in chunk.chars() {
                out.push(if ch == '\n' { '\n' } else { ' ' });
            }
            if ticks >= fence_len && trimmed[ticks..].trim().is_empty() {
                in_fence = false;
                fence_len = 0;
            }
            continue;
        }

        // Mask matched single-line inline code spans (`...` or ``...``).
        let bytes = chunk.as_bytes();
        let mut i = 0usize;
        while i < bytes.len() {
            if bytes[i] == b'`' {
                let run = bytes[i..].iter().take_while(|&&b| b == b'`').count();
                let search_from = i + run;
                if let Some(rel_end) = find_closing_ticks(bytes, search_from, run) {
                    let span_end = rel_end + run;
                    for _ in i..span_end {
                        out.push(' ');
                    }
                    i = span_end;
                    continue;
                }
            }
            let ch = chunk[i..].chars().next().expect("valid UTF-8 char");
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

fn find_closing_ticks(bytes: &[u8], from: usize, run: usize) -> Option<usize> {
    let mut i = from;
    while i < bytes.len() {
        if bytes[i] == b'`' {
            let count = bytes[i..].iter().take_while(|&&b| b == b'`').count();
            if count == run {
                return Some(i);
            }
            i += count;
        } else {
            i += 1;
        }
    }
    None
}

/// Deterministically parses GitHub official closing keywords (`Closes|Fixes|Resolves` and their
/// official inflections) referencing issues in `repo_full_name` (`owner/repo`).
///
/// Supported forms (ASCII case-insensitive):
/// - `<keyword> #123` / `<keyword>: #123`
/// - `<keyword> owner/repo#123` / `<keyword>: owner/repo#123`
/// - `<keyword> https://github.com/owner/repo/issues/123`
pub(crate) fn extract_closing_issue_numbers(text: &str, repo_full_name: &str) -> BTreeSet<i64> {
    let mut out = BTreeSet::new();
    if text.is_empty() {
        return out;
    }
    let cleaned = mask_markdown_code(text);
    let bytes = cleaned.as_bytes();
    let repo_bytes = repo_full_name.as_bytes();
    let url_prefix = format!("https://github.com/{repo_full_name}/issues/");
    let url_prefix_bytes = url_prefix.as_bytes();

    let mut i = 0usize;
    while i < bytes.len() {
        if i > 0 && is_word_byte(bytes[i - 1]) {
            i += 1;
            continue;
        }
        let matched = CLOSING_KEYWORDS.iter().find(|kw| {
            let kb = kw.as_bytes();
            bytes.len() >= i + kb.len()
                && bytes[i..i + kb.len()].eq_ignore_ascii_case(kb)
                && bytes
                    .get(i + kb.len())
                    .is_none_or(|&next| !is_word_byte(next))
        });
        let Some(kw) = matched else {
            i += 1;
            continue;
        };
        let mut j = i + kw.len();
        let had_colon = if bytes.get(j) == Some(&b':') {
            j += 1;
            true
        } else {
            false
        };
        let ws_start = j;
        while j < bytes.len() && bytes[j].is_ascii_whitespace() {
            j += 1;
        }
        let had_ws = j > ws_start;
        if !had_colon && !had_ws {
            i += kw.len();
            continue;
        }

        // Pattern 1: `#<digits>`
        let digit_start = if bytes.get(j) == Some(&b'#') {
            Some(j + 1)
        } else if !repo_bytes.is_empty()
            // Pattern 2: `<owner>/<repo>#<digits>`
            && bytes.len() > j + repo_bytes.len()
            && bytes[j..j + repo_bytes.len()].eq_ignore_ascii_case(repo_bytes)
            && bytes.get(j + repo_bytes.len()) == Some(&b'#')
        {
            Some(j + repo_bytes.len() + 1)
        } else if !repo_bytes.is_empty()
            // Pattern 3: `https://github.com/<owner>/<repo>/issues/<digits>`
            && bytes.len() > j + url_prefix_bytes.len()
            && bytes[j..j + url_prefix_bytes.len()].eq_ignore_ascii_case(url_prefix_bytes)
        {
            Some(j + url_prefix_bytes.len())
        } else {
            None
        };

        if let Some(ds) = digit_start {
            let mut de = ds;
            while de < bytes.len() && bytes[de].is_ascii_digit() {
                de += 1;
            }
            if de > ds
                && bytes.get(de).is_none_or(|&next| !is_word_byte(next))
                && let Ok(num) = cleaned[ds..de].parse::<i64>()
                && num > 0
            {
                out.insert(num);
                i = de;
                continue;
            }
        }
        i += kw.len();
    }
    out
}

/// Parses GitHub Issue Timeline API entries (`GET /repos/{full_name}/issues/{n}/timeline`)
/// for structured `cross-referenced` events originating from open or merged PRs in `repo_full_name`.
pub(crate) fn parse_timeline_referencing_prs(
    body: &Value,
    repo_full_name: &str,
) -> Vec<TimelinePrRef> {
    let Some(entries) = body.as_array() else {
        return Vec::new();
    };
    let mut by_num: BTreeMap<i64, LinkedPrState> = BTreeMap::new();
    for entry in entries {
        if entry["event"].as_str() != Some("cross-referenced") {
            continue;
        }
        let issue = &entry["source"]["issue"];
        if !issue["pull_request"].is_object() {
            continue;
        }
        let Some(number) = issue["number"].as_i64().filter(|&n| n > 0) else {
            continue;
        };
        if !timeline_source_matches_repo(issue, repo_full_name) {
            continue;
        }
        let merged = issue["pull_request"]["merged_at"].is_string()
            || issue["merged"].as_bool() == Some(true);
        let state = if merged {
            LinkedPrState::Merged
        } else if issue["state"].as_str() == Some("open") {
            LinkedPrState::Open
        } else {
            // Closed unmerged PR does not resolve the issue.
            continue;
        };
        by_num
            .entry(number)
            .and_modify(|existing| {
                if state == LinkedPrState::Open {
                    *existing = LinkedPrState::Open;
                }
            })
            .or_insert(state);
    }
    by_num
        .into_iter()
        .map(|(number, state)| TimelinePrRef { number, state })
        .collect()
}

fn starts_with_ignore_ascii_case(s: &str, prefix: &str) -> bool {
    s.as_bytes()
        .get(..prefix.len())
        .is_some_and(|head| head.eq_ignore_ascii_case(prefix.as_bytes()))
}

fn ends_with_ignore_ascii_case(s: &str, suffix: &str) -> bool {
    s.len()
        .checked_sub(suffix.len())
        .and_then(|start| s.as_bytes().get(start..))
        .is_some_and(|tail| tail.eq_ignore_ascii_case(suffix.as_bytes()))
}

fn timeline_source_matches_repo(issue: &Value, repo_full_name: &str) -> bool {
    if let Some(full) = issue["repository"]["full_name"].as_str() {
        return full.eq_ignore_ascii_case(repo_full_name);
    }
    if let Some(url) = issue["repository_url"].as_str() {
        let suffix = format!("/{repo_full_name}");
        return ends_with_ignore_ascii_case(url, &suffix);
    }
    if let Some(url) = issue["pull_request"]["html_url"]
        .as_str()
        .or_else(|| issue["html_url"].as_str())
    {
        let needle = format!("/{repo_full_name}/").to_ascii_lowercase();
        return url.to_ascii_lowercase().contains(&needle);
    }
    // Minimal timeline fixtures without repository metadata default to same repo.
    true
}

/// Deterministically identifies release-notes / changelog-only PRs that require no code review.
///
/// Both conditions must hold:
/// 1. Structured PR metadata marks it as a release PR (`head.ref` under `release/` or `releases/`,
///    or conventional release title prefix such as `chore(release):` / `release:`).
/// 2. The compare diff is non-empty, not truncated (`< 300` files), and EVERY modified file
///    (including rename sources via `previous_filename`) belongs strictly to release documentation
///    / changelog / version-marker paths.
///
/// Any PR that also modifies or renames source code, build configs, workflows, or manifests is
/// NOT skipped.
pub(crate) fn is_release_only_pr(live: &Value, compare: &Value) -> bool {
    has_release_pr_marker(live) && all_files_are_release_metadata(compare)
}

fn has_release_pr_marker(live: &Value) -> bool {
    let head_ref = live["head"]["ref"].as_str().unwrap_or("").trim();
    if RELEASE_BRANCH_PREFIXES
        .iter()
        .any(|p| starts_with_ignore_ascii_case(head_ref, p))
    {
        return true;
    }
    let title = live["title"].as_str().unwrap_or("").trim();
    RELEASE_TITLE_PREFIXES
        .iter()
        .any(|p| starts_with_ignore_ascii_case(title, p))
}

fn all_files_are_release_metadata(compare: &Value) -> bool {
    let Some(files) = compare["files"].as_array() else {
        return false;
    };
    if files.is_empty() || files.len() >= GITHUB_COMPARE_MAX_FILES {
        return false;
    }
    files.iter().all(|f| {
        let filename_ok = f["filename"].as_str().is_some_and(is_release_metadata_path);
        let prev_ok = f["previous_filename"].is_null()
            || f["previous_filename"]
                .as_str()
                .is_some_and(is_release_metadata_path);
        filename_ok && prev_ok
    })
}

fn is_release_metadata_path(raw: &str) -> bool {
    let normalized = raw.replace('\\', "/");
    let path = normalized.trim().trim_start_matches("./");
    if path.is_empty() || path.split('/').any(|seg| seg == "..") {
        return false;
    }
    let lower = path.to_ascii_lowercase();
    let basename = lower.rsplit('/').next().unwrap_or("");
    if RELEASE_METADATA_FILENAMES.contains(&basename) {
        return true;
    }
    let in_release_notes_dir = RELEASE_NOTE_DIRS
        .iter()
        .any(|dir| lower.starts_with(dir) || lower.contains(&format!("/{dir}")));
    in_release_notes_dir && (lower.ends_with(".md") || lower.ends_with(".txt"))
}

/// Evaluates the repository's `pr_review_scope` setting (`all | unlinked | external`).
pub(crate) fn pr_review_scope_skip(scope: &str, pr: Option<&PrRow>) -> Option<PrScopeSkip> {
    match scope {
        "unlinked" => pr
            .and_then(|p| p.item_id.as_ref())
            .map(|id| PrScopeSkip::LinkedToItem(id.clone())),
        "external" => {
            if let Some(item_id) = pr.and_then(|p| p.item_id.as_ref()) {
                return Some(PrScopeSkip::LinkedToItem(item_id.clone()));
            }
            if pr.is_some_and(|p| p.opened_by != "other") {
                return Some(PrScopeSkip::NotExternal);
            }
            None
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn closing_keywords_parse_official_forms_and_reject_false_positives() {
        let body = "\
Summary: fixup #999, unclosed #888, my_fixes #777, prefixed #666.
Closes #12
fixes: #34, Resolves acme/widget#56
Closed https://github.com/Acme/Widget/issues/78.
Fixes other/repo#90
Resolves https://github.com/other/repo/issues/91
Inline code `Closes #101` should be ignored.
```
Fixes #102
```
Also fixes #12a (not valid) and Fixed #42!
";
        let got = extract_closing_issue_numbers(body, "acme/widget");
        let expected: BTreeSet<i64> = [12, 34, 42, 56, 78].into_iter().collect();
        assert_eq!(got, expected);
    }

    #[test]
    fn closing_keywords_unclosed_backtick_does_not_eat_body() {
        let body = "Note: stray ` backtick on line 1\nCloses #77\n";
        let got = extract_closing_issue_numbers(body, "acme/widget");
        assert_eq!(got, BTreeSet::from([77]));
    }

    #[test]
    fn timeline_parser_keeps_open_and_merged_same_repo_prs_only() {
        let body = json!([
            {
                "event": "labeled",
                "label": {"name": "bug"}
            },
            {
                "event": "cross-referenced",
                "source": {
                    "type": "issue",
                    "issue": {
                        "number": 10,
                        "state": "open",
                        "repository": {"full_name": "acme/widget"}
                    }
                }
            },
            {
                "event": "cross-referenced",
                "source": {
                    "type": "issue",
                    "issue": {
                        "number": 20,
                        "state": "open",
                        "pull_request": {"url": "https://api.github.com/repos/acme/widget/pulls/20", "merged_at": null},
                        "repository": {"full_name": "Acme/Widget"}
                    }
                }
            },
            {
                "event": "cross-referenced",
                "source": {
                    "type": "issue",
                    "issue": {
                        "number": 21,
                        "state": "closed",
                        "pull_request": {"url": "https://api.github.com/repos/acme/widget/pulls/21", "merged_at": "2026-12-01T00:00:00Z"},
                        "repository": {"full_name": "acme/widget"}
                    }
                }
            },
            {
                "event": "cross-referenced",
                "source": {
                    "type": "issue",
                    "issue": {
                        "number": 22,
                        "state": "closed",
                        "pull_request": {"url": "https://api.github.com/repos/acme/widget/pulls/22", "merged_at": null},
                        "repository": {"full_name": "acme/widget"}
                    }
                }
            },
            {
                "event": "cross-referenced",
                "source": {
                    "type": "issue",
                    "issue": {
                        "number": 23,
                        "state": "open",
                        "pull_request": {"url": "https://api.github.com/repos/other/repo/pulls/23", "merged_at": null},
                        "repository": {"full_name": "other/repo"}
                    }
                }
            }
        ]);
        let got = parse_timeline_referencing_prs(&body, "acme/widget");
        assert_eq!(
            got,
            vec![
                TimelinePrRef {
                    number: 20,
                    state: LinkedPrState::Open,
                },
                TimelinePrRef {
                    number: 21,
                    state: LinkedPrState::Merged,
                },
            ]
        );
    }

    #[test]
    fn release_only_pr_requires_both_marker_and_release_metadata_files() {
        let release_pr = json!({
            "title": "chore(release): v0.22.0",
            "head": {"ref": "release/v0.22.0"}
        });
        let release_diff = json!({
            "files": [
                {"filename": "docs/releases/0.22.0.md"},
                {"filename": "CHANGELOG.md"}
            ]
        });
        assert!(is_release_only_pr(&release_pr, &release_diff));

        // Sneaking a source file into a release PR must NOT be skipped.
        let mixed_diff = json!({
            "files": [
                {"filename": "docs/releases/0.22.0.md"},
                {"filename": "src/auth.rs"}
            ]
        });
        assert!(!is_release_only_pr(&release_pr, &mixed_diff));

        // Manifest changes must NOT be skipped blindly.
        let manifest_diff = json!({
            "files": [
                {"filename": "docs/releases/0.22.0.md"},
                {"filename": "Cargo.toml"}
            ]
        });
        assert!(!is_release_only_pr(&release_pr, &manifest_diff));

        // Non-release PR editing docs/releases is not marked as release PR.
        let regular_pr = json!({
            "title": "docs: fix typo in release guide",
            "head": {"ref": "fix/typo"}
        });
        assert!(!is_release_only_pr(&regular_pr, &release_diff));

        // Renaming a source file into a release-notes path must NOT bypass code review.
        let rename_code_diff = json!({
            "files": [
                {
                    "filename": "docs/releases/auth.md",
                    "previous_filename": "src/auth.rs"
                }
            ]
        });
        assert!(!is_release_only_pr(&release_pr, &rename_code_diff));

        // Renaming one release-metadata file to another remains eligible.
        let rename_meta_diff = json!({
            "files": [
                {
                    "filename": "docs/releases/CHANGELOG.md",
                    "previous_filename": "CHANGELOG.md"
                }
            ]
        });
        assert!(is_release_only_pr(&release_pr, &rename_meta_diff));

        // Malformed non-string previous_filename must not pass.
        let bad_prev_diff = json!({
            "files": [
                {
                    "filename": "docs/releases/0.22.0.md",
                    "previous_filename": 123
                }
            ]
        });
        assert!(!is_release_only_pr(&release_pr, &bad_prev_diff));

        // Non-ASCII (Chinese) PR titles and branch names must not panic on byte-boundary checks.
        let chinese_pr = json!({
            "title": "修复登录超时问题",
            "head": {"ref": "修复/登录超时问题"}
        });
        assert!(!is_release_only_pr(&chinese_pr, &release_diff));

        // Empty or truncated compare is never skipped.
        assert!(!is_release_only_pr(&release_pr, &json!({"files": []})));
        let truncated: Vec<Value> = (0..GITHUB_COMPARE_MAX_FILES)
            .map(|i| json!({"filename": format!("docs/releases/{i}.md")}))
            .collect();
        assert!(!is_release_only_pr(
            &release_pr,
            &json!({"files": truncated})
        ));
    }

    #[test]
    fn timeline_source_matches_repo_handles_non_ascii_repository_url() {
        let body = json!([
            {
                "event": "cross-referenced",
                "source": {
                    "type": "issue",
                    "issue": {
                        "number": 31,
                        "state": "open",
                        "repository_url": "https://example.test/中文路径/登录超时",
                        "pull_request": {"url": "https://api.github.com/repos/other/repo/pulls/31"}
                    }
                }
            },
            {
                "event": "cross-referenced",
                "source": {
                    "type": "issue",
                    "issue": {
                        "number": 32,
                        "state": "open",
                        "repository_url": "https://api.github.com/repos/Acme/Widget",
                        "pull_request": {"url": "https://api.github.com/repos/acme/widget/pulls/32"}
                    }
                }
            }
        ]);
        let got = parse_timeline_referencing_prs(&body, "acme/widget");
        assert_eq!(
            got,
            vec![TimelinePrRef {
                number: 32,
                state: LinkedPrState::Open,
            }]
        );
    }

    #[test]
    fn settle_delay_handles_fresh_and_aged_issues_with_second_quantization() {
        let settle = Duration::from_secs(45);
        // Fresh issue created at 100.000s, now is 100.400s -> quantization protects full 45s wait.
        assert_eq!(
            remaining_settle_delay(settle, Some(100_000), 100_400),
            Duration::from_secs(45)
        );
        // Issue created 20s ago (100.000s, now 120.500s) -> min elapsed 19.5s -> 25.5s left.
        assert_eq!(
            remaining_settle_delay(settle, Some(100_000), 120_500),
            Duration::from_millis(25_500)
        );
        // Aged issue (polled 120s after creation) -> zero wait.
        assert_eq!(
            remaining_settle_delay(settle, Some(100_000), 220_000),
            Duration::ZERO
        );
        // Zero configured delay -> zero wait.
        assert_eq!(
            remaining_settle_delay(Duration::ZERO, Some(100_000), 100_100),
            Duration::ZERO
        );
    }

    #[test]
    fn pr_review_scope_filters_linked_and_non_external_prs() {
        let pr = |item_id: Option<&str>, opened_by: &str| PrRow {
            id: "ghp_1".into(),
            workspace_id: "ws".into(),
            repo_id: "ghr_1".into(),
            number: 1,
            gh_id: 1,
            title: "t".into(),
            url: "u".into(),
            state: "open".into(),
            draft: false,
            head_ref: "feat".into(),
            head_sha: "a".repeat(40),
            base_ref: "main".into(),
            author_login: "u".into(),
            author_account_id: None,
            opened_by: opened_by.into(),
            body_excerpt: String::new(),
            checks_state: "none".into(),
            review_state: "none".into(),
            mergeable: None,
            item_id: item_id.map(String::from),
            link_source: None,
            created: 0,
            updated: 0,
            merged_at: None,
            closed_at: None,
        };
        let linked = pr(Some("ST-10"), "steve");
        let mine = pr(None, "me");
        let external = pr(None, "other");

        assert_eq!(pr_review_scope_skip("all", Some(&linked)), None);
        assert_eq!(
            pr_review_scope_skip("unlinked", Some(&linked)),
            Some(PrScopeSkip::LinkedToItem("ST-10".into()))
        );
        assert_eq!(pr_review_scope_skip("unlinked", Some(&mine)), None);
        assert_eq!(
            pr_review_scope_skip("external", Some(&linked)),
            Some(PrScopeSkip::LinkedToItem("ST-10".into()))
        );
        assert_eq!(
            pr_review_scope_skip("external", Some(&mine)),
            Some(PrScopeSkip::NotExternal)
        );
        assert_eq!(pr_review_scope_skip("external", Some(&external)), None);
    }
}
