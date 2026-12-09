//! `channel.v2` platform-agnostic outbound pipeline:
//! - Deterministic Markdown → Layer 1 [`steve_channel_api::ContentBlock`] parser ([`markdown`]);
//! - Capability-driven degradation chain (`Card → RichText → Plain`), orthogonal target planning
//!   (`ThreadTarget × reply_to`), `@requester` placement (for both `Bot` and `DelegatedUser` /
//!   `Mode::Own`), and structured `Footer` attribution ([`degrade`]);
//! - Deterministic long-message chunking governed by [`steve_channel_api::ChannelLimits`] ([`chunk`]);
//! - Unified `ChannelDriver` execution & `chan_messages` v2 persistence ([`sender`]).

pub mod chunk;
pub mod degrade;
pub mod gate;
pub mod markdown;
pub mod sender;

pub use chunk::{ChunkInput, chunk_content, split_text_deterministic};
pub use degrade::{
    DEFAULT_AI_SIGNATURE, MentionPlacement, OutboundAttribution, OutboundBody, OutboundIntent,
    OutboundPlan, RenderTier, card_to_blocks, plan_outbound, plan_target,
    resolve_mention_placement,
};
pub use gate::{
    WriteGateCx, WriteGateDenial, WriteGatePath, WriteGateReason, WriteGateRequirement,
    check_driver_writable, check_driver_writable_detailed, enforce_write_gate,
    enforce_write_gate_detailed, is_space_private_audience,
};
pub use markdown::{parse_inlines, parse_markdown_blocks};
pub use sender::{
    AppendReactionOutcome, EditDelivery, EmojiReactionOutcome, OutboundDelivery, PersistOutboundCx,
    SendIntentError, SentChunk, append_semantic_reaction, edit_intent, react_emoji_or_ack,
    react_semantic, replace_semantic_reaction, send_intent, send_intent_detailed,
};
