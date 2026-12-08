//! Repository-level & project-level declarative pre-merge checks (`AGENTS.md` + project config).

use std::collections::BTreeMap;

use regex::{Regex, RegexBuilder};
use steve_types::{PreMergeCheckResult, PreMergeCheckRule};

use super::error::ChangeRequestError;
use super::host::ChangeRequestHost;

const FENCE_TAG: &str = "```steve-pre-merge";
/// Bounded regex compiled size limit to prevent pathological compilation in pre-merge checks.
pub const MAX_PRE_MERGE_REGEX_BYTES: usize = 256 * 1024;

/// Extracts declarative `steve-pre-merge` JSON blocks from a repository's `AGENTS.md`.
/// Returns an explicit config error when a `steve-pre-merge` block contains invalid JSON.
pub fn parse_agents_pre_merge_checks(
    agents_md: Option<&str>,
) -> Result<Vec<PreMergeCheckRule>, ChangeRequestError> {
    let Some(body) = agents_md else {
        return Ok(Vec::new());
    };
    let mut rules = Vec::new();
    let mut lines = body.lines().peekable();
    while let Some(line) = lines.next() {
        if line.trim() == FENCE_TAG {
            let mut block = String::new();
            let mut closed = false;
            for inner in lines.by_ref() {
                if inner.trim() == "```" {
                    closed = true;
                    break;
                }
                block.push_str(inner);
                block.push('\n');
            }
            if !closed {
                return Err(ChangeRequestError::ConfigError(
                    "unclosed ```steve-pre-merge block in AGENTS.md".into(),
                ));
            }
            let parsed: Vec<PreMergeCheckRule> = serde_json::from_str(&block).map_err(|e| {
                ChangeRequestError::ConfigError(format!(
                    "malformed JSON in AGENTS.md ```steve-pre-merge block: {e}"
                ))
            })?;
            rules.extend(parsed);
        }
    }
    Ok(rules)
}

/// Merges `AGENTS.md` checks with project-level overrides (project rules win on duplicate `name`).
pub fn merge_pre_merge_checks(
    agents_rules: Vec<PreMergeCheckRule>,
    project_rules: Vec<PreMergeCheckRule>,
) -> Vec<PreMergeCheckRule> {
    let mut by_name = BTreeMap::new();
    for rule in agents_rules {
        by_name.insert(rule_name(&rule).to_string(), rule);
    }
    for rule in project_rules {
        by_name.insert(rule_name(&rule).to_string(), rule);
    }
    by_name.into_values().collect()
}

fn rule_name(rule: &PreMergeCheckRule) -> &str {
    match rule {
        PreMergeCheckRule::MonotonicLockFile { name, .. }
        | PreMergeCheckRule::ReviewRequirement { name, .. } => name.as_str(),
    }
}

/// Evaluates deterministic pre-merge rules (such as monotonic migration `LOCK` ordering) via the
/// hosting plugin's remote file API (zero local filesystem access).
pub async fn evaluate_pre_merge_checks(
    host: &dyn ChangeRequestHost,
    ws: &str,
    repo_id: &str,
    base_branch: &str,
    head_sha: &str,
    changed_files: &[String],
    rules: &[PreMergeCheckRule],
) -> Result<Vec<PreMergeCheckResult>, ChangeRequestError> {
    let mut results = Vec::new();
    for rule in rules {
        let PreMergeCheckRule::MonotonicLockFile {
            name,
            path,
            line_regex,
        } = rule
        else {
            continue;
        };
        let relevant = file_or_sibling_dir_changed(path, changed_files);
        if !relevant {
            results.push(PreMergeCheckResult {
                name: name.to_string(),
                passed: true,
                detail: format!("{path}: unchanged"),
                blocking_rework: false,
            });
            continue;
        }
        let re = compile_pre_merge_regex(name, line_regex)?;
        let base_content = host
            .read_repo_file(ws, repo_id, base_branch, path)
            .await?
            .unwrap_or_default();
        let head_content = host.read_repo_file(ws, repo_id, head_sha, path).await?;
        let Some(head_text) = head_content else {
            results.push(PreMergeCheckResult {
                name: name.to_string(),
                passed: false,
                detail: format!("{path} is missing at head {head_sha}"),
                blocking_rework: true,
            });
            continue;
        };
        let siblings = changed_sibling_files(path, changed_files);
        results.push(check_monotonic_lock_contents_with_siblings(
            name,
            path,
            &re,
            &base_content,
            &head_text,
            &siblings,
        ));
    }
    Ok(results)
}

/// Compiles a `MonotonicLockFile::line_regex` with an explicit NFA size limit and validates
/// capture group 1 (used to extract the monotonic entry number).
pub fn compile_pre_merge_regex(name: &str, line_regex: &str) -> Result<Regex, ChangeRequestError> {
    let re = RegexBuilder::new(line_regex)
        .size_limit(MAX_PRE_MERGE_REGEX_BYTES)
        .build()?;
    if re.captures_len() < 2 {
        return Err(ChangeRequestError::ConfigError(format!(
            "pre-merge rule `{name}` line_regex `{line_regex}` must declare capture group 1 for entry numbering"
        )));
    }
    Ok(re)
}

fn changed_sibling_files<'a>(lock_path: &str, changed_files: &'a [String]) -> Vec<&'a str> {
    let Some((dir, _)) = lock_path.rsplit_once('/') else {
        return Vec::new();
    };
    let prefix = format!("{dir}/");
    changed_files
        .iter()
        .filter(|f| f.as_str() != lock_path && f.starts_with(&prefix))
        .map(String::as_str)
        .collect()
}

fn file_or_sibling_dir_changed(lock_path: &str, changed_files: &[String]) -> bool {
    if changed_files.iter().any(|f| f == lock_path) {
        return true;
    }
    let Some((dir, _)) = lock_path.rsplit_once('/') else {
        return false;
    };
    let prefix = format!("{dir}/");
    changed_files.iter().any(|f| f.starts_with(&prefix))
}

#[cfg(test)]
fn check_monotonic_lock_contents(
    name: &str,
    path: &str,
    re: &Regex,
    base: &str,
    head: &str,
) -> PreMergeCheckResult {
    check_monotonic_lock_contents_with_siblings(name, path, re, base, head, &[])
}

fn check_monotonic_lock_contents_with_siblings(
    name: &str,
    path: &str,
    re: &Regex,
    base: &str,
    head: &str,
    siblings: &[&str],
) -> PreMergeCheckResult {
    let parse_nums = |text: &str| -> Result<(Vec<u64>, BTreeMap<u64, String>), String> {
        let mut seq = Vec::new();
        let mut map = BTreeMap::new();
        for line in text.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            if let Some(caps) = re.captures(trimmed)
                && let Some(m) = caps.get(1)
            {
                let n: u64 = m
                    .as_str()
                    .parse()
                    .map_err(|_| format!("invalid number '{}' in {path}", m.as_str()))?;
                if map.insert(n, trimmed.to_string()).is_some() {
                    return Err(format!("duplicate entry number {n} in {path}"));
                }
                seq.push(n);
            }
        }
        Ok((seq, map))
    };

    let (base_seq, base_map) = match parse_nums(base) {
        Ok(v) => v,
        Err(err) => {
            return PreMergeCheckResult {
                name: name.to_string(),
                passed: false,
                detail: err,
                blocking_rework: false,
            };
        }
    };
    let (head_seq, head_map) = match parse_nums(head) {
        Ok(v) => v,
        Err(err) => {
            return PreMergeCheckResult {
                name: name.to_string(),
                passed: false,
                detail: err,
                blocking_rework: true,
            };
        }
    };

    // Every existing baseline entry must remain in head identically (no removal, renumbering, or
    // hash/filename collision).
    for b in &base_seq {
        let base_line = &base_map[b];
        match head_map.get(b) {
            None => {
                return PreMergeCheckResult {
                    name: name.to_string(),
                    passed: false,
                    detail: format!("{path} removed or renumbered baseline entry {b}"),
                    blocking_rework: true,
                };
            }
            Some(head_line) if head_line != base_line => {
                return PreMergeCheckResult {
                    name: name.to_string(),
                    passed: false,
                    detail: format!(
                        "{path} conflict on entry {b}: target branch has `{base_line}`, PR head has `{head_line}`"
                    ),
                    blocking_rework: true,
                };
            }
            Some(_) => {}
        }
    }

    let base_max = base_seq.iter().copied().max().unwrap_or(0);
    let added: Vec<u64> = head_seq
        .iter()
        .copied()
        .filter(|n| !base_map.contains_key(n))
        .collect();
    if let Some(&bad) = added.iter().find(|&&n| n <= base_max) {
        return PreMergeCheckResult {
            name: name.to_string(),
            passed: false,
            detail: format!(
                "{path} conflict: new entry {bad} must be strictly greater than target branch max {base_max}"
            ),
            blocking_rework: true,
        };
    }

    // Also check new additions strictly increase sequentially without gaps relative to base_max.
    for (expected, &n) in (base_max + 1..).zip(added.iter()) {
        if n != expected {
            return PreMergeCheckResult {
                name: name.to_string(),
                passed: false,
                detail: format!(
                    "{path} conflict: expected next entry {expected} after target branch max {base_max}, found {n}"
                ),
                blocking_rework: true,
            };
        }
    }

    // Fail closed if a changed file in the sibling directory uses a numeric entry omitted from
    // `head_map` (including when `line_regex` targets LOCK-line metadata and returns `None` on the
    // bare sibling filename), or when LOCK added no entries while an unmatched sibling changed.
    for sibling in siblings {
        let filename = sibling.rsplit('/').next().unwrap_or(sibling);
        let captured = re
            .captures(filename)
            .and_then(|caps| caps.get(1))
            .map(|m| m.as_str());
        let leading_digits: String = filename
            .chars()
            .take_while(|c| c.is_ascii_digit())
            .collect();
        let entry_str =
            captured.or_else(|| (!leading_digits.is_empty()).then_some(leading_digits.as_str()));
        if let Some(raw_num) = entry_str {
            match raw_num.parse::<u64>() {
                Ok(n) if head_map.contains_key(&n) => {}
                Ok(n) => {
                    return PreMergeCheckResult {
                        name: name.to_string(),
                        passed: false,
                        detail: format!(
                            "{path} missing entry {n} for changed sibling file `{sibling}`"
                        ),
                        blocking_rework: true,
                    };
                }
                Err(_) => {
                    return PreMergeCheckResult {
                        name: name.to_string(),
                        passed: false,
                        detail: format!("{path}: invalid entry number in sibling file `{sibling}`"),
                        blocking_rework: true,
                    };
                }
            }
        } else if added.is_empty() {
            return PreMergeCheckResult {
                name: name.to_string(),
                passed: false,
                detail: format!(
                    "{path} unchanged while sibling file `{sibling}` changed without matching entry"
                ),
                blocking_rework: true,
            };
        }
    }

    PreMergeCheckResult {
        name: name.to_string(),
        passed: true,
        detail: if added.is_empty() {
            format!("{path}: up to date with target branch (max {base_max})")
        } else {
            format!("{path}: verified new entries {:?} > {base_max}", added)
        },
        blocking_rework: false,
    }
}

/// Returns review instructions whose globs match at least one changed file.
pub fn matching_review_requirements<'a>(
    changed_files: &[String],
    rules: &'a [PreMergeCheckRule],
) -> Vec<&'a str> {
    let mut out = Vec::new();
    for rule in rules {
        if let PreMergeCheckRule::ReviewRequirement {
            path_globs,
            instruction,
            ..
        } = rule
            && (path_globs.is_empty()
                || changed_files
                    .iter()
                    .any(|file| path_globs.iter().any(|g| glob_match(g, file))))
        {
            out.push(instruction.as_str());
        }
    }
    out
}

#[derive(Clone, Copy)]
enum GlobTok {
    AnyDeep,
    AnySeg,
    AnyChar,
    Literal(char),
}

/// Polynomial-time deterministic path glob matcher (`**`, `*`, `?`, literal characters).
pub fn glob_match(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let mut toks = Vec::with_capacity(p.len());
    let mut i = 0;
    while i < p.len() {
        if i + 1 < p.len() && p[i] == '*' && p[i + 1] == '*' {
            i += 2;
            if i < p.len() && p[i] == '/' {
                i += 1;
            }
            toks.push(GlobTok::AnyDeep);
        } else if p[i] == '*' {
            i += 1;
            toks.push(GlobTok::AnySeg);
        } else if p[i] == '?' {
            i += 1;
            toks.push(GlobTok::AnyChar);
        } else {
            toks.push(GlobTok::Literal(p[i]));
            i += 1;
        }
    }
    let t: Vec<char> = text.chars().collect();
    let m = t.len();
    let mut dp = vec![false; m + 1];
    dp[0] = true;
    for tok in toks {
        let mut next = vec![false; m + 1];
        match tok {
            GlobTok::AnyDeep => {
                next[0] = dp[0];
                for j in 1..=m {
                    next[j] = dp[j] || next[j - 1];
                }
            }
            GlobTok::AnySeg => {
                next[0] = dp[0];
                for j in 1..=m {
                    next[j] = dp[j] || (t[j - 1] != '/' && next[j - 1]);
                }
            }
            GlobTok::AnyChar => {
                next[1..=m].copy_from_slice(&dp[..m]);
            }
            GlobTok::Literal(c) => {
                for j in 1..=m {
                    next[j] = dp[j - 1] && t[j - 1] == c;
                }
            }
        }
        dp = next;
    }
    dp[m]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_agents_md_steve_pre_merge_block_and_merges_overrides() {
        let md = r#"
# Docs
```steve-pre-merge
[
  {
    "kind": "monotonic_lock_file",
    "name": "migration_lock",
    "path": "hub-rs/crates/steve-store/migrations/LOCK",
    "line_regex": "^(\\d+)\\.sql\\b"
  },
  {
    "kind": "review_requirement",
    "name": "web_ui",
    "path_globs": ["web/src/**"],
    "instruction": "Inspect before/after screenshots under Quiet UI rules."
  }
]
```
"#;
        let parsed = parse_agents_pre_merge_checks(Some(md)).unwrap();
        assert_eq!(parsed.len(), 2);

        let override_rule = PreMergeCheckRule::ReviewRequirement {
            name: "web_ui".into(),
            path_globs: vec!["web/src/**/*.tsx".into()],
            instruction: "Project override".into(),
        };
        let merged = merge_pre_merge_checks(parsed, vec![override_rule]);
        assert_eq!(merged.len(), 2);
        let reqs = matching_review_requirements(&["web/src/github/repo.tsx".into()], &merged);
        assert_eq!(reqs, vec!["Project override"]);
    }

    #[test]
    fn rejects_malformed_steve_pre_merge_json() {
        let md = "```steve-pre-merge\n{broken\n```\n";
        assert!(parse_agents_pre_merge_checks(Some(md)).is_err());
    }

    #[test]
    fn monotonic_lock_detects_collision_gap_and_clean_append() {
        let re = Regex::new(r"^(\d+)\.sql\b").unwrap();
        let base = "152.sql a\n153.sql b\n";
        let clean = check_monotonic_lock_contents(
            "migration_lock",
            "LOCK",
            &re,
            base,
            "152.sql a\n153.sql b\n154.sql c\n",
        );
        assert!(clean.passed, "{}", clean.detail);

        let duplicate = check_monotonic_lock_contents(
            "migration_lock",
            "LOCK",
            &re,
            base,
            "152.sql a\n153.sql b\n153.sql other\n",
        );
        assert!(!duplicate.passed);
        assert!(duplicate.blocking_rework);

        let base_moved = "152.sql a\n153.sql b\n154.sql other\n";
        let conflict = check_monotonic_lock_contents(
            "migration_lock",
            "LOCK",
            &re,
            base_moved,
            "152.sql a\n153.sql b\n154.sql mine\n",
        );
        assert!(!conflict.passed);
        assert!(conflict.blocking_rework);

        let gap = check_monotonic_lock_contents(
            "migration_lock",
            "LOCK",
            &re,
            base,
            "152.sql a\n153.sql b\n155.sql c\n",
        );
        assert!(!gap.passed);
    }

    #[test]
    fn glob_matches_recursive_and_single_segment_and_handles_adversarial_patterns() {
        assert!(glob_match("web/src/**", "web/src/github/repo.tsx"));
        assert!(glob_match("web/src/**/repo.tsx", "web/src/repo.tsx"));
        assert!(!glob_match("web/src/*.ts", "web/src/github/repo.tsx"));
        assert!(glob_match("web/src/*.ts", "web/src/app.ts"));
        let evil_pat = "a*".repeat(40) + "b";
        let evil_txt = "a".repeat(80) + "c";
        assert!(!glob_match(&evil_pat, &evil_txt));
    }

    #[test]
    fn regex_without_capture_group_is_rejected_and_sibling_without_lock_fails_closed() {
        let err = compile_pre_merge_regex("lock", r"^\d+\.sql$").unwrap_err();
        assert!(matches!(err, ChangeRequestError::ConfigError(_)));

        let re = compile_pre_merge_regex("lock", r"^(\d+)\.sql\b").unwrap();
        let res = check_monotonic_lock_contents_with_siblings(
            "migration_lock",
            "migrations/LOCK",
            &re,
            "152.sql a\n",
            "152.sql a\n",
            &["migrations/153.sql"],
        );
        assert!(!res.passed);
        assert!(res.blocking_rework);

        // Even when `line_regex` expects trailing hash/text on LOCK lines (so `captures(filename)`
        // returns `None` on bare sibling filenames), numbered and unnumbered siblings fail closed.
        let strict_lock_re = compile_pre_merge_regex("lock", r"^(\d+)\.sql\s+[0-9a-f]+$").unwrap();
        let numbered_missing = check_monotonic_lock_contents_with_siblings(
            "migration_lock",
            "migrations/LOCK",
            &strict_lock_re,
            "152.sql aaaa\n",
            "152.sql aaaa\n",
            &["migrations/153.sql"],
        );
        assert!(!numbered_missing.passed);
        assert!(numbered_missing.blocking_rework);

        let unnumbered_sibling = check_monotonic_lock_contents_with_siblings(
            "migration_lock",
            "migrations/LOCK",
            &strict_lock_re,
            "152.sql aaaa\n",
            "152.sql aaaa\n",
            &["migrations/untracked.sql"],
        );
        assert!(!unnumbered_sibling.passed);
        assert!(unnumbered_sibling.blocking_rework);
    }
}
