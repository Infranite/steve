//! Group 8 owns events and reasons for knowledge sources and documents.
//! Associated ID labels (KbSourceId, KbDocId) are all defined centrally in `id.rs`.

use crate::*;
use serde::{Deserialize, Serialize};

/// Disclosure level of a fact. `Never` content never leaves the database: not in search results,
/// MCP answers or prompts. The other three travel with their level so the channel module can check
/// what an outgoing message reveals.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Level {
    /// 公开: can be quoted.
    Public,
    /// 可转述结论: state conclusions only.
    Conclusion,
    /// 仅用于推理: use for reasoning, never mention.
    Reasoning,
    /// 不可使用.
    Never,
}

impl Level {
    pub const ALL: [Level; 4] = [
        Level::Public,
        Level::Conclusion,
        Level::Reasoning,
        Level::Never,
    ];

    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|l| l.code() == s)
    }

    /// For rows: an unreadable code is treated as `never`, so it is withheld rather than leaked.
    pub fn from_db(s: &str) -> Self {
        Self::parse(s).unwrap_or(Self::Never)
    }

    pub fn code(self) -> &'static str {
        match self {
            Self::Public => "public",
            Self::Conclusion => "conclusion",
            Self::Reasoning => "reasoning",
            Self::Never => "never",
        }
    }
}

pub const REASONS: &[ReasonSet] = &[];

#[derive(Clone, Debug, PartialEq, Eq, Serialize, strum::EnumCount)]
#[serde(tag = "type")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum KnowledgeEvent {
    #[serde(rename = "kb")]
    Kb { id: String, ws: WorkspaceId },
}

impl Scoped for KnowledgeEvent {
    fn scope(&self) -> Scope {
        match self {
            Self::Kb { ws, .. } => Scope::Ws(ws.clone()),
        }
    }
}

impl KnowledgeEvent {
    /// The public SSE tag for this domain event.
    pub fn wire_type(&self) -> &'static str {
        match self {
            Self::Kb { .. } => "kb",
        }
    }
}

impl KnowledgeEvent {
    pub fn entity_id(&self) -> Option<&str> {
        match self {
            Self::Kb { id, .. } => Some(id.as_str()),
        }
    }
}
