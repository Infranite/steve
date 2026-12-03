//! Deterministic Markdown → `channel.v2` [`ContentBlock`] parser.
//!
//! Converts Hub/agent Markdown output into platform-agnostic Layer 1 blocks (headings, fenced code
//! blocks, bullet/ordered lists, block quotes, horizontal dividers, paragraphs, and inline styles
//! + links) without any heuristic content masking or platform-specific syntax.

use steve_channel_api::{ContentBlock, InlineNode, TextStyleFlags};

/// Maximum ATX heading level supported by `channel.v2` (`1..=6`).
const MAX_HEADING_LEVEL: u8 = 6;

/// Parses Markdown text into deterministic `channel.v2` [`ContentBlock`]s.
///
/// Every character of human content is preserved (no automatic redaction or secret scanning).
pub fn parse_markdown_blocks(input: &str) -> Vec<ContentBlock> {
    let normalized = input.replace("\r\n", "\n");
    let lines: Vec<&str> = normalized.lines().collect();
    parse_lines(&lines)
}

fn parse_lines(lines: &[&str]) -> Vec<ContentBlock> {
    let mut blocks = Vec::new();
    let mut i = 0;

    while i < lines.len() {
        let line = lines[i];
        let trimmed = line.trim();

        if trimmed.is_empty() {
            i += 1;
            continue;
        }

        // 1. Fenced code block (```lang ... ```)
        if let Some(fence_rest) = trimmed.strip_prefix("```") {
            let lang = fence_rest.trim();
            let language = (!lang.is_empty()).then(|| lang.to_owned());
            i += 1;
            let mut code_lines = Vec::new();
            while i < lines.len() {
                if lines[i].trim() == "```" {
                    i += 1;
                    break;
                }
                code_lines.push(lines[i]);
                i += 1;
            }
            blocks.push(ContentBlock::CodeBlock {
                language,
                code: code_lines.join("\n"),
            });
            continue;
        }

        // 2. Horizontal divider (`---`, `***`, `___`)
        if is_divider(trimmed) {
            blocks.push(ContentBlock::Divider);
            i += 1;
            continue;
        }

        // 3. ATX Heading (`# `..`###### `)
        if let Some((level, rest)) = parse_heading(trimmed) {
            let inlines = parse_inlines(rest);
            blocks.push(ContentBlock::Heading {
                level,
                inlines: if inlines.is_empty() {
                    vec![InlineNode::text(rest)]
                } else {
                    inlines
                },
            });
            i += 1;
            continue;
        }

        // 4. Block quote (`> ...`)
        if trimmed.starts_with('>') {
            let mut quote_lines = Vec::new();
            while i < lines.len() {
                let q = lines[i].trim_start();
                if let Some(rest) = q.strip_prefix('>') {
                    quote_lines.push(rest.strip_prefix(' ').unwrap_or(rest));
                    i += 1;
                } else {
                    break;
                }
            }
            let inner = parse_lines(&quote_lines);
            if !inner.is_empty() {
                blocks.push(ContentBlock::BlockQuote { blocks: inner });
            }
            continue;
        }

        // 5. Unordered list (`- `, `* `, `+ `)
        if parse_unordered_item(line).is_some() {
            let mut items = Vec::new();
            while i < lines.len() {
                if let Some(text) = parse_unordered_item(lines[i]) {
                    items.push(vec![ContentBlock::Paragraph {
                        inlines: parse_inlines(text),
                    }]);
                    i += 1;
                } else {
                    break;
                }
            }
            blocks.push(ContentBlock::List {
                ordered: false,
                start: 1,
                items,
            });
            continue;
        }

        // 6. Ordered list (`1. `, `2. `, ...)
        if let Some((first_num, _)) = parse_ordered_item(line) {
            let mut items = Vec::new();
            while i < lines.len() {
                if let Some((_, text)) = parse_ordered_item(lines[i]) {
                    items.push(vec![ContentBlock::Paragraph {
                        inlines: parse_inlines(text),
                    }]);
                    i += 1;
                } else {
                    break;
                }
            }
            blocks.push(ContentBlock::List {
                ordered: true,
                start: first_num,
                items,
            });
            continue;
        }

        // 7. Paragraph (collect contiguous lines until blank or next block construct)
        let mut para_lines = Vec::new();
        while i < lines.len() {
            let cur = lines[i];
            let t = cur.trim();
            if t.is_empty()
                || t.starts_with("```")
                || is_divider(t)
                || parse_heading(t).is_some()
                || t.starts_with('>')
                || parse_unordered_item(cur).is_some()
                || parse_ordered_item(cur).is_some()
            {
                break;
            }
            para_lines.push(cur);
            i += 1;
        }
        let mut inlines = Vec::new();
        for (idx, p_line) in para_lines.iter().enumerate() {
            if idx > 0 {
                inlines.push(InlineNode::LineBreak);
            }
            inlines.extend(parse_inlines(p_line));
        }
        if !inlines.is_empty() {
            blocks.push(ContentBlock::Paragraph { inlines });
        }
    }

    blocks
}

fn is_divider(trimmed: &str) -> bool {
    if trimmed.len() < 3 {
        return false;
    }
    let first = trimmed.as_bytes()[0];
    matches!(first, b'-' | b'*' | b'_')
        && trimmed.bytes().all(|b| b == first || b == b' ')
        && trimmed.bytes().filter(|&b| b == first).count() >= 3
}

fn parse_heading(trimmed: &str) -> Option<(u8, &str)> {
    let hashes = trimmed.bytes().take_while(|&b| b == b'#').count();
    if hashes == 0 || hashes > usize::from(MAX_HEADING_LEVEL) {
        return None;
    }
    let rest = trimmed[hashes..].strip_prefix(' ')?;
    let title = rest.trim();
    if title.is_empty() {
        return None;
    }
    Some((hashes as u8, title))
}

fn parse_unordered_item(line: &str) -> Option<&str> {
    let s = line.trim_start();
    for prefix in ["- ", "* ", "+ "] {
        if let Some(rest) = s.strip_prefix(prefix) {
            return Some(rest);
        }
    }
    None
}

fn parse_ordered_item(line: &str) -> Option<(u32, &str)> {
    let s = line.trim_start();
    let digits = s.bytes().take_while(|b| b.is_ascii_digit()).count();
    if digits == 0 || digits > 6 {
        return None;
    }
    let num: u32 = s[..digits].parse().ok()?;
    let rest = s[digits..].strip_prefix(". ")?;
    Some((num, rest))
}

/// Parses inline Markdown spans into deterministic [`InlineNode`]s.
pub fn parse_inlines(input: &str) -> Vec<InlineNode> {
    let mut out = Vec::new();
    let mut buf = String::new();
    let mut rest = input;

    let flush = |buf: &mut String, out: &mut Vec<InlineNode>| {
        if !buf.is_empty() {
            out.push(InlineNode::text(std::mem::take(buf)));
        }
    };

    while !rest.is_empty() {
        // 1. Inline code (`...`)
        if let Some(after) = rest.strip_prefix('`')
            && let Some(end) = after.find('`')
            && end > 0
        {
            flush(&mut buf, &mut out);
            out.push(InlineNode::styled(
                TextStyleFlags::default().code(),
                vec![InlineNode::text(&after[..end])],
            ));
            rest = &after[end + 1..];
            continue;
        }

        // 2. Link `[label](url)` (safe schemes only: http/https/mailto)
        if rest.starts_with('[')
            && let Some((label, url, consumed)) = parse_link(rest)
        {
            flush(&mut buf, &mut out);
            let label_nodes = parse_inlines(label);
            out.push(InlineNode::link(
                url,
                if label_nodes.is_empty() {
                    vec![InlineNode::text(label)]
                } else {
                    label_nodes
                },
            ));
            rest = &rest[consumed..];
            continue;
        }

        // 3. Delimited styles (longest delimiter first)
        let style_hit = [
            ("***", TextStyleFlags::default().bold().italic()),
            ("**", TextStyleFlags::default().bold()),
            ("~~", TextStyleFlags::default().strike()),
            ("*", TextStyleFlags::default().italic()),
        ]
        .into_iter()
        .find_map(|(delim, flags)| {
            let after = rest.strip_prefix(delim)?;
            let end = after.find(delim)?;
            if end == 0 {
                return None;
            }
            Some((delim, flags, &after[..end], delim.len() * 2 + end))
        });

        if let Some((_, flags, inner, consumed)) = style_hit {
            flush(&mut buf, &mut out);
            let children = parse_inlines(inner);
            out.push(InlineNode::styled(
                flags,
                if children.is_empty() {
                    vec![InlineNode::text(inner)]
                } else {
                    children
                },
            ));
            rest = &rest[consumed..];
            continue;
        }

        let ch = rest.chars().next().expect("non-empty rest");
        buf.push(ch);
        rest = &rest[ch.len_utf8()..];
    }

    flush(&mut buf, &mut out);
    out
}

fn parse_link(s: &str) -> Option<(&str, &str, usize)> {
    let after_open = s.strip_prefix('[')?;
    let close_bracket = after_open.find(']')?;
    let label = &after_open[..close_bracket];
    if label.is_empty() {
        return None;
    }
    let after_bracket = &after_open[close_bracket + 1..];
    let after_paren = after_bracket.strip_prefix('(')?;
    let close_paren = after_paren.find(')')?;
    let url = after_paren[..close_paren].trim();
    if !(url.starts_with("https://") || url.starts_with("http://") || url.starts_with("mailto:")) {
        return None;
    }
    let consumed = 1 + close_bracket + 1 + 1 + close_paren + 1;
    Some((label, url, consumed))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_headings_code_lists_quotes_dividers_and_inline_styles() {
        let md = "\
## 发布总结

这是 **加粗**、*斜体*、~~删除线~~、`行内代码` 和 [文档](https://example.com/doc)。

- 第一项
- 第二项

```rust
fn main() {
    println!(\"hi\");
}
```

> 关键说明

---
";
        let blocks = parse_markdown_blocks(md);
        assert!(matches!(blocks[0], ContentBlock::Heading { level: 2, .. }));
        assert!(matches!(blocks[1], ContentBlock::Paragraph { .. }));
        assert!(matches!(
            blocks[2],
            ContentBlock::List {
                ordered: false,
                start: 1,
                ref items,
            } if items.len() == 2
        ));
        assert!(matches!(
            blocks[3],
            ContentBlock::CodeBlock {
                language: Some(ref lang),
                ref code,
            } if lang == "rust" && code.contains("println!")
        ));
        assert!(matches!(blocks[4], ContentBlock::BlockQuote { .. }));
        assert!(matches!(blocks[5], ContentBlock::Divider));
    }
}
