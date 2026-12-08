//! Shared contracts for reliable conversation item routing, cycle reopens, and routing observability.

use crate::{ItemId, Millis};
use serde::{Deserialize, Serialize};

/// Maximum number of structured references accepted on a single conversation message.
pub const MAX_THREAD_REFS: usize = 10;

/// Maximum number of typed relations accepted on item creation (matches the `deps` request limit).
pub const MAX_ITEM_RELATIONS: usize = 200;

/// Typed relationship between two items (or a self-cycle reopen origin).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum ItemRelationKind {
    Blocks,
    Relates,
    From,
}

impl ItemRelationKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Blocks => "blocks",
            Self::Relates => "relates",
            Self::From => "from",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "blocks" => Some(Self::Blocks),
            "relates" => Some(Self::Relates),
            "from" => Some(Self::From),
            _ => None,
        }
    }
}

/// Direction of an item relation relative to the inspected item.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum ItemRelationDirection {
    Outgoing,
    Incoming,
}

impl ItemRelationDirection {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Outgoing => "outgoing",
            Self::Incoming => "incoming",
        }
    }
}

/// One stored relationship attached to an item, returned in item detail responses.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct ItemRelation {
    pub item_id: ItemId,
    pub kind: ItemRelationKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub reason: Option<String>,
    pub source: String,
    pub created: Millis,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub prev_cycle: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub new_cycle: Option<i64>,
}

/// Request element for attaching typed relations when creating or mutating an item via API.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct ItemRelationInput {
    pub target: ItemId,
    pub kind: ItemRelationKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub reason: Option<String>,
}

/// Typed relation carried inside an offer card or route card before the item is created or acted on.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct OfferRelation {
    pub item_id: ItemId,
    pub kind: ItemRelationKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub source: Option<String>,
}

/// Structured entity reference carried by a conversation message (`refs` API / `@` item picker).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum ThreadRef {
    Item {
        id: ItemId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(optional))]
        title: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(optional))]
        relation: Option<ItemRelationKind>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(optional))]
        why: Option<String>,
    },
}

impl ThreadRef {
    /// Item identifier for item references.
    pub fn item_id(&self) -> &str {
        match self {
            Self::Item { id, .. } => id.as_str(),
        }
    }
}

/// How the item target of a routed message was obtained.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum ThreadRouteRefSource {
    Structured,
    Model,
    None,
}

impl ThreadRouteRefSource {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Structured => "structured",
            Self::Model => "model",
            Self::None => "none",
        }
    }
}

/// Deterministic delivery mode chosen for a routed message.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum ThreadRouteDelivery {
    Inline,
    ItemSingle,
    ItemMultiOffer,
    SupplementActive,
    SupplementNewCycle,
    CancelledPrompt,
    Status,
    Config,
    Ask,
    Reroute,
}

impl ThreadRouteDelivery {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Inline => "inline",
            Self::ItemSingle => "item_single",
            Self::ItemMultiOffer => "item_multi_offer",
            Self::SupplementActive => "supplement_active",
            Self::SupplementNewCycle => "supplement_new_cycle",
            Self::CancelledPrompt => "cancelled_prompt",
            Self::Status => "status",
            Self::Config => "config",
            Self::Ask => "ask",
            Self::Reroute => "reroute",
        }
    }
}

/// State of an undoable automatic cycle reopen triggered by supplementing a closed item.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum ThreadCycleReopenState {
    Active,
    Undone,
}

/// Metadata attached to a Steve reply when supplementing a closed item opened a new cycle.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct ThreadCycleReopen {
    pub item_id: ItemId,
    pub item_title: String,
    pub prev_cycle: i64,
    pub new_cycle: i64,
    pub prev_outcome: String,
    pub prev_delivery_revision: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub prev_acceptance: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub prev_closed_at: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub prev_closed_reason: Option<String>,
    #[serde(default)]
    pub prev_archived: bool,
    pub summary: String,
    pub truncated: bool,
    pub state: ThreadCycleReopenState,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[cfg_attr(test, ts(as = "Option<Vec<OfferRelation>>", optional))]
    pub extra_relations: Vec<OfferRelation>,
}

/// Resolution state of a cancelled-item routing prompt card ("重新打开，还是新建").
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum ThreadCancelledChoice {
    Open,
    Reopened,
    CreatedNew,
}

/// Metadata attached to a Steve reply when a supplement targets a cancelled item.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct ThreadCancelledRoute {
    pub item_id: ItemId,
    pub item_title: String,
    pub origin_message_id: String,
    pub summary: String,
    pub truncated: bool,
    pub state: ThreadCancelledChoice,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub result_item_id: Option<ItemId>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[cfg_attr(test, ts(as = "Option<Vec<OfferRelation>>", optional))]
    pub extra_relations: Vec<OfferRelation>,
}

/// Concise supplement summary for a reply card while the full message lives on the item timeline.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct ThreadSupplementSummary {
    pub item_id: ItemId,
    pub item_title: String,
    pub summary: String,
    pub truncated: bool,
}

/// Action sent to `POST /api/thread/:id/route-action`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum ThreadRouteAction {
    UndoReopen,
    Reopen,
    CreateNew,
}

/// Typed response returned by `POST /api/thread/:id/route-action`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct ThreadRouteActionResponse {
    pub ok: bool,
    pub item_id: ItemId,
    pub state: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub result_item_id: Option<ItemId>,
}
