//! Deterministic long-message chunker governed strictly by [`ChannelLimits`].
//!
//! Never drops or censors user content: splits cleanly across block boundaries, fenced code-block
//! lines (preserving the language tag on every piece), list items (preserving ordered numbering),
//! and sentence/line/UTF-8 character boundaries, placing `@requester` on chunk 1 and structured
//! `Footer` attribution on the final chunk.

use steve_channel_api::{
    CardHeader, ChannelLimits, ContentBlock, DegradationCode, InlineNode, MessageContent,
    SemanticCard,
};

use super::degrade::{block_to_plain, prepend_mention_to_blocks, provenance_for};

/// Minimum usable text budget (chars) after reserving room for chunk indicators and headers.
const MIN_CHUNK_BUDGET_CHARS: usize = 32;
/// Minimum usable text budget (bytes) after reserving room for chunk indicators.
const MIN_CHUNK_BUDGET_BYTES: usize = 64;
/// Characters reserved for a multi-chunk continuation badge like ` (12/12)` or `\n(12/12)`.
const CHUNK_BADGE_RESERVE_CHARS: usize = 12;
/// UTF-8 bytes reserved for a multi-chunk continuation badge.
const CHUNK_BADGE_RESERVE_BYTES: usize = 16;

/// Intermediate capability-degraded payload handed to [`chunk_content`].
pub enum ChunkInput {
    Card(SemanticCard),
    RichBlocks {
        blocks: Vec<ContentBlock>,
        lead_mention: Option<InlineNode>,
        footer_blocks: Vec<ContentBlock>,
    },
    PlainSegments {
        segments: Vec<String>,
        lead_prefix: Option<String>,
        footer_line: Option<String>,
    },
}

/// Splits `input` into one or more validated [`MessageContent`] chunks fitting `limits`.
pub fn chunk_content(
    input: ChunkInput,
    limits: &ChannelLimits,
    degradations: &[DegradationCode],
) -> Vec<MessageContent> {
    let lim = limits.clamped_to_ceiling();
    let max_chars = lim.max_text_chars as usize;
    let max_bytes = lim.max_text_bytes;
    let max_blocks = lim.max_blocks_per_message;
    let prov = provenance_for(degradations);

    match input {
        ChunkInput::Card(card) => chunk_card(card, max_chars, max_bytes, max_blocks, &prov),
        ChunkInput::RichBlocks {
            blocks,
            lead_mention,
            footer_blocks,
        } => chunk_rich_blocks(
            blocks,
            lead_mention,
            footer_blocks,
            max_chars,
            max_bytes,
            max_blocks,
            &prov,
        ),
        ChunkInput::PlainSegments {
            segments,
            lead_prefix,
            footer_line,
        } => chunk_plain(segments, lead_prefix, footer_line, max_chars, max_bytes),
    }
}

fn fits_limits(
    content: &MessageContent,
    max_chars: usize,
    max_bytes: usize,
    max_blocks: usize,
) -> bool {
    content.plain_fallback.chars().count() <= max_chars
        && content.plain_fallback.len() <= max_bytes
        && count_blocks(&content.blocks) <= max_blocks
        && content.validate().is_ok()
}

fn count_blocks(blocks: &[ContentBlock]) -> usize {
    let mut total = 0;
    for b in blocks {
        total += 1;
        match b {
            ContentBlock::List { items, .. } => {
                for item in items {
                    total += count_blocks(item);
                }
            }
            ContentBlock::BlockQuote { blocks: inner } => {
                total += count_blocks(inner);
            }
            ContentBlock::Card { card } => {
                total += count_blocks(&card.body);
            }
            _ => {}
        }
    }
    total
}

fn chunk_card(
    card: SemanticCard,
    max_chars: usize,
    max_bytes: usize,
    max_blocks: usize,
    prov: &steve_channel_api::ContentProvenance,
) -> Vec<MessageContent> {
    let single = MessageContent::from_blocks(
        vec![ContentBlock::Card { card: card.clone() }],
        prov.clone(),
    );
    if fits_limits(&single, max_chars, max_bytes, max_blocks) {
        return vec![single];
    }

    // Reserve budget for header, fields/footer overhead, and `(k/N)` subtitle badge.
    let header_chars = card.header.as_ref().map_or(0, |h| {
        h.title.chars().count() + h.subtitle.as_deref().map_or(0, |s| s.chars().count()) + 16
    });
    let header_bytes = card.header.as_ref().map_or(0, |h| {
        h.title.len() + h.subtitle.as_deref().map_or(0, str::len) + 24
    });
    let footer_chars = card.footer.as_ref().map_or(0, |f| {
        f.iter()
            .map(super::degrade::inline_to_plain)
            .map(|s| s.chars().count())
            .sum::<usize>()
            + 4
    });
    let footer_bytes = card.footer.as_ref().map_or(0, |f| {
        f.iter()
            .map(super::degrade::inline_to_plain)
            .map(|s| s.len())
            .sum::<usize>()
            + 8
    });
    let body_char_budget = max_chars
        .saturating_sub(header_chars + footer_chars + CHUNK_BADGE_RESERVE_CHARS)
        .max(MIN_CHUNK_BUDGET_CHARS);
    let body_byte_budget = max_bytes
        .saturating_sub(header_bytes + footer_bytes + CHUNK_BADGE_RESERVE_BYTES)
        .max(MIN_CHUNK_BUDGET_BYTES);
    let body_block_budget = max_blocks.saturating_sub(2).max(1);

    let pieces = split_blocks_to_budget(
        &card.body,
        body_char_budget,
        body_byte_budget,
        body_block_budget,
    );
    let total = pieces.len().max(1);
    let mut out = Vec::with_capacity(total);

    for (idx, body) in pieces.into_iter().enumerate() {
        let is_first = idx == 0;
        let is_last = idx + 1 == total;
        let header = card.header.as_ref().map(|h| {
            let badge = format!("({}/{})", idx + 1, total);
            let subtitle = match h.subtitle.as_deref().filter(|s| !s.trim().is_empty()) {
                Some(sub) => Some(format!("{sub} {badge}")),
                None => Some(badge),
            };
            CardHeader {
                title: h.title.clone(),
                subtitle,
                tone: h.tone,
            }
        });
        let chunk_card = SemanticCard {
            header,
            body,
            fields: if is_first {
                card.fields.clone()
            } else {
                Vec::new()
            },
            actions: if is_last {
                card.actions.clone()
            } else {
                Vec::new()
            },
            footer: if is_last { card.footer.clone() } else { None },
        };
        out.push(MessageContent::from_blocks(
            vec![ContentBlock::Card { card: chunk_card }],
            prov.clone(),
        ));
    }

    out
}

fn chunk_rich_blocks(
    blocks: Vec<ContentBlock>,
    lead_mention: Option<InlineNode>,
    footer_blocks: Vec<ContentBlock>,
    max_chars: usize,
    max_bytes: usize,
    max_blocks: usize,
    prov: &steve_channel_api::ContentProvenance,
) -> Vec<MessageContent> {
    // Fast path: try single message with lead_mention + all blocks + footer.
    let mut single_blocks = blocks.clone();
    if let Some(m) = lead_mention.clone() {
        prepend_mention_to_blocks(&mut single_blocks, m);
    }
    single_blocks.extend(footer_blocks.iter().cloned());
    let single = MessageContent::from_blocks(single_blocks, prov.clone());
    if !single.blocks.is_empty() && fits_limits(&single, max_chars, max_bytes, max_blocks) {
        return vec![single];
    }

    // Multi-chunk deterministic splitting.
    let mention_chars = lead_mention.as_ref().map_or(0, |m| {
        super::degrade::inline_to_plain(m).chars().count() + 2
    });
    let mention_bytes = lead_mention
        .as_ref()
        .map_or(0, |m| super::degrade::inline_to_plain(m).len() + 2);
    let footer_plain =
        MessageContent::from_blocks(footer_blocks.clone(), prov.clone()).plain_fallback;
    let footer_chars = if footer_plain.is_empty() {
        0
    } else {
        footer_plain.chars().count() + 2
    };
    let footer_bytes = if footer_plain.is_empty() {
        0
    } else {
        footer_plain.len() + 2
    };
    let footer_block_count = count_blocks(&footer_blocks);

    let reserve_chars = mention_chars.max(footer_chars) + CHUNK_BADGE_RESERVE_CHARS;
    let reserve_bytes = mention_bytes.max(footer_bytes) + CHUNK_BADGE_RESERVE_BYTES;
    let char_budget = max_chars.saturating_sub(reserve_chars).max(
        MIN_CHUNK_BUDGET_CHARS.min(max_chars.saturating_sub(CHUNK_BADGE_RESERVE_CHARS).max(1)),
    );
    let byte_budget = max_bytes.saturating_sub(reserve_bytes).max(
        MIN_CHUNK_BUDGET_BYTES.min(max_bytes.saturating_sub(CHUNK_BADGE_RESERVE_BYTES).max(1)),
    );
    let block_budget = max_blocks.saturating_sub(footer_block_count + 2).max(1);

    let mut groups = split_blocks_to_budget(&blocks, char_budget, byte_budget, block_budget);
    if groups.is_empty() {
        groups.push(Vec::new());
    }

    // If attaching lead_mention to group 0 or footer to the last group would overflow, isolate cleanly.
    if let Some(mention) = lead_mention
        && let Some(first) = groups.first_mut()
    {
        prepend_mention_to_blocks(first, mention);
    }

    if !footer_blocks.is_empty() {
        let fits_last = groups.last().is_some_and(|last| {
            let mut probe = last.clone();
            probe.extend(footer_blocks.iter().cloned());
            let c = MessageContent::from_blocks(probe, prov.clone());
            c.plain_fallback.chars().count() + CHUNK_BADGE_RESERVE_CHARS <= max_chars
                && c.plain_fallback.len() + CHUNK_BADGE_RESERVE_BYTES <= max_bytes
                && count_blocks(&c.blocks) + 1 <= max_blocks
        });
        if fits_last {
            if let Some(last) = groups.last_mut() {
                last.extend(footer_blocks);
            }
        } else {
            groups.push(footer_blocks);
        }
    }

    let total = groups.len();
    groups
        .into_iter()
        .enumerate()
        .map(|(idx, mut g)| {
            if total > 1 {
                let badge = format!("({}/{})", idx + 1, total);
                // Append indicator onto the last paragraph or as a trailing paragraph if within block budget.
                if count_blocks(&g) < max_blocks {
                    g.push(ContentBlock::Paragraph {
                        inlines: vec![InlineNode::text(badge)],
                    });
                } else if let Some(ContentBlock::Paragraph { inlines }) = g.last_mut() {
                    inlines.push(InlineNode::text(format!(" {badge}")));
                }
            }
            MessageContent::from_blocks(g, prov.clone())
        })
        .collect()
}

fn chunk_plain(
    segments: Vec<String>,
    lead_prefix: Option<String>,
    footer_line: Option<String>,
    max_chars: usize,
    max_bytes: usize,
) -> Vec<MessageContent> {
    let mut joined = segments
        .into_iter()
        .filter(|s| !s.trim().is_empty())
        .collect::<Vec<_>>()
        .join("\n\n");
    if let Some(prefix) = lead_prefix.as_deref() {
        if joined.is_empty() {
            joined = prefix.trim_end().to_owned();
        } else {
            joined = format!("{prefix}{joined}");
        }
    }
    let single_text = match footer_line.as_deref() {
        Some(f) if !joined.is_empty() => format!("{joined}\n{f}"),
        Some(f) => f.to_owned(),
        None => joined.clone(),
    };
    if !single_text.is_empty()
        && single_text.chars().count() <= max_chars
        && single_text.len() <= max_bytes
    {
        return vec![MessageContent::plain(single_text)];
    }

    let footer_chars = footer_line.as_deref().map_or(0, |f| f.chars().count() + 1);
    let footer_bytes = footer_line.as_deref().map_or(0, |f| f.len() + 1);
    let char_budget = max_chars.saturating_sub(CHUNK_BADGE_RESERVE_CHARS).max(1);
    let byte_budget = max_bytes.saturating_sub(CHUNK_BADGE_RESERVE_BYTES).max(1);

    let mut pieces = split_text_deterministic(&joined, char_budget, byte_budget);
    if pieces.is_empty() {
        pieces.push(String::new());
    }
    if let Some(footer) = footer_line {
        let fits_last = pieces.last().is_some_and(|last| {
            last.chars().count() + footer_chars + CHUNK_BADGE_RESERVE_CHARS <= max_chars
                && last.len() + footer_bytes + CHUNK_BADGE_RESERVE_BYTES <= max_bytes
        });
        if fits_last {
            if let Some(last) = pieces.last_mut() {
                if !last.is_empty() {
                    last.push('\n');
                }
                last.push_str(&footer);
            }
        } else {
            pieces.push(footer);
        }
    }

    let total = pieces.len();
    pieces
        .into_iter()
        .enumerate()
        .map(|(idx, mut text)| {
            if total > 1 {
                text.push_str(&format!("\n({}/{})", idx + 1, total));
            }
            MessageContent::plain(text)
        })
        .collect()
}

/// Splits an arbitrary sequence of [`ContentBlock`]s into bounded groups, subdividing any
/// individual oversized `CodeBlock`, `Paragraph`, `List`, or `BlockQuote` cleanly.
fn split_blocks_to_budget(
    blocks: &[ContentBlock],
    max_chars: usize,
    max_bytes: usize,
    max_blocks: usize,
) -> Vec<Vec<ContentBlock>> {
    // First break any single block that by itself exceeds the per-chunk budget.
    let mut atoms = Vec::with_capacity(blocks.len());
    for block in blocks {
        atoms.extend(subdivide_block(block, max_chars, max_bytes, max_blocks));
    }

    let mut groups: Vec<Vec<ContentBlock>> = Vec::new();
    let mut current: Vec<ContentBlock> = Vec::new();
    let mut cur_chars = 0usize;
    let mut cur_bytes = 0usize;
    let mut cur_blocks = 0usize;

    for atom in atoms {
        let plain = block_to_plain(&atom);
        let atom_chars = plain.chars().count();
        let atom_bytes = plain.len();
        let atom_blocks = count_blocks(std::slice::from_ref(&atom));
        let sep_chars = if current.is_empty() { 0 } else { 2 };
        let sep_bytes = sep_chars;

        let would_overflow = !current.is_empty()
            && (cur_chars + sep_chars + atom_chars > max_chars
                || cur_bytes + sep_bytes + atom_bytes > max_bytes
                || cur_blocks + atom_blocks > max_blocks);

        if would_overflow {
            groups.push(std::mem::take(&mut current));
            cur_chars = 0;
            cur_bytes = 0;
            cur_blocks = 0;
        }

        let sep = if current.is_empty() { 0 } else { 2 };
        cur_chars += sep + atom_chars;
        cur_bytes += sep + atom_bytes;
        cur_blocks += atom_blocks;
        current.push(atom);
    }

    if !current.is_empty() {
        groups.push(current);
    }
    groups
}

fn subdivide_block(
    block: &ContentBlock,
    max_chars: usize,
    max_bytes: usize,
    max_blocks: usize,
) -> Vec<ContentBlock> {
    let plain = block_to_plain(block);
    let bcount = count_blocks(std::slice::from_ref(block));
    if plain.chars().count() <= max_chars && plain.len() <= max_bytes && bcount <= max_blocks {
        return vec![block.clone()];
    }

    match block {
        ContentBlock::CodeBlock { language, code } => {
            // Reserve fence overhead (` ```lang\n...\n``` `).
            let lang_len = language.as_deref().map_or(0, str::len);
            let overhead = 8 + lang_len;
            let c_budget = max_chars.saturating_sub(overhead).max(16);
            let b_budget = max_bytes.saturating_sub(overhead).max(32);
            split_code_lines(code, c_budget, b_budget)
                .into_iter()
                .map(|slice| ContentBlock::CodeBlock {
                    language: language.clone(),
                    code: slice,
                })
                .collect()
        }
        ContentBlock::List {
            ordered,
            start,
            items,
        } => {
            // Split list across item boundaries, preserving ordered start index.
            let mut out = Vec::new();
            let mut cur_items: Vec<Vec<ContentBlock>> = Vec::new();
            let mut cur_start = *start;
            let mut cur_chars = 0usize;
            let mut cur_bytes = 0usize;
            let mut cur_blocks = 1usize; // the List node itself

            for (idx, item) in items.iter().enumerate() {
                let item_plain = item
                    .iter()
                    .map(block_to_plain)
                    .collect::<Vec<_>>()
                    .join(" ");
                let ic = item_plain.chars().count() + 6;
                let ib = item_plain.len() + 6;
                let inodes = count_blocks(item);

                if !cur_items.is_empty()
                    && (cur_chars + ic > max_chars
                        || cur_bytes + ib > max_bytes
                        || cur_blocks + inodes > max_blocks)
                {
                    out.push(ContentBlock::List {
                        ordered: *ordered,
                        start: cur_start,
                        items: std::mem::take(&mut cur_items),
                    });
                    cur_start = *start + idx as u32;
                    cur_chars = 0;
                    cur_bytes = 0;
                    cur_blocks = 1;
                }
                if ic > max_chars || ib > max_bytes {
                    // Single oversized list item: split as clean paragraphs.
                    if !cur_items.is_empty() {
                        out.push(ContentBlock::List {
                            ordered: *ordered,
                            start: cur_start,
                            items: std::mem::take(&mut cur_items),
                        });
                    }
                    let prefix = if *ordered {
                        format!("{}. ", *start + idx as u32)
                    } else {
                        "- ".to_owned()
                    };
                    for p in split_text_deterministic(
                        &format!("{prefix}{item_plain}"),
                        max_chars,
                        max_bytes,
                    ) {
                        out.push(ContentBlock::Paragraph {
                            inlines: vec![InlineNode::text(p)],
                        });
                    }
                    cur_start = *start + idx as u32 + 1;
                    cur_chars = 0;
                    cur_bytes = 0;
                    cur_blocks = 1;
                } else {
                    cur_chars += ic;
                    cur_bytes += ib;
                    cur_blocks += inodes;
                    cur_items.push(item.clone());
                }
            }
            if !cur_items.is_empty() {
                out.push(ContentBlock::List {
                    ordered: *ordered,
                    start: cur_start,
                    items: cur_items,
                });
            }
            out
        }
        ContentBlock::BlockQuote { blocks: inner } => {
            let sub = split_blocks_to_budget(
                inner,
                max_chars.saturating_sub(4).max(16),
                max_bytes.saturating_sub(4).max(32),
                max_blocks.saturating_sub(1).max(1),
            );
            sub.into_iter()
                .map(|blocks| ContentBlock::BlockQuote { blocks })
                .collect()
        }
        _ => split_text_deterministic(&plain, max_chars, max_bytes)
            .into_iter()
            .map(|slice| ContentBlock::Paragraph {
                inlines: vec![InlineNode::text(slice)],
            })
            .collect(),
    }
}

fn split_code_lines(code: &str, max_chars: usize, max_bytes: usize) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut cur_chars = 0usize;

    for line in code.split('\n') {
        let lc = line.chars().count();
        let lb = line.len();
        if lc > max_chars || lb > max_bytes {
            if !cur.is_empty() {
                out.push(std::mem::take(&mut cur));
                cur_chars = 0;
            }
            out.extend(split_text_deterministic(line, max_chars, max_bytes));
            continue;
        }
        let add_sep = usize::from(!cur.is_empty());
        if !cur.is_empty()
            && (cur_chars + add_sep + lc > max_chars || cur.len() + add_sep + lb > max_bytes)
        {
            out.push(std::mem::take(&mut cur));
            cur_chars = 0;
        }
        if !cur.is_empty() {
            cur.push('\n');
            cur_chars += 1;
        }
        cur.push_str(line);
        cur_chars += lc;
    }

    if !cur.is_empty() || out.is_empty() {
        out.push(cur);
    }
    out
}

/// Splits `text` deterministically on `\n`, sentence punctuation, whitespace, or UTF-8 char
/// boundaries while preserving every character verbatim.
pub fn split_text_deterministic(text: &str, max_chars: usize, max_bytes: usize) -> Vec<String> {
    if text.is_empty() {
        return Vec::new();
    }
    let max_chars = max_chars.max(1);
    let max_bytes = max_bytes.max(4);
    let mut out = Vec::new();
    let mut rest = text;

    while !rest.is_empty() {
        if rest.chars().count() <= max_chars && rest.len() <= max_bytes {
            out.push(rest.to_owned());
            break;
        }

        // Find the furthest valid UTF-8 byte boundary fitting both `max_chars` and `max_bytes`.
        let mut hard_end = 0usize;
        for (char_count, (byte_idx, ch)) in rest.char_indices().enumerate() {
            let next_byte = byte_idx + ch.len_utf8();
            if char_count + 1 > max_chars || next_byte > max_bytes {
                break;
            }
            hard_end = next_byte;
        }
        if hard_end == 0 {
            // Single character exceeds max_bytes (defensive floor); still advance by 1 char.
            hard_end = rest.chars().next().map_or(0, char::len_utf8);
        }

        let window = &rest[..hard_end];
        let split_at = best_natural_break(window).unwrap_or(hard_end);
        let split_at = if split_at == 0 { hard_end } else { split_at };

        out.push(rest[..split_at].to_owned());
        rest = &rest[split_at..];
        // Trim only a single separator newline cleanly consumed at the split boundary if splitting on `\n`.
        if let Some(stripped) = rest.strip_prefix('\n')
            && out.last().is_some_and(|prev| !prev.ends_with('\n'))
        {
            rest = stripped;
        }
    }

    out
}

/// Prefers breaking at paragraph newline (`\n\n`), line newline (`\n`), CJK/Latin sentence end,
/// or space inside the second half of `window` so chunks stay balanced and readable.
fn best_natural_break(window: &str) -> Option<usize> {
    let min_keep = window.len() / 3;
    if let Some(pos) = window.rfind("\n\n")
        && pos >= min_keep
    {
        return Some(pos);
    }
    if let Some(pos) = window.rfind('\n')
        && pos >= min_keep
    {
        return Some(pos);
    }
    for (idx, ch) in window.char_indices().rev() {
        let end = idx + ch.len_utf8();
        if end < min_keep {
            break;
        }
        if matches!(ch, '。' | '！' | '？' | '；' | '.' | '!' | '?') {
            return Some(end);
        }
    }
    if let Some(pos) = window.rfind(' ')
        && pos >= min_keep
    {
        return Some(pos + 1);
    }
    None
}
