//! Structured owner decision card contract, named writing limits, and deterministic
//! regex-free validation and template fallback builders.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

/// Maximum CJK-equivalent characters for a card title (`44` half-width columns).
/// Rationale: on a 390px mobile viewport, card inner text width is ~334px at 15px headline size
/// (~22.2 full-width glyphs), so capping titles at 22 full-width units ensures single-line scannability.
pub const CARD_TITLE_MAX_CHARS: usize = 22;

/// Maximum half-width display columns for a card title (`2 * CARD_TITLE_MAX_CHARS`).
pub const CARD_TITLE_MAX_HALF_WIDTH_COLS: usize = CARD_TITLE_MAX_CHARS * 2;

/// Maximum CJK-equivalent characters for the one-sentence `impact` field (`120` half-width columns).
/// Rationale: keeps the consequence summary scannable in 1–2 lines right beneath the card title.
pub const CARD_IMPACT_MAX_CHARS: usize = 60;

/// Maximum CJK-equivalent characters before the Web UI folds the Markdown body behind an expand toggle.
/// Rationale: ~360 full-width chars fits cleanly within the initial viewport without burying action buttons.
pub const CARD_BODY_FOLD_CHARS: usize = 360;

/// Maximum newline-separated lines before the Web UI folds the Markdown body behind an expand toggle.
pub const CARD_BODY_FOLD_LINES: usize = 8;

/// Maximum CJK-equivalent characters allowed inside a single unstructured prose paragraph or list item.
/// Rationale: prevents walls of dense prose; longer content must be split into concise Markdown steps/bullets.
pub const CARD_BODY_PARAGRAPH_MAX_CHARS: usize = 160;

/// Hard storage/wire upper bound for a card's Markdown `body` in CJK-equivalent characters.
pub const CARD_BODY_MAX_CHARS: usize = 4_000;

/// Minimum Unicode scalar count for an action button label.
/// Rationale: deterministically rejects single-character bare approvals/denials without matching locale words.
pub const CARD_OPTION_LABEL_MIN_CHARS: usize = 2;

/// Maximum CJK-equivalent characters for an action button label (`40` half-width columns).
pub const CARD_OPTION_LABEL_MAX_CHARS: usize = 20;

/// Maximum CJK-equivalent characters for an option's consequence (`effect`) line.
pub const CARD_OPTION_EFFECT_MAX_CHARS: usize = 60;

/// Minimum CJK-equivalent characters for an option's consequence (`effect`) line.
pub const CARD_OPTION_EFFECT_MIN_CHARS: usize = 4;

/// Maximum CJK-equivalent characters for a `CardSource.label` (`80` half-width columns).
/// Rationale: sources identify where a decision came from via links, never pasting long verbatim quotes.
pub const CARD_SOURCE_LABEL_MAX_CHARS: usize = 40;

/// Maximum CJK-equivalent characters for one plain-language internal term explanation.
pub const CARD_TERM_EXPLANATION_MAX_CHARS: usize = 50;

/// Minimum number of options required on model-authored decision cards.
pub const CARD_MIN_OPTIONS_MODEL: usize = 2;

/// Maximum number of options allowed on a single decision card (matches affectUI DecisionCard 5-row limit).
pub const CARD_MAX_OPTIONS: usize = 5;

/// Maximum model rewrite attempts when validation fails before deterministic template fallback kicks in.
pub const CARD_REWRITE_MAX_ATTEMPTS: usize = 2;

/// ASCII bare labels forbidden on owner decision buttons because they do not state the action/consequence.
pub const BARE_ASCII_OPTION_LABELS: &[&str] = &[
    "y", "n", "yes", "no", "ok", "okay", "true", "false", "agree", "disagree", "confirm", "cancel",
    "approve", "reject", "allow", "deny", "accept", "decline", "pass", "fail", "submit",
];

/// An internal technical term paired with a concise plain-language explanation for the owner.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InternalTermSpec {
    pub term: &'static str,
    pub plain: &'static str,
}

/// Known internal filenames, protocol names, and engineering jargon that must be explained on first use.
pub const INTERNAL_TERMS: &[InternalTermSpec] = &[
    InternalTermSpec {
        term: "SKILL.md",
        plain: "通用技能手册：存进去后，以后各项目里的助手都会按这套步骤处理同类问题",
    },
    InternalTermSpec {
        term: "AGENTS.md",
        plain: "项目协作规范：记录这个代码库的构建、测试和开发约束，助手干活前都会先读它",
    },
    InternalTermSpec {
        term: "CLAUDE.md",
        plain: "项目助手说明：记录这个代码库的规范，供代码助手自动遵守",
    },
    InternalTermSpec {
        term: "worktree",
        plain: "独立工作目录：从主代码库隔离出来的临时分支目录，改代码互不干扰",
    },
    InternalTermSpec {
        term: "harness",
        plain: "底层运行器：实际执行对话和工具调用的代码代理程序（如 Claude Code、Codex）",
    },
    InternalTermSpec {
        term: "MCP",
        plain: "工具连接接口：让助手安全调用外部工具和读取数据的标准通道",
    },
    InternalTermSpec {
        term: "ACP",
        plain: "代理通信协议：Hub 调度本地或远程助手执行任务的标准通道",
    },
    InternalTermSpec {
        term: "PAT",
        plain: "个人访问令牌：代表你本人身份操作 GitHub 的授权凭证",
    },
    InternalTermSpec {
        term: "SSE",
        plain: "实时推送通道：服务器持续向页面推送最新进展的连接",
    },
    InternalTermSpec {
        term: "WAL",
        plain: "数据库预写日志：保证本地数据写入不丢失的临时日志文件",
    },
];

/// Where a decision card originated.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum CardSourceKind {
    Item,
    Session,
    Chat,
    PullRequest,
    Mail,
    Flow,
    Project,
    Account,
}

/// Link-only provenance attached to a decision card (no long raw quotes).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct CardSource {
    pub kind: CardSourceKind,
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub href: Option<String>,
}

/// One concrete choice on an owner decision card, stating both action label and consequence.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct CardOption {
    pub id: String,
    pub label: String,
    pub effect: String,
    #[serde(default)]
    pub recommended: bool,
}

/// One plain-language glossary entry explaining an internal term appearing in the card.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct CardTerm {
    pub term: String,
    pub plain: String,
}

/// Structured owner-facing decision card payload enforced across every Hub decision surface.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct DecisionCard {
    /// One short question stating what the owner needs to decide (`<= CARD_TITLE_MAX_CHARS`).
    pub title: String,
    /// One sentence stating what changes once the owner answers (`<= CARD_IMPACT_MAX_CHARS`).
    pub impact: String,
    /// Concise Markdown containing only the facts/steps needed to decide (folded past named limits).
    #[serde(default)]
    pub body: String,
    /// Origin links (`item`, `session`, `chat`, `pull_request`, etc.) without verbatim quote walls.
    #[serde(default)]
    pub sources: Vec<CardSource>,
    /// Concrete action choices with explicit consequences and optional recommendation flag.
    #[serde(default)]
    pub options: Vec<CardOption>,
    /// Plain-language explanations for any internal jargon present in the card.
    #[serde(default)]
    pub terms: Vec<CardTerm>,
    /// Whether the UI should also show a free-text input row (e.g. ask, rework, reject reason).
    #[serde(default)]
    pub allow_free_text: bool,
    /// True when the Hub synthesized this card from a deterministic template after model retries failed.
    #[serde(default)]
    pub fallback_used: bool,
}

/// Controls strictness depending on whether the card was authored by an AI model or a deterministic builder.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ValidationProfile {
    ModelGenerated,
    SystemBuilt,
}

/// Deterministic specification violation detected on a [`DecisionCard`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CardViolation {
    EmptyTitle,
    MultilineTitle,
    TitleTooLong {
        actual: usize,
        limit: usize,
    },
    EmptyImpact,
    MultilineImpact,
    ImpactTooLong {
        actual: usize,
        limit: usize,
    },
    BodyTooLong {
        actual: usize,
        limit: usize,
    },
    UnstructuredProseWall {
        actual: usize,
        limit: usize,
    },
    TooFewOptions {
        actual: usize,
        minimum: usize,
    },
    TooManyOptions {
        actual: usize,
        maximum: usize,
    },
    EmptyOptionId {
        index: usize,
    },
    DuplicateOptionId {
        id: String,
    },
    EmptyOptionLabel {
        id: String,
    },
    BareOptionLabel {
        id: String,
        label: String,
    },
    OptionLabelTooLong {
        id: String,
        actual: usize,
        limit: usize,
    },
    MissingOptionEffect {
        id: String,
    },
    OptionEffectTooLong {
        id: String,
        actual: usize,
        limit: usize,
    },
    OptionEffectRepeatsLabel {
        id: String,
    },
    MultipleRecommendedOptions,
    UnexplainedTerm {
        term: &'static str,
    },
    EmptyTermExplanation {
        term: String,
    },
    TermExplanationTooLong {
        term: String,
        actual: usize,
        limit: usize,
    },
    SourceMissingLabel {
        index: usize,
    },
    SourceMultilineLabel {
        index: usize,
    },
    SourceLabelTooLong {
        index: usize,
        actual: usize,
        limit: usize,
    },
    SourceInvalidHref {
        index: usize,
    },
}

impl CardViolation {
    /// Bounded low-cardinality code used as Prometheus metric `reason` label.
    pub const fn code(&self) -> &'static str {
        match self {
            Self::EmptyTitle => "empty_title",
            Self::MultilineTitle => "multiline_title",
            Self::TitleTooLong { .. } => "title_too_long",
            Self::EmptyImpact => "empty_impact",
            Self::MultilineImpact => "multiline_impact",
            Self::ImpactTooLong { .. } => "impact_too_long",
            Self::BodyTooLong { .. } => "body_too_long",
            Self::UnstructuredProseWall { .. } => "unstructured_prose_wall",
            Self::TooFewOptions { .. } => "too_few_options",
            Self::TooManyOptions { .. } => "too_many_options",
            Self::EmptyOptionId { .. } => "empty_option_id",
            Self::DuplicateOptionId { .. } => "duplicate_option_id",
            Self::EmptyOptionLabel { .. } => "empty_option_label",
            Self::BareOptionLabel { .. } => "bare_option_label",
            Self::OptionLabelTooLong { .. } => "option_label_too_long",
            Self::MissingOptionEffect { .. } => "missing_option_effect",
            Self::OptionEffectTooLong { .. } => "option_effect_too_long",
            Self::OptionEffectRepeatsLabel { .. } => "option_effect_repeats_label",
            Self::MultipleRecommendedOptions => "multiple_recommended_options",
            Self::UnexplainedTerm { .. } => "unexplained_term",
            Self::EmptyTermExplanation { .. } => "empty_term_explanation",
            Self::TermExplanationTooLong { .. } => "term_explanation_too_long",
            Self::SourceMissingLabel { .. } => "source_missing_label",
            Self::SourceMultilineLabel { .. } => "source_multiline_label",
            Self::SourceLabelTooLong { .. } => "source_label_too_long",
            Self::SourceInvalidHref { .. } => "source_invalid_href",
        }
    }

    /// Actionable description sent back to a model during a rewrite attempt.
    pub fn describe(&self) -> String {
        match self {
            Self::EmptyTitle => "title is required and must be a one-line question".into(),
            Self::MultilineTitle => "title must be a single line (no newlines)".into(),
            Self::TitleTooLong { actual, limit } => {
                format!("title length {actual} exceeds CARD_TITLE_MAX_CHARS ({limit})")
            }
            Self::EmptyImpact => {
                "impact is required and must explain in one sentence what happens after deciding"
                    .into()
            }
            Self::MultilineImpact => "impact must be a single line (no newlines)".into(),
            Self::ImpactTooLong { actual, limit } => {
                format!("impact length {actual} exceeds CARD_IMPACT_MAX_CHARS ({limit})")
            }
            Self::BodyTooLong { actual, limit } => {
                format!("body length {actual} exceeds CARD_BODY_MAX_CHARS ({limit})")
            }
            Self::UnstructuredProseWall { actual, limit } => format!(
                "body contains an unstructured paragraph of {actual} chars (limit {limit}); rewrite using concise Markdown bullet/numbered steps and bold keywords"
            ),
            Self::TooFewOptions { actual, minimum } => {
                format!("options count {actual} is below minimum ({minimum})")
            }
            Self::TooManyOptions { actual, maximum } => {
                format!("options count {actual} exceeds maximum ({maximum})")
            }
            Self::EmptyOptionId { index } => format!("options[{index}].id must not be empty"),
            Self::DuplicateOptionId { id } => format!("duplicate option id '{id}'"),
            Self::EmptyOptionLabel { id } => format!("option '{id}' must have a non-empty label"),
            Self::BareOptionLabel { id, label } => format!(
                "option '{id}' uses bare label '{label}'; replace with a clear action verb/outcome label (at least {CARD_OPTION_LABEL_MIN_CHARS} chars, never yes/no)"
            ),
            Self::OptionLabelTooLong { id, actual, limit } => format!(
                "option '{id}' label length {actual} exceeds CARD_OPTION_LABEL_MAX_CHARS ({limit})"
            ),
            Self::MissingOptionEffect { id } => format!(
                "option '{id}' must include a non-empty 'effect' explaining what happens when chosen (at least {CARD_OPTION_EFFECT_MIN_CHARS} chars)"
            ),
            Self::OptionEffectTooLong { id, actual, limit } => format!(
                "option '{id}' effect length {actual} exceeds CARD_OPTION_EFFECT_MAX_CHARS ({limit})"
            ),
            Self::OptionEffectRepeatsLabel { id } => {
                format!("option '{id}' effect must explain the outcome, not repeat the label")
            }
            Self::MultipleRecommendedOptions => {
                "at most one option may set recommended=true".into()
            }
            Self::UnexplainedTerm { term } => format!(
                "internal term '{term}' appears without a plain-language entry in 'terms' (explain it in plain language or rephrase without jargon)"
            ),
            Self::EmptyTermExplanation { term } => {
                format!("term '{term}' must have a non-empty plain-language explanation")
            }
            Self::TermExplanationTooLong {
                term,
                actual,
                limit,
            } => format!(
                "term '{term}' explanation length {actual} exceeds CARD_TERM_EXPLANATION_MAX_CHARS ({limit})"
            ),
            Self::SourceMissingLabel { index } => {
                format!("sources[{index}].label must not be empty")
            }
            Self::SourceMultilineLabel { index } => {
                format!("sources[{index}].label must be a single line")
            }
            Self::SourceLabelTooLong {
                index,
                actual,
                limit,
            } => format!(
                "sources[{index}].label length {actual} exceeds CARD_SOURCE_LABEL_MAX_CHARS ({limit})"
            ),
            Self::SourceInvalidHref { index } => format!(
                "sources[{index}].href must use http://, https://, or in-app #/ without whitespace or control characters"
            ),
        }
    }
}

/// Counts CJK-equivalent character width units without regex.
/// Half-width ASCII scalars count as 1 unit; wide / non-ASCII scalars count as 2 units.
/// Dividing `(units + 1) / 2` gives a 1:1 CJK char count and treats 2 ASCII chars as ~1 CJK char.
pub fn display_chars(s: &str) -> usize {
    let units: usize = s
        .trim()
        .chars()
        .map(|c| if c.is_ascii() { 1 } else { 2 })
        .sum();
    units.div_ceil(2)
}

/// Collapses whitespace into a single line and clips cleanly within `max_chars` CJK-equivalent units.
pub fn clip_display_chars(s: &str, max_chars: usize) -> String {
    let collapsed = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if max_chars == 0 || collapsed.is_empty() {
        return String::new();
    }
    if display_chars(&collapsed) <= max_chars {
        return collapsed;
    }
    let max_units = max_chars * 2;
    let reserve_units = if max_units > 2 { 2 } else { 0 };
    let budget = max_units - reserve_units;
    let mut used = 0usize;
    let mut out = String::new();
    for ch in collapsed.chars() {
        let w = if ch.is_ascii() { 1 } else { 2 };
        if used + w > budget {
            break;
        }
        used += w;
        out.push(ch);
    }
    let trimmed = out.trim_end();
    if trimmed.is_empty() {
        return collapsed.chars().take(1).collect();
    }
    if reserve_units > 0 {
        format!("{trimmed}…")
    } else {
        trimmed.to_owned()
    }
}

/// Clips a single-line question title while preserving a trailing question mark when truncated.
pub fn clip_question_title(s: &str, max_chars: usize) -> String {
    let collapsed = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if display_chars(&collapsed) <= max_chars {
        return collapsed;
    }
    let question_tail = if collapsed.ends_with('？') {
        Some('？')
    } else if collapsed.ends_with('?') {
        Some('?')
    } else {
        None
    };
    let Some(q) = question_tail else {
        return clip_display_chars(&collapsed, max_chars);
    };
    let tail_chars = 1;
    let stem = clip_display_chars(&collapsed, max_chars.saturating_sub(tail_chars));
    let stem = stem.trim_end_matches(['？', '?']);
    format!("{stem}{q}")
}

/// Checks whether a button label is bare/uninformative (e.g., `yes`, `no`, `ok`, `confirm`, or < 2 chars).
pub fn is_bare_option_label(label: &str) -> bool {
    let trimmed = label.trim();
    if trimmed.is_empty() {
        return false;
    }
    let stripped = trimmed
        .trim_matches(|c: char| c.is_ascii_punctuation())
        .trim();
    if stripped.chars().count() < CARD_OPTION_LABEL_MIN_CHARS {
        return true;
    }
    let lower = stripped.to_ascii_lowercase();
    BARE_ASCII_OPTION_LABELS.contains(&lower.as_str())
}

fn is_word_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

/// Scans `text` for internal engineering terms from [`INTERNAL_TERMS`] using pure ASCII boundary checks (no regex).
pub fn detect_internal_terms(text: &str) -> Vec<&'static InternalTermSpec> {
    let lower = text.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    let mut found = Vec::new();
    for spec in INTERNAL_TERMS {
        let needle = spec.term.to_ascii_lowercase();
        let nbytes = needle.as_bytes();
        let mut offset = 0usize;
        let mut matched = false;
        while let Some(pos) = lower[offset..].find(&needle) {
            let start = offset + pos;
            let end = start + nbytes.len();
            let before_ok = start == 0 || !is_word_char(bytes[start - 1]);
            let after_ok = end == bytes.len() || !is_word_char(bytes[end]);
            if before_ok && after_ok {
                matched = true;
                break;
            }
            offset = start + 1;
        }
        if matched {
            found.push(spec);
        }
    }
    found
}

fn is_markdown_structured_line(line: &str) -> bool {
    let t = line.trim_start();
    if t.starts_with('#')
        || t.starts_with("> ")
        || t.starts_with('|')
        || t.starts_with("- ")
        || t.starts_with("* ")
        || t.starts_with("+ ")
        || t.starts_with("```")
    {
        return true;
    }
    let digits = t.bytes().take_while(|b| b.is_ascii_digit()).count();
    if digits > 0 {
        let rest = &t[digits..];
        return rest.starts_with(". ") || rest.starts_with(") ");
    }
    false
}

fn has_unstructured_prose_wall(body: &str) -> Option<usize> {
    let mut in_fence = false;
    let mut para_chars = 0usize;
    let mut worst = 0usize;
    for raw_line in body.lines() {
        let trimmed = raw_line.trim();
        if trimmed.starts_with("```") {
            in_fence = !in_fence;
            para_chars = 0;
            continue;
        }
        if in_fence {
            continue;
        }
        if trimmed.is_empty() {
            para_chars = 0;
            continue;
        }
        if is_markdown_structured_line(trimmed) {
            para_chars = 0;
            let item_chars = display_chars(trimmed);
            if item_chars > CARD_BODY_PARAGRAPH_MAX_CHARS {
                worst = worst.max(item_chars);
            }
            continue;
        }
        para_chars += display_chars(trimmed);
        if para_chars > CARD_BODY_PARAGRAPH_MAX_CHARS {
            worst = worst.max(para_chars);
        }
    }
    (worst > 0).then_some(worst)
}

fn same_normalized(a: &str, b: &str) -> bool {
    let norm = |s: &str| -> String {
        s.chars()
            .filter(|c| !c.is_whitespace() && !c.is_ascii_punctuation())
            .flat_map(char::to_lowercase)
            .collect()
    };
    let na = norm(a);
    !na.is_empty() && na == norm(b)
}

/// Validates a [`DecisionCard`] deterministically against all writing spec constraints.
pub fn validate_card(
    card: &DecisionCard,
    profile: ValidationProfile,
) -> Result<(), Vec<CardViolation>> {
    let mut out = Vec::new();
    let title = card.title.trim();
    if title.is_empty() {
        out.push(CardViolation::EmptyTitle);
    } else {
        if title.contains('\n') || title.contains('\r') {
            out.push(CardViolation::MultilineTitle);
        }
        let n = display_chars(title);
        if n > CARD_TITLE_MAX_CHARS {
            out.push(CardViolation::TitleTooLong {
                actual: n,
                limit: CARD_TITLE_MAX_CHARS,
            });
        }
    }

    let impact = card.impact.trim();
    if impact.is_empty() {
        out.push(CardViolation::EmptyImpact);
    } else {
        if impact.contains('\n') || impact.contains('\r') {
            out.push(CardViolation::MultilineImpact);
        }
        let n = display_chars(impact);
        if n > CARD_IMPACT_MAX_CHARS {
            out.push(CardViolation::ImpactTooLong {
                actual: n,
                limit: CARD_IMPACT_MAX_CHARS,
            });
        }
    }

    let body = card.body.trim();
    if !body.is_empty() {
        let total = display_chars(body);
        if total > CARD_BODY_MAX_CHARS {
            out.push(CardViolation::BodyTooLong {
                actual: total,
                limit: CARD_BODY_MAX_CHARS,
            });
        }
        if let Some(wall) = has_unstructured_prose_wall(body) {
            out.push(CardViolation::UnstructuredProseWall {
                actual: wall,
                limit: CARD_BODY_PARAGRAPH_MAX_CHARS,
            });
        }
    }

    let min_opts = match profile {
        ValidationProfile::ModelGenerated => CARD_MIN_OPTIONS_MODEL,
        ValidationProfile::SystemBuilt => 1,
    };
    if card.options.len() < min_opts {
        out.push(CardViolation::TooFewOptions {
            actual: card.options.len(),
            minimum: min_opts,
        });
    }
    if card.options.len() > CARD_MAX_OPTIONS {
        out.push(CardViolation::TooManyOptions {
            actual: card.options.len(),
            maximum: CARD_MAX_OPTIONS,
        });
    }

    let mut seen_ids = BTreeSet::new();
    let mut recommended_count = 0usize;
    for (idx, opt) in card.options.iter().enumerate() {
        let id = opt.id.trim();
        if id.is_empty() {
            out.push(CardViolation::EmptyOptionId { index: idx });
        } else if !seen_ids.insert(id.to_owned()) {
            out.push(CardViolation::DuplicateOptionId { id: id.to_owned() });
        }
        let label = opt.label.trim();
        if label.is_empty() {
            out.push(CardViolation::EmptyOptionLabel { id: id.to_owned() });
        } else {
            if is_bare_option_label(label) {
                out.push(CardViolation::BareOptionLabel {
                    id: id.to_owned(),
                    label: label.to_owned(),
                });
            }
            let n = display_chars(label);
            if n > CARD_OPTION_LABEL_MAX_CHARS {
                out.push(CardViolation::OptionLabelTooLong {
                    id: id.to_owned(),
                    actual: n,
                    limit: CARD_OPTION_LABEL_MAX_CHARS,
                });
            }
        }
        let effect = opt.effect.trim();
        if display_chars(effect) < CARD_OPTION_EFFECT_MIN_CHARS {
            out.push(CardViolation::MissingOptionEffect { id: id.to_owned() });
        } else {
            if same_normalized(effect, label) {
                out.push(CardViolation::OptionEffectRepeatsLabel { id: id.to_owned() });
            }
            let n = display_chars(effect);
            if n > CARD_OPTION_EFFECT_MAX_CHARS {
                out.push(CardViolation::OptionEffectTooLong {
                    id: id.to_owned(),
                    actual: n,
                    limit: CARD_OPTION_EFFECT_MAX_CHARS,
                });
            }
        }
        if opt.recommended {
            recommended_count += 1;
        }
    }
    if recommended_count > 1 {
        out.push(CardViolation::MultipleRecommendedOptions);
    }

    for (idx, src) in card.sources.iter().enumerate() {
        let label = src.label.trim();
        if label.is_empty() {
            out.push(CardViolation::SourceMissingLabel { index: idx });
        } else {
            if label.contains('\n') || label.contains('\r') {
                out.push(CardViolation::SourceMultilineLabel { index: idx });
            }
            let n = display_chars(label);
            if n > CARD_SOURCE_LABEL_MAX_CHARS {
                out.push(CardViolation::SourceLabelTooLong {
                    index: idx,
                    actual: n,
                    limit: CARD_SOURCE_LABEL_MAX_CHARS,
                });
            }
        }
        if let Some(href) = src.href.as_deref()
            && !is_safe_card_href(href)
        {
            out.push(CardViolation::SourceInvalidHref { index: idx });
        }
    }

    for term in &card.terms {
        let t = term.term.trim();
        let p = term.plain.trim();
        if p.is_empty() || same_normalized(t, p) {
            out.push(CardViolation::EmptyTermExplanation { term: t.to_owned() });
        } else {
            let n = display_chars(p);
            if n > CARD_TERM_EXPLANATION_MAX_CHARS {
                out.push(CardViolation::TermExplanationTooLong {
                    term: t.to_owned(),
                    actual: n,
                    limit: CARD_TERM_EXPLANATION_MAX_CHARS,
                });
            }
        }
    }

    if profile == ValidationProfile::ModelGenerated {
        let mut combined = String::new();
        combined.push_str(title);
        combined.push('\n');
        combined.push_str(impact);
        combined.push('\n');
        combined.push_str(body);
        for opt in &card.options {
            combined.push('\n');
            combined.push_str(&opt.label);
            combined.push('\n');
            combined.push_str(&opt.effect);
        }
        for spec in detect_internal_terms(&combined) {
            let explained = card.terms.iter().any(|t| {
                t.term.trim().eq_ignore_ascii_case(spec.term) && !t.plain.trim().is_empty()
            });
            if !explained {
                out.push(CardViolation::UnexplainedTerm { term: spec.term });
            }
        }
    }

    if out.is_empty() { Ok(()) } else { Err(out) }
}

/// Formats validation errors as a bullet list to guide model rewrites.
pub fn format_violations_for_rewrite(violations: &[CardViolation]) -> String {
    violations
        .iter()
        .enumerate()
        .map(|(i, v)| format!("{}. [{}] {}", i + 1, v.code(), v.describe()))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Structured input to [`build_template_card`] for deterministic fallback or system-built cards.
#[derive(Clone, Debug)]
pub struct TemplateCardInput {
    pub title: String,
    pub impact: String,
    pub body: String,
    pub sources: Vec<CardSource>,
    pub options: Vec<CardOption>,
    pub terms: Vec<CardTerm>,
    pub allow_free_text: bool,
    pub fallback_used: bool,
}

/// Converts raw text into concise Markdown bullets bounded by [`CARD_BODY_PARAGRAPH_MAX_CHARS`] and [`CARD_BODY_MAX_CHARS`].
pub fn format_structured_markdown_body(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if has_unstructured_prose_wall(trimmed).is_none()
        && display_chars(trimmed) <= CARD_BODY_MAX_CHARS
    {
        return trimmed.to_owned();
    }
    let mut lines = Vec::new();
    let mut in_fence = false;
    for raw_line in trimmed.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with("```") {
            in_fence = !in_fence;
            lines.push(line.to_owned());
            continue;
        }
        if in_fence {
            lines.push(raw_line.to_owned());
            continue;
        }
        if is_markdown_structured_line(line) {
            lines.push(clip_display_chars(line, CARD_BODY_PARAGRAPH_MAX_CHARS));
            continue;
        }
        // Split dense lines at sentence/clause boundaries into concise bullet lines.
        let mut cur = String::new();
        for ch in line.chars() {
            cur.push(ch);
            let at_break = matches!(ch, '。' | '；' | ';' | '!' | '！' | '?' | '？')
                || (ch == '.' && cur.len() > 24);
            if (at_break && display_chars(&cur) >= 16)
                || display_chars(&cur) >= CARD_BODY_PARAGRAPH_MAX_CHARS - 8
            {
                let item = clip_display_chars(cur.trim(), CARD_BODY_PARAGRAPH_MAX_CHARS - 4);
                if !item.is_empty() {
                    lines.push(format!("- {item}"));
                }
                cur.clear();
            }
        }
        let rem = clip_display_chars(cur.trim(), CARD_BODY_PARAGRAPH_MAX_CHARS - 4);
        if !rem.is_empty() {
            lines.push(format!("- {rem}"));
        }
    }
    let joined = lines.join("\n");
    if display_chars(&joined) <= CARD_BODY_MAX_CHARS {
        joined
    } else {
        clip_markdown_lines(&lines, CARD_BODY_MAX_CHARS)
    }
}

/// Returns true when a [`CardSource::href`] uses an allowed protocol prefix (`http://`,
/// `https://` ASCII case-insensitively with a non-empty target, or in-app `#/`) and contains
/// no whitespace or control characters.
pub fn is_safe_card_href(href: &str) -> bool {
    if href.is_empty() || href.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return false;
    }
    if href.starts_with("#/") {
        return true;
    }
    let has_http_scheme = |prefix: &str| {
        href.len() > prefix.len()
            && href.is_char_boundary(prefix.len())
            && href[..prefix.len()].eq_ignore_ascii_case(prefix)
    };
    has_http_scheme("https://") || has_http_scheme("http://")
}

fn display_units(s: &str) -> usize {
    s.chars().map(|c| if c.is_ascii() { 1 } else { 2 }).sum()
}

fn clip_single_line_units(s: &str, max_units: usize) -> String {
    let mut out = String::new();
    let mut used = 0usize;
    for ch in s.chars() {
        let w = if ch.is_ascii() { 1 } else { 2 };
        if used + w > max_units {
            break;
        }
        out.push(ch);
        used += w;
    }
    out.trim_end().to_owned()
}

fn clip_markdown_lines(lines: &[String], max_chars: usize) -> String {
    const CLOSE_FENCE: &str = "\n```";
    const ELLIPSIS_LINE: &str = "\n…";
    let max_units = max_chars.saturating_mul(2);
    let close_units = display_units(CLOSE_FENCE);
    let ellipsis_units = display_units(ELLIPSIS_LINE);
    let mut kept: Vec<String> = Vec::new();
    let mut used_units = 0usize;
    let mut in_fence = false;
    let mut truncated = false;

    for line in lines {
        let is_fence = line.trim_start().starts_with("```");
        let next_in_fence = if is_fence { !in_fence } else { in_fence };
        let sep_units = usize::from(!kept.is_empty());
        let line_units = display_units(line);
        let reserve_units = ellipsis_units + if next_in_fence { close_units } else { 0 };
        if used_units + sep_units + line_units + reserve_units <= max_units {
            kept.push(line.clone());
            used_units += sep_units + line_units;
            in_fence = next_in_fence;
            continue;
        }
        if !is_fence && (in_fence || kept.is_empty()) {
            let room = max_units.saturating_sub(used_units + sep_units + reserve_units);
            if room > 0 {
                let clipped = clip_single_line_units(line, room);
                if !clipped.is_empty() {
                    kept.push(clipped);
                }
            }
        }
        truncated = true;
        break;
    }

    if in_fence {
        if kept
            .last()
            .is_some_and(|l| l.trim_start().starts_with("```"))
        {
            kept.pop();
        } else {
            kept.push("```".to_owned());
        }
    }
    if truncated && !kept.is_empty() {
        let mut out = kept.join("\n");
        if display_chars(&out) + 1 <= max_chars {
            out.push_str(ELLIPSIS_LINE);
        }
        if display_chars(&out) <= max_chars {
            return out;
        }
    }
    let mut out = kept.join("\n");
    while display_chars(&out) > max_chars && !kept.is_empty() {
        kept.pop();
        out = kept.join("\n");
    }
    out
}

/// Ensures every internal term appearing in the card has a plain-language explanation.
pub fn attach_missing_terms(card: &mut DecisionCard) {
    let mut combined = String::new();
    combined.push_str(&card.title);
    combined.push('\n');
    combined.push_str(&card.impact);
    combined.push('\n');
    combined.push_str(&card.body);
    for opt in &card.options {
        combined.push('\n');
        combined.push_str(&opt.label);
        combined.push('\n');
        combined.push_str(&opt.effect);
    }
    for spec in detect_internal_terms(&combined) {
        if let Some(existing) = card
            .terms
            .iter_mut()
            .find(|t| t.term.trim().eq_ignore_ascii_case(spec.term))
        {
            if existing.plain.trim().is_empty() || same_normalized(&existing.term, &existing.plain)
            {
                existing.plain = clip_display_chars(spec.plain, CARD_TERM_EXPLANATION_MAX_CHARS);
            } else {
                existing.plain =
                    clip_display_chars(&existing.plain, CARD_TERM_EXPLANATION_MAX_CHARS);
            }
        } else {
            card.terms.push(CardTerm {
                term: spec.term.to_owned(),
                plain: clip_display_chars(spec.plain, CARD_TERM_EXPLANATION_MAX_CHARS),
            });
        }
    }
}

/// Builds a specification-compliant [`DecisionCard`] deterministically from structured parts.
pub fn build_template_card(input: &TemplateCardInput) -> DecisionCard {
    let title = {
        let clipped = clip_question_title(&input.title, CARD_TITLE_MAX_CHARS);
        if clipped.is_empty() {
            "请确认下一步处理方式？".to_owned()
        } else {
            clipped
        }
    };
    let impact = {
        let single = input
            .impact
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        let clipped = clip_display_chars(&single, CARD_IMPACT_MAX_CHARS);
        if clipped.is_empty() {
            "选择后将按你的决定继续推进当前事项。".to_owned()
        } else {
            clipped
        }
    };
    let body = format_structured_markdown_body(&input.body);
    let sources = input
        .sources
        .iter()
        .filter_map(|s| {
            let label = s.label.split_whitespace().collect::<Vec<_>>().join(" ");
            let label = clip_display_chars(&label, CARD_SOURCE_LABEL_MAX_CHARS);
            (!label.is_empty()).then(|| CardSource {
                kind: s.kind,
                label,
                href: s
                    .href
                    .as_deref()
                    .map(str::trim)
                    .filter(|h| is_safe_card_href(h))
                    .map(str::to_owned),
            })
        })
        .collect();
    let mut seen_ids = BTreeSet::new();
    let mut seen_recommended = false;
    let mut options: Vec<CardOption> = input
        .options
        .iter()
        .take(CARD_MAX_OPTIONS)
        .enumerate()
        .filter_map(|(idx, o)| {
            let id = o.id.trim();
            if id.is_empty() || !seen_ids.insert(id.to_owned()) {
                return None;
            }
            let raw_label = o.label.split_whitespace().collect::<Vec<_>>().join(" ");
            let label = if raw_label.is_empty() || is_bare_option_label(&raw_label) {
                clip_display_chars(fallback_option_label(id, idx), CARD_OPTION_LABEL_MAX_CHARS)
            } else {
                clip_display_chars(&raw_label, CARD_OPTION_LABEL_MAX_CHARS)
            };
            let raw_effect = o.effect.split_whitespace().collect::<Vec<_>>().join(" ");
            let effect = if display_chars(&raw_effect) < CARD_OPTION_EFFECT_MIN_CHARS
                || same_normalized(&raw_effect, &label)
            {
                clip_display_chars(fallback_option_effect(id), CARD_OPTION_EFFECT_MAX_CHARS)
            } else {
                clip_display_chars(&raw_effect, CARD_OPTION_EFFECT_MAX_CHARS)
            };
            let recommended = if o.recommended && !seen_recommended {
                seen_recommended = true;
                true
            } else {
                false
            };
            Some(CardOption {
                id: id.to_owned(),
                label,
                effect,
                recommended,
            })
        })
        .collect();
    if options.is_empty() {
        options.push(CardOption {
            id: "confirm".into(),
            label: "继续处理".into(),
            effect: "确认此方案并继续执行当前事项".into(),
            recommended: true,
        });
    }
    let terms = input
        .terms
        .iter()
        .filter_map(|t| {
            let term = t.term.trim();
            let plain = t.plain.split_whitespace().collect::<Vec<_>>().join(" ");
            if term.is_empty() || plain.is_empty() || same_normalized(term, &plain) {
                return None;
            }
            Some(CardTerm {
                term: term.to_owned(),
                plain: clip_display_chars(&plain, CARD_TERM_EXPLANATION_MAX_CHARS),
            })
        })
        .collect();
    let mut card = DecisionCard {
        title,
        impact,
        body,
        sources,
        options,
        terms,
        allow_free_text: input.allow_free_text,
        fallback_used: input.fallback_used,
    };
    attach_missing_terms(&mut card);
    card
}

#[cfg(test)]
mod tests {
    use super::*;

    fn valid_sample() -> DecisionCard {
        DecisionCard {
            title: "把「修偶发测试」存成通用技能？".into(),
            impact: "同意后，以后修偶发测试的 Bot 都按这 4 步做".into(),
            body: "- **为什么保留**：用并发压测和确定性信号替代盲目重试\n1. 用并发脚本复现偶发超时\n2. 定位未清理的异步状态\n3. 改用确定性唤醒替代固定等待".into(),
            sources: vec![CardSource {
                kind: CardSourceKind::Item,
                label: "ST-260 交付时".into(),
                href: Some("#/items/ST-260".into()),
            }],
            options: vec![
                CardOption {
                    id: "yes".into(),
                    label: "存成技能".into(),
                    effect: "写入通用技能手册，后续各项目 Bot 直接复用".into(),
                    recommended: true,
                },
                CardOption {
                    id: "no".into(),
                    label: "不用".into(),
                    effect: "放弃这条建议，不改动通用技能手册".into(),
                    recommended: false,
                },
            ],
            terms: vec![],
            allow_free_text: false,
            fallback_used: false,
        }
    }

    #[test]
    fn valid_structured_card_passes() {
        let card = valid_sample();
        assert_eq!(
            validate_card(&card, ValidationProfile::ModelGenerated),
            Ok(())
        );
    }

    #[test]
    fn rejects_overlong_title() {
        let mut card = valid_sample();
        card.title =
            "这是一个非常非常非常非常非常非常非常非常长的一句话标题超出了手机一行宽度？".into();
        let err = validate_card(&card, ValidationProfile::ModelGenerated).unwrap_err();
        assert!(
            err.iter()
                .any(|v| matches!(v, CardViolation::TitleTooLong { .. }))
        );

        let mut ascii = valid_sample();
        ascii.title =
            "This is a much longer ASCII card title that wraps on 390px viewports?".into();
        let err = validate_card(&ascii, ValidationProfile::ModelGenerated).unwrap_err();
        assert!(
            err.iter()
                .any(|v| matches!(v, CardViolation::TitleTooLong { .. }))
        );
    }

    #[test]
    fn rejects_missing_impact() {
        let mut card = valid_sample();
        card.impact = "   ".into();
        let err = validate_card(&card, ValidationProfile::ModelGenerated).unwrap_err();
        assert!(err.contains(&CardViolation::EmptyImpact));
    }

    #[test]
    fn rejects_bare_yes_no_and_one_char_options() {
        for bare in ["yes", "no", "YES", "No", "ok", "confirm", "是", "否"] {
            let mut card = valid_sample();
            card.options[0].label = bare.into();
            let err = validate_card(&card, ValidationProfile::ModelGenerated).unwrap_err();
            assert!(
                err.iter()
                    .any(|v| matches!(v, CardViolation::BareOptionLabel { .. })),
                "expected BareOptionLabel for {bare:?}, got {err:?}"
            );
        }
    }

    #[test]
    fn rejects_missing_or_repetitive_option_effect() {
        let mut card = valid_sample();
        card.options[0].effect = "".into();
        let err = validate_card(&card, ValidationProfile::ModelGenerated).unwrap_err();
        assert!(
            err.iter()
                .any(|v| matches!(v, CardViolation::MissingOptionEffect { .. }))
        );

        let mut repeat = valid_sample();
        repeat.options[0].effect = repeat.options[0].label.clone();
        let err = validate_card(&repeat, ValidationProfile::ModelGenerated).unwrap_err();
        assert!(
            err.iter()
                .any(|v| matches!(v, CardViolation::OptionEffectRepeatsLabel { .. }))
        );
    }

    #[test]
    fn rejects_unstructured_prose_wall_while_allowing_markdown_lists() {
        let mut card = valid_sample();
        card.body = "这是一大坨没有换行和列表分段的连续说明文字，把所有背景原因操作步骤和历史原话全部混在一个自然段里面让主人不得不在手机上从头到尾硬啃完整段话才能看懂到底发生了什么事而且还要在里面自己找出关键决策点，这种写法在卡片里必须被确定性代码直接拦截并退回模型重写直到改成分条的列表或编号步骤为止，这样才符合规范。".repeat(2);
        let err = validate_card(&card, ValidationProfile::ModelGenerated).unwrap_err();
        assert!(
            err.iter()
                .any(|v| matches!(v, CardViolation::UnstructuredProseWall { .. }))
        );
    }

    #[test]
    fn rejects_unexplained_internal_terms_and_accepts_when_explained() {
        let mut card = valid_sample();
        card.body = "- 更新 `SKILL.md` 中的重试排查步骤\n- 同步校验 `AGENTS.md` 约束".into();
        let err = validate_card(&card, ValidationProfile::ModelGenerated).unwrap_err();
        assert!(err.contains(&CardViolation::UnexplainedTerm { term: "SKILL.md" }));
        assert!(err.contains(&CardViolation::UnexplainedTerm { term: "AGENTS.md" }));

        card.terms.push(CardTerm {
            term: "SKILL.md".into(),
            plain: "跨项目通用技能手册：以后助手都会按这套步骤做".into(),
        });
        card.terms.push(CardTerm {
            term: "AGENTS.md".into(),
            plain: "项目协作规范：记录这个代码库的开发和测试约束".into(),
        });
        assert_eq!(
            validate_card(&card, ValidationProfile::ModelGenerated),
            Ok(())
        );
    }

    #[test]
    fn template_fallback_always_produces_valid_card() {
        let messy = TemplateCardInput {
            title: "这是一条超长超长超长超长超长超长超长超长超长超长超长超长的 SKILL.md 建议标题？".into(),
            impact: "".into(),
            body: "没有分段的超长文本。".repeat(30) + " 其中提到了 SKILL.md 和 worktree。",
            sources: vec![CardSource {
                kind: CardSourceKind::Item,
                label: "ST-260 这是一段不小心塞进来源字段的超长原话引用用来测试来源标签会自动裁剪到合理长度".into(),
                href: Some("#/items/ST-260".into()),
            }],
            options: vec![
                CardOption {
                    id: "yes".into(),
                    label: "yes".into(),
                    effect: "".into(),
                    recommended: true,
                },
                CardOption {
                    id: "no".into(),
                    label: "no".into(),
                    effect: "放弃写入".into(),
                    recommended: false,
                },
            ],
            terms: vec![],
            allow_free_text: false,
            fallback_used: true,
        };
        let built = build_template_card(&messy);
        assert!(built.fallback_used);
        assert!(display_chars(&built.title) <= CARD_TITLE_MAX_CHARS);
        assert!(built.terms.iter().any(|t| t.term == "SKILL.md"));
        assert!(built.terms.iter().any(|t| t.term == "worktree"));
        assert_eq!(
            validate_card(&built, ValidationProfile::SystemBuilt),
            Ok(())
        );
    }

    #[test]
    fn build_template_card_assigns_distinct_labels_for_bare_options() {
        let approval_fallback = build_template_card(&TemplateCardInput {
            title: "执行发布脚本？".into(),
            impact: "确认后将触发脚本运行。".into(),
            body: "- **动作**：运行校验".into(),
            sources: vec![],
            options: vec![
                CardOption {
                    id: "yes".into(),
                    label: "yes".into(),
                    effect: "".into(),
                    recommended: true,
                },
                CardOption {
                    id: "no".into(),
                    label: "no".into(),
                    effect: "".into(),
                    recommended: false,
                },
            ],
            terms: vec![],
            allow_free_text: false,
            fallback_used: true,
        });
        assert_eq!(approval_fallback.options[0].label, "批准执行");
        assert_eq!(approval_fallback.options[1].label, "暂不执行");
        assert_ne!(
            approval_fallback.options[0].label,
            approval_fallback.options[1].label
        );
        assert_eq!(
            validate_card(&approval_fallback, ValidationProfile::SystemBuilt),
            Ok(())
        );

        let custom_fallback = build_template_card(&TemplateCardInput {
            title: "选择哪种构建策略？".into(),
            impact: "决定本次构建产物的优化级别。".into(),
            body: "- **说明**：两种策略互斥".into(),
            sources: vec![],
            options: vec![
                CardOption {
                    id: "fast_path".into(),
                    label: "是".into(),
                    effect: "".into(),
                    recommended: true,
                },
                CardOption {
                    id: "safe_path".into(),
                    label: "否".into(),
                    effect: "".into(),
                    recommended: false,
                },
            ],
            terms: vec![],
            allow_free_text: false,
            fallback_used: true,
        });
        assert_eq!(custom_fallback.options[0].label, "选择方案一");
        assert_eq!(custom_fallback.options[1].label, "选择方案二");
        assert_ne!(
            custom_fallback.options[0].label,
            custom_fallback.options[1].label
        );
        assert_eq!(
            validate_card(&custom_fallback, ValidationProfile::SystemBuilt),
            Ok(())
        );
    }

    #[test]
    fn validates_and_filters_source_href_protocol_whitelist() {
        for safe in [
            "https://example.com/pr/1",
            "HTTPS://EXAMPLE.COM/PR/2",
            "http://localhost:8080/health",
            "#/items/ST-1",
            "#/",
        ] {
            assert!(is_safe_card_href(safe), "expected safe href: {safe:?}");
        }
        for bad in [
            "",
            "   ",
            "javascript:alert(1)",
            "JavaScript:alert(1)",
            "data:text/html,<script>alert(1)</script>",
            "vbscript:msgbox(1)",
            "//evil.com/phish",
            "/relative/path",
            "http://",
            "https://",
            "https://example.com/a b",
            "https://example.com/\nfoo",
            "\thttps://example.com",
            "https://example.com\x07",
        ] {
            assert!(!is_safe_card_href(bad), "expected rejected href: {bad:?}");
        }

        let card = DecisionCard {
            title: "确认来源链接？".into(),
            impact: "确认后仅保留安全协议来源链接。".into(),
            body: "- **说明**：检查来源协议白名单".into(),
            sources: vec![
                CardSource {
                    kind: CardSourceKind::Item,
                    label: "合法内链".into(),
                    href: Some("#/items/ST-1".into()),
                },
                CardSource {
                    kind: CardSourceKind::PullRequest,
                    label: "非法脚本".into(),
                    href: Some("javascript:alert(1)".into()),
                },
                CardSource {
                    kind: CardSourceKind::PullRequest,
                    label: "大写外链".into(),
                    href: Some("HTTPS://example.com/pr/9".into()),
                },
            ],
            options: vec![
                CardOption {
                    id: "yes".into(),
                    label: "批准执行".into(),
                    effect: "按当前配置继续执行".into(),
                    recommended: true,
                },
                CardOption {
                    id: "no".into(),
                    label: "暂不执行".into(),
                    effect: "取消本次操作保持现状".into(),
                    recommended: false,
                },
            ],
            terms: vec![],
            allow_free_text: false,
            fallback_used: false,
        };
        let err = validate_card(&card, ValidationProfile::SystemBuilt).unwrap_err();
        assert_eq!(err, vec![CardViolation::SourceInvalidHref { index: 1 }]);

        let built = build_template_card(&TemplateCardInput {
            title: card.title,
            impact: card.impact,
            body: card.body,
            sources: card.sources,
            options: card.options,
            terms: vec![],
            allow_free_text: false,
            fallback_used: false,
        });
        assert_eq!(built.sources[0].href.as_deref(), Some("#/items/ST-1"));
        assert_eq!(built.sources[1].href, None);
        assert_eq!(
            built.sources[2].href.as_deref(),
            Some("HTTPS://example.com/pr/9")
        );
        assert_eq!(
            validate_card(&built, ValidationProfile::SystemBuilt),
            Ok(())
        );
    }

    #[test]
    fn format_structured_markdown_body_preserves_lines_and_closes_fence_above_limit() {
        let long_bullets = (0..180)
            .map(|i| format!("- **步骤 {i}**：检查模块状态并确认回归用例全部通过，保留独立换行。"))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(display_chars(&long_bullets) > CARD_BODY_MAX_CHARS);
        let built_bullets = build_template_card(&TemplateCardInput {
            title: "确认执行长清单？".into(),
            impact: "确认后将按截断后的结构化清单继续处理。".into(),
            body: long_bullets,
            sources: vec![],
            options: vec![CardOption {
                id: "yes".into(),
                label: "继续执行".into(),
                effect: "按步骤逐条完成校验".into(),
                recommended: true,
            }],
            terms: vec![],
            allow_free_text: false,
            fallback_used: false,
        });
        assert!(built_bullets.body.contains('\n'));
        assert!(display_chars(&built_bullets.body) <= CARD_BODY_MAX_CHARS);
        assert_eq!(
            validate_card(&built_bullets, ValidationProfile::SystemBuilt),
            Ok(())
        );

        let long_fence = format!(
            "- **摘要**：以下是超长日志片段\n```text\n{}\n```",
            (0..220)
                .map(|i| format!("line-{i:03}: 输出包含大量诊断字符用于触发四千字截断边界检测"))
                .collect::<Vec<_>>()
                .join("\n")
        );
        assert!(display_chars(&long_fence) > CARD_BODY_MAX_CHARS);
        let built_fence = build_template_card(&TemplateCardInput {
            title: "查看超长日志后继续？".into(),
            impact: "确认后将保留闭合代码块并继续排查。".into(),
            body: long_fence,
            sources: vec![],
            options: vec![CardOption {
                id: "yes".into(),
                label: "继续排查".into(),
                effect: "带着当前日志继续定位问题".into(),
                recommended: true,
            }],
            terms: vec![],
            allow_free_text: false,
            fallback_used: false,
        });
        let fence_count = built_fence
            .body
            .lines()
            .filter(|l| l.trim_start().starts_with("```"))
            .count();
        assert_eq!(
            fence_count % 2,
            0,
            "unclosed fence in:\n{}",
            built_fence.body
        );
        assert!(display_chars(&built_fence.body) <= CARD_BODY_MAX_CHARS);
        assert_eq!(
            validate_card(&built_fence, ValidationProfile::SystemBuilt),
            Ok(())
        );
    }
}

fn fallback_option_label(id: &str, idx: usize) -> &'static str {
    match id.trim().to_ascii_lowercase().as_str() {
        "yes" | "approve" | "confirm" | "ok" | "allow" => "批准执行",
        "no" | "reject" | "deny" | "cancel" => "暂不执行",
        "retry" => "重试一次",
        "drop" => "取消处理",
        "look" => "我先查看",
        "continue" => "继续执行",
        "pass" => "验收通过",
        "rework" => "退回返工",
        _ => match idx {
            0 => "选择方案一",
            1 => "选择方案二",
            2 => "选择方案三",
            3 => "选择方案四",
            _ => "选择方案五",
        },
    }
}

fn fallback_option_effect(id: &str) -> &'static str {
    match id.trim().to_ascii_lowercase().as_str() {
        "yes" | "approve" | "confirm" | "ok" | "allow" => "同意后将立即执行该操作并更新处理状态",
        "no" | "reject" | "deny" | "cancel" => "拒绝该操作，保持现状等待后续处理",
        "retry" => "保留现有上下文并重新尝试执行一次",
        "drop" => "放弃当前待处理项并关闭后续推进",
        "look" => "暂停自动处理，交给你查看详细现场",
        "continue" => "按当前恢复方案继续往下推进",
        "pass" => "确认交付结果合格并完成本次验收",
        "rework" => "退回当前产出并说明需要补充修改的地方",
        _ => "按该选项执行并更新当前处理状态",
    }
}
