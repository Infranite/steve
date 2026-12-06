//! Group 5 owns events and reasons for GitHub and mail notifications; follows the plugin contract when integrations move out.
//! Associated ID labels (MailThreadId, NotificationId) are all defined centrally in `id.rs`.

use crate::*;
use serde::Serialize;

pub const REASONS: &[ReasonSet] = &[];

/// Installation capabilities for features whose routes come from optional extensions.
#[derive(Clone, Copy, Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct OptionalModules {
    pub feishu_registration: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, strum::EnumCount)]
#[serde(tag = "type")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum IntegrationsEvent {
    #[serde(rename = "gh")]
    Gh { id: String, ws: WorkspaceId },
    #[serde(rename = "gh_config")]
    GhConfig { id: String, ws: WorkspaceId },
    #[serde(rename = "mail")]
    Mail { id: MailThreadId, ws: WorkspaceId },
    #[serde(rename = "mail_config")]
    MailConfig { id: ConnectionId, ws: WorkspaceId },
}

impl Scoped for IntegrationsEvent {
    fn scope(&self) -> Scope {
        match self {
            Self::Gh { ws, .. }
            | Self::GhConfig { ws, .. }
            | Self::Mail { ws, .. }
            | Self::MailConfig { ws, .. } => Scope::Ws(ws.clone()),
        }
    }
}

impl IntegrationsEvent {
    /// The public SSE tag for this domain event.
    pub fn wire_type(&self) -> &'static str {
        match self {
            Self::Gh { .. } => "gh",
            Self::GhConfig { .. } => "gh_config",
            Self::Mail { .. } => "mail",
            Self::MailConfig { .. } => "mail_config",
        }
    }
}

impl IntegrationsEvent {
    pub fn entity_id(&self) -> Option<&str> {
        match self {
            Self::Gh { id, .. } | Self::GhConfig { id, .. } => Some(id.as_str()),
            Self::Mail { id, .. } => Some(id.as_str()),
            Self::MailConfig { id, .. } => Some(id.as_str()),
        }
    }
}
