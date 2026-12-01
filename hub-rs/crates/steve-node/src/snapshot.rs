//! Byte-budgeted pagination for [`Snapshot`] responses so every page fits inside [`MAX_FRAME`].

use std::io::Write;

use serde::Serialize;
use serde_json::Value;
use steve_node_api::*;

/// Default item count cap per snapshot page when a caller passes `limit == 0`.
pub(crate) const SNAPSHOT_DEFAULT_PAGE_LIMIT: usize = 100;

/// Reserve inside [`MAX_FRAME`] for the surrounding wire `Envelope`, `Outcome::Ok` wrapper, and
/// `Snapshot` container fields (`entries`, `heads`, `next` cursor).
const SNAPSHOT_ENVELOPE_RESERVE: usize = 4 * 1024;

/// Maximum serialized JSON bytes for a single [`Snapshot`] page, derived directly from
/// [`MAX_FRAME`] so no snapshot answer exceeds the wire frame limit.
pub const SNAPSHOT_PAGE_WIRE_BUDGET: usize = MAX_FRAME - SNAPSHOT_ENVELOPE_RESERVE;

/// Marker appended to fields truncated when a single oversized [`SnapshotEntry`] is shrunk to fit
/// inside [`SNAPSHOT_PAGE_WIRE_BUDGET`].
pub(crate) const SNAPSHOT_TRUNCATED_MARK: &str =
    "…[truncated by node: exceeded snapshot frame budget]";

/// Progressive character caps tried when shrinking large payload/detail strings of a single
/// oversized [`SnapshotEntry`] before falling back to structural payload collapse.
const SNAPSHOT_ENTRY_SHRINK_CHARS: [usize; 3] = [4_000, 500, 64];

struct ByteCounter(usize);

impl Write for ByteCounter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0 += buf.len();
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Exact compact JSON byte length of `value` without allocating an intermediate buffer.
pub(crate) fn encoded_json_len<T: Serialize>(value: &T) -> ApiResult<usize> {
    let mut counter = ByteCounter(0);
    serde_json::to_writer(&mut counter, value)
        .map_err(|e| Error::new(Code::Internal, e.to_string()))?;
    Ok(counter.0)
}

/// Builds one [`Snapshot`] page starting at `(entry_offset, head_offset)`, bounded by both `limit`
/// (item count) and [`SNAPSHOT_PAGE_WIRE_BUDGET`] (encoded JSON bytes).
pub(crate) fn build_page(
    token: u64,
    snapshot: &Snapshot,
    entry_offset: usize,
    head_offset: usize,
    limit: usize,
) -> ApiResult<Snapshot> {
    build_page_with_budget(
        token,
        snapshot,
        entry_offset,
        head_offset,
        limit,
        SNAPSHOT_PAGE_WIRE_BUDGET,
    )
}

pub(crate) fn build_page_with_budget(
    token: u64,
    snapshot: &Snapshot,
    entry_offset: usize,
    head_offset: usize,
    limit: usize,
    budget: usize,
) -> ApiResult<Snapshot> {
    if entry_offset > snapshot.entries.len() || head_offset > snapshot.heads.len() {
        return Err(Error::new(Code::Invalid, "not a snapshot cursor"));
    }
    let limit = if limit == 0 {
        SNAPSHOT_DEFAULT_PAGE_LIMIT
    } else {
        limit
    };
    let worst_next = Cursor::try_from(format!(
        "snap{token}.{}.{}",
        snapshot.entries.len(),
        snapshot.heads.len()
    ))
    .map_err(|e| Error::new(Code::Internal, e.to_string()))?;
    let base_bytes = encoded_json_len(&Snapshot {
        entries: Vec::new(),
        heads: Vec::new(),
        next: Some(worst_next),
    })?;
    if base_bytes > budget {
        return Err(Error::new(
            Code::Exhausted,
            format!("snapshot page envelope is {base_bytes} bytes, over the {budget} budget"),
        )
        .retry(Retry::Never));
    }

    let mut used_bytes = base_bytes;
    let mut entries = Vec::new();
    for entry in snapshot.entries.iter().skip(entry_offset).take(limit) {
        let raw_len = encoded_json_len(entry)?;
        let sep = usize::from(!entries.is_empty());
        if used_bytes + sep + raw_len <= budget {
            entries.push(entry.clone());
            used_bytes += sep + raw_len;
            continue;
        }
        if !entries.is_empty() {
            break;
        }
        // Single entry alone exceeds the page budget: shrink its bulky non-identity fields so
        // reconciliation advances deterministically instead of wedging on one large operation.
        let max_entry_bytes = budget.saturating_sub(base_bytes);
        let (fitted, fitted_len) = fit_oversized_entry(entry, raw_len, max_entry_bytes)?;
        entries.push(fitted);
        used_bytes += fitted_len;
        break;
    }

    let mut heads = Vec::new();
    for head in snapshot.heads.iter().skip(head_offset).take(limit) {
        let raw_len = encoded_json_len(head)?;
        let sep = usize::from(!heads.is_empty());
        if used_bytes + sep + raw_len <= budget {
            heads.push(head.clone());
            used_bytes += sep + raw_len;
            continue;
        }
        if !entries.is_empty() || !heads.is_empty() {
            break;
        }
        return Err(Error::new(
            Code::Exhausted,
            format!(
                "snapshot stream head {} is {raw_len} bytes, over the {budget} page budget",
                head.stream
            ),
        )
        .retry(Retry::Never));
    }

    let next_entry = entry_offset + entries.len();
    let next_head = head_offset + heads.len();
    let more = next_entry < snapshot.entries.len() || next_head < snapshot.heads.len();
    let next = if more {
        Some(
            Cursor::try_from(format!("snap{token}.{next_entry}.{next_head}"))
                .map_err(|e| Error::new(Code::Internal, e.to_string()))?,
        )
    } else {
        None
    };

    let page = Snapshot {
        entries,
        heads,
        next,
    };
    let actual_bytes = encoded_json_len(&page)?;
    if actual_bytes > budget {
        return Err(Error::new(
            Code::Exhausted,
            format!("snapshot page encoded to {actual_bytes} bytes, over the {budget} page budget"),
        )
        .retry(Retry::Never));
    }
    metrics::counter!("steve_node_snapshot_served_pages_total").increment(1);
    metrics::histogram!("steve_node_snapshot_served_page_bytes").record(actual_bytes as f64);
    Ok(page)
}

fn fit_oversized_entry(
    entry: &SnapshotEntry,
    original_bytes: usize,
    max_bytes: usize,
) -> ApiResult<(SnapshotEntry, usize)> {
    let mut trimmed = entry.clone();

    // Stage 1: progressively truncate long payload/detail strings while preserving operation
    // identity, digest, outcome, and every pending permission request id.
    for max_chars in SNAPSHOT_ENTRY_SHRINK_CHARS {
        shrink_entry_strings(&mut trimmed, max_chars);
        let len = encoded_json_len(&trimmed)?;
        if len <= max_bytes {
            return Ok(finish_truncated_entry(trimmed, original_bytes, len));
        }
    }

    // Stage 2: collapse bulky collections/payloads while preserving outcome and pending IDs
    // (never silently drop a pending permission id, because reconcile expires missing cards).
    collapse_entry_payloads(&mut trimmed);
    let len = encoded_json_len(&trimmed)?;
    if len <= max_bytes {
        return Ok(finish_truncated_entry(trimmed, original_bytes, len));
    }

    // Stage 3: last-resort drop of Finished::result if a non-text result variant still overflows.
    if let Observed::Finished { result, error, .. } = &mut trimmed.receipt.state
        && result.take().is_some()
    {
        if error.is_none() {
            *error = Some(Error::new(Code::Exhausted, SNAPSHOT_TRUNCATED_MARK).retry(Retry::Never));
        }
        let len = encoded_json_len(&trimmed)?;
        if len <= max_bytes {
            return Ok(finish_truncated_entry(trimmed, original_bytes, len));
        }
    }

    let final_len = encoded_json_len(&trimmed)?;
    tracing::warn!(
        operation = %entry.receipt.operation,
        original_bytes,
        final_len,
        max_bytes,
        "single snapshot entry exceeds page budget even after truncation"
    );
    Err(Error::new(
        Code::Exhausted,
        format!(
            "snapshot entry {} is {final_len} bytes after truncation, over the {max_bytes} page budget",
            entry.receipt.operation
        ),
    )
    .retry(Retry::Never))
}

fn finish_truncated_entry(
    entry: SnapshotEntry,
    original_bytes: usize,
    truncated_bytes: usize,
) -> (SnapshotEntry, usize) {
    tracing::warn!(
        operation = %entry.receipt.operation,
        original_bytes,
        truncated_bytes,
        "truncated oversized single snapshot entry to fit frame budget"
    );
    metrics::counter!("steve_node_snapshot_entry_truncations_total").increment(1);
    (entry, truncated_bytes)
}

fn truncate_with_mark(s: &mut String, max_chars: usize) -> bool {
    let Some((byte_idx, _)) = s.char_indices().nth(max_chars) else {
        return false;
    };
    s.truncate(byte_idx);
    s.push_str(SNAPSHOT_TRUNCATED_MARK);
    true
}

fn cut_json_strings(v: &mut Value, max_chars: usize) {
    match v {
        Value::String(s) => {
            truncate_with_mark(s, max_chars);
        }
        Value::Array(items) => {
            for item in items {
                cut_json_strings(item, max_chars);
            }
        }
        Value::Object(map) => {
            for val in map.values_mut() {
                cut_json_strings(val, max_chars);
            }
        }
        _ => {}
    }
}

fn shrink_error(err: &mut Error, max_chars: usize) {
    truncate_with_mark(&mut err.safe_detail, max_chars);
    if !err.params.0.is_empty()
        && let Ok(mut val) = serde_json::to_value(&err.params)
    {
        cut_json_strings(&mut val, max_chars);
        if let Ok(shrunk) = serde_json::from_value(val) {
            err.params = shrunk;
        }
    }
}

fn shrink_entry_strings(entry: &mut SnapshotEntry, max_chars: usize) {
    match &mut entry.receipt.state {
        Observed::Unknown { reason } => {
            truncate_with_mark(reason, max_chars);
        }
        Observed::Finished { result, error, .. } => {
            if let Some(err) = error {
                shrink_error(err, max_chars);
            }
            if let Some(op_result) = result {
                match op_result {
                    OperationResult::Exec(exec) => {
                        let out_cut = truncate_with_mark(&mut exec.stdout, max_chars);
                        let err_cut = truncate_with_mark(&mut exec.stderr, max_chars);
                        if out_cut || err_cut {
                            exec.truncated = true;
                        }
                    }
                    OperationResult::Execution(comp) => {
                        truncate_with_mark(&mut comp.stop_reason, max_chars);
                        if let Some(err) = &mut comp.error {
                            shrink_error(err, max_chars);
                        }
                        for part in &mut comp.result {
                            match part {
                                Part::Text { text } => {
                                    truncate_with_mark(text, max_chars);
                                }
                                Part::File { name, .. } => {
                                    truncate_with_mark(name, max_chars);
                                }
                                Part::Diff { path, old, new, .. } => {
                                    truncate_with_mark(path, max_chars);
                                    if let Some(old) = old {
                                        truncate_with_mark(old, max_chars);
                                    }
                                    truncate_with_mark(new, max_chars);
                                }
                                Part::Image { .. } => {}
                            }
                        }
                        if let Some(job) = &mut comp.job {
                            for path in &mut job.files_read {
                                truncate_with_mark(path, max_chars);
                            }
                            if let JobEnd::Violated { tool, target, .. } = &mut job.end {
                                truncate_with_mark(tool, max_chars);
                                if let Some(target) = target {
                                    truncate_with_mark(target, max_chars);
                                }
                            }
                        }
                    }
                    OperationResult::Git(facts) => {
                        truncate_with_mark(&mut facts.head, max_chars);
                        if let Some(branch) = &mut facts.branch {
                            truncate_with_mark(branch, max_chars);
                        }
                        for read in &mut facts.reads {
                            if let Ok(mut val) = serde_json::to_value(&read.answer) {
                                cut_json_strings(&mut val, max_chars);
                                if let Ok(shrunk) = serde_json::from_value(val) {
                                    read.answer = shrunk;
                                }
                            }
                        }
                    }
                    OperationResult::Session(_)
                    | OperationResult::Workspace(_)
                    | OperationResult::Pages { .. }
                    | OperationResult::Unit => {}
                }
            }
        }
        Observed::Accepted | Observed::Running | Observed::Waiting { .. } => {}
    }

    for req in &mut entry.pending {
        truncate_with_mark(&mut req.title, max_chars);
        match &mut req.action {
            Action::Exec { command, .. } => {
                truncate_with_mark(command, max_chars);
            }
            Action::Write { change_summary, .. } => {
                truncate_with_mark(change_summary, max_chars);
            }
            Action::Search { query } => {
                truncate_with_mark(query, max_chars);
            }
            Action::Fetch { url } => {
                truncate_with_mark(url, max_chars);
            }
            Action::Tool { name, args } => {
                truncate_with_mark(name, max_chars);
                cut_json_strings(args, max_chars);
            }
            Action::Unknown { summary } => {
                truncate_with_mark(summary, max_chars);
            }
            Action::Delete { .. } | Action::Move { .. } | Action::Read { .. } => {}
        }
    }
}

fn collapse_entry_payloads(entry: &mut SnapshotEntry) {
    if let Observed::Finished { result, error, .. } = &mut entry.receipt.state {
        if let Some(err) = error {
            err.params.0.clear();
            truncate_with_mark(&mut err.safe_detail, SNAPSHOT_ENTRY_SHRINK_CHARS[2]);
        }
        if let Some(op_result) = result {
            match op_result {
                OperationResult::Exec(exec) => {
                    exec.stdout = SNAPSHOT_TRUNCATED_MARK.into();
                    exec.stderr.clear();
                    exec.truncated = true;
                }
                OperationResult::Execution(comp) => {
                    if !comp.result.is_empty() {
                        comp.result = vec![Part::Text {
                            text: SNAPSHOT_TRUNCATED_MARK.into(),
                        }];
                    }
                    if let Some(err) = &mut comp.error {
                        err.params.0.clear();
                    }
                    if let Some(job) = &mut comp.job {
                        job.files_read.clear();
                    }
                }
                OperationResult::Git(facts) => {
                    facts.reads.clear();
                }
                OperationResult::Session(_)
                | OperationResult::Workspace(_)
                | OperationResult::Pages { .. }
                | OperationResult::Unit => {}
            }
        }
    }

    for req in &mut entry.pending {
        req.title = SNAPSHOT_TRUNCATED_MARK.into();
        req.action = Action::Unknown {
            summary: SNAPSHOT_TRUNCATED_MARK.into(),
        };
        req.preconditions.clear();
        req.own_pids.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    fn exec_entry(idx: usize, stdout_bytes: usize) -> SnapshotEntry {
        SnapshotEntry {
            receipt: Receipt {
                operation: OperationId::new(format!("op_{idx:04}")).unwrap(),
                state: Observed::Finished {
                    outcome: Outcome::Succeeded,
                    result: Some(OperationResult::Exec(ExecResult {
                        exit_code: Some(0),
                        stdout: "a".repeat(stdout_bytes),
                        stderr: String::new(),
                        truncated: false,
                    })),
                    error: None,
                },
            },
            method: "exec".into(),
            digest: Digest::sha256(format!("digest-{idx}").as_bytes()),
            execution: None,
            workspace: Some(WorkspaceRef {
                node: NodeId::new("local").unwrap(),
                id: WorkspaceId::new("ws_1").unwrap(),
            }),
            pending: Vec::new(),
            cancel_requested: false,
        }
    }

    fn head(idx: usize) -> StreamHead {
        StreamHead {
            stream: StreamId::new(format!("stream_{idx:04}")).unwrap(),
            epoch: Epoch::new("ep1").unwrap(),
            produced: 10,
            acknowledged: 10,
        }
    }

    fn permission_request(idx: usize, command_bytes: usize) -> PermissionRequest {
        PermissionRequest {
            id: PermissionId::new(format!("perm_{idx:04}")).unwrap(),
            execution: ExecutionRef::Turn {
                session: SessionId::new("s1").unwrap(),
                turn: TurnId::new("t1").unwrap(),
                attempt: AttemptId::new("a1").unwrap(),
            },
            invocation: CallId::new(format!("call_{idx:04}")).unwrap(),
            title: format!("cmd {idx}"),
            action: Action::Exec {
                command: "x".repeat(command_bytes),
                cwd: None,
                network: NetworkScope::Denied,
            },
            preconditions: Vec::new(),
            digest: Digest::sha256(format!("perm-digest-{idx}").as_bytes()),
            choices: vec![PermissionDecision::AllowOnce, PermissionDecision::Reject],
            expires_at: Timestamp(1_000_000),
            own_pids: Vec::new(),
        }
    }

    #[test]
    fn pages_large_entries_and_heads_within_budget_without_duplicates() {
        let entries: Vec<_> = (0..200).map(|i| exec_entry(i, 1_300)).collect();
        let heads: Vec<_> = (0..50).map(head).collect();
        let total = Snapshot {
            entries,
            heads,
            next: None,
        };
        assert!(
            encoded_json_len(&total).unwrap() > MAX_FRAME,
            "fixture must exceed MAX_FRAME as a single page"
        );

        let mut entry_offset = 0usize;
        let mut head_offset = 0usize;
        let mut seen_entries = HashSet::new();
        let mut seen_heads = HashSet::new();
        let mut pages = 0usize;
        loop {
            let page = build_page(1, &total, entry_offset, head_offset, 200).unwrap();
            let bytes = encoded_json_len(&page).unwrap();
            assert!(
                bytes <= SNAPSHOT_PAGE_WIRE_BUDGET,
                "page {pages} encoded to {bytes} bytes, over budget {SNAPSHOT_PAGE_WIRE_BUDGET}"
            );
            assert!(bytes < MAX_FRAME);
            for e in &page.entries {
                assert!(
                    seen_entries.insert(e.receipt.operation.to_string()),
                    "duplicate entry {}",
                    e.receipt.operation
                );
            }
            for h in &page.heads {
                assert!(
                    seen_heads.insert(h.stream.to_string()),
                    "duplicate head {}",
                    h.stream
                );
            }
            pages += 1;
            let Some(next) = page.next else {
                break;
            };
            let rest = next.as_str().strip_prefix("snap1.").unwrap();
            let (e_off, h_off) = rest.split_once('.').unwrap();
            let next_e: usize = e_off.parse().unwrap();
            let next_h: usize = h_off.parse().unwrap();
            assert!(
                next_e > entry_offset || next_h > head_offset,
                "cursor failed to advance"
            );
            entry_offset = next_e;
            head_offset = next_h;
        }
        assert!(pages >= 2, "200x1.5KB snapshot must span multiple pages");
        assert_eq!(seen_entries.len(), 200);
        assert_eq!(seen_heads.len(), 50);
    }

    #[test]
    fn truncates_oversized_single_entry_and_preserves_identity_and_following_entries() {
        let oversized = exec_entry(1, MAX_FRAME + 32 * 1024);
        let original_digest = oversized.digest.clone();
        let total = Snapshot {
            entries: vec![exec_entry(0, 1_000), oversized, exec_entry(2, 1_000)],
            heads: vec![head(0)],
            next: None,
        };

        let mut entry_offset = 0usize;
        let mut head_offset = 0usize;
        let mut collected = Vec::new();
        loop {
            let page = build_page(7, &total, entry_offset, head_offset, 200).unwrap();
            assert!(encoded_json_len(&page).unwrap() <= SNAPSHOT_PAGE_WIRE_BUDGET);
            collected.extend(page.entries);
            let Some(next) = page.next else {
                break;
            };
            let (e_off, h_off) = next
                .as_str()
                .strip_prefix("snap7.")
                .unwrap()
                .split_once('.')
                .unwrap();
            entry_offset = e_off.parse().unwrap();
            head_offset = h_off.parse().unwrap();
        }

        assert_eq!(collected.len(), 3);
        assert_eq!(collected[0].receipt.operation.as_str(), "op_0000");
        assert_eq!(collected[1].receipt.operation.as_str(), "op_0001");
        assert_eq!(collected[1].digest, original_digest);
        assert_eq!(collected[1].method, "exec");
        match &collected[1].receipt.state {
            Observed::Finished {
                outcome,
                result: Some(OperationResult::Exec(exec)),
                ..
            } => {
                assert_eq!(*outcome, Outcome::Succeeded);
                assert!(exec.truncated);
                assert!(exec.stdout.ends_with(SNAPSHOT_TRUNCATED_MARK));
            }
            other => panic!("unexpected truncated state: {other:?}"),
        }
        assert_eq!(collected[2].receipt.operation.as_str(), "op_0002");
    }

    #[test]
    fn truncates_oversized_pending_permission_while_preserving_id() {
        let mut entry = exec_entry(0, 128);
        entry.pending = vec![permission_request(1, MAX_FRAME + 8 * 1024)];
        let total = Snapshot {
            entries: vec![entry],
            heads: Vec::new(),
            next: None,
        };

        let page = build_page(2, &total, 0, 0, 200).unwrap();
        assert!(encoded_json_len(&page).unwrap() <= SNAPSHOT_PAGE_WIRE_BUDGET);
        assert_eq!(page.entries.len(), 1);
        assert_eq!(page.entries[0].pending.len(), 1);
        assert_eq!(page.entries[0].pending[0].id.as_str(), "perm_0001");
    }

    #[test]
    fn irreducible_oversized_entry_returns_typed_exhausted_error() {
        let mut entry = exec_entry(0, 64);
        // Even minimal pending permission skeletons exceed a small custom budget; never loop or
        // silently drop pending permission IDs.
        entry.pending = (0..10).map(|i| permission_request(i, 32)).collect();
        let total = Snapshot {
            entries: vec![entry],
            heads: Vec::new(),
            next: None,
        };
        let err = build_page_with_budget(3, &total, 0, 0, 200, 512).unwrap_err();
        assert_eq!(err.code, Code::Exhausted);
        assert_eq!(err.retry, Retry::Never);
    }
}
