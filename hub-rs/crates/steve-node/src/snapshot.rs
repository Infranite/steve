//! Byte-budgeted pagination for [`Snapshot`] responses so every page fits inside [`MAX_FRAME`].

use std::io::Write;

use serde::Serialize;
use steve_node_api::*;

/// Default item count cap per snapshot page when a caller passes `limit == 0`.
pub(crate) const SNAPSHOT_DEFAULT_PAGE_LIMIT: usize = 100;

/// Reserve inside [`MAX_FRAME`] for the surrounding wire `Envelope`, `Outcome::Ok` wrapper, and
/// `Snapshot` container fields (`entries`, `heads`, `next` cursor).
const SNAPSHOT_ENVELOPE_RESERVE: usize = 4 * 1024;

/// Maximum serialized JSON bytes for a single [`Snapshot`] page, derived directly from
/// [`MAX_FRAME`] so no snapshot answer exceeds the wire frame limit.
pub const SNAPSHOT_PAGE_WIRE_BUDGET: usize = MAX_FRAME - SNAPSHOT_ENVELOPE_RESERVE;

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

    let max_item_bytes = budget.saturating_sub(base_bytes);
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
        // Never rewrite or truncate a persisted receipt: fail explicitly if one entry alone
        // exceeds the page budget.
        return Err(Error::new(
            Code::Exhausted,
            format!(
                "snapshot entry {} is {raw_len} bytes, over the {max_item_bytes} page budget",
                entry.receipt.operation
            ),
        )
        .retry(Retry::Never));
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
                "snapshot stream head {} is {raw_len} bytes, over the {max_item_bytes} page budget",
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
    fn oversized_single_entry_returns_typed_exhausted_error_without_rewriting_receipt() {
        let oversized = exec_entry(1, MAX_FRAME + 32 * 1024);
        let oversized_len = encoded_json_len(&oversized).unwrap();
        let total = Snapshot {
            entries: vec![exec_entry(0, 1_000), oversized, exec_entry(2, 1_000)],
            heads: vec![head(0)],
            next: None,
        };

        // Page 1 returns the preceding fitting entry (and head) and advances the cursor to the
        // oversized entry without modifying it.
        let first = build_page(7, &total, 0, 0, 200).unwrap();
        assert!(encoded_json_len(&first).unwrap() <= SNAPSHOT_PAGE_WIRE_BUDGET);
        assert_eq!(first.entries.len(), 1);
        assert_eq!(first.entries[0].receipt.operation.as_str(), "op_0000");
        let next = first.next.expect("cursor must advance to oversized entry");
        let (e_off, h_off) = next
            .as_str()
            .strip_prefix("snap7.")
            .unwrap()
            .split_once('.')
            .unwrap();
        let next_e: usize = e_off.parse().unwrap();
        let next_h: usize = h_off.parse().unwrap();
        assert_eq!(next_e, 1);

        // Page 2 fails explicitly with Exhausted + Retry::Never rather than mutating the receipt.
        let err = build_page(7, &total, next_e, next_h, 200).unwrap_err();
        assert_eq!(err.code, Code::Exhausted);
        assert_eq!(err.retry, Retry::Never);
        assert!(
            err.safe_detail.starts_with(&format!(
                "snapshot entry op_0001 is {oversized_len} bytes, over the "
            )),
            "unexpected detail: {}",
            err.safe_detail
        );
        assert!(
            err.safe_detail.ends_with(" page budget"),
            "unexpected detail: {}",
            err.safe_detail
        );
    }

    #[test]
    fn oversized_entry_at_offset_zero_returns_typed_exhausted_error() {
        let oversized = exec_entry(0, 1_024);
        let total = Snapshot {
            entries: vec![oversized],
            heads: Vec::new(),
            next: None,
        };
        let err = build_page_with_budget(3, &total, 0, 0, 200, 512).unwrap_err();
        assert_eq!(err.code, Code::Exhausted);
        assert_eq!(err.retry, Retry::Never);
        assert!(
            err.safe_detail.starts_with("snapshot entry op_0000 is "),
            "unexpected detail: {}",
            err.safe_detail
        );
    }
}
