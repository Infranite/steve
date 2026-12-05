//! Capability-driven outbound degradation (`Card → RichText → Plain`), orthogonal target
//! resolution (`ThreadTarget × reply_to`), `@requester` mention placement (both `Bot` and
//! `DelegatedUser` / `Mode::Own`), and structured `Footer` attribution.

use steve_channel_api::{
    AccountMode, CapabilityState, CardAction, CardSpec, CardTone, ChannelCapabilities,
    ChannelHello, ContentBlock, ContentFidelity, ContentProvenance, DegradationCode, InlineNode,
    MentionTarget, MessageContent, MessageLocator, OutboundTarget, PrincipalId, PrincipalKind,
    PrincipalRef, RemoteSpaceId, RichTextSpec, SemanticCard, SpaceKind, TextStyleFlags,
    ThreadTarget,
};

use super::chunk::{ChunkInput, chunk_content};
use super::markdown::parse_markdown_blocks;

/// Default structured footer signature when `ai_mark` is enabled on a delegated user account
/// without a custom persona signature.
pub const DEFAULT_AI_SIGNATURE: &str = "由 Steve 代发";

/// Structured body supplied by Hub callers before capability-driven degradation and chunking.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OutboundBody {
    /// Platform-agnostic card primitive (Bot progress cards, interactive cards, structured summaries).
    Card(SemanticCard),
    /// Standard Markdown parsed deterministically into Layer 1 blocks.
    Markdown(String),
    /// Pre-built Layer 1 blocks.
    Blocks(Vec<ContentBlock>),
    /// Plain text body.
    Plain(String),
}

/// Structured attribution placed in `SemanticCard.footer`, `ContentBlock::Footer`, or plain tail.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct OutboundAttribution {
    /// Persona or assistant signature label (e.g. `"Steve"`, `"由 Steve 代发"`).
    pub signature: Option<String>,
    /// Optional explicit recipient displayed in the footer (`"发送给 @Name"`).
    pub recipient: Option<PrincipalRef>,
    /// When `true` on `DelegatedUser`, ensures AI attribution is present even if `signature` is `None`.
    pub show_ai_mark: bool,
}

impl OutboundAttribution {
    /// Resolves the effective footer signature text, if any.
    pub fn effective_signature(&self, mode: AccountMode) -> Option<&str> {
        if let Some(sig) = self
            .signature
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Some(sig);
        }
        if mode == AccountMode::DelegatedUser && self.show_ai_mark {
            return Some(DEFAULT_AI_SIGNATURE);
        }
        None
    }

    pub fn is_empty(&self, mode: AccountMode) -> bool {
        self.effective_signature(mode).is_none() && self.recipient.is_none()
    }
}

/// Where the requester `@mention` should be placed in the outbound message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MentionPlacement {
    /// Prepend `@requester ` at the start of the first chunk (group reply to another person).
    InlinePrefix,
    /// Do not inject an automatic `@mention` (self-replies for both `Bot` and `DelegatedUser`,
    /// 1:1 DM, SelfNote, or no requester).
    None,
}

/// Complete platform-agnostic outbound intent before capability degradation & chunking.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutboundIntent {
    pub space_id: RemoteSpaceId,
    pub space_kind: SpaceKind,
    pub thread: ThreadTarget,
    pub reply_to: Option<MessageLocator>,
    pub broadcast_to_space: bool,
    pub body: OutboundBody,
    /// Requester being answered (used for `@提问人` in both `Bot` and `DelegatedUser` modes).
    pub requester: Option<PrincipalRef>,
    pub attribution: OutboundAttribution,
    pub idempotency_key: String,
    pub silent: bool,
    pub suppress_link_previews: bool,
}

/// Final rendering tier selected after inspecting [`ChannelCapabilities`] and [`AccountMode`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RenderTier {
    Card,
    RichText,
    Plain,
}

impl RenderTier {
    pub const fn as_label(self) -> &'static str {
        match self {
            Self::Card => "card",
            Self::RichText => "rich_text",
            Self::Plain => "plain",
        }
    }
}

/// Deterministic render + target + chunk plan ready to execute over [`steve_channel_api::ChannelDriver`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutboundPlan {
    pub tier: RenderTier,
    pub first_target: OutboundTarget,
    pub chunks: Vec<MessageContent>,
    pub degradations: Vec<DegradationCode>,
    pub mention_placement: MentionPlacement,
}

/// Determines `@提问人` placement for both `Bot` and `DelegatedUser` (`Mode::Own`) accounts.
///
/// Only human requesters other than `self_principal_id` receive an inline mention in group spaces;
/// bots and system senders are never `@`-mentioned.
pub fn resolve_mention_placement(
    _mode: AccountMode,
    space_kind: SpaceKind,
    self_principal_id: &PrincipalId,
    requester: Option<&PrincipalRef>,
) -> MentionPlacement {
    let Some(req) = requester else {
        return MentionPlacement::None;
    };
    if !matches!(
        req.kind,
        PrincipalKind::Human | PrincipalKind::ExternalGuest
    ) {
        return MentionPlacement::None;
    }
    if matches!(space_kind, SpaceKind::Direct | SpaceKind::SelfNote) {
        return MentionPlacement::None;
    }
    if req.id != *self_principal_id {
        // In group/topic spaces, replying to another person @mentions them inline — including
        // DelegatedUser (`Mode::Own`), fixing the legacy Bot-only restriction.
        MentionPlacement::InlinePrefix
    } else {
        // Never @-mention when the replied-to sender IS the replying account (Bot and Own alike).
        MentionPlacement::None
    }
}

/// Resolves orthogonal [`OutboundTarget`] placement strictly against declared [`ChannelCapabilities`].
pub fn plan_target(
    space_id: &RemoteSpaceId,
    thread: &ThreadTarget,
    reply_to: Option<&MessageLocator>,
    broadcast_to_space: bool,
    caps: &ChannelCapabilities,
) -> (OutboundTarget, Vec<DegradationCode>) {
    let mut degradations = Vec::new();
    let thread_spec = caps.threads.spec();
    let quote_spec = caps.reply_quote.spec();

    let mut effective_reply_to = reply_to.cloned();
    let effective_thread = match thread {
        ThreadTarget::MainTimeline => ThreadTarget::MainTimeline,
        ThreadTarget::Existing { thread_id } => {
            if thread_spec.is_some() {
                ThreadTarget::Existing {
                    thread_id: thread_id.clone(),
                }
            } else {
                push_unique(
                    &mut degradations,
                    DegradationCode::ThreadFellBackToReplyQuote,
                );
                ThreadTarget::MainTimeline
            }
        }
        ThreadTarget::StartFromMessage { locator } => {
            if thread_spec.is_some_and(|s| s.can_start_from_message) {
                ThreadTarget::StartFromMessage {
                    locator: locator.clone(),
                }
            } else {
                push_unique(
                    &mut degradations,
                    DegradationCode::ThreadFellBackToReplyQuote,
                );
                if effective_reply_to.is_none() {
                    effective_reply_to = Some(locator.clone());
                }
                ThreadTarget::MainTimeline
            }
        }
        ThreadTarget::CreateTopic { title } => {
            if thread_spec.is_some_and(|s| s.can_create_standalone_topic) {
                ThreadTarget::CreateTopic {
                    title: title.clone(),
                }
            } else {
                push_unique(
                    &mut degradations,
                    DegradationCode::ThreadFellBackToReplyQuote,
                );
                ThreadTarget::MainTimeline
            }
        }
    };

    // Validate orthogonal `reply_to` quote against `ReplyQuoteSpec`.
    if effective_reply_to.is_some() {
        let quote_allowed = match &effective_thread {
            ThreadTarget::Existing { .. } => {
                quote_spec.is_some_and(|s| s.supports_quote_inside_thread)
            }
            _ => quote_spec.is_some_and(|s| s.supports_outbound_quote),
        };
        if !quote_allowed {
            effective_reply_to = None;
            push_unique(
                &mut degradations,
                DegradationCode::ReplyQuoteDegradedToPrefix,
            );
        }
    }

    let effective_broadcast = if broadcast_to_space {
        if thread_spec.is_some_and(|s| s.supports_broadcast_to_space) {
            true
        } else {
            push_unique(&mut degradations, DegradationCode::BroadcastIgnored);
            false
        }
    } else {
        false
    };

    let target = OutboundTarget {
        space_id: space_id.clone(),
        thread: effective_thread,
        reply_to: effective_reply_to,
        broadcast_to_space: effective_broadcast,
    };
    (target, degradations)
}

/// Plans full capability-driven degradation (`Card → RichText → Plain`), target placement,
/// `@requester` mentions, structured `Footer`, and deterministic long-message chunking.
pub fn plan_outbound(intent: &OutboundIntent, hello: &ChannelHello) -> OutboundPlan {
    let caps = &hello.capabilities;
    let limits = hello.limits.clamped_to_ceiling();
    let (first_target, mut degradations) = plan_target(
        &intent.space_id,
        &intent.thread,
        intent.reply_to.as_ref(),
        intent.broadcast_to_space,
        caps,
    );

    let mention_placement = resolve_mention_placement(
        hello.account_mode,
        intent.space_kind,
        &hello.self_principal.id,
        intent.requester.as_ref(),
    );

    let lead_mention = match mention_placement {
        MentionPlacement::InlinePrefix => intent
            .requester
            .as_ref()
            .map(|req| InlineNode::mention_user(req.clone(), false)),
        MentionPlacement::None => None,
    };

    let footer_inlines = build_footer_inlines(
        hello.account_mode,
        &hello.self_principal.id,
        &intent.attribution,
    );

    let rich_spec = caps.rich_text.spec();
    let card_spec = match &caps.cards {
        CapabilityState::Available { spec, .. } | CapabilityState::Degraded { spec, .. }
            if hello.account_mode == AccountMode::Bot && spec.can_send_outbound =>
        {
            Some(spec)
        }
        _ => None,
    };

    // Tier selection: Card → RichText → Plain.
    let (tier, chunk_input) = match &intent.body {
        OutboundBody::Card(card) => {
            if let Some(cspec) = card_spec {
                let normalized = normalize_card(
                    card.clone(),
                    cspec,
                    rich_spec,
                    lead_mention.as_ref(),
                    footer_inlines.as_deref(),
                    &mut degradations,
                );
                (RenderTier::Card, ChunkInput::Card(normalized))
            } else {
                push_unique(&mut degradations, DegradationCode::CardDegradedToRichText);
                let mut blocks = card_to_blocks(card);
                let combined_footer = footer_inlines.or_else(|| card.footer.clone());
                let (tier, input) = degrade_blocks(
                    &mut blocks,
                    rich_spec,
                    lead_mention,
                    combined_footer,
                    &mut degradations,
                );
                (tier, input)
            }
        }
        OutboundBody::Markdown(md) => {
            let mut blocks = parse_markdown_blocks(md);
            if blocks.is_empty() && !md.trim().is_empty() {
                blocks.push(ContentBlock::Paragraph {
                    inlines: vec![InlineNode::text(md.trim())],
                });
            }
            degrade_blocks(
                &mut blocks,
                rich_spec,
                lead_mention,
                footer_inlines,
                &mut degradations,
            )
        }
        OutboundBody::Blocks(raw_blocks) => {
            let mut blocks = raw_blocks.clone();
            degrade_blocks(
                &mut blocks,
                rich_spec,
                lead_mention,
                footer_inlines,
                &mut degradations,
            )
        }
        OutboundBody::Plain(text) => {
            let mut blocks = if text.trim().is_empty() {
                Vec::new()
            } else {
                vec![ContentBlock::Paragraph {
                    inlines: vec![InlineNode::text(text.clone())],
                }]
            };
            degrade_blocks(
                &mut blocks,
                rich_spec,
                lead_mention,
                footer_inlines,
                &mut degradations,
            )
        }
    };

    let chunks = chunk_content(chunk_input, &limits, &degradations);
    OutboundPlan {
        tier,
        first_target,
        chunks,
        degradations,
        mention_placement,
    }
}

fn degrade_blocks(
    blocks: &mut Vec<ContentBlock>,
    rich_spec: Option<&RichTextSpec>,
    lead_mention: Option<InlineNode>,
    footer_inlines: Option<Vec<InlineNode>>,
    degradations: &mut Vec<DegradationCode>,
) -> (RenderTier, ChunkInput) {
    if let Some(spec) = rich_spec {
        let normalized_blocks = normalize_blocks(blocks, spec, degradations);
        let lead = lead_mention.map(|m| normalize_inline(&m, spec, degradations));
        let footer = footer_inlines.map(|inlines| {
            let norm: Vec<InlineNode> = inlines
                .iter()
                .map(|n| normalize_inline(n, spec, degradations))
                .collect();
            let mut fblocks = Vec::new();
            if spec.supports_dividers {
                fblocks.push(ContentBlock::Divider);
            }
            if spec.supports_footer_block {
                fblocks.push(ContentBlock::Footer { inlines: norm });
            } else {
                let mut prefixed = vec![InlineNode::text("── ")];
                prefixed.extend(norm);
                fblocks.push(ContentBlock::Paragraph { inlines: prefixed });
            }
            fblocks
        });
        (
            RenderTier::RichText,
            ChunkInput::RichBlocks {
                blocks: normalized_blocks,
                lead_mention: lead,
                footer_blocks: footer.unwrap_or_default(),
            },
        )
    } else {
        push_unique(degradations, DegradationCode::RichTextDegradedToPlain);
        if lead_mention.is_some()
            || footer_inlines
                .as_ref()
                .is_some_and(|v| v.iter().any(|n| matches!(n, InlineNode::Mention { .. })))
        {
            push_unique(degradations, DegradationCode::MentionDegradedToText);
        }
        let plain_blocks: Vec<String> = blocks.iter().map(block_to_plain).collect();
        let lead_prefix = lead_mention.map(|m| format!("{} ", inline_to_plain(&m)));
        let footer_line = footer_inlines.map(|inlines| {
            let s: String = inlines.iter().map(inline_to_plain).collect();
            format!("── {s}")
        });
        (
            RenderTier::Plain,
            ChunkInput::PlainSegments {
                segments: plain_blocks,
                lead_prefix,
                footer_line,
            },
        )
    }
}

fn normalize_card(
    mut card: SemanticCard,
    cspec: &CardSpec,
    rich_spec: Option<&RichTextSpec>,
    lead_mention: Option<&InlineNode>,
    footer_inlines: Option<&[InlineNode]>,
    degradations: &mut Vec<DegradationCode>,
) -> SemanticCard {
    // Normalize card body against rich_text spec if present, else plain paragraphs.
    if let Some(rspec) = rich_spec {
        card.body = normalize_blocks(&card.body, rspec, degradations);
    } else {
        card.body = card
            .body
            .iter()
            .map(|b| ContentBlock::Paragraph {
                inlines: vec![InlineNode::text(block_to_plain(b))],
            })
            .collect();
    }

    // Prepend lead `@requester` mention to card body if requested.
    if let Some(mention) = lead_mention {
        let node = match rich_spec {
            Some(rspec) => normalize_inline(mention, rspec, degradations),
            None => {
                push_unique(degradations, DegradationCode::MentionDegradedToText);
                InlineNode::text(inline_to_plain(mention))
            }
        };
        prepend_mention_to_blocks(&mut card.body, node);
    }

    // Respect CardSpec.supports_fields.
    if !cspec.supports_fields && !card.fields.is_empty() {
        let field_items = card
            .fields
            .drain(..)
            .map(|f| {
                vec![ContentBlock::Paragraph {
                    inlines: vec![InlineNode::text(format!("{}：{}", f.label, f.value))],
                }]
            })
            .collect();
        card.body.insert(
            0,
            ContentBlock::List {
                ordered: false,
                start: 1,
                items: field_items,
            },
        );
    }

    // Respect CardSpec.supports_actions & max_actions.
    if !cspec.supports_actions {
        card.actions.clear();
    } else if let Some(max_actions) = cspec.max_actions {
        card.actions.truncate(usize::from(max_actions));
    }

    // Attach structured footer (explicit attribution overrides or complements card.footer).
    let effective_footer = footer_inlines
        .map(|slice| slice.to_vec())
        .or_else(|| card.footer.take());
    if let Some(inlines) = effective_footer {
        let normalized: Vec<InlineNode> = match rich_spec {
            Some(rspec) => inlines
                .iter()
                .map(|n| normalize_inline(n, rspec, degradations))
                .collect(),
            None => inlines
                .iter()
                .map(|n| InlineNode::text(inline_to_plain(n)))
                .collect(),
        };
        if cspec.supports_footer {
            card.footer = Some(normalized);
        } else {
            let mut prefixed = vec![InlineNode::text("── ")];
            prefixed.extend(normalized);
            card.body
                .push(ContentBlock::Paragraph { inlines: prefixed });
        }
    }

    card
}

/// Converts a [`SemanticCard`] deterministically into structured [`ContentBlock`]s when cards
/// cannot be sent (e.g. `DelegatedUser` mode or a bot platform without outbound card support).
pub fn card_to_blocks(card: &SemanticCard) -> Vec<ContentBlock> {
    let mut blocks = Vec::new();
    if let Some(header) = &card.header {
        let badge = tone_badge(header.tone);
        let mut title = String::new();
        if !badge.is_empty() {
            title.push_str(badge);
            title.push(' ');
        }
        title.push_str(&header.title);
        if let Some(sub) = header.subtitle.as_deref().filter(|s| !s.trim().is_empty()) {
            title.push_str(" · ");
            title.push_str(sub.trim());
        }
        blocks.push(ContentBlock::Heading {
            level: 2,
            inlines: vec![InlineNode::text(title)],
        });
    }
    if !card.fields.is_empty() {
        let items = card
            .fields
            .iter()
            .map(|f| {
                vec![ContentBlock::Paragraph {
                    inlines: vec![
                        InlineNode::styled(
                            TextStyleFlags::default().bold(),
                            vec![InlineNode::text(format!("{}：", f.label))],
                        ),
                        InlineNode::text(f.value.clone()),
                    ],
                }]
            })
            .collect();
        blocks.push(ContentBlock::List {
            ordered: false,
            start: 1,
            items,
        });
    }
    blocks.extend(card.body.iter().cloned());
    if !card.actions.is_empty() {
        let mut action_items = Vec::new();
        for action in &card.actions {
            match action {
                CardAction::Link { label, url } => {
                    action_items.push(vec![ContentBlock::Paragraph {
                        inlines: vec![InlineNode::link(url.clone(), vec![InlineNode::text(label)])],
                    }]);
                }
                CardAction::Button { label, .. } => {
                    action_items.push(vec![ContentBlock::Paragraph {
                        inlines: vec![InlineNode::text(format!("[{label}]"))],
                    }]);
                }
                CardAction::Select {
                    placeholder,
                    options,
                    ..
                } => {
                    let names: Vec<&str> = options.iter().map(|o| o.label.as_str()).collect();
                    let label = placeholder.as_deref().unwrap_or("选项");
                    action_items.push(vec![ContentBlock::Paragraph {
                        inlines: vec![InlineNode::text(format!("{label}：{}", names.join(" / ")))],
                    }]);
                }
            }
        }
        if !action_items.is_empty() {
            blocks.push(ContentBlock::List {
                ordered: false,
                start: 1,
                items: action_items,
            });
        }
    }
    blocks
}

fn tone_badge(tone: CardTone) -> &'static str {
    match tone {
        CardTone::Neutral => "",
        CardTone::Info => "ℹ️",
        CardTone::Success => "✅",
        CardTone::Warn => "⚠️",
        CardTone::Danger => "❌",
    }
}

fn normalize_blocks(
    blocks: &[ContentBlock],
    spec: &RichTextSpec,
    degradations: &mut Vec<DegradationCode>,
) -> Vec<ContentBlock> {
    let mut out = Vec::with_capacity(blocks.len());
    for block in blocks {
        match block {
            ContentBlock::Paragraph { inlines } => {
                out.push(ContentBlock::Paragraph {
                    inlines: inlines
                        .iter()
                        .map(|n| normalize_inline(n, spec, degradations))
                        .collect(),
                });
            }
            ContentBlock::Heading { level, inlines } => {
                let norm: Vec<InlineNode> = inlines
                    .iter()
                    .map(|n| normalize_inline(n, spec, degradations))
                    .collect();
                if spec.supports_headings {
                    out.push(ContentBlock::Heading {
                        level: (*level).clamp(1, 6),
                        inlines: norm,
                    });
                } else if spec.outbound_styles.bold {
                    out.push(ContentBlock::Paragraph {
                        inlines: vec![InlineNode::styled(TextStyleFlags::default().bold(), norm)],
                    });
                } else {
                    out.push(ContentBlock::Paragraph { inlines: norm });
                }
            }
            ContentBlock::CodeBlock { language, code } => {
                if spec.supports_code_blocks {
                    out.push(ContentBlock::CodeBlock {
                        language: language.clone(),
                        code: code.clone(),
                    });
                } else {
                    let lang = language.as_deref().unwrap_or("");
                    out.push(ContentBlock::Paragraph {
                        inlines: vec![InlineNode::text(format!("```{lang}\n{code}\n```"))],
                    });
                }
            }
            ContentBlock::List {
                ordered,
                start,
                items,
            } => {
                if spec.supports_lists {
                    let norm_items = items
                        .iter()
                        .map(|item_blocks| normalize_blocks(item_blocks, spec, degradations))
                        .collect();
                    out.push(ContentBlock::List {
                        ordered: *ordered,
                        start: *start,
                        items: norm_items,
                    });
                } else {
                    let mut inlines = Vec::new();
                    for (idx, item_blocks) in items.iter().enumerate() {
                        if idx > 0 {
                            inlines.push(InlineNode::LineBreak);
                        }
                        let prefix = if *ordered {
                            format!("{}. ", *start + idx as u32)
                        } else {
                            "- ".to_owned()
                        };
                        inlines.push(InlineNode::text(prefix));
                        let text: String = item_blocks
                            .iter()
                            .map(block_to_plain)
                            .collect::<Vec<_>>()
                            .join(" ");
                        inlines.push(InlineNode::text(text));
                    }
                    out.push(ContentBlock::Paragraph { inlines });
                }
            }
            ContentBlock::BlockQuote { blocks: inner } => {
                if spec.supports_block_quotes {
                    out.push(ContentBlock::BlockQuote {
                        blocks: normalize_blocks(inner, spec, degradations),
                    });
                } else {
                    let quoted = inner
                        .iter()
                        .map(block_to_plain)
                        .collect::<Vec<_>>()
                        .join("\n")
                        .lines()
                        .map(|l| format!("> {l}"))
                        .collect::<Vec<_>>()
                        .join("\n");
                    out.push(ContentBlock::Paragraph {
                        inlines: vec![InlineNode::text(quoted)],
                    });
                }
            }
            ContentBlock::Divider => {
                if spec.supports_dividers {
                    out.push(ContentBlock::Divider);
                } else {
                    out.push(ContentBlock::Paragraph {
                        inlines: vec![InlineNode::text("───")],
                    });
                }
            }
            ContentBlock::Footer { inlines } => {
                let norm: Vec<InlineNode> = inlines
                    .iter()
                    .map(|n| normalize_inline(n, spec, degradations))
                    .collect();
                if spec.supports_footer_block {
                    out.push(ContentBlock::Footer { inlines: norm });
                } else {
                    let mut prefixed = vec![InlineNode::text("── ")];
                    prefixed.extend(norm);
                    out.push(ContentBlock::Paragraph { inlines: prefixed });
                }
            }
            ContentBlock::Card { card } => {
                push_unique(degradations, DegradationCode::CardDegradedToRichText);
                let flat = card_to_blocks(card);
                out.extend(normalize_blocks(&flat, spec, degradations));
            }
            other => out.push(other.clone()),
        }
    }
    out
}

fn normalize_inline(
    node: &InlineNode,
    spec: &RichTextSpec,
    degradations: &mut Vec<DegradationCode>,
) -> InlineNode {
    match node {
        InlineNode::Text { text } => InlineNode::Text { text: text.clone() },
        InlineNode::LineBreak => InlineNode::LineBreak,
        InlineNode::Styled { flags, children } => {
            let masked = TextStyleFlags {
                bold: flags.bold && spec.outbound_styles.bold,
                italic: flags.italic && spec.outbound_styles.italic,
                strike: flags.strike && spec.outbound_styles.strike,
                underline: flags.underline && spec.outbound_styles.underline,
                code: flags.code && spec.outbound_styles.code,
                spoiler: flags.spoiler && spec.outbound_styles.spoiler,
            };
            let norm_children: Vec<InlineNode> = children
                .iter()
                .map(|c| normalize_inline(c, spec, degradations))
                .collect();
            if masked.is_empty() {
                if norm_children.len() == 1 {
                    norm_children.into_iter().next().unwrap()
                } else {
                    InlineNode::text(
                        norm_children
                            .iter()
                            .map(inline_to_plain)
                            .collect::<String>(),
                    )
                }
            } else {
                InlineNode::Styled {
                    flags: masked,
                    children: norm_children,
                }
            }
        }
        InlineNode::Link { url, label } => InlineNode::Link {
            url: url.clone(),
            label: label
                .iter()
                .map(|c| normalize_inline(c, spec, degradations))
                .collect(),
        },
        InlineNode::Mention { target } => {
            if spec.supports_inline_mentions {
                InlineNode::Mention {
                    target: target.clone(),
                }
            } else {
                push_unique(degradations, DegradationCode::MentionDegradedToText);
                InlineNode::text(mention_to_plain(target))
            }
        }
        InlineNode::Emoji { emoji } => match emoji {
            steve_channel_api::EmojiRef::Custom { .. } if !spec.supports_custom_emoji => {
                InlineNode::text(emoji.plain_display())
            }
            _ => InlineNode::Emoji {
                emoji: emoji.clone(),
            },
        },
    }
}

pub(crate) fn build_footer_inlines(
    mode: AccountMode,
    self_principal_id: &PrincipalId,
    attr: &OutboundAttribution,
) -> Option<Vec<InlineNode>> {
    let sig = attr.effective_signature(mode);
    let recipient = attr.recipient.as_ref();
    if sig.is_none() && recipient.is_none() {
        return None;
    }
    let mut out = Vec::new();
    if let Some(sig) = sig {
        out.push(InlineNode::text(sig));
    }
    if let Some(rec) = recipient {
        if !out.is_empty() {
            out.push(InlineNode::text(" · 发送给 "));
        } else {
            out.push(InlineNode::text("发送给 "));
        }
        if matches!(
            rec.kind,
            PrincipalKind::Human | PrincipalKind::ExternalGuest
        ) {
            let is_self = rec.id == *self_principal_id;
            out.push(InlineNode::mention_user(rec.clone(), is_self));
        } else {
            out.push(InlineNode::text(rec.readable_label()));
        }
    }
    Some(out)
}

pub(crate) fn prepend_mention_to_blocks(blocks: &mut Vec<ContentBlock>, mention: InlineNode) {
    match blocks.first_mut() {
        Some(ContentBlock::Paragraph { inlines }) => {
            inlines.insert(0, InlineNode::text(" "));
            inlines.insert(0, mention);
        }
        _ => {
            blocks.insert(
                0,
                ContentBlock::Paragraph {
                    inlines: vec![mention],
                },
            );
        }
    }
}

pub(crate) fn block_to_plain(block: &ContentBlock) -> String {
    MessageContent::from_blocks(vec![block.clone()], ContentProvenance::default()).plain_fallback
}

pub(crate) fn inline_to_plain(node: &InlineNode) -> String {
    match node {
        InlineNode::Text { text } => text.clone(),
        InlineNode::LineBreak => "\n".to_owned(),
        InlineNode::Styled { children, .. } => children.iter().map(inline_to_plain).collect(),
        InlineNode::Link { url, label } => {
            let text: String = label.iter().map(inline_to_plain).collect();
            if text.is_empty() || text == *url {
                url.clone()
            } else {
                format!("{text} ({url})")
            }
        }
        InlineNode::Mention { target } => mention_to_plain(target),
        InlineNode::Emoji { emoji } => emoji.plain_display(),
    }
}

fn mention_to_plain(target: &MentionTarget) -> String {
    match target {
        MentionTarget::User { principal, .. } => {
            let name = principal
                .display_name
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("成员");
            format!("@{name}")
        }
        MentionTarget::All => "@all".to_owned(),
        MentionTarget::Here => "@here".to_owned(),
        MentionTarget::Role { label, .. } => format!("@{label}"),
        MentionTarget::Space { label, space_id } => {
            let name = label.as_deref().unwrap_or(space_id.as_str());
            format!("#{name}")
        }
    }
}

pub(crate) fn provenance_for(degradations: &[DegradationCode]) -> ContentProvenance {
    if degradations.is_empty() {
        ContentProvenance::default()
    } else {
        ContentProvenance {
            fidelity: ContentFidelity::Partial {
                omitted: degradations.iter().map(|d| format!("{d:?}")).collect(),
            },
            native_url: None,
            platform_type: None,
        }
    }
}

fn push_unique(list: &mut Vec<DegradationCode>, code: DegradationCode) {
    if !list.contains(&code) {
        list.push(code);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use steve_channel_api::{
        ChannelLimits, PlatformCode, PluginId, RealmId, TenantInfo, WritePolicy,
    };

    fn test_hello(mode: AccountMode, self_id: &str) -> ChannelHello {
        let caps = steve_channel_api::ChannelCapabilities {
            threads: CapabilityState::available(steve_channel_api::ThreadSpec {
                model: steve_channel_api::ThreadModel::SubStream,
                can_start_from_message: true,
                can_create_standalone_topic: false,
                supports_broadcast_to_space: false,
                supports_thread_history: true,
            }),
            reply_quote: CapabilityState::available(steve_channel_api::ReplyQuoteSpec {
                supports_inbound_quote: true,
                supports_outbound_quote: true,
                supports_quote_inside_thread: true,
                degrades_to_prefix_quote: false,
            }),
            rich_text: CapabilityState::available(RichTextSpec {
                inbound_styles: TextStyleFlags::NONE,
                outbound_styles: TextStyleFlags::NONE.bold().italic().code(),
                supports_code_blocks: true,
                supports_lists: true,
                supports_headings: true,
                supports_block_quotes: true,
                supports_dividers: true,
                supports_footer_block: false,
                supports_inline_mentions: true,
                supports_custom_emoji: false,
            }),
            attachments: CapabilityState::unavailable(
                steve_channel_api::CapabilityGapReason::PlatformUnsupported,
            ),
            cards: CapabilityState::unavailable(
                steve_channel_api::CapabilityGapReason::ModeUnsupported,
            ),
            editing: CapabilityState::unavailable(
                steve_channel_api::CapabilityGapReason::PlatformUnsupported,
            ),
            deletion: CapabilityState::unavailable(
                steve_channel_api::CapabilityGapReason::PlatformUnsupported,
            ),
            reactions: CapabilityState::unavailable(
                steve_channel_api::CapabilityGapReason::PlatformUnsupported,
            ),
            read_state: CapabilityState::unavailable(
                steve_channel_api::CapabilityGapReason::PlatformUnsupported,
            ),
            history: CapabilityState::unavailable(
                steve_channel_api::CapabilityGapReason::PlatformUnsupported,
            ),
            audience: CapabilityState::unavailable(
                steve_channel_api::CapabilityGapReason::PlatformUnsupported,
            ),
            interactivity: CapabilityState::unavailable(
                steve_channel_api::CapabilityGapReason::ModeUnsupported,
            ),
            signals: CapabilityState::unavailable(
                steve_channel_api::CapabilityGapReason::PlatformUnsupported,
            ),
            native_links: CapabilityState::unavailable(
                steve_channel_api::CapabilityGapReason::PlatformUnsupported,
            ),
            directory: CapabilityState::unavailable(
                steve_channel_api::CapabilityGapReason::PlatformUnsupported,
            ),
            live_turn: CapabilityState::unavailable(
                steve_channel_api::CapabilityGapReason::ModeUnsupported,
            ),
        };
        ChannelHello {
            protocol_version: steve_channel_api::CHANNEL_PROTOCOL_VERSION,
            plugin_id: PluginId::from("test"),
            plugin_version: "0.1.0".into(),
            platform_code: PlatformCode::from("feishu"),
            profiles: Vec::new(),
            account_mode: mode,
            realm: RealmId::from("lark-t1"),
            tenant: TenantInfo::unknown(),
            self_org_profile: None,
            self_principal: PrincipalRef::human(self_id, "Owner"),
            auth_state: steve_channel_api::AuthState::Ready,
            write_policy: WritePolicy::Allowed,
            time_precision_ms: 1,
            time_ms: steve_channel_api::TimestampMs::new(1_000),
            limits: ChannelLimits::default(),
            capabilities: caps,
        }
    }

    #[test]
    fn mention_placement_matrix_covers_bot_delegated_self_and_dm() {
        let self_id = PrincipalId::from("u_self");
        let self_ref = PrincipalRef::human("u_self", "Owner");
        let peer_ref = PrincipalRef::human("u_peer", "Alice");

        for group_kind in [SpaceKind::Group, SpaceKind::Channel, SpaceKind::Forum] {
            assert_eq!(
                resolve_mention_placement(AccountMode::Bot, group_kind, &self_id, Some(&peer_ref)),
                MentionPlacement::InlinePrefix
            );
            assert_eq!(
                resolve_mention_placement(AccountMode::Bot, group_kind, &self_id, Some(&self_ref)),
                MentionPlacement::None
            );
            assert_eq!(
                resolve_mention_placement(
                    AccountMode::DelegatedUser,
                    group_kind,
                    &self_id,
                    Some(&peer_ref),
                ),
                MentionPlacement::InlinePrefix
            );
            assert_eq!(
                resolve_mention_placement(
                    AccountMode::DelegatedUser,
                    group_kind,
                    &self_id,
                    Some(&self_ref),
                ),
                MentionPlacement::None
            );
            assert_eq!(
                resolve_mention_placement(AccountMode::DelegatedUser, group_kind, &self_id, None),
                MentionPlacement::None
            );
        }

        for private_kind in [SpaceKind::Direct, SpaceKind::SelfNote] {
            assert_eq!(
                resolve_mention_placement(
                    AccountMode::DelegatedUser,
                    private_kind,
                    &self_id,
                    Some(&peer_ref),
                ),
                MentionPlacement::None
            );
            assert_eq!(
                resolve_mention_placement(
                    AccountMode::DelegatedUser,
                    private_kind,
                    &self_id,
                    Some(&self_ref),
                ),
                MentionPlacement::None
            );
            assert_eq!(
                resolve_mention_placement(
                    AccountMode::Bot,
                    private_kind,
                    &self_id,
                    Some(&peer_ref)
                ),
                MentionPlacement::None
            );
        }
    }

    #[test]
    fn delegated_self_reply_omits_mention_and_footer() {
        let hello = test_hello(AccountMode::DelegatedUser, "u_owner");
        let plan = plan_outbound(
            &OutboundIntent {
                space_id: RemoteSpaceId::from("oc_1"),
                space_kind: SpaceKind::Group,
                thread: ThreadTarget::MainTimeline,
                reply_to: None,
                broadcast_to_space: false,
                body: OutboundBody::Markdown("[AI] 收到".into()),
                requester: Some(PrincipalRef::human("u_owner", "Owner")),
                attribution: OutboundAttribution::default(),
                idempotency_key: "k1".into(),
                silent: false,
                suppress_link_previews: false,
            },
            &hello,
        );
        assert_eq!(plan.mention_placement, MentionPlacement::None);
        assert_eq!(plan.chunks.len(), 1);
        let chunk = &plan.chunks[0];
        assert!(!chunk.mentions_self());
        assert!(
            !chunk
                .blocks
                .iter()
                .any(|b| matches!(b, ContentBlock::Footer { .. })),
            "delegated self reply must not emit a footer: {:?}",
            chunk.blocks
        );
        assert!(chunk.plain_fallback.contains("[AI] 收到"));
        assert!(!chunk.plain_fallback.contains("发送给"));
        assert!(!chunk.plain_fallback.contains(DEFAULT_AI_SIGNATURE));
    }

    #[test]
    fn non_human_requesters_are_never_at_mentioned_in_body_or_footer() {
        let self_id = PrincipalId::from("u_self");
        let bot_ref = PrincipalRef::bot("bot_alarm", "AlarmBot");
        let sys_ref = PrincipalRef::system("sys_1");

        for group_kind in [SpaceKind::Group, SpaceKind::Channel, SpaceKind::Forum] {
            for mode in [AccountMode::Bot, AccountMode::DelegatedUser] {
                assert_eq!(
                    resolve_mention_placement(mode, group_kind, &self_id, Some(&bot_ref)),
                    MentionPlacement::None
                );
                assert_eq!(
                    resolve_mention_placement(mode, group_kind, &self_id, Some(&sys_ref)),
                    MentionPlacement::None
                );
            }
        }

        let footer = build_footer_inlines(
            AccountMode::Bot,
            &self_id,
            &OutboundAttribution {
                signature: None,
                recipient: Some(bot_ref),
                show_ai_mark: false,
            },
        )
        .expect("recipient footer present");
        assert!(
            !footer
                .iter()
                .any(|node| matches!(node, InlineNode::Mention { .. })),
            "bot recipient must degrade to plain text instead of @mention: {footer:?}"
        );
    }
}
