//! Deterministic, regex-free GitHub Actions workflow YAML metadata parser and resolver.
//!
//! Extracts structured job definitions (`id`, `name`, `needs`, and `timeout-minutes`) from raw
//! workflow YAML retrieved at a workflow run's commit SHA (`GET /repos/{o}/{r}/contents/{path}`),
//! without third-party YAML dependencies or text heuristics.

use std::collections::{BTreeMap, BTreeSet};

use base64::Engine as _;
use serde_json::Value;

/// GitHub Actions default per-job timeout limit when `jobs.<id>.timeout-minutes` is omitted
/// (6 hours = 360 minutes per GitHub Actions documentation).
pub const DEFAULT_ACTIONS_JOB_TIMEOUT_MINUTES: u64 = 360;

/// Maximum decoded workflow YAML size (512 KiB) fetched via the GitHub Contents API.
/// Real workflows (such as `.github/workflows/ci.yml` at ~60 KiB) fit well within this cap.
pub const MAX_WORKFLOW_YAML_BYTES: usize = 512 * 1024;

/// Defensive upper bound on parsed workflow jobs per workflow file.
pub const MAX_WORKFLOW_JOBS: usize = 256;

/// Whole-second ISO-8601 quantization tolerance when comparing `completed_at - started_at` (ms)
/// against `timeout-minutes * 60_000`.
///
/// GitHub REST timestamps have 1-second resolution (`floor(end) - ceil(start)` yields a worst-case
/// negative truncation error strictly below `2_000 ms`, whereas runner teardown only lengthens
/// observed duration). Using `2_000 ms` prevents 1s-resolution false negatives without accepting
/// earlier manual cancellations.
pub const JOB_TIMEOUT_CLOCK_TOLERANCE_MS: i64 = 2_000;

/// Minimum GitHub Actions `timeout-minutes` value (1 minute = 60,000 ms), guaranteeing parsed
/// fixed timeouts always stay well above [`JOB_TIMEOUT_CLOCK_TOLERANCE_MS`].
const MIN_TIMEOUT_MINUTES: f64 = 1.0;

/// Defensive finite upper bound on `timeout-minutes` (one year in minutes) preventing arithmetic
/// overflow on malformed inputs.
const MAX_TIMEOUT_MINUTES_U64: u64 = 365 * 24 * 60;
const MAX_TIMEOUT_MINUTES: f64 = MAX_TIMEOUT_MINUTES_U64 as f64;

/// Internal graph-node prefix used in `job_needs` for YAML job IDs so transitive multi-hop edges
/// remain intact across skipped intermediate jobs without colliding with display names.
const SYNTHETIC_JOB_ID_PREFIX: &str = "\0job:";

/// Structured job timeout configuration from `jobs.<id>.timeout-minutes`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobTimeoutSpec {
    /// Fixed timeout in milliseconds (explicit numeric `timeout-minutes`, or the Actions default of
    /// [`DEFAULT_ACTIONS_JOB_TIMEOUT_MINUTES`] when omitted).
    FixedMs(i64),
    /// Dynamic expression (e.g. `${{ inputs.timeout }}`) or unparseable value; never guessed.
    Dynamic,
}

/// Structured job definition parsed from a workflow's `jobs:` mapping.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkflowJobDef {
    pub id: String,
    pub name: Option<String>,
    pub needs: Vec<String>,
    pub timeout: JobTimeoutSpec,
}

/// Parsed subset of a GitHub Actions workflow YAML file needed for deterministic triage.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WorkflowDef {
    pub jobs: Vec<WorkflowJobDef>,
}

/// Per-run structured workflow metadata resolved onto concrete check-run / job display names.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ResolvedRunWorkflow {
    /// Directed dependency edges keyed by lowercase runtime job name (and internal YAML ID nodes).
    pub job_needs: BTreeMap<String, Vec<String>>,
    /// Fixed `timeout-minutes` limits (ms) keyed by lowercase runtime job name.
    pub job_timeouts_ms: BTreeMap<String, i64>,
}

/// Failure modes when decoding a GitHub Contents API response body for a workflow file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContentsDecodeError {
    TooLarge,
    InvalidPayload,
}

/// True when `path` is a safe relative repository file path (non-empty, relative, no `..`/`.` or NUL).
pub fn is_safe_workflow_path(path: &str) -> bool {
    let trimmed = path.trim();
    if trimmed.is_empty()
        || trimmed.starts_with('/')
        || trimmed.starts_with('\\')
        || trimmed.contains('\0')
        || trimmed.contains('\\')
    {
        return false;
    }
    let mut has_component = false;
    for comp in trimmed.split('/') {
        if comp.is_empty() || comp == "." || comp == ".." {
            return false;
        }
        has_component = true;
    }
    has_component
}

/// Builds a properly encoded GitHub REST Contents API path+query
/// (`/repos/{owner}/{repo}/contents/{workflow_path}?ref={git_ref}`) using strict URL encoding.
pub fn contents_api_path(full_name: &str, workflow_path: &str, git_ref: &str) -> Option<String> {
    if !is_safe_workflow_path(workflow_path) {
        return None;
    }
    let ref_trimmed = git_ref.trim();
    if ref_trimmed.is_empty() {
        return None;
    }
    let mut owners = full_name.split('/').filter(|s| !s.is_empty());
    let owner = owners.next()?;
    let repo = owners.next()?;
    if owners.next().is_some() {
        return None;
    }
    let mut url = url::Url::parse("https://api.github.com").ok()?;
    {
        let mut segs = url.path_segments_mut().ok()?;
        segs.push("repos");
        segs.push(owner);
        segs.push(repo);
        segs.push("contents");
        for part in workflow_path.trim().split('/') {
            segs.push(part);
        }
    }
    url.query_pairs_mut().append_pair("ref", ref_trimmed);
    Some(format!("{}?{}", url.path(), url.query()?))
}

/// Decodes a `GET /repos/{o}/{r}/contents/{path}` JSON response containing a base64 workflow file,
/// enforcing [`MAX_WORKFLOW_YAML_BYTES`].
pub fn decode_github_contents_yaml(body: &Value) -> Result<String, ContentsDecodeError> {
    if let Some(kind) = body["type"].as_str()
        && kind != "file"
    {
        return Err(ContentsDecodeError::InvalidPayload);
    }
    if body["size"]
        .as_u64()
        .is_some_and(|n| n > MAX_WORKFLOW_YAML_BYTES as u64)
    {
        return Err(ContentsDecodeError::TooLarge);
    }
    if body["encoding"].as_str() != Some("base64") {
        return Err(ContentsDecodeError::InvalidPayload);
    }
    let Some(raw) = body["content"].as_str() else {
        return Err(ContentsDecodeError::InvalidPayload);
    };
    let max_b64_len = (MAX_WORKFLOW_YAML_BYTES / 3 + 2) * 4;
    let mut cleaned = String::with_capacity(raw.len().min(max_b64_len));
    for b in raw.bytes() {
        if b.is_ascii_whitespace() {
            continue;
        }
        if cleaned.len() >= max_b64_len {
            return Err(ContentsDecodeError::TooLarge);
        }
        cleaned.push(b as char);
    }
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(cleaned.as_bytes())
        .map_err(|_| ContentsDecodeError::InvalidPayload)?;
    if bytes.len() > MAX_WORKFLOW_YAML_BYTES {
        return Err(ContentsDecodeError::TooLarge);
    }
    String::from_utf8(bytes).map_err(|_| ContentsDecodeError::InvalidPayload)
}

fn default_timeout_spec() -> JobTimeoutSpec {
    JobTimeoutSpec::FixedMs((DEFAULT_ACTIONS_JOB_TIMEOUT_MINUTES as i64) * 60_000)
}

fn strip_yaml_comment(s: &str) -> &str {
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if in_double {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_double = false;
            }
            i += 1;
            continue;
        }
        if in_single {
            if b == b'\'' {
                if bytes.get(i + 1) == Some(&b'\'') {
                    i += 2;
                    continue;
                }
                in_single = false;
            }
            i += 1;
            continue;
        }
        match b {
            b'\'' => in_single = true,
            b'"' => in_double = true,
            b'#' if i == 0 || matches!(bytes[i - 1], b' ' | b'\t') => {
                return s[..i].trim_end();
            }
            _ => {}
        }
        i += 1;
    }
    s.trim_end()
}

fn split_yaml_mapping(line_trimmed: &str) -> Option<(&str, &str)> {
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    let bytes = line_trimmed.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if in_double {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_double = false;
            }
            i += 1;
            continue;
        }
        if in_single {
            if b == b'\'' {
                if bytes.get(i + 1) == Some(&b'\'') {
                    i += 2;
                    continue;
                }
                in_single = false;
            }
            i += 1;
            continue;
        }
        match b {
            b'\'' => in_single = true,
            b'"' => in_double = true,
            b':' if i + 1 == bytes.len() || matches!(bytes[i + 1], b' ' | b'\t') => {
                let key = line_trimmed[..i].trim();
                let val = line_trimmed[i + 1..].trim();
                return (!key.is_empty()).then_some((key, val));
            }
            _ => {}
        }
        i += 1;
    }
    None
}

fn unquote_yaml_scalar(s: &str) -> String {
    let t = s.trim();
    if t.len() >= 2 && t.starts_with('\'') && t.ends_with('\'') {
        return t[1..t.len() - 1].replace("''", "'");
    }
    if t.len() >= 2 && t.starts_with('"') && t.ends_with('"') {
        let inner = &t[1..t.len() - 1];
        let mut out = String::with_capacity(inner.len());
        let mut chars = inner.chars();
        while let Some(c) = chars.next() {
            if c == '\\' {
                if let Some(next) = chars.next() {
                    match next {
                        '\\' | '"' | '/' => out.push(next),
                        'n' => out.push('\n'),
                        'r' => out.push('\r'),
                        't' => out.push('\t'),
                        other => {
                            out.push('\\');
                            out.push(other);
                        }
                    }
                } else {
                    out.push('\\');
                }
            } else {
                out.push(c);
            }
        }
        return out;
    }
    t.to_owned()
}

fn is_block_scalar_header(val_no_comment: &str) -> bool {
    let t = val_no_comment.trim();
    let Some(rest) = t.strip_prefix('|').or_else(|| t.strip_prefix('>')) else {
        return false;
    };
    let mut seen_chomp = false;
    let mut seen_digit = false;
    for ch in rest.chars() {
        match ch {
            '-' | '+' if !seen_chomp => seen_chomp = true,
            '1'..='9' if !seen_digit => seen_digit = true,
            _ => return false,
        }
    }
    true
}

fn parse_timeout_minutes(val_no_comment: &str) -> JobTimeoutSpec {
    let raw = unquote_yaml_scalar(val_no_comment);
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.contains("${{") {
        return JobTimeoutSpec::Dynamic;
    }
    if let Ok(mins) = trimmed.parse::<u64>() {
        if mins == 0 || mins > MAX_TIMEOUT_MINUTES_U64 {
            return JobTimeoutSpec::Dynamic;
        }
        return mins
            .checked_mul(60_000)
            .and_then(|ms| i64::try_from(ms).ok())
            .filter(|ms| *ms > JOB_TIMEOUT_CLOCK_TOLERANCE_MS)
            .map_or(JobTimeoutSpec::Dynamic, JobTimeoutSpec::FixedMs);
    }
    if let Ok(mins) = trimmed.parse::<f64>()
        && mins.is_finite()
        && (MIN_TIMEOUT_MINUTES..=MAX_TIMEOUT_MINUTES).contains(&mins)
    {
        let ms = (mins * 60_000.0).round();
        if ms.is_finite() && ms >= 60_000.0 && ms <= i64::MAX as f64 {
            return JobTimeoutSpec::FixedMs(ms as i64);
        }
    }
    JobTimeoutSpec::Dynamic
}

fn parse_flow_needs(flow: &str, out: &mut Vec<String>) {
    let inner = flow
        .trim()
        .strip_prefix('[')
        .unwrap_or(flow)
        .rsplit_once(']')
        .map(|(head, _)| head)
        .unwrap_or(flow);
    for item in inner.split(',') {
        let name = unquote_yaml_scalar(item);
        let name = name.trim();
        if !name.is_empty() {
            out.push(name.to_owned());
        }
    }
}

/// Parses GitHub Actions `jobs.<id>.{name, needs, timeout-minutes}` from workflow YAML text.
pub fn parse_workflow_yaml(yaml: &str) -> WorkflowDef {
    let clean = yaml.strip_prefix('\u{feff}').unwrap_or(yaml);
    let mut jobs = Vec::new();
    let mut in_jobs = false;
    let mut jobs_indent: Option<usize> = None;
    let mut current_job: Option<WorkflowJobDef> = None;
    let mut job_prop_indent: Option<usize> = None;
    let mut in_needs_block: Option<usize> = None;
    let mut in_needs_flow: Option<String> = None;
    let mut block_scalar_parent_indent: Option<usize> = None;

    let flush_job = |cur: &mut Option<WorkflowJobDef>, out: &mut Vec<WorkflowJobDef>| {
        if let Some(job) = cur.take()
            && out.len() < MAX_WORKFLOW_JOBS
        {
            out.push(job);
        }
    };

    for raw_line in clean.lines() {
        let line = raw_line.trim_end_matches('\r');
        let non_space = line.trim_start_matches(' ');
        let indent = line.len() - non_space.len();
        if non_space.is_empty() {
            continue;
        }
        if let Some(parent_indent) = block_scalar_parent_indent {
            if indent > parent_indent {
                continue;
            }
            block_scalar_parent_indent = None;
        }
        if non_space.starts_with('\t') {
            continue;
        }
        let trimmed = non_space.trim_end();
        if trimmed.starts_with('#') || trimmed == "---" || trimmed == "..." {
            continue;
        }

        if let Some(mut buf) = in_needs_flow.take() {
            let piece = strip_yaml_comment(trimmed).trim();
            if !buf.is_empty() {
                buf.push(' ');
            }
            buf.push_str(piece);
            if let Some(close_idx) = buf.find(']') {
                if let Some(job) = current_job.as_mut() {
                    parse_flow_needs(&buf[..=close_idx], &mut job.needs);
                }
            } else {
                in_needs_flow = Some(buf);
            }
            continue;
        }

        if indent == 0 && !(trimmed == "-" || trimmed.starts_with("- ")) {
            flush_job(&mut current_job, &mut jobs);
            jobs_indent = None;
            job_prop_indent = None;
            in_needs_block = None;
            if let Some((raw_key, raw_val)) = split_yaml_mapping(trimmed) {
                let key = unquote_yaml_scalar(raw_key);
                let val_no_comment = strip_yaml_comment(raw_val).trim();
                in_jobs = key == "jobs" && val_no_comment.is_empty();
                if is_block_scalar_header(val_no_comment) {
                    block_scalar_parent_indent = Some(0);
                }
            } else {
                in_jobs = false;
            }
            continue;
        }

        if !in_jobs {
            continue;
        }

        let j_indent = *jobs_indent.get_or_insert(indent);
        if indent < j_indent {
            flush_job(&mut current_job, &mut jobs);
            in_jobs = false;
            jobs_indent = None;
            job_prop_indent = None;
            in_needs_block = None;
            continue;
        }

        if indent == j_indent {
            flush_job(&mut current_job, &mut jobs);
            job_prop_indent = None;
            in_needs_block = None;
            if jobs.len() < MAX_WORKFLOW_JOBS
                && let Some((raw_key, raw_val)) = split_yaml_mapping(trimmed)
            {
                let id = unquote_yaml_scalar(raw_key).trim().to_owned();
                let val_no_comment = strip_yaml_comment(raw_val).trim();
                if is_block_scalar_header(val_no_comment) {
                    block_scalar_parent_indent = Some(indent);
                }
                if !id.is_empty() {
                    current_job = Some(WorkflowJobDef {
                        id,
                        name: None,
                        needs: Vec::new(),
                        timeout: default_timeout_spec(),
                    });
                }
            }
            continue;
        }

        let Some(job) = current_job.as_mut() else {
            continue;
        };

        if let Some(needs_indent) = in_needs_block {
            if indent >= needs_indent && (trimmed == "-" || trimmed.starts_with("- ")) {
                let item = strip_yaml_comment(trimmed.strip_prefix('-').unwrap_or("")).trim();
                let dep = unquote_yaml_scalar(item);
                let dep = dep.trim();
                if !dep.is_empty() {
                    job.needs.push(dep.to_owned());
                }
                continue;
            }
            in_needs_block = None;
        }

        // Check block scalar headers even on nested `steps:` keys (including `- run: |`) so
        // embedded shell/python heredocs never look like YAML mappings.
        let mapping_probe = trimmed.strip_prefix("- ").unwrap_or(trimmed).trim_start();
        if let Some((_, raw_val)) = split_yaml_mapping(mapping_probe) {
            let val_no_comment = strip_yaml_comment(raw_val).trim();
            if is_block_scalar_header(val_no_comment) {
                block_scalar_parent_indent = Some(indent);
            }
        }

        let prop_indent = *job_prop_indent.get_or_insert(indent);
        if indent != prop_indent {
            continue;
        }

        let Some((raw_key, raw_val)) = split_yaml_mapping(trimmed) else {
            continue;
        };
        let key = unquote_yaml_scalar(raw_key);
        let val_no_comment = strip_yaml_comment(raw_val).trim();
        match key.as_str() {
            "name" => {
                if !is_block_scalar_header(val_no_comment) {
                    let val = unquote_yaml_scalar(val_no_comment);
                    let val = val.trim();
                    if !val.is_empty() {
                        job.name = Some(val.to_owned());
                    }
                }
            }
            "timeout-minutes" => {
                job.timeout = parse_timeout_minutes(val_no_comment);
            }
            "needs" => {
                if val_no_comment.is_empty() {
                    in_needs_block = Some(indent);
                } else if val_no_comment.starts_with('[') {
                    if let Some(close_idx) = val_no_comment.find(']') {
                        parse_flow_needs(&val_no_comment[..=close_idx], &mut job.needs);
                    } else {
                        in_needs_flow = Some(val_no_comment.to_owned());
                    }
                } else if !is_block_scalar_header(val_no_comment) {
                    let dep = unquote_yaml_scalar(val_no_comment);
                    let dep = dep.trim();
                    if !dep.is_empty() {
                        job.needs.push(dep.to_owned());
                    }
                }
            }
            _ => {}
        }
    }

    flush_job(&mut current_job, &mut jobs);
    WorkflowDef { jobs }
}

fn match_name_template(template: &str, runtime_lower: &str) -> Option<usize> {
    if !template.contains("${{") {
        return None;
    }
    let mut segments: Vec<String> = Vec::new();
    let mut rest = template;
    while let Some(open) = rest.find("${{") {
        segments.push(rest[..open].to_ascii_lowercase());
        let after_open = &rest[open + 3..];
        let close = after_open.find("}}")?;
        rest = &after_open[close + 2..];
    }
    segments.push(rest.to_ascii_lowercase());
    if segments.len() < 2 {
        return None;
    }
    let literal_chars: usize = segments.iter().map(|s| s.chars().count()).sum();
    if literal_chars == 0 {
        return None;
    }

    let first = &segments[0];
    let last = &segments[segments.len() - 1];
    let mut candidate = runtime_lower.strip_prefix(first.as_str())?;
    candidate = candidate.strip_suffix(last.as_str())?;
    for seg in &segments[1..segments.len() - 1] {
        let min_char_len = candidate.chars().next()?.len_utf8();
        let search_slice = candidate.get(min_char_len..)?;
        let pos = search_slice.find(seg.as_str())?;
        candidate = &search_slice[pos + seg.len()..];
    }
    if candidate.is_empty() {
        return None;
    }
    Some(literal_chars)
}

fn is_default_matrix_name(job_id_lower: &str, runtime_lower: &str) -> bool {
    let Some(after_id) = runtime_lower.strip_prefix(job_id_lower) else {
        return false;
    };
    let Some(inner) = after_id
        .strip_prefix(" (")
        .and_then(|s| s.strip_suffix(')'))
    else {
        return false;
    };
    !inner.trim().is_empty()
}

impl WorkflowDef {
    /// Deterministically resolves one concrete Actions runtime job / check-run name to its
    /// [`WorkflowJobDef`]. Returns `None` when no job matches or when template matching ties.
    pub fn match_job(&self, runtime_name: &str) -> Option<&WorkflowJobDef> {
        let trimmed = runtime_name.trim();
        if trimmed.is_empty() {
            return None;
        }
        let runtime_lower = trimmed.to_ascii_lowercase();

        // 1) Exact match against an explicit literal `name:`.
        if let Some(job) = self.jobs.iter().find(|j| {
            j.name.as_deref().is_some_and(|n| {
                !n.contains("${{") && n.trim().eq_ignore_ascii_case(&runtime_lower)
            })
        }) {
            return Some(job);
        }

        // 2) Exact match against `<job_id>` when the job omitted `name:`.
        if let Some(job) = self
            .jobs
            .iter()
            .find(|j| j.name.is_none() && j.id.eq_ignore_ascii_case(&runtime_lower))
        {
            return Some(job);
        }

        // 3) Matrix template match on `name: ... ${{ ... }} ...` (refusing ties).
        let mut best: Option<(usize, &WorkflowJobDef)> = None;
        let mut tied = false;
        for job in &self.jobs {
            let Some(tmpl) = job.name.as_deref() else {
                continue;
            };
            if let Some(score) = match_name_template(tmpl, &runtime_lower) {
                match best {
                    None => {
                        best = Some((score, job));
                        tied = false;
                    }
                    Some((best_score, _)) if score > best_score => {
                        best = Some((score, job));
                        tied = false;
                    }
                    Some((best_score, _)) if score == best_score => {
                        tied = true;
                    }
                    Some(_) => {}
                }
            }
        }
        if !tied && let Some((_, job)) = best {
            return Some(job);
        }

        // 4) GitHub default matrix display name (`"<job_id> (<matrix values>)"`) when `name:` omitted.
        let mut matrix_matches = self.jobs.iter().filter(|j| {
            j.name.is_none() && is_default_matrix_name(&j.id.to_ascii_lowercase(), &runtime_lower)
        });
        if let Some(first) = matrix_matches.next()
            && matrix_matches.next().is_none()
        {
            return Some(first);
        }

        // 5) Fallback exact match on `<job_id>` even if `name:` was specified (e.g. caller passed ID).
        self.jobs
            .iter()
            .find(|j| j.id.eq_ignore_ascii_case(&runtime_lower))
    }

    /// Resolves `jobs.<id>.needs` and `jobs.<id>.timeout-minutes` onto concrete runtime job names.
    pub fn resolve_for_jobs(&self, runtime_names: &[&str]) -> ResolvedRunWorkflow {
        let mut matched_names_by_id: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        for runtime_name in runtime_names {
            let norm = runtime_name.trim().to_ascii_lowercase();
            if norm.is_empty() {
                continue;
            }
            if let Some(def) = self.match_job(runtime_name) {
                matched_names_by_id
                    .entry(def.id.to_ascii_lowercase())
                    .or_default()
                    .insert(norm);
            }
        }

        let upstream_for = |job: &WorkflowJobDef| -> Vec<String> {
            let mut deps = BTreeSet::new();
            for dep in &job.needs {
                let dep_lower = dep.trim().to_ascii_lowercase();
                if dep_lower.is_empty() {
                    continue;
                }
                deps.insert(format!("{SYNTHETIC_JOB_ID_PREFIX}{dep_lower}"));
                if let Some(concrete) = matched_names_by_id.get(&dep_lower) {
                    deps.extend(concrete.iter().cloned());
                }
            }
            deps.into_iter().collect()
        };

        let mut job_needs = BTreeMap::new();
        let mut job_timeouts_ms = BTreeMap::new();
        for job in &self.jobs {
            let id_lower = job.id.to_ascii_lowercase();
            let deps = upstream_for(job);
            // Keep synthetic ID nodes so multi-hop `needs` survives even when an intermediate job
            // was skipped and has no matching concrete check row.
            job_needs.insert(format!("{SYNTHETIC_JOB_ID_PREFIX}{id_lower}"), deps.clone());
            if let Some(concrete) = matched_names_by_id.get(&id_lower) {
                for runtime_lower in concrete {
                    job_needs.insert(runtime_lower.clone(), deps.clone());
                    if let JobTimeoutSpec::FixedMs(ms) = job.timeout {
                        job_timeouts_ms.insert(runtime_lower.clone(), ms);
                    }
                }
            }
        }

        ResolvedRunWorkflow {
            job_needs,
            job_timeouts_ms,
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn parses_all_needs_forms_timeouts_comments_and_ignores_step_nested_fields() {
        let yaml = r#"
name: Build and Verify
on: push
jobs:
  # Scalar needs + explicit timeout with comment + step timeout that must NOT overwrite job timeout
  lint:
    name: 'Repo: lint # check'
    timeout-minutes: 15 # minutes
    steps:
      - uses: actions/checkout@v4
      - name: Slow linter step
        timeout-minutes: 2
        run: |
          python3 - <<'PY'
          # Inside block scalar; must never be parsed as YAML jobs!
          fake:
            timeout-minutes: 1
            needs: [nonexistent]
          PY
      - run: >-
          echo done
  # Omitted timeout defaults to 360m, scalar single `needs`
  build:
    needs: lint
    timeout-minutes: 1.5
    steps:
      - name: Compile
        run: cargo build
  # Multiline flow sequence needs
  shards:
    name: unit-test (${{ matrix.os }}, ${{ matrix.shard }}/${{ matrix.shards }})
    needs: [
      build, # built binary
      "lint"
    ]
    steps:
      - run: cargo test
  # Flush block sequence `needs` + omitted timeout (defaults to 360m)
  indented-block-needs:
    needs:
      - shards
    steps:
      - run: echo ok
  flush-block-needs:
    needs:
    - lint
    - build
    steps:
      - name: Dynamic step
        run: echo ok
  dynamic-timeout:
    timeout-minutes: ${{ inputs.timeout_mins }}
    needs:
      - flush-block-needs
  gate:
    name: "All checks passed"
    needs: [lint, build, shards, indented-block-needs, flush-block-needs]
    timeout-minutes: 5
"#;
        let def = parse_workflow_yaml(yaml);
        let by_id: BTreeMap<&str, &WorkflowJobDef> =
            def.jobs.iter().map(|j| (j.id.as_str(), j)).collect();

        let lint = by_id["lint"];
        assert_eq!(lint.name.as_deref(), Some("Repo: lint # check"));
        assert_eq!(lint.timeout, JobTimeoutSpec::FixedMs(15 * 60_000));
        assert!(lint.needs.is_empty(), "{:?}", lint.needs);

        let build = by_id["build"];
        assert_eq!(build.name, None);
        assert_eq!(build.timeout, JobTimeoutSpec::FixedMs(90_000));
        assert_eq!(build.needs, vec!["lint"]);

        let shards = by_id["shards"];
        assert_eq!(
            shards.needs,
            vec!["build", "lint"],
            "multiline flow needs must parse cleanly"
        );
        assert_eq!(
            shards.timeout,
            JobTimeoutSpec::FixedMs((DEFAULT_ACTIONS_JOB_TIMEOUT_MINUTES as i64) * 60_000)
        );

        assert_eq!(by_id["indented-block-needs"].needs, vec!["shards"]);
        assert_eq!(by_id["flush-block-needs"].needs, vec!["lint", "build"]);
        assert_eq!(
            by_id["flush-block-needs"].timeout,
            JobTimeoutSpec::FixedMs((DEFAULT_ACTIONS_JOB_TIMEOUT_MINUTES as i64) * 60_000)
        );
        assert_eq!(by_id["dynamic-timeout"].timeout, JobTimeoutSpec::Dynamic);
        assert_eq!(by_id["gate"].name.as_deref(), Some("All checks passed"));
        assert_eq!(by_id["gate"].timeout, JobTimeoutSpec::FixedMs(5 * 60_000));
    }

    #[test]
    fn matches_matrix_templates_default_matrix_and_preserves_multihop_across_skipped_jobs() {
        let yaml = r#"
jobs:
  build:
    timeout-minutes: 30
  matrix-default:
    needs: [build]
    timeout-minutes: 25
  test-linux:
    name: rust-test (ubuntu-22.04, ${{ matrix.shard }}/${{ matrix.shards }})
    needs: build
    timeout-minutes: 45
  test-macos:
    name: rust-test (macos-15, ${{ matrix.shard }}/${{ matrix.shards }})
    needs: build
    timeout-minutes: 50
  fully-dynamic:
    name: ${{ matrix.custom }}
    needs: [build]
  tie-a:
    name: custom-${{ matrix.a }}
    timeout-minutes: 10
  tie-b:
    name: custom-${{ matrix.b }}
    timeout-minutes: 20
  skipped-mid:
    name: middle-aggregator
    needs: [build]
  test:
    name: CI gate
    needs: [build, test-linux, skipped-mid]
"#;
        let def = parse_workflow_yaml(yaml);
        assert_eq!(
            def.match_job("rust-test (macos-15, 1/2)")
                .map(|j| j.id.as_str()),
            Some("test-macos")
        );
        assert_eq!(
            def.match_job("rust-test (ubuntu-22.04, 3/4)")
                .map(|j| j.id.as_str()),
            Some("test-linux")
        );
        assert_eq!(
            def.match_job("matrix-default (ubuntu-22.04)")
                .map(|j| j.id.as_str()),
            Some("matrix-default")
        );
        assert_eq!(
            def.match_job("completely-unknown"),
            None,
            "purely dynamic `${{{{ matrix.custom }}}}` must never match arbitrarily"
        );
        assert_eq!(
            def.match_job("custom-value"),
            None,
            "ambiguous tied templates must return None"
        );

        // Even though `skipped-mid` is absent from runtime job names AND another job literally has
        // ID `test`? Resolve `build` + `CI gate` without `skipped-mid` in runtime_names:
        let resolved = def.resolve_for_jobs(&["build", "rust-test (macos-15, 1/2)", "CI gate"]);
        assert_eq!(
            resolved.job_timeouts_ms.get("build").copied(),
            Some(30 * 60_000)
        );
        assert_eq!(
            resolved
                .job_timeouts_ms
                .get("rust-test (macos-15, 1/2)")
                .copied(),
            Some(50 * 60_000)
        );
        assert_eq!(
            resolved.job_needs.get("ci gate").map(|deps| {
                deps.iter()
                    .any(|d| d == &format!("{SYNTHETIC_JOB_ID_PREFIX}skipped-mid"))
            }),
            Some(true)
        );
        assert_eq!(
            resolved
                .job_needs
                .get(&format!("{SYNTHETIC_JOB_ID_PREFIX}skipped-mid"))
                .map(|deps| deps.iter().any(|d| d == "build")),
            Some(true)
        );
    }

    #[test]
    fn validates_paths_and_decodes_github_contents_base64() {
        assert!(is_safe_workflow_path(".github/workflows/ci.yml"));
        assert!(!is_safe_workflow_path(""));
        assert!(!is_safe_workflow_path("/etc/passwd"));
        assert!(!is_safe_workflow_path(".github/../secret.yml"));
        assert!(!is_safe_workflow_path(".github/./ci.yml"));
        assert!(!is_safe_workflow_path("dir\\ci.yml"));

        assert_eq!(
            contents_api_path("Infranite/steve", ".github/workflows/ci.yml", "abc 123").as_deref(),
            Some("/repos/Infranite/steve/contents/.github/workflows/ci.yml?ref=abc+123")
        );
        assert_eq!(
            contents_api_path("Infranite/steve", "../ci.yml", "main"),
            None
        );

        let yaml = "jobs:\n  build:\n    timeout-minutes: 45\n";
        let raw_b64 = base64::engine::general_purpose::STANDARD.encode(yaml.as_bytes());
        let wrapped = format!("{}\n{}", &raw_b64[..20], &raw_b64[20..]);
        let ok_body = json!({
            "type": "file",
            "encoding": "base64",
            "size": yaml.len(),
            "content": wrapped,
        });
        assert_eq!(decode_github_contents_yaml(&ok_body), Ok(yaml.to_owned()));

        let too_big = json!({
            "type": "file",
            "encoding": "base64",
            "size": MAX_WORKFLOW_YAML_BYTES + 1,
            "content": raw_b64,
        });
        assert_eq!(
            decode_github_contents_yaml(&too_big),
            Err(ContentsDecodeError::TooLarge)
        );

        let wrong_kind = json!({
            "type": "dir",
            "encoding": "base64",
            "content": raw_b64,
        });
        assert_eq!(
            decode_github_contents_yaml(&wrong_kind),
            Err(ContentsDecodeError::InvalidPayload)
        );
    }

    #[test]
    fn parses_real_repository_ci_workflow() {
        let yaml = include_str!("../../../../.github/workflows/ci.yml");
        let def = parse_workflow_yaml(yaml);
        let ids: BTreeSet<&str> = def.jobs.iter().map(|j| j.id.as_str()).collect();
        for required_id in [
            "scripts",
            "web-build",
            "web",
            "browser-extended",
            "changes",
            "rust-plan",
            "macos-watchdog",
            "rust-build-linux",
            "rust-build-macos",
            "rust-test-linux",
            "rust-test-macos",
            "rust-linux",
            "rust-macos",
            "apple",
            "postgres-contract",
            "release-check",
            "test",
        ] {
            assert!(
                ids.contains(required_id),
                "missing job `{required_id}` in {ids:?}"
            );
        }

        let resolved = def.resolve_for_jobs(&[
            "scripts",
            "web",
            "changes",
            "rust-build (macos-15)",
            "rust-test (macos-15, 1/2)",
            "rust (macos-15)",
            "CI gate",
        ]);
        for name in [
            "scripts",
            "web",
            "changes",
            "rust-build (macos-15)",
            "rust-test (macos-15, 1/2)",
            "rust (macos-15)",
            "ci gate",
        ] {
            let ms = resolved
                .job_timeouts_ms
                .get(name)
                .copied()
                .unwrap_or_else(|| panic!("expected FixedMs timeout for `{name}`"));
            assert!(ms > 0, "expected positive timeout for `{name}`, got {ms}");
        }

        let mac_build_needs = resolved.job_needs.get("rust-build (macos-15)").unwrap();
        assert!(mac_build_needs.iter().any(|d| d == "changes"));
        let mac_test_needs = resolved.job_needs.get("rust-test (macos-15, 1/2)").unwrap();
        assert!(mac_test_needs.iter().any(|d| d == "rust-build (macos-15)"));
        let mac_rust_needs = resolved.job_needs.get("rust (macos-15)").unwrap();
        assert!(
            mac_rust_needs
                .iter()
                .any(|d| d == "rust-test (macos-15, 1/2)")
        );
        let gate_needs = resolved.job_needs.get("ci gate").unwrap();
        assert!(gate_needs.iter().any(|d| d == "rust (macos-15)"));
        let web_needs = resolved.job_needs.get("web").unwrap();
        assert!(web_needs.iter().any(|d| d == "changes"));
        assert!(!web_needs.iter().any(|d| d == "rust-build (macos-15)"));
    }

    #[test]
    fn rejects_sub_minute_zero_negative_and_overflow_timeout_minutes() {
        let yaml = r#"
jobs:
  zero:
    timeout-minutes: 0
  negative:
    timeout-minutes: -5
  tiny_fraction:
    timeout-minutes: 0.01
  five_hundredths:
    timeout-minutes: 0.05
  below_one:
    timeout-minutes: 0.99
  too_large_int:
    timeout-minutes: 525601
  too_large_float:
    timeout-minutes: 600000.5
  exact_one:
    timeout-minutes: 1
  one_and_half:
    timeout-minutes: 1.5
"#;
        let def = parse_workflow_yaml(yaml);
        let by_id: BTreeMap<&str, &WorkflowJobDef> =
            def.jobs.iter().map(|j| (j.id.as_str(), j)).collect();
        for id in [
            "zero",
            "negative",
            "tiny_fraction",
            "five_hundredths",
            "below_one",
            "too_large_int",
            "too_large_float",
        ] {
            assert_eq!(
                by_id[id].timeout,
                JobTimeoutSpec::Dynamic,
                "invalid or sub-minute timeout-minutes for `{id}` must not produce a FixedMs threshold"
            );
        }
        assert_eq!(by_id["exact_one"].timeout, JobTimeoutSpec::FixedMs(60_000));
        assert_eq!(
            by_id["one_and_half"].timeout,
            JobTimeoutSpec::FixedMs(90_000)
        );
    }

    #[test]
    fn ignores_block_scalar_headers_for_job_name_and_needs() {
        let yaml = r#"
jobs:
  pipe-name:
    name: |
      Multiline description
      timeout-minutes: 1
      needs: [fake-dep]
    timeout-minutes: 20
    needs: |
      ignored-body
    steps:
      - run: echo ok
  folded-name:
    name: >-
      Folded display name
    timeout-minutes: 15
    needs: [pipe-name]
  strip-name:
    name: |-
      Chomped display name
    needs: folded-name
"#;
        let def = parse_workflow_yaml(yaml);
        let by_id: BTreeMap<&str, &WorkflowJobDef> =
            def.jobs.iter().map(|j| (j.id.as_str(), j)).collect();

        let pipe = by_id["pipe-name"];
        assert_eq!(pipe.name, None, "`name: |` must not store literal \"|\"");
        assert_eq!(pipe.timeout, JobTimeoutSpec::FixedMs(20 * 60_000));
        assert!(pipe.needs.is_empty(), "`needs: |` must not store \"|\"");

        let folded = by_id["folded-name"];
        assert_eq!(folded.name, None);
        assert_eq!(folded.timeout, JobTimeoutSpec::FixedMs(15 * 60_000));
        assert_eq!(folded.needs, vec!["pipe-name"]);

        let strip = by_id["strip-name"];
        assert_eq!(strip.name, None);
        assert_eq!(strip.needs, vec!["folded-name"]);
    }
}
