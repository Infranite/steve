//! Unified three-layer content model (`MessageContent`) shared by inbound and outbound messages.
//!
//! - **Layer 1 (`blocks`)**: Faithful structured AST (paragraphs, headings, lists, quotes, code
//!   blocks, dividers, multi-attachments, semantic cards, forwarded bundles, shared objects,
//!   structured footers, and structured `UnsupportedBlock`).
//! - **Layer 2 (`plain_fallback`)**: Deterministic plain-text fallback with resolved `@mentions`
//!   and readable summaries.
//! - **Layer 3 (`provenance`)**: Fidelity indicator, optional `native_url`, and diagnostic
//!   `platform_type`.
//!
//! Structural validation (`MessageContent::validate`) enforces only platform-agnostic structural
//! invariants (non-empty, nesting depth ceiling, recursive total block count, attachment count,
//! heading range, valid opaque IDs, and `UnsupportedBlock` context). Platform-specific translation
//! checks belong exclusively in the conformance suite rather than blocking literal human text.

use std::fmt;

use serde::{Deserialize, Serialize};

use super::ids::{
    ActionId, AssetId, ForwardExpandRef, PrincipalRef, RemoteSpaceId, TimestampMs,
    is_valid_opaque_id,
};
use super::{MAX_ATTACHMENTS_PER_MESSAGE, MAX_BLOCKS_PER_MESSAGE, MAX_CONTENT_NESTING_DEPTH};

/// Inline text style bit-set serialized as explicit typed booleans.
#[derive(Clone, Copy, PartialEq, Eq, Default, Debug, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct TextStyleFlags {
    #[serde(default)]
    pub bold: bool,
    #[serde(default)]
    pub italic: bool,
    #[serde(default)]
    pub strike: bool,
    #[serde(default)]
    pub underline: bool,
    #[serde(default)]
    pub code: bool,
    #[serde(default)]
    pub spoiler: bool,
}

impl TextStyleFlags {
    pub const NONE: Self = Self {
        bold: false,
        italic: false,
        strike: false,
        underline: false,
        code: false,
        spoiler: false,
    };

    pub const ALL: Self = Self {
        bold: true,
        italic: true,
        strike: true,
        underline: true,
        code: true,
        spoiler: true,
    };

    pub const fn bold(mut self) -> Self {
        self.bold = true;
        self
    }

    pub const fn italic(mut self) -> Self {
        self.italic = true;
        self
    }

    pub const fn strike(mut self) -> Self {
        self.strike = true;
        self
    }

    pub const fn underline(mut self) -> Self {
        self.underline = true;
        self
    }

    pub const fn code(mut self) -> Self {
        self.code = true;
        self
    }

    pub const fn spoiler(mut self) -> Self {
        self.spoiler = true;
        self
    }

    pub const fn is_empty(self) -> bool {
        !(self.bold || self.italic || self.strike || self.underline || self.code || self.spoiler)
    }

    /// True when every flag enabled in `self` is also enabled in `supported`.
    pub const fn is_subset_of(self, supported: Self) -> bool {
        (!self.bold || supported.bold)
            && (!self.italic || supported.italic)
            && (!self.strike || supported.strike)
            && (!self.underline || supported.underline)
            && (!self.code || supported.code)
            && (!self.spoiler || supported.spoiler)
    }
}

/// Target of a structured `@` or `#` mention.
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum MentionTarget {
    User {
        principal: PrincipalRef,
        /// True when this mention addresses the connected account itself.
        #[serde(default)]
        is_self: bool,
    },
    All,
    Here,
    Role {
        id: String,
        label: String,
    },
    Space {
        space_id: RemoteSpaceId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        label: Option<String>,
    },
}

/// Unicode or platform-custom emoji reference.
#[derive(Clone, PartialEq, Eq, Hash, Debug, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum EmojiRef {
    Unicode {
        glyph: String,
    },
    Custom {
        key: String,
        shortcode: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        asset: Option<AssetId>,
    },
}

impl EmojiRef {
    pub fn unicode(glyph: impl Into<String>) -> Self {
        Self::Unicode {
            glyph: glyph.into(),
        }
    }

    pub fn custom(key: impl Into<String>, shortcode: impl Into<String>) -> Self {
        Self::Custom {
            key: key.into(),
            shortcode: shortcode.into(),
            asset: None,
        }
    }

    pub fn plain_display(&self) -> String {
        match self {
            Self::Unicode { glyph } => glyph.clone(),
            Self::Custom { shortcode, .. } => format!(":{shortcode}:"),
        }
    }
}

/// Inline AST node inside paragraphs, headings, links, and footers.
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum InlineNode {
    Text {
        text: String,
    },
    Styled {
        flags: TextStyleFlags,
        children: Vec<InlineNode>,
    },
    Link {
        url: String,
        label: Vec<InlineNode>,
    },
    Mention {
        target: MentionTarget,
    },
    Emoji {
        emoji: EmojiRef,
    },
    LineBreak,
}

impl InlineNode {
    pub fn text(text: impl Into<String>) -> Self {
        Self::Text { text: text.into() }
    }

    pub fn styled(flags: TextStyleFlags, children: Vec<InlineNode>) -> Self {
        Self::Styled { flags, children }
    }

    pub fn link(url: impl Into<String>, label: Vec<InlineNode>) -> Self {
        Self::Link {
            url: url.into(),
            label,
        }
    }

    pub fn mention_user(principal: PrincipalRef, is_self: bool) -> Self {
        Self::Mention {
            target: MentionTarget::User { principal, is_self },
        }
    }
}

/// Classification of an attached media resource.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum MediaKind {
    Image,
    File,
    Audio,
    Video,
    Sticker,
}

impl MediaKind {
    pub const fn code(self) -> &'static str {
        match self {
            Self::Image => "image",
            Self::File => "file",
            Self::Audio => "audio",
            Self::Video => "video",
            Self::Sticker => "sticker",
        }
    }
}

/// Metadata reference to an out-of-band media asset. Bytes never travel inline in JSON frames.
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct AttachmentRef {
    pub asset_id: AssetId,
    pub kind: MediaKind,
    pub downloadable: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mime: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(type = "number | null"))]
    pub size_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub width: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub height: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(type = "number | null"))]
    pub duration_ms: Option<u64>,
    #[serde(default)]
    pub is_voice_note: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transcript: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caption: Option<String>,
}

/// Semantic accent tone for a platform-agnostic card header.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Default, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum CardTone {
    #[default]
    Neutral,
    Info,
    Success,
    Warn,
    Danger,
}

#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct CardHeader {
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subtitle: Option<String>,
    #[serde(default)]
    pub tone: CardTone,
}

#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct CardField {
    pub label: String,
    pub value: String,
    #[serde(default)]
    pub short: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Default, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum CardActionStyle {
    #[default]
    Default,
    Primary,
    Danger,
}

#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct CardSelectOption {
    pub value: String,
    pub label: String,
}

/// Interactive element on a [`SemanticCard`].
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CardAction {
    Button {
        action_id: ActionId,
        label: String,
        #[serde(default)]
        style: CardActionStyle,
        #[serde(default)]
        disabled: bool,
    },
    Select {
        action_id: ActionId,
        placeholder: Option<String>,
        options: Vec<CardSelectOption>,
    },
    Link {
        label: String,
        url: String,
    },
}

/// Platform-agnostic card primitive mapped by each plugin to native card syntax.
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct SemanticCard {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub header: Option<CardHeader>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub body: Vec<ContentBlock>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fields: Vec<CardField>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub actions: Vec<CardAction>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub footer: Option<Vec<InlineNode>>,
}

/// One message entry inside a merged-forward bundle.
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct ForwardedItem {
    pub sender: PrincipalRef,
    pub created_at: TimestampMs,
    pub content: MessageContent,
}

/// Single or merged-forward conversation transcript.
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct ForwardedBundle {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    pub item_count: u32,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub items: Vec<ForwardedItem>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expand_ref: Option<ForwardExpandRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native_url: Option<String>,
}

/// Kind of structured shared object (space card, contact card, doc, event, poll, location).
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum SharedObjectKind {
    Space,
    Contact,
    Document,
    CalendarEvent,
    Meeting,
    Poll,
    Location,
    LinkPreview,
    Other,
}

#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct SharedObject {
    pub kind: SharedObjectKind,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub object_id: Option<String>,
}

/// High-level category for unknown or platform-exclusive message payloads.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum UnsupportedCategory {
    System,
    Card,
    AppObject,
    Media,
    Financial,
    Other,
}

/// Structured faithful representation of an unknown or platform-exclusive message type.
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct UnsupportedBlock {
    pub platform_type: String,
    pub category: UnsupportedCategory,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native_url: Option<String>,
}

/// Top-level structural content block (Layer 1 of [`MessageContent`]).
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ContentBlock {
    Paragraph {
        inlines: Vec<InlineNode>,
    },
    Heading {
        level: u8,
        inlines: Vec<InlineNode>,
    },
    List {
        ordered: bool,
        #[serde(default = "default_list_start")]
        start: u32,
        items: Vec<Vec<ContentBlock>>,
    },
    BlockQuote {
        blocks: Vec<ContentBlock>,
    },
    CodeBlock {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        language: Option<String>,
        code: String,
    },
    Divider,
    Attachment {
        attachment: AttachmentRef,
    },
    Card {
        card: SemanticCard,
    },
    ForwardedBundle {
        bundle: ForwardedBundle,
    },
    SharedObject {
        object: SharedObject,
    },
    Footer {
        inlines: Vec<InlineNode>,
    },
    Unsupported {
        unsupported: UnsupportedBlock,
    },
}

fn default_list_start() -> u32 {
    1
}

/// Fidelity level of Layer 1 relative to the original platform message.
#[derive(Clone, PartialEq, Eq, Debug, Default, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ContentFidelity {
    #[default]
    Full,
    Partial {
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        omitted: Vec<String>,
    },
    SummaryOnly,
}

/// Layer 3 provenance metadata and escape hatch to the native IM client.
#[derive(Clone, PartialEq, Eq, Debug, Default, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct ContentProvenance {
    #[serde(default)]
    pub fidelity: ContentFidelity,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native_url: Option<String>,
    /// Metadata-only diagnostic platform type tag; core logic MUST NOT branch on it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub platform_type: Option<String>,
}

/// Three-layer content model shared by all inbound and outbound `channel.v2` messages.
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct MessageContent {
    pub blocks: Vec<ContentBlock>,
    pub plain_fallback: String,
    #[serde(default)]
    pub provenance: ContentProvenance,
}

/// Typed structural validation violations detected on a [`MessageContent`] payload.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum ContentViolation {
    EmptyContent,
    NestingTooDeep { depth: usize, max: usize },
    TooManyBlocks { count: usize, max: usize },
    TooManyAttachments { count: usize, max: usize },
    InvalidHeadingLevel { level: u8 },
    InvalidAttachmentAssetId { asset_id: String },
    UnsupportedMissingPlatformType,
    UnsupportedMissingContext,
}

impl fmt::Display for ContentViolation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyContent => {
                write!(f, "message content has no blocks and empty plain_fallback")
            }
            Self::NestingTooDeep { depth, max } => {
                write!(f, "content nesting depth {depth} exceeds ceiling {max}")
            }
            Self::TooManyBlocks { count, max } => {
                write!(f, "message has {count} blocks, exceeding ceiling {max}")
            }
            Self::TooManyAttachments { count, max } => {
                write!(
                    f,
                    "message has {count} attachments, exceeding ceiling {max}"
                )
            }
            Self::InvalidHeadingLevel { level } => {
                write!(f, "heading level {level} outside valid range 1..=6")
            }
            Self::InvalidAttachmentAssetId { asset_id } => {
                write!(f, "attachment asset_id is invalid: {asset_id:?}")
            }
            Self::UnsupportedMissingPlatformType => {
                write!(f, "unsupported block missing non-empty platform_type")
            }
            Self::UnsupportedMissingContext => {
                write!(
                    f,
                    "unsupported block must provide at least one of title, summary, or native_url"
                )
            }
        }
    }
}

impl MessageContent {
    /// Builds a plain single-paragraph text message with full fidelity.
    pub fn plain(text: impl Into<String>) -> Self {
        let text = text.into();
        let blocks = if text.is_empty() {
            Vec::new()
        } else {
            vec![ContentBlock::Paragraph {
                inlines: vec![InlineNode::text(text.clone())],
            }]
        };
        Self {
            blocks,
            plain_fallback: text,
            provenance: ContentProvenance::default(),
        }
    }

    /// Builds a `MessageContent` from Layer 1 blocks and deterministically synthesizes Layer 2
    /// (`plain_fallback`).
    pub fn from_blocks(blocks: Vec<ContentBlock>, provenance: ContentProvenance) -> Self {
        let plain_fallback = render_plain_fallback(&blocks);
        Self {
            blocks,
            plain_fallback,
            provenance,
        }
    }

    /// Builds a faithful `Unsupported` message with `SummaryOnly` provenance.
    pub fn unsupported(block: UnsupportedBlock) -> Self {
        let provenance = ContentProvenance {
            fidelity: ContentFidelity::SummaryOnly,
            native_url: block.native_url.clone(),
            platform_type: Some(block.platform_type.clone()),
        };
        Self::from_blocks(
            vec![ContentBlock::Unsupported { unsupported: block }],
            provenance,
        )
    }

    /// Collects references to every [`AttachmentRef`] across top-level blocks, quotes, lists,
    /// card bodies, and embedded forwarded items.
    pub fn attachments(&self) -> Vec<&AttachmentRef> {
        let mut out = Vec::new();
        collect_attachments(&self.blocks, 0, &mut out);
        out
    }

    /// True when any inline mention node in Layer 1 explicitly mentions the connected account.
    pub fn mentions_self(&self) -> bool {
        blocks_mention_self(&self.blocks, 0)
    }

    /// Validates platform-agnostic structural invariants across the entire nested AST.
    pub fn validate(&self) -> Result<(), ContentViolation> {
        let mut block_count = 0usize;
        let mut attachment_count = 0usize;
        self.validate_nested(0, &mut block_count, &mut attachment_count)
    }

    fn validate_nested(
        &self,
        depth: usize,
        block_count: &mut usize,
        attachment_count: &mut usize,
    ) -> Result<(), ContentViolation> {
        if depth > MAX_CONTENT_NESTING_DEPTH {
            return Err(ContentViolation::NestingTooDeep {
                depth,
                max: MAX_CONTENT_NESTING_DEPTH,
            });
        }
        if self.blocks.is_empty() && self.plain_fallback.trim().is_empty() {
            return Err(ContentViolation::EmptyContent);
        }
        validate_blocks(&self.blocks, depth, block_count, attachment_count)
    }
}

fn validate_blocks(
    blocks: &[ContentBlock],
    depth: usize,
    block_count: &mut usize,
    attachment_count: &mut usize,
) -> Result<(), ContentViolation> {
    if depth > MAX_CONTENT_NESTING_DEPTH {
        return Err(ContentViolation::NestingTooDeep {
            depth,
            max: MAX_CONTENT_NESTING_DEPTH,
        });
    }
    for block in blocks {
        *block_count += 1;
        if *block_count > MAX_BLOCKS_PER_MESSAGE {
            return Err(ContentViolation::TooManyBlocks {
                count: *block_count,
                max: MAX_BLOCKS_PER_MESSAGE,
            });
        }
        match block {
            ContentBlock::Paragraph { inlines } | ContentBlock::Footer { inlines } => {
                validate_inlines(inlines, depth)?;
            }
            ContentBlock::Heading { level, inlines } => {
                if !(1..=6).contains(level) {
                    return Err(ContentViolation::InvalidHeadingLevel { level: *level });
                }
                validate_inlines(inlines, depth)?;
            }
            ContentBlock::List { items, .. } => {
                for item in items {
                    validate_blocks(item, depth + 1, block_count, attachment_count)?;
                }
            }
            ContentBlock::BlockQuote { blocks } => {
                validate_blocks(blocks, depth + 1, block_count, attachment_count)?;
            }
            ContentBlock::Attachment { attachment } => {
                *attachment_count += 1;
                if *attachment_count > MAX_ATTACHMENTS_PER_MESSAGE {
                    return Err(ContentViolation::TooManyAttachments {
                        count: *attachment_count,
                        max: MAX_ATTACHMENTS_PER_MESSAGE,
                    });
                }
                if !is_valid_opaque_id(attachment.asset_id.as_str()) {
                    return Err(ContentViolation::InvalidAttachmentAssetId {
                        asset_id: attachment.asset_id.as_str().to_owned(),
                    });
                }
            }
            ContentBlock::Card { card } => {
                validate_blocks(&card.body, depth + 1, block_count, attachment_count)?;
                if let Some(footer) = &card.footer {
                    validate_inlines(footer, depth + 1)?;
                }
            }
            ContentBlock::ForwardedBundle { bundle } => {
                for item in &bundle.items {
                    item.content
                        .validate_nested(depth + 1, block_count, attachment_count)?;
                }
            }
            ContentBlock::Unsupported { unsupported } => {
                if unsupported.platform_type.trim().is_empty() {
                    return Err(ContentViolation::UnsupportedMissingPlatformType);
                }
                let has_title = unsupported
                    .title
                    .as_deref()
                    .is_some_and(|s| !s.trim().is_empty());
                let has_summary = unsupported
                    .summary
                    .as_deref()
                    .is_some_and(|s| !s.trim().is_empty());
                let has_url = unsupported
                    .native_url
                    .as_deref()
                    .is_some_and(|s| !s.trim().is_empty());
                if !(has_title || has_summary || has_url) {
                    return Err(ContentViolation::UnsupportedMissingContext);
                }
            }
            ContentBlock::CodeBlock { .. }
            | ContentBlock::Divider
            | ContentBlock::SharedObject { .. } => {}
        }
    }
    Ok(())
}

fn validate_inlines(inlines: &[InlineNode], depth: usize) -> Result<(), ContentViolation> {
    if depth > MAX_CONTENT_NESTING_DEPTH {
        return Err(ContentViolation::NestingTooDeep {
            depth,
            max: MAX_CONTENT_NESTING_DEPTH,
        });
    }
    for node in inlines {
        match node {
            InlineNode::Styled { children, .. }
            | InlineNode::Link {
                label: children, ..
            } => validate_inlines(children, depth + 1)?,
            InlineNode::Text { .. }
            | InlineNode::Mention { .. }
            | InlineNode::Emoji { .. }
            | InlineNode::LineBreak => {}
        }
    }
    Ok(())
}

fn collect_attachments<'a>(
    blocks: &'a [ContentBlock],
    depth: usize,
    out: &mut Vec<&'a AttachmentRef>,
) {
    if depth > MAX_CONTENT_NESTING_DEPTH {
        return;
    }
    for block in blocks {
        match block {
            ContentBlock::Attachment { attachment } => out.push(attachment),
            ContentBlock::List { items, .. } => {
                for item in items {
                    collect_attachments(item, depth + 1, out);
                }
            }
            ContentBlock::BlockQuote { blocks } => collect_attachments(blocks, depth + 1, out),
            ContentBlock::Card { card } => collect_attachments(&card.body, depth + 1, out),
            ContentBlock::ForwardedBundle { bundle } => {
                for item in &bundle.items {
                    collect_attachments(&item.content.blocks, depth + 1, out);
                }
            }
            _ => {}
        }
    }
}

fn blocks_mention_self(blocks: &[ContentBlock], depth: usize) -> bool {
    if depth > MAX_CONTENT_NESTING_DEPTH {
        return false;
    }
    blocks.iter().any(|b| match b {
        ContentBlock::Paragraph { inlines }
        | ContentBlock::Heading { inlines, .. }
        | ContentBlock::Footer { inlines } => inlines_mention_self(inlines, depth),
        ContentBlock::List { items, .. } => items.iter().any(|i| blocks_mention_self(i, depth + 1)),
        ContentBlock::BlockQuote { blocks } => blocks_mention_self(blocks, depth + 1),
        ContentBlock::Card { card } => {
            blocks_mention_self(&card.body, depth + 1)
                || card
                    .footer
                    .as_deref()
                    .is_some_and(|f| inlines_mention_self(f, depth + 1))
        }
        _ => false,
    })
}

fn inlines_mention_self(inlines: &[InlineNode], depth: usize) -> bool {
    if depth > MAX_CONTENT_NESTING_DEPTH {
        return false;
    }
    inlines.iter().any(|n| match n {
        InlineNode::Mention {
            target: MentionTarget::User { is_self: true, .. },
        } => true,
        InlineNode::Styled { children, .. }
        | InlineNode::Link {
            label: children, ..
        } => inlines_mention_self(children, depth + 1),
        _ => false,
    })
}

/// Deterministically synthesizes a clean Layer-2 `plain_fallback` from Layer-1 blocks.
///
/// Bounded by [`MAX_CONTENT_NESTING_DEPTH`] so deeply nested untrusted `BlockQuote`/`List`/`Card`/
/// `Styled`/`Link` trees cannot trigger stack overflow.
pub fn render_plain_fallback(blocks: &[ContentBlock]) -> String {
    render_blocks_plain(blocks, 0)
}

fn render_blocks_plain(blocks: &[ContentBlock], depth: usize) -> String {
    if depth > MAX_CONTENT_NESTING_DEPTH {
        return String::new();
    }
    let mut parts = Vec::new();
    for block in blocks {
        let rendered = render_block_plain(block, depth);
        if !rendered.is_empty() {
            parts.push(rendered);
        }
    }
    parts.join("\n")
}

fn render_block_plain(block: &ContentBlock, depth: usize) -> String {
    if depth > MAX_CONTENT_NESTING_DEPTH {
        return String::new();
    }
    match block {
        ContentBlock::Paragraph { inlines } | ContentBlock::Heading { inlines, .. } => {
            render_inlines_plain(inlines, depth)
        }
        ContentBlock::List {
            ordered,
            start,
            items,
        } => items
            .iter()
            .enumerate()
            .map(|(i, item)| {
                let body = render_blocks_plain(item, depth + 1);
                if *ordered {
                    format!("{}. {body}", start.saturating_add(i as u32))
                } else {
                    format!("- {body}")
                }
            })
            .collect::<Vec<_>>()
            .join("\n"),
        ContentBlock::BlockQuote { blocks } => render_blocks_plain(blocks, depth + 1)
            .lines()
            .map(|line| format!("> {line}"))
            .collect::<Vec<_>>()
            .join("\n"),
        ContentBlock::CodeBlock { language, code } => {
            let lang = language.as_deref().unwrap_or("");
            format!("```{lang}\n{code}\n```")
        }
        ContentBlock::Divider => "---".to_owned(),
        ContentBlock::Attachment { attachment } => {
            let mut label = match (&attachment.name, &attachment.caption) {
                (Some(name), Some(caption)) => {
                    format!("[{}: {name}] {caption}", attachment.kind.code())
                }
                (Some(name), None) => format!("[{}: {name}]", attachment.kind.code()),
                (None, Some(caption)) => format!("[{}] {caption}", attachment.kind.code()),
                (None, None) => format!("[{}]", attachment.kind.code()),
            };
            if let Some(t) = attachment
                .transcript
                .as_deref()
                .filter(|s| !s.trim().is_empty())
            {
                label.push(' ');
                label.push_str(t);
            }
            label
        }
        ContentBlock::Card { card } => render_card_plain(card, depth + 1),
        ContentBlock::ForwardedBundle { bundle } => {
            let mut lines = Vec::new();
            let header = match &bundle.title {
                Some(t) => format!("[forward: {t} ({})]", bundle.item_count),
                None => format!("[forward ({})]", bundle.item_count),
            };
            lines.push(header);
            for item in &bundle.items {
                lines.push(format!(
                    "{}: {}",
                    item.sender.readable_label(),
                    item.content.plain_fallback
                ));
            }
            lines.join("\n")
        }
        ContentBlock::SharedObject { object } => {
            let mut parts = vec![object.title.clone()];
            if let Some(s) = object.summary.as_deref().filter(|s| !s.trim().is_empty()) {
                parts.push(s.to_owned());
            }
            if let Some(u) = object.url.as_deref().filter(|s| !s.trim().is_empty()) {
                parts.push(u.to_owned());
            }
            parts.join(" — ")
        }
        ContentBlock::Footer { inlines } => render_inlines_plain(inlines, depth),
        ContentBlock::Unsupported { unsupported } => {
            let mut parts = Vec::new();
            if let Some(t) = unsupported
                .title
                .as_deref()
                .filter(|s| !s.trim().is_empty())
            {
                parts.push(t.to_owned());
            }
            if let Some(s) = unsupported
                .summary
                .as_deref()
                .filter(|s| !s.trim().is_empty())
            {
                parts.push(s.to_owned());
            }
            if parts.is_empty() {
                if let Some(url) = unsupported
                    .native_url
                    .as_deref()
                    .filter(|s| !s.trim().is_empty())
                {
                    format!("[{}] {url}", unsupported.platform_type)
                } else {
                    format!("[{}]", unsupported.platform_type)
                }
            } else {
                format!("[{}] {}", unsupported.platform_type, parts.join(": "))
            }
        }
    }
}

fn render_card_plain(card: &SemanticCard, depth: usize) -> String {
    if depth > MAX_CONTENT_NESTING_DEPTH {
        return String::new();
    }
    let mut lines = Vec::new();
    if let Some(h) = &card.header {
        if let Some(sub) = h.subtitle.as_deref().filter(|s| !s.trim().is_empty()) {
            lines.push(format!("{} — {sub}", h.title));
        } else {
            lines.push(h.title.clone());
        }
    }
    let body = render_blocks_plain(&card.body, depth + 1);
    if !body.is_empty() {
        lines.push(body);
    }
    for field in &card.fields {
        lines.push(format!("{}: {}", field.label, field.value));
    }
    if let Some(footer) = &card.footer {
        let f = render_inlines_plain(footer, depth + 1);
        if !f.is_empty() {
            lines.push(f);
        }
    }
    lines.join("\n")
}

fn render_inlines_plain(inlines: &[InlineNode], depth: usize) -> String {
    if depth > MAX_CONTENT_NESTING_DEPTH {
        return String::new();
    }
    let mut out = String::new();
    for node in inlines {
        match node {
            InlineNode::Text { text } => out.push_str(text),
            InlineNode::Styled { flags, children } => {
                let inner = render_inlines_plain(children, depth + 1);
                if flags.strike {
                    out.push_str("~~");
                    out.push_str(&inner);
                    out.push_str("~~");
                } else if flags.code {
                    out.push('`');
                    out.push_str(&inner);
                    out.push('`');
                } else {
                    out.push_str(&inner);
                }
            }
            InlineNode::Link { url, label } => {
                let text = render_inlines_plain(label, depth + 1);
                if text.is_empty() || text == *url {
                    out.push_str(url);
                } else {
                    out.push_str(&text);
                    out.push_str(" (");
                    out.push_str(url);
                    out.push(')');
                }
            }
            InlineNode::Mention { target } => match target {
                MentionTarget::User { principal, .. } => {
                    out.push('@');
                    out.push_str(principal.readable_label());
                }
                MentionTarget::All => out.push_str("@all"),
                MentionTarget::Here => out.push_str("@here"),
                MentionTarget::Role { label, .. } => {
                    out.push('@');
                    out.push_str(label);
                }
                MentionTarget::Space { space_id, label } => {
                    out.push('#');
                    out.push_str(label.as_deref().unwrap_or_else(|| space_id.as_str()));
                }
            },
            InlineNode::Emoji { emoji } => out.push_str(&emoji.plain_display()),
            InlineNode::LineBreak => out.push('\n'),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ids::PrincipalRef;

    #[test]
    fn literal_discussion_of_placeholder_words_is_allowed_in_structural_validation() {
        let msg = MessageContent::plain("Why did the old client print [system message]?");
        assert_eq!(msg.validate(), Ok(()));
    }

    #[test]
    fn nested_blocks_enforce_depth_and_total_block_ceiling() {
        let mut block = ContentBlock::Paragraph {
            inlines: vec![InlineNode::text("deep")],
        };
        for _ in 0..=MAX_CONTENT_NESTING_DEPTH {
            block = ContentBlock::BlockQuote {
                blocks: vec![block],
            };
        }
        let too_deep = MessageContent::from_blocks(vec![block], ContentProvenance::default());
        assert!(matches!(
            too_deep.validate(),
            Err(ContentViolation::NestingTooDeep { .. })
        ));

        // Hidden block explosion inside a single card body must be caught recursively.
        let many: Vec<ContentBlock> = (0..=MAX_BLOCKS_PER_MESSAGE)
            .map(|i| ContentBlock::Paragraph {
                inlines: vec![InlineNode::text(format!("line {i}"))],
            })
            .collect();
        let card_msg = MessageContent::from_blocks(
            vec![ContentBlock::Card {
                card: SemanticCard {
                    header: None,
                    body: many,
                    fields: Vec::new(),
                    actions: Vec::new(),
                    footer: None,
                },
            }],
            ContentProvenance::default(),
        );
        assert!(matches!(
            card_msg.validate(),
            Err(ContentViolation::TooManyBlocks { .. })
        ));

        // ForwardedBundle inner items are validated recursively.
        let bad_forward = MessageContent::from_blocks(
            vec![ContentBlock::ForwardedBundle {
                bundle: ForwardedBundle {
                    title: Some("Thread".to_owned()),
                    item_count: 1,
                    items: vec![ForwardedItem {
                        sender: PrincipalRef::human("u_1", "Ada"),
                        created_at: TimestampMs::new(1_796_083_200_000),
                        content: MessageContent {
                            blocks: Vec::new(),
                            plain_fallback: String::new(),
                            provenance: ContentProvenance::default(),
                        },
                    }],
                    expand_ref: None,
                    native_url: None,
                },
            }],
            ContentProvenance::default(),
        );
        assert_eq!(bad_forward.validate(), Err(ContentViolation::EmptyContent));
    }

    #[test]
    fn render_plain_fallback_bounds_recursion_on_deep_blocks_and_inlines() {
        // Construct deeply nested untrusted blocks and inlines far beyond MAX_CONTENT_NESTING_DEPTH
        // to prove rendering terminates cleanly without stack overflow.
        let mut block = ContentBlock::Paragraph {
            inlines: vec![InlineNode::text("unreachable-leaf")],
        };
        for _ in 0..256 {
            block = ContentBlock::BlockQuote {
                blocks: vec![block],
            };
        }
        let rendered_blocks = render_plain_fallback(&[block]);
        assert!(!rendered_blocks.contains("unreachable-leaf"));

        let mut list_block = ContentBlock::Paragraph {
            inlines: vec![InlineNode::text("deep-list-leaf")],
        };
        for _ in 0..256 {
            list_block = ContentBlock::List {
                ordered: false,
                start: 1,
                items: vec![vec![list_block]],
            };
        }
        let rendered_lists = render_plain_fallback(&[list_block]);
        assert!(!rendered_lists.contains("deep-list-leaf"));

        let mut inline = InlineNode::text("deep-inline-leaf");
        for _ in 0..256 {
            inline = InlineNode::Styled {
                flags: TextStyleFlags {
                    bold: true,
                    ..TextStyleFlags::default()
                },
                children: vec![inline],
            };
        }
        let rendered_inlines = render_plain_fallback(&[ContentBlock::Paragraph {
            inlines: vec![inline],
        }]);
        assert!(!rendered_inlines.contains("deep-inline-leaf"));
    }
}
