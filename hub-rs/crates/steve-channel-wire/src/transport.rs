//! Typed transport handoff contract between plugin process supervision (P-lane S1-3) and
//! `channel.v2` wire sessions (`steve-channel-wire` / `steve-channels`).
//!
//! Process supervision owns spawning, companion daemons, Vault secret injection, and socket
//! readiness; it hands a [`ChannelTransport`] (or the Vault-backed connection fields defined
//! here) to [`crate::WireChannelDriver::connect`] / [`crate::WireChannelDriver::probe_hello`].

use std::collections::BTreeMap;
use std::fmt;
#[cfg(unix)]
use std::path::PathBuf;

use steve_channel_api::ChannelError;
use zeroize::Zeroizing;

use crate::endpoint::{EndpointRefusal, WsEndpoint, is_valid_bearer_token};

/// Vault connection field: Unix Domain Socket path of a local Hub-supervised plugin (`0600`).
pub const FIELD_SOCK: &str = "socket_path";
/// Vault connection field: `wss://` (or literal loopback `ws://`) URL of a remote/WS endpoint.
pub const FIELD_URL: &str = "url";
/// Vault connection field: Bearer token (16..=4096 printable ASCII) for WebSocket endpoints.
pub const FIELD_TOKEN: &str = "token";
/// Vault connection field: optional `sha256:...` TLS leaf pin for `wss://` endpoints.
pub const FIELD_PIN: &str = "pin";

/// Non-secret connection config key: Hub-trusted plugin id bound to `steve_plugin_*` metrics.
pub const CFG_PLUGIN_ID: &str = "plugin_id";
/// Non-secret connection config key: fallback manual revoke command if plugin is unreachable.
pub const CFG_REVOKE_HINT: &str = "revoke_hint";
/// Non-secret connection config key: optional platform id from the store v2 manifest.
pub const CFG_PLATFORM: &str = "platform";

/// Maximum accepted byte length of a Unix socket path in connection fields.
pub const MAX_SOCKET_PATH_BYTES: usize = 256;

/// Validated transport endpoint for dialing a `channel.v2` plugin or remote gateway.
#[derive(Clone)]
pub enum ChannelTransport {
    /// Local Hub-supervised plugin speaking NDJSON JSON-RPC 2.0 + `SMV2` binary media over one
    /// `0600` Unix Domain Socket.
    #[cfg(unix)]
    UnixSocket { path: PathBuf },
    /// Remote self-hosted gateway (or loopback WS fallback) speaking WebSocket JSON-RPC 2.0 +
    /// same-origin HTTP `/v2/media` with Bearer authentication and optional TLS leaf pinning.
    WebSocket {
        endpoint: WsEndpoint,
        token: Zeroizing<String>,
    },
}

impl fmt::Debug for ChannelTransport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            #[cfg(unix)]
            Self::UnixSocket { path } => f
                .debug_struct("ChannelTransport::UnixSocket")
                .field("path", path)
                .finish(),
            Self::WebSocket { endpoint, .. } => f
                .debug_struct("ChannelTransport::WebSocket")
                .field("url", &endpoint.url)
                .field("host", &endpoint.host)
                .field("token", &"<redacted>")
                .finish(),
        }
    }
}

impl ChannelTransport {
    /// Builds a validated Unix Domain Socket transport for a local Hub-supervised plugin.
    #[cfg(unix)]
    pub fn unix(path: impl Into<PathBuf>) -> Result<Self, ChannelError> {
        let path = path.into();
        let Some(raw) = path.to_str() else {
            return Err(ChannelError::invalid_field(
                FIELD_SOCK,
                "socket_path_not_utf8",
            ));
        };
        let trimmed = raw.trim();
        if trimmed.is_empty()
            || trimmed.len() > MAX_SOCKET_PATH_BYTES
            || trimmed.chars().any(char::is_control)
            || !path.is_absolute()
        {
            return Err(ChannelError::invalid_field(
                FIELD_SOCK,
                "socket_path_must_be_absolute",
            ));
        }
        Ok(Self::UnixSocket {
            path: PathBuf::from(trimmed),
        })
    }

    /// Builds a validated WebSocket + HTTP `/v2/media` transport, checking URL shape, host guard,
    /// optional TLS leaf pin, and Bearer token syntax.
    pub fn websocket(url: &str, token: &str, pin: Option<&str>) -> Result<Self, ChannelError> {
        if !is_valid_bearer_token(token) {
            return Err(ChannelError::invalid_field(
                FIELD_TOKEN,
                EndpointRefusal::Token.code(),
            ));
        }
        let endpoint = WsEndpoint::parse(url, pin)
            .map_err(|r| ChannelError::invalid_field(FIELD_URL, r.code()))?;
        endpoint
            .check_host_guard()
            .map_err(|r| ChannelError::invalid_field(FIELD_URL, r.code()))?;
        Ok(Self::WebSocket {
            endpoint,
            token: Zeroizing::new(token.to_owned()),
        })
    }

    /// Parses and validates a [`ChannelTransport`] from Vault-decrypted connection fields.
    ///
    /// Accepts either [`FIELD_SOCK`] (local managed plugin) OR [`FIELD_URL`] + [`FIELD_TOKEN`]
    /// (with optional [`FIELD_PIN`]). Rejects missing or mutually conflicting fields fail-closed.
    pub fn from_connection_fields<S: AsRef<str>>(
        fields: &BTreeMap<String, S>,
    ) -> Result<Self, ChannelError> {
        let sock = fields
            .get(FIELD_SOCK)
            .map(|s| s.as_ref().trim())
            .filter(|s| !s.is_empty());
        let url = fields
            .get(FIELD_URL)
            .map(|s| s.as_ref().trim())
            .filter(|s| !s.is_empty());
        let token = fields
            .get(FIELD_TOKEN)
            .map(|s| s.as_ref().trim())
            .filter(|s| !s.is_empty());
        let pin = fields
            .get(FIELD_PIN)
            .map(|s| s.as_ref().trim())
            .filter(|s| !s.is_empty());

        match (sock, url) {
            (Some(_), Some(_)) => Err(ChannelError::invalid_field(
                "transport",
                "ambiguous_transport_both_socket_and_url",
            )),
            #[cfg(unix)]
            (Some(path), None) => Self::unix(path),
            #[cfg(not(unix))]
            (Some(_), None) => Err(ChannelError::invalid_field(
                FIELD_SOCK,
                "unix_socket_unsupported_on_platform",
            )),
            (None, Some(url)) => {
                let tok = token.ok_or_else(|| {
                    ChannelError::invalid_field(FIELD_TOKEN, EndpointRefusal::Token.code())
                })?;
                Self::websocket(url, tok, pin)
            }
            (None, None) => Err(ChannelError::invalid_field(
                "transport",
                "missing_transport_socket_or_url",
            )),
        }
    }

    /// Bounded label identifying the transport family (safe for logs/metrics).
    pub const fn kind_label(&self) -> &'static str {
        match self {
            #[cfg(unix)]
            Self::UnixSocket { .. } => "unix_socket",
            Self::WebSocket { .. } => "websocket",
        }
    }
}

#[cfg(test)]
mod tests {
    use steve_channel_api::ChannelErrorCode;

    use super::*;

    #[test]
    fn parses_unix_and_websocket_connection_fields_and_rejects_ambiguous() {
        #[cfg(unix)]
        {
            let mut m = BTreeMap::new();
            m.insert(FIELD_SOCK.to_string(), "/tmp/steve-test/run.sock");
            let t = ChannelTransport::from_connection_fields(&m).unwrap();
            assert_eq!(t.kind_label(), "unix_socket");

            // Relative socket paths are rejected fail-closed.
            m.insert(FIELD_SOCK.to_string(), "relative/run.sock");
            assert_eq!(
                ChannelTransport::from_connection_fields(&m)
                    .unwrap_err()
                    .code,
                ChannelErrorCode::InvalidRequest
            );
        }

        let mut ws = BTreeMap::new();
        ws.insert(FIELD_URL.to_string(), "ws://127.0.0.1:18701/ws");
        ws.insert(FIELD_TOKEN.to_string(), "0123456789abcdef0123456789abcdef");
        let t = ChannelTransport::from_connection_fields(&ws).unwrap();
        assert_eq!(t.kind_label(), "websocket");
        // Debug formatting must never leak bearer tokens.
        assert!(!format!("{t:?}").contains("0123456789abcdef"));

        // Ambiguous (both socket_path and url) fails closed.
        ws.insert(FIELD_SOCK.to_string(), "/tmp/steve-test/run.sock");
        assert_eq!(
            ChannelTransport::from_connection_fields(&ws)
                .unwrap_err()
                .code,
            ChannelErrorCode::InvalidRequest
        );

        // Empty fields fail closed.
        let empty: BTreeMap<String, &str> = BTreeMap::new();
        assert_eq!(
            ChannelTransport::from_connection_fields(&empty)
                .unwrap_err()
                .code,
            ChannelErrorCode::InvalidRequest
        );
    }
}
