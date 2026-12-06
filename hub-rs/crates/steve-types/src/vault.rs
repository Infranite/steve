//! Group 8 owns events and reasons for vault items.
//! Associated ID labels (VaultItemId) are all defined centrally in `id.rs`.

use crate::*;
use serde::Serialize;

reasons! {
    pub enum VaultReason = "vault" {
        ExecutionNodeUnavailable = execution_node_unavailable [Unavailable] (),
        KeyStoreTimedOut = key_store_timed_out [Unavailable] (),
    }
    retired {}
}

pub const REASONS: &[ReasonSet] = &[VaultReason::SET];

#[derive(Clone, Debug, PartialEq, Eq, Serialize, strum::EnumCount)]
#[serde(tag = "type")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum VaultEvent {
    #[serde(rename = "vault")]
    Vault { id: VaultItemId, ws: WorkspaceId },
    #[serde(rename = "vault_config")]
    VaultConfig { id: VaultItemId, ws: WorkspaceId },
}

impl Scoped for VaultEvent {
    fn scope(&self) -> Scope {
        match self {
            Self::Vault { ws, .. } | Self::VaultConfig { ws, .. } => Scope::Ws(ws.clone()),
        }
    }
}

impl VaultEvent {
    /// The public SSE tag for this domain event.
    pub fn wire_type(&self) -> &'static str {
        match self {
            Self::Vault { .. } => "vault",
            Self::VaultConfig { .. } => "vault_config",
        }
    }
}

impl VaultEvent {
    pub fn entity_id(&self) -> Option<&str> {
        match self {
            Self::Vault { id, .. } | Self::VaultConfig { id, .. } => Some(id.as_str()),
        }
    }
}
