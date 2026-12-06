//! The external channel (`ext_ws`): a messaging system or connector bridged by a separate
//! `channel.v2` plugin or remote gateway spoken to via [`steve_channel_wire::WireChannelDriver`].
//!
//! Two transports share the exact same `channel.v2` contract:
//! - Local Hub-supervised plugins over a `0600` Unix Domain Socket (NDJSON JSON-RPC 2.0 + `SMV2`
//!   binary media side-channel), connected in-process by `steve-hub::plugins`.
//! - Remote self-hosted gateways over WebSocket (`wss://` with webpki or leaf certificate pin, or
//!   literal loopback `ws://`) + same-origin HTTP `/v2/media`, connected via credential form.
//!
//! A connection is explicitly self (`ext_ws`, `Mode::Own` / `AccountMode::DelegatedUser`) or bot
//! (`ext_ws.bot`, `Mode::Bot` / `AccountMode::Bot`). Only self registers [`ActAsUser`]; bot uses
//! [`ChannelAdapter`]. Both share [`ExtWsHook`] (`v2_session`), media, history, profiles, and
//! non-IM coexisting profiles (`calendar.v1`, `workspace_ops.v1`).

mod feed;
mod provider;
pub mod wire;

pub(crate) use feed::lift_connection_refusals_if_ready;
pub use feed::{CURSOR, ExtWsHook};
pub use provider::{
    CHANNEL_MESSAGING, ExtWs, ME, PIN, PLATFORM, PLUGIN_ID, REALM, REVOKE_HINT, SOCK,
    SUPPORTS_REVOKE, TOKEN, TRANSPORT_CONFIG_KEYS, URL,
};
pub(crate) use provider::{WRITE_POLICY, WRITE_POLICY_AT, write_policy_name};
pub use steve_channel_wire::WireTiming as Timing;

use crate::channel::ChannelFeatures;
use crate::ext::{ChannelDecl, MessageIds, Mode, Receive, StartMethod};

/// `connections.adapter`.
pub const ADAPTER: &str = "ext_ws";
/// Explicit bot identity, never an act-as-user connection.
pub const BOT_ADAPTER: &str = "ext_ws.bot";
/// The handle system of the people its messages come from (`<realm>:id:<value>`).
pub const SYSTEM: &str = "ext_ws";
/// The system's label.
pub const SYSTEM_LABEL: &str = "其他聊天工具";

/// You, through a `channel.v2` plugin or gateway (`AccountMode::DelegatedUser`).
pub fn decl() -> ChannelDecl {
    ChannelDecl::new(ADAPTER)
        .handle_system(SYSTEM)
        .mode(Mode::Own)
        .features(ChannelFeatures {
            as_user: true,
            thread_reply: true,
            recall: true,
            reactions: true,
            ..ChannelFeatures::default()
        })
        .receive(Receive::LongConnection, Some("msg.receive"))
        .message_ids(MessageIds::None)
        .created_precision_ms(1000)
        .start(StartMethod::Form)
}

/// A bot through the same `channel.v2` contract (`AccountMode::Bot`); selected explicitly at
/// connect time.
pub fn bot_decl() -> ChannelDecl {
    ChannelDecl::new(BOT_ADAPTER)
        .handle_system(SYSTEM)
        .mode(Mode::Bot)
        .features(ChannelFeatures {
            thread_reply: true,
            ..ChannelFeatures::default()
        })
        .receive(Receive::LongConnection, Some("msg.receive"))
        .message_ids(MessageIds::None)
        .created_precision_ms(1000)
        .start(StartMethod::Form)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use crate::ext::ChannelSide;

    use super::*;

    #[test]
    fn the_side_passes_its_check() {
        let ext = Arc::new(ExtWs::new());
        let side = ChannelSide::new(decl(), ext.clone())
            .act_as_user(ext.clone())
            .media(ext.clone())
            .connector(ext.clone())
            .history(ext.clone())
            .profiles(ext);
        assert_eq!(side.check(), Ok(()));
        let bot = Arc::new(ExtWs::bot());
        assert_eq!(
            ChannelSide::new(bot_decl(), bot.clone())
                .adapter(bot.clone())
                .media(bot.clone())
                .connector(bot.clone())
                .history(bot.clone())
                .profiles(bot)
                .check(),
            Ok(())
        );
    }
}
