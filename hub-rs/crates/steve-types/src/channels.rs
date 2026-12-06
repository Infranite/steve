//! Group 7 owns events and reasons for spaces, channel messages, personas, channel configuration, connections and digests.
//! Associated ID labels (SpaceId, ChanMessageId, PersonaId, ConnectionId) are all defined centrally in `id.rs`.

use crate::*;
use serde::Serialize;

pub const REASONS: &[ReasonSet] = &[];

/// Structured change category for [`ChannelsEvent::Space`] so settings and configuration views
/// refresh only on lifecycle/configuration mutations while data views consume every space update.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum SpaceEventKind {
    Config,
    Data,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, strum::EnumCount)]
#[serde(tag = "type")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum ChannelsEvent {
    #[serde(rename = "connection")]
    Connection { id: ConnectionId, ws: WorkspaceId },
    #[serde(rename = "space")]
    Space {
        id: SpaceId,
        ws: WorkspaceId,
        kind: SpaceEventKind,
    },
    #[serde(rename = "space_cleanup")]
    SpaceCleanup { id: AccountId, ws: WorkspaceId },
    #[serde(rename = "chan_message")]
    ChanMessage {
        id: ChanMessageId,
        space_id: SpaceId,
        ws: WorkspaceId,
    },
    #[serde(rename = "persona")]
    Persona { id: PersonaId, ws: WorkspaceId },
    #[serde(rename = "digest")]
    Digest { id: String, ws: WorkspaceId },
    #[serde(rename = "channel")]
    Channel { id: ConnectionId, ws: WorkspaceId },
}

impl Scoped for ChannelsEvent {
    fn scope(&self) -> Scope {
        match self {
            Self::Connection { ws, .. } => Scope::Ws(ws.clone()),
            Self::Space { ws, .. } => Scope::Ws(ws.clone()),
            Self::SpaceCleanup { ws, .. } => Scope::Ws(ws.clone()),
            Self::ChanMessage { ws, .. } => Scope::Ws(ws.clone()),
            Self::Persona { ws, .. } => Scope::Ws(ws.clone()),
            Self::Digest { ws, .. } => Scope::Ws(ws.clone()),
            Self::Channel { ws, .. } => Scope::Ws(ws.clone()),
        }
    }
}

impl ChannelsEvent {
    /// The public SSE tag for this domain event.
    pub fn wire_type(&self) -> &'static str {
        match self {
            Self::Connection { .. } => "connection",
            Self::Space { .. } => "space",
            Self::SpaceCleanup { .. } => "space_cleanup",
            Self::ChanMessage { .. } => "chan_message",
            Self::Persona { .. } => "persona",
            Self::Digest { .. } => "digest",
            Self::Channel { .. } => "channel",
        }
    }
}

impl ChannelsEvent {
    pub fn entity_id(&self) -> Option<&str> {
        match self {
            Self::Connection { id, .. } => Some(id.as_str()),
            Self::Space { id, .. } => Some(id.as_str()),
            Self::SpaceCleanup { id, .. } => Some(id.as_str()),
            Self::ChanMessage { id, .. } => Some(id.as_str()),
            Self::Persona { id, .. } => Some(id.as_str()),
            Self::Digest { id, .. } => Some(id.as_str()),
            Self::Channel { id, .. } => Some(id.as_str()),
        }
    }
}
