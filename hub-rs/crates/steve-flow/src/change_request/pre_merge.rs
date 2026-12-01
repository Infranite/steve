//! Repository-level & project-level declarative pre-merge checks (`AGENTS.md` + project config).

use std::collections::BTreeMap;

use regex::Regex;
use steve_types::{PreMergeCheckResult, PreMergeCheckRule};

use super::error::ChangeRequestError;
use super::host::ChangeRequestHost;

const FENCE_TAG: &str = "```steve-pre-merge";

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
        let re = Regex::new(line_regex)?;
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
        results.push(check_monotonic_lock_contents(
            name,
            path,
            &re,
            &base_content,
            &head_text,
        ));
    }
    Ok(results)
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

fn check_monotonic_lock_contents(
    name: &str,
    path: &str,
    re: &Regex,
    base: &str,
    head: &str,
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
    let mut expected = base_max + 1;
    for n in &added {
        if *n != expected {
            return PreMergeCheckResult {
                name: name.to_string(),
                passed: false,
                detail: format!(
                    "{path} conflict: expected next entry {expected} after target branch max {base_max}, found {n}"
                ),
                blocking_rework: true,
            };
        }
        expected += 1;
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

/// Minimal deterministic path glob matcher (`**`, `*`, literal characters).
pub fn glob_match(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    glob_match_chars(&p, &t)
}

fn glob_match_chars(p: &[char], t: &[char]) -> bool {
    if p.is_empty() {
        return t.is_empty();
    }
    if p.len() >= 2 && p[0] == '*' && p[1] == '*' {
        let mut rest = &p[2..];
        if rest.first() == Some(&'/') {
            rest = &rest[1..];
        }
        for i in 0..=t.len() {
            if glob_match_chars(rest, &t[i..]) {
                return true;
            }
        }
        return false;
    }
    if p[0] == '*' {
        for i in 0..=t.len() {
            if i > 0 && t[i - 1] == '/' {
                break;
            }
            if glob_match_chars(&p[1..], &t[i..]) {
                return true;
            }
        }
        return false;
    }
    if !t.is_empty() && (p[0] == '?' || p[0] == t[0]) {
        return glob_match_chars(&p[1..], &t[1..]);
    }
    false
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
    fn glob_matches_recursive_and_single_segment() {
        assert!(glob_match("web/src/**", "web/src/github/repo.tsx"));
        assert!(!glob_match("web/src/*.ts", "web/src/github/repo.tsx"));
        assert!(glob_match("web/src/*.ts", "web/src/app.ts"));
    }
}
