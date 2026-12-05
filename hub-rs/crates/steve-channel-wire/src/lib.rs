//! Wire codec, transports, unified session client/server, and `steve_plugin_*` boundary metrics
//! for `channel.v2`.
//!
//! Supports:
//! - Local managed plugins over Unix Domain Sockets (NDJSON JSON-RPC 2.0 + `SMV2` binary media).
//! - Remote self-hosted gateways over WebSocket (`wss://` with webpki or leaf pin, or literal
//!   loopback `ws://`) + same-origin HTTP `/v2/media` (sharing the same TLS trust configuration).
//! - Generic async byte streams (`tokio::io::DuplexStream`, `UnixStream::pair`) for hermetic
//!   testing and in-process bridges.

pub mod codec;
pub mod endpoint;
pub mod media;
pub mod meters;
pub mod server;
pub mod session;
pub mod transport;
#[cfg(feature = "ws-server")]
pub mod ws_server;

pub use codec::{
    EmptyParams, EmptyRes, GetMessagesRes, HUB_SUPPORTED_FEATURES, HelloOutcome, HelloParams,
    HubFeature, IncomingFrame, InteractionAckParams, MAX_MEDIA_HEADER_BYTES,
    METHOD_CAPABILITIES_CONFIGURE, METHOD_CHANGES_ACK, METHOD_CHANGES_BATCH,
    METHOD_CHANGES_SUBSCRIBE, METHOD_DIRECTORY_DEPARTMENT_MEMBERS,
    METHOD_DIRECTORY_DEPARTMENTS_LIST, METHOD_DIRECTORY_PEOPLE_LOOKUP,
    METHOD_DIRECTORY_PEOPLE_SEARCH, METHOD_DIRECTORY_SELF_CONTEXT, METHOD_HEALTH_GET, METHOD_HELLO,
    METHOD_INTERACTIONS_ACK, METHOD_MESSAGES_DELETE, METHOD_MESSAGES_EDIT,
    METHOD_MESSAGES_EXPAND_FORWARD, METHOD_MESSAGES_GET, METHOD_MESSAGES_HISTORY,
    METHOD_MESSAGES_MARK_READ, METHOD_MESSAGES_SEARCH, METHOD_MESSAGES_SEND, METHOD_METRICS_REPORT,
    METHOD_PEOPLE_LOOKUP, METHOD_PING, METHOD_PROFILE_CALL, METHOD_REACTIONS_MUTATE,
    METHOD_SESSION_DISCONNECT, METHOD_SIGNALS_TYPING, METHOD_SPACES_GET, METHOD_SPACES_LIST,
    METHOD_SPACES_MEMBERS, METHOD_SPACES_OPEN_DIRECT, METHOD_THREADS_HISTORY, METHOD_TURNS_CLOSE,
    METHOD_TURNS_EVENT, METHOD_TURNS_NOTIFY, METHOD_TURNS_OPEN, METHOD_TURNS_PROMPT_APPROVAL,
    METHOD_TURNS_PROMPT_INPUT, METHOD_TURNS_SETTLE_APPROVAL, METHOD_TURNS_SETTLE_INPUT,
    MediaStreamReqHeader, MediaStreamResHeader, PingRes, SpaceGetParams, UNIX_MEDIA_MAGIC,
    WireFrameError,
};
pub use endpoint::{
    EndpointRefusal, MAX_BEARER_TOKEN_BYTES, MIN_BEARER_TOKEN_BYTES, WsEndpoint,
    is_valid_bearer_token,
};
pub use media::{smv2_download_on_stream, smv2_upload_on_stream};
pub use meters::PluginSessionMeters;
#[cfg(unix)]
pub use server::{UnixChannelServer, serve_unix_connection};
pub use server::{connect_duplex_wire, serve_demux_connection, serve_ndjson_connection};
pub use session::{
    HUB_WIRE_VERSION, MediaChannel, WireChannelDriver, WireTiming, validate_directory_self_context,
};
pub use transport::{
    CFG_PLATFORM, CFG_PLUGIN_ID, CFG_REVOKE_HINT, ChannelTransport, FIELD_PIN, FIELD_SOCK,
    FIELD_TOKEN, FIELD_URL, MAX_SOCKET_PATH_BYTES,
};
#[cfg(feature = "ws-server")]
pub use ws_server::{
    DEFAULT_TEST_WS_TOKEN, DEFAULT_WS_MEDIA_MAX_BYTES, MAX_WS_MEDIA_BYTES_CEILING, WsChannelServer,
};
