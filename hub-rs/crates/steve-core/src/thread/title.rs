//! Title generation validation and deterministic fallback titling for thread-created items (#671).
//!
//! No `\p{Han}` string literals appear outside `#[cfg(test)]` (guarded by `zh_compare`).

/// Maximum length (in Unicode scalar values) accepted for a model-generated item title.
pub const MAX_GENERATED_TITLE_CHARS: usize = 40;

/// Minimum length (in Unicode scalar values) accepted for a model-generated item title.
pub const MIN_GENERATED_TITLE_CHARS: usize = 1;

/// Maximum length (in Unicode scalar values) for a deterministic fallback title.
pub const MAX_FALLBACK_TITLE_CHARS: usize = 36;

/// Shortest allowed clause prefix when breaking a long sentence at punctuation.
pub const MIN_FALLBACK_BREAK_CHARS: usize = 6;

/// Minimum length (in Unicode scalar values) before a depth-0 colon to strip a request preamble.
const MIN_PREAMBLE_COLON_CHARS: usize = 2;

/// Maximum length of a top-level request preamble before a colon separator.
const MAX_PREAMBLE_COLON_CHARS: usize = 48;

/// Minimum characters required after a trailing comma in a generated title so single-character cutoffs are rejected.
const MIN_TRAILING_COMMA_CLAUSE_CHARS: usize = 2;

/// Minimum non-empty characters kept when stripping a preamble or taking a leading sentence.
const MIN_FALLBACK_BODY_CHARS: usize = 2;

/// English function words/connectors that must not remain dangling at the end of a title.
/// Excludes `"in"`, `"on"`, and `"by"` because they commonly close complete phrasal verbs
/// (e.g. `"Fix OAuth sign in"`, `"Turn dark mode on"`).
const EN_TRAILING_CONNECTORS: &[&str] = &[
    "and", "but", "or", "the", "a", "an", "to", "for", "with", "of", "at", "from",
];

/// Returns `true` when all paired ASCII and fullwidth brackets/quotes are balanced.
pub fn has_balanced_brackets(s: &str) -> bool {
    let mut stack: Vec<char> = Vec::new();
    for ch in s.chars() {
        match ch {
            '(' => stack.push(')'),
            '[' => stack.push(']'),
            '{' => stack.push('}'),
            '（' => stack.push('）'),
            '【' => stack.push('】'),
            '《' => stack.push('》'),
            '「' => stack.push('」'),
            '『' => stack.push('』'),
            '“' => stack.push('”'),
            ')' | ']' | '}' | '）' | '】' | '》' | '」' | '』' | '”' => {
                if stack.pop() != Some(ch) {
                    return false;
                }
            }
            _ => {}
        }
    }
    stack.is_empty()
}

fn is_open_bracket(ch: char) -> bool {
    matches!(ch, '(' | '[' | '{' | '（' | '【' | '《' | '「' | '『' | '“')
}

fn matching_close(ch: char) -> Option<char> {
    match ch {
        '(' => Some(')'),
        '[' => Some(']'),
        '{' => Some('}'),
        '（' => Some('）'),
        '【' => Some('】'),
        '《' => Some('》'),
        '「' => Some('」'),
        '『' => Some('』'),
        '“' => Some('”'),
        _ => None,
    }
}

fn is_dangling_trailing_punct(ch: char) -> bool {
    matches!(
        ch,
        '，' | ','
            | '、'
            | '；'
            | ';'
            | '：'
            | ':'
            | '—'
            | '–'
            | '-'
            | '/'
            | '…'
            | '('
            | '（'
            | '['
            | '【'
            | '《'
            | '「'
            | '『'
            | '“'
    )
}

fn is_clause_separator(ch: char) -> bool {
    matches!(
        ch,
        '；' | ';' | '：' | ':' | '—' | '–' | '，' | ',' | '、' | '·'
    )
}

fn normalize_inline(raw: &str) -> String {
    raw.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn strip_outer_quotes(s: &str) -> &str {
    for (open, close) in [('"', '"'), ('\'', '\'')] {
        if let Some(rest) = s.strip_prefix(open).and_then(|t| t.strip_suffix(close)) {
            return rest.trim();
        }
    }
    if let Some(rest) = s.strip_prefix('“').and_then(|t| t.strip_suffix('”'))
        && has_balanced_brackets(rest)
    {
        return rest.trim();
    }
    s
}

fn is_en_trailing_connector(word: &str) -> bool {
    // Single-letter `"a"` is only a dangling article when lowercase; uppercase `"A"` denotes a label (e.g. "Plan A", "方案 A").
    EN_TRAILING_CONNECTORS.iter().any(|c| {
        if c.len() == 1 {
            word == *c
        } else {
            word.eq_ignore_ascii_case(c)
        }
    })
}

/// If `s` ends with an ASCII word in [`EN_TRAILING_CONNECTORS`] (optionally preceded by whitespace),
/// returns the byte index where that trailing whitespace+connector span starts.
fn trailing_en_connector_start(s: &str) -> Option<usize> {
    let trimmed = s.trim_end();
    if trimmed.is_empty() {
        return None;
    }
    let word_start = trimmed.rfind(char::is_whitespace).map_or(0, |ws| {
        ws + trimmed[ws..].chars().next().map_or(1, char::len_utf8)
    });
    let word = &trimmed[word_start..];
    if !is_en_trailing_connector(word) {
        return None;
    }
    if word_start == 0 {
        return Some(0);
    }
    let ws_start = trimmed[..word_start]
        .trim_end_matches(char::is_whitespace)
        .len();
    Some(ws_start)
}

/// Validates a model-generated item title. Returns `None` if it is blank, over-long,
/// ends with an ellipsis or dangling punctuation/connector, or leaves brackets unbalanced.
pub fn validate_generated_title(raw: &str) -> Option<String> {
    let mut cleaned = normalize_inline(raw);
    cleaned = strip_outer_quotes(&cleaned).to_string();
    cleaned = cleaned.trim().to_string();
    if cleaned.is_empty() || cleaned.ends_with('…') || cleaned.ends_with("...") {
        return None;
    }
    while let Some(last) = cleaned.chars().next_back() {
        if matches!(last, '。' | '.' | '！' | '!') && !cleaned.ends_with("...") {
            cleaned.pop();
        } else {
            break;
        }
    }
    let cleaned = cleaned.trim().to_string();
    if cleaned.is_empty() || cleaned.ends_with('…') || cleaned.ends_with("...") {
        return None;
    }
    let count = cleaned.chars().count();
    if !(MIN_GENERATED_TITLE_CHARS..=MAX_GENERATED_TITLE_CHARS).contains(&count) {
        return None;
    }
    if !has_balanced_brackets(&cleaned) {
        return None;
    }
    if cleaned
        .chars()
        .next_back()
        .is_some_and(is_dangling_trailing_punct)
    {
        return None;
    }
    if trailing_en_connector_start(&cleaned).is_some() {
        return None;
    }
    if let Some((idx, sep)) = cleaned
        .char_indices()
        .rfind(|(_, c)| matches!(c, '，' | ','))
    {
        let tail = cleaned[idx + sep.len_utf8()..].trim();
        if tail.chars().count() < MIN_TRAILING_COMMA_CLAUSE_CHARS {
            return None;
        }
    }
    Some(cleaned)
}

/// Strips a leading clause-level colon request preamble from the first non-empty line,
/// uniformly across languages without regexes and without splitting inside brackets or URLs.
pub fn strip_direct_preamble(raw: &str) -> String {
    let first_line = raw
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("");
    let line = normalize_inline(first_line);
    if line.is_empty() {
        return String::new();
    }

    let mut stack: Vec<char> = Vec::new();
    for (idx, ch) in line.char_indices() {
        if let Some(close) = matching_close(ch) {
            stack.push(close);
            continue;
        }
        if stack.last().copied() == Some(ch) {
            stack.pop();
            continue;
        }
        if !stack.is_empty() {
            continue;
        }
        if ch == '：'
            || (ch == ':'
                && line[idx + 1..]
                    .chars()
                    .next()
                    .is_some_and(char::is_whitespace))
        {
            let prefix = line[..idx].trim();
            let prefix_chars = prefix.chars().count();
            let rest = line[idx + ch.len_utf8()..].trim();
            // Keep single-token ASCII prefixes like `feat(web): ...` or `ST-123: ...` while stripping
            // multi-word request wrappers (e.g. `Please create an item for steve: ...`).
            let is_preamble_wrapper = !prefix.is_ascii() || prefix.chars().any(char::is_whitespace);
            if (MIN_PREAMBLE_COLON_CHARS..=MAX_PREAMBLE_COLON_CHARS).contains(&prefix_chars)
                && has_balanced_brackets(prefix)
                && is_preamble_wrapper
                && rest.chars().count() >= MIN_FALLBACK_BODY_CHARS
            {
                return rest.to_string();
            }
            // Only inspect the first clause-level depth-0 colon on the opening line.
            break;
        }
    }

    line
}

fn first_sentence(s: &str) -> &str {
    let mut stack: Vec<char> = Vec::new();
    let mut iter = s.char_indices().peekable();
    while let Some((idx, ch)) = iter.next() {
        if let Some(close) = matching_close(ch) {
            stack.push(close);
            continue;
        }
        if stack.last().copied() == Some(ch) {
            stack.pop();
            continue;
        }
        if !stack.is_empty() {
            continue;
        }
        if matches!(ch, '。' | '！' | '？' | '!' | '?') {
            return s[..idx].trim();
        }
        if ch == '.' {
            let next = iter.peek().map(|(_, c)| *c);
            if next.is_none() || next.is_some_and(char::is_whitespace) {
                return s[..idx].trim();
            }
        }
    }
    s.trim()
}

fn trim_trailing_dangling(s: &str) -> String {
    let mut out = s.trim().to_string();
    loop {
        let trimmed = out
            .trim_end_matches(|c: char| {
                c.is_whitespace() || is_dangling_trailing_punct(c) || matches!(c, '.' | '。')
            })
            .to_string();
        if trimmed != out {
            out = trimmed;
            continue;
        }
        if let Some(start) = trailing_en_connector_start(&out)
            && out[..start].chars().count() >= MIN_FALLBACK_BREAK_CHARS
        {
            out = out[..start].trim_end().to_string();
            continue;
        }
        break;
    }
    out
}

/// Deterministic fallback title: strips direct request preamble, takes the first sentence,
/// and breaks cleanly at punctuation or clause/word boundaries while keeping brackets balanced.
pub fn fallback_title(raw: &str) -> String {
    let stripped = strip_direct_preamble(raw);
    if stripped.is_empty() {
        return String::new();
    }
    let sentence_raw = first_sentence(&stripped);
    let sentence = if sentence_raw.chars().count() >= MIN_FALLBACK_BODY_CHARS {
        sentence_raw
    } else {
        stripped.as_str()
    };

    if sentence.chars().count() <= MAX_FALLBACK_TITLE_CHARS && has_balanced_brackets(sentence) {
        let clean = trim_trailing_dangling(sentence);
        if !clean.is_empty() {
            return clean;
        }
    }

    let mut stack: Vec<char> = Vec::new();
    let mut last_clause: Option<usize> = None;
    let mut last_open_bracket: Option<usize> = None;
    let mut last_space: Option<usize> = None;
    let mut hard_end = sentence.len();

    for (char_idx, (byte_idx, ch)) in sentence.char_indices().enumerate() {
        if char_idx >= MAX_FALLBACK_TITLE_CHARS {
            hard_end = byte_idx;
            break;
        }
        if stack.is_empty() && is_open_bracket(ch) {
            let prefix = trim_trailing_dangling(&sentence[..byte_idx]);
            if prefix.chars().count() >= MIN_FALLBACK_BREAK_CHARS {
                last_open_bracket = Some(byte_idx);
            }
        }
        if let Some(close) = matching_close(ch) {
            stack.push(close);
            continue;
        }
        if stack.last().copied() == Some(ch) {
            stack.pop();
            continue;
        }
        if !stack.is_empty() {
            continue;
        }
        if is_clause_separator(ch) {
            let prefix = trim_trailing_dangling(&sentence[..byte_idx]);
            if prefix.chars().count() >= MIN_FALLBACK_BREAK_CHARS && has_balanced_brackets(&prefix)
            {
                last_clause = Some(byte_idx);
            }
        } else if ch.is_whitespace() {
            let prefix = trim_trailing_dangling(&sentence[..byte_idx]);
            if prefix.chars().count() >= MIN_FALLBACK_BREAK_CHARS && has_balanced_brackets(&prefix)
            {
                last_space = Some(byte_idx);
            }
        }
    }

    if let Some(end) = last_clause {
        let candidate = trim_trailing_dangling(&sentence[..end]);
        if !candidate.is_empty() && has_balanced_brackets(&candidate) {
            return candidate;
        }
    }
    if let Some(end) = last_open_bracket {
        let candidate = trim_trailing_dangling(&sentence[..end]);
        if !candidate.is_empty() && has_balanced_brackets(&candidate) {
            return candidate;
        }
    }
    if let Some(end) = last_space {
        let candidate = trim_trailing_dangling(&sentence[..end]);
        if !candidate.is_empty() && has_balanced_brackets(&candidate) {
            return candidate;
        }
    }

    // If a bracket was opened before `hard_end` and not closed by `hard_end`, cut before it.
    let prefix = &sentence[..hard_end];
    if !has_balanced_brackets(prefix) {
        let mut s: Vec<(usize, char)> = Vec::new();
        for (idx, ch) in prefix.char_indices() {
            if let Some(close) = matching_close(ch) {
                s.push((idx, close));
            } else if s.last().map(|(_, c)| *c) == Some(ch) {
                s.pop();
            }
        }
        if let Some(&(open_idx, _)) = s.first() {
            let candidate = trim_trailing_dangling(&prefix[..open_idx]);
            if candidate.chars().count() >= MIN_FALLBACK_BODY_CHARS
                && has_balanced_brackets(&candidate)
            {
                return candidate;
            }
        }
    }

    let clean = trim_trailing_dangling(prefix);
    if !clean.is_empty() {
        return clean;
    }
    prefix.trim().to_string()
}

/// Validates an offer title or deterministically falls back from `goal` (`true` when fallen back).
pub fn sanitize_offer_title(raw_title: &str, goal: &str) -> (String, bool) {
    match validate_generated_title(raw_title) {
        Some(clean) => (clean, false),
        None => {
            let chosen = [
                fallback_title(goal),
                normalize_inline(goal),
                fallback_title(raw_title),
                normalize_inline(raw_title),
            ]
            .into_iter()
            .find(|s| !s.is_empty())
            .unwrap_or_default();
            (chosen, true)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fallback_handles_st_254_without_splitting_inside_parentheses_or_branch() {
        let msg = "请为 steve 项目建一个事项接手 GitHub #706（对话页：平台标签、IM 式会话页），在已推送的分支 design/im-chat 上继续做，开一个 PR（Closes #706）。\n\n背景：\n在 #706 里把平台标签、IM 式会话页做好。";
        let got = fallback_title(msg);
        assert!(has_balanced_brackets(&got), "unbalanced brackets: {got}");
        assert!(!got.contains("分支 de"), "truncated mid-branch: {got}");
        assert_eq!(got, "请为 steve 项目建一个事项接手 GitHub #706");
    }

    #[test]
    fn fallback_handles_st_255_with_closed_brackets() {
        let msg = "请为 steve 项目建一个事项、一个 PR：Web 主色从蓝改成墨黑（主人 11-30 拍板）。\n背景：主色方案确认。";
        let got = fallback_title(msg);
        assert!(has_balanced_brackets(&got), "unbalanced brackets: {got}");
        assert_eq!(got, "Web 主色从蓝改成墨黑（主人 11-30 拍板）");
    }

    #[test]
    fn fallback_handles_st_263_without_cutting_at_dan() {
        let msg = "请为 steve 项目建一个事项、一个 PR（主人 11-30 早上的反馈）：0.18 的事项页和会话页降噪以后虽然简洁了，但有两个问题——1）列表行缺少关键信息；2）会话页底部间距不对。";
        let got = fallback_title(msg);
        assert!(has_balanced_brackets(&got), "unbalanced brackets: {got}");
        assert!(!got.ends_with('但'), "cut half-sentence on 但: {got}");
        assert_eq!(got, "0.18 的事项页和会话页降噪以后虽然简洁了，但有两个问题");
    }

    #[test]
    fn validate_rejects_broken_titles_and_accepts_concise_ones() {
        assert_eq!(
            validate_generated_title("平台标签、IM 式会话页），在已推送的分支 de"),
            None
        );
        assert_eq!(
            validate_generated_title("Web 主色从蓝改成墨黑（主人 11-30 拍板"),
            None
        );
        assert_eq!(validate_generated_title("修对话建事项，"), None);
        assert_eq!(validate_generated_title("Fix login bug and"), None);
        assert_eq!(validate_generated_title("Create a"), None);
        assert_eq!(
            validate_generated_title("采用方案 A").as_deref(),
            Some("采用方案 A")
        );
        assert_eq!(
            validate_generated_title("Adopt Plan A").as_deref(),
            Some("Adopt Plan A")
        );
        assert_eq!(validate_generated_title("修一下登录..."), None);
        assert_eq!(validate_generated_title("Fix foo...!"), None);
        assert_eq!(validate_generated_title("Fix foo…!"), None);
        assert_eq!(validate_generated_title("Fix foo... !"), None);
        assert_eq!(
            validate_generated_title("Fix OAuth sign in").as_deref(),
            Some("Fix OAuth sign in")
        );
        assert_eq!(
            validate_generated_title("Turn dark mode on").as_deref(),
            Some("Turn dark mode on")
        );
        assert_eq!(
            validate_generated_title("“接手 GitHub #706 对话页改造。”").as_deref(),
            Some("接手 GitHub #706 对话页改造")
        );
        assert_eq!(
            validate_generated_title("修对话建事项的标题与项目推断").as_deref(),
            Some("修对话建事项的标题与项目推断")
        );
    }

    #[test]
    fn fallback_preserves_ascii_word_boundaries() {
        let msg =
            "Please create an item to inspect design/im-chat layout regression on mobile safari";
        let got = fallback_title(msg);
        assert!(has_balanced_brackets(&got));
        assert!(got.chars().count() <= MAX_FALLBACK_TITLE_CHARS);
        assert!(!got.ends_with("mob"));
        assert!(!got.ends_with("to"));
    }

    #[test]
    fn fallback_handles_utf8_byte_vs_char_and_pr_template_and_english_preambles() {
        // 2 Han chars = 6 UTF-8 bytes (`>= MIN_FALLBACK_BREAK_CHARS`), must not strip `for`.
        assert_eq!(trim_trailing_dangling("修复 for"), "修复 for");
        assert_eq!(fallback_title("修复 for"), "修复 for");

        // Do not strip "PR" inside real titles like "建个事项 PR 模板优化".
        assert_eq!(
            fallback_title("建个事项 PR 模板优化"),
            "建个事项 PR 模板优化"
        );

        // Decoupled colon preamble stripping handles English and Chinese consistently while keeping single-token scopes.
        assert_eq!(
            strip_direct_preamble("Please create an item for steve: Fix OAuth sign in"),
            "Fix OAuth sign in"
        );
        assert_eq!(
            strip_direct_preamble("feat(web): align card"),
            "feat(web): align card"
        );
        assert_eq!(
            strip_direct_preamble("https://github.com/Infranite/steve/issues/706"),
            "https://github.com/Infranite/steve/issues/706"
        );

        // Offer::new("bad...", "") must never produce an empty title.
        assert_eq!(
            sanitize_offer_title("bad...", ""),
            ("bad".to_string(), true)
        );
        let offer = crate::gateway::Offer::new("bad...", "");
        assert_eq!(offer.title, "bad");
        assert!(offer.title_fallback);
    }
}
