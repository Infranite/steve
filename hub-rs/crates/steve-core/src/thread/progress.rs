//! Bounded thread progress shaping and threshold constants.

/// Max characters retained per thought block so live SSE frames and snapshots stay bounded.
pub(crate) const MAX_THOUGHT_CHARS: usize = 4_000;
/// Max thought entries kept in the in-flight snapshot and persisted `meta.steps`.
pub(crate) const MAX_THOUGHTS_IN_SNAPSHOT: usize = 8;
/// Max characters kept for a tool brief or single-line description.
pub(crate) const MAX_TOOL_DESCRIPTION_CHARS: usize = 200;
/// Max characters kept for a tool result excerpt preview.
pub(crate) const MAX_TOOL_EXCERPT_CHARS: usize = 600;
/// Max characters kept for a tool error summary.
pub(crate) const MAX_TOOL_ERROR_CHARS: usize = 300;
/// Max tool entries retained in the `/api/summary` live snapshot.
pub(crate) const MAX_TOOLS_IN_SNAPSHOT: usize = 40;
/// Max plan entries published or persisted per research run.
pub(crate) const MAX_PLAN_ENTRIES: usize = 24;
/// Max characters per plan step label.
pub(crate) const MAX_PLAN_ENTRY_CHARS: usize = 160;
/// Max subtask entries retained in the live snapshot and persisted `meta.steps`.
pub(crate) const MAX_SUBTASKS_IN_SNAPSHOT: usize = 12;
/// Max characters for subtask title, progress, summary, or error lines.
pub(crate) const MAX_SUBTASK_TEXT_CHARS: usize = 240;
/// Minimum interval (ms) between non-terminal SSE emissions for the same streaming thought.
pub(crate) const THOUGHT_THROTTLE_MS: i64 = 120;

/// Trim outer whitespace from `raw` and clip cleanly to `max_chars` without altering content.
pub fn bound_chars(raw: &str, max_chars: usize) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() || max_chars == 0 {
        return String::new();
    }

    let mut count = 0usize;
    let mut cut = None;
    for (idx, _) in trimmed.char_indices() {
        if count == max_chars {
            cut = Some(idx);
            break;
        }
        count += 1;
    }
    match cut {
        Some(idx) => {
            let prefix = trimmed[..idx].trim_end();
            format!("{prefix}…")
        }
        None => trimmed.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preserves_urls_ids_tokens_and_headers_verbatim() {
        let raw = "https://example.com/docs/12345?id=abc999&token=url_tok_42\nTOKEN_LIMIT=4000\nAuthorization: Bearer abc.def.ghi\nAuthorization: Basic dXNlcjpwYXNz\napi_key=my_value_123\nghp_0123456789abcdef\nsk-1234567890abcdef\n-----BEGIN RSA PRIVATE KEY-----\nMIIEowIBAAK\n-----END RSA PRIVATE KEY-----\ntoken usage: 42 tokens";
        let out = bound_chars(raw, 500);
        assert_eq!(out, raw);
        assert!(!out.contains("[REDACTED]"), "{out}");
    }

    #[test]
    fn bounds_on_utf8_boundaries_for_cjk_and_ascii() {
        let raw = "  正在读取主线代码，验证状态机转换与测试覆盖率  ";
        let out = bound_chars(raw, 8);
        assert_eq!(out, "正在读取主线代码…");
        assert_eq!(bound_chars("   ", 20), "");
        assert_eq!(bound_chars("short", 20), "short");
        assert_eq!(bound_chars("short", 0), "");
    }
}
