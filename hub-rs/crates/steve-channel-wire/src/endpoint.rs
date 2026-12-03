//! Remote WebSocket endpoint validation, TLS trust/pinning, bearer token validation, outbound
//! host guard, and same-origin HTTP `/v2/media` URL construction (`protocol.rs` §1.2, §7.2).

use std::net::IpAddr;
use std::time::Duration;

use steve_channel_api::{
    AssetId, ChannelError, ChannelErrorCode, ErrorScope, MessageLocator, RetryDirective,
    is_valid_path_segment_id,
};
use steve_node_wire::tls::{self, Trust};

/// Minimum bearer token length in bytes (`protocol.rs` §1.2).
pub const MIN_BEARER_TOKEN_BYTES: usize = 16;

/// Maximum bearer token length in bytes (`protocol.rs` §1.2).
pub const MAX_BEARER_TOKEN_BYTES: usize = 4096;

/// Environment variable forbidding real-network outbound dials in isolated test environments.
const FORBID_REAL_HOSTS_ENV: &str = "STEVE_FORBID_REAL_HOSTS";

/// Validated remote WebSocket gateway endpoint.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct WsEndpoint {
    pub url: String,
    pub host: String,
    pub trust: Trust,
}

/// Typed validation failure when parsing a remote gateway URL, TLS pin, or bearer token.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum EndpointRefusal {
    Scheme,
    Shape,
    Query,
    PlainNotLoopback,
    Pin,
    Token,
    HostForbidden,
}

impl EndpointRefusal {
    pub const fn code(&self) -> &'static str {
        match self {
            Self::Scheme => "invalid_scheme",
            Self::Shape => "invalid_url_shape",
            Self::Query => "query_forbidden",
            Self::PlainNotLoopback => "plain_not_loopback",
            Self::Pin => "invalid_tls_pin",
            Self::Token => "invalid_bearer_token",
            Self::HostForbidden => "host_forbidden",
        }
    }
}

/// Validates a bearer token (16–4096 bytes of printable ASCII without whitespace).
pub fn is_valid_bearer_token(token: &str) -> bool {
    (MIN_BEARER_TOKEN_BYTES..=MAX_BEARER_TOKEN_BYTES).contains(&token.len())
        && token.bytes().all(|b| (0x21..=0x7e).contains(&b))
}

impl WsEndpoint {
    /// Parses and validates a remote gateway URL (`wss://` or literal loopback `ws://`) and
    /// optional `sha256:<64 hex>` leaf certificate pin.
    pub fn parse(url: &str, pin: Option<&str>) -> Result<Self, EndpointRefusal> {
        let url = url.trim();
        let plain = url.starts_with("ws://");
        if !plain && !url.starts_with("wss://") {
            return Err(EndpointRefusal::Scheme);
        }
        let host = tls::host_of(url).map_err(|_| EndpointRefusal::Shape)?;
        if url.contains('?') {
            return Err(EndpointRefusal::Query);
        }
        let pin = pin.map(str::trim).filter(|p| !p.is_empty());
        let trust = if plain {
            if !host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback()) {
                return Err(EndpointRefusal::PlainNotLoopback);
            }
            Trust::LoopbackPlaintext
        } else {
            match pin {
                Some(p) => tls::parse_pins(p).map_err(|_| EndpointRefusal::Pin)?,
                None => Trust::WebPki,
            }
        };
        Ok(Self {
            url: url.to_owned(),
            host,
            trust,
        })
    }

    /// Enforces `STEVE_FORBID_REAL_HOSTS=1` before any outbound dial or media request.
    pub fn check_host_guard(&self) -> Result<(), EndpointRefusal> {
        let forbid = std::env::var(FORBID_REAL_HOSTS_ENV)
            .ok()
            .is_some_and(|v| matches!(v.trim(), "1" | "true" | "TRUE" | "yes"));
        if !forbid || is_loopback_or_test_host(&self.host) {
            Ok(())
        } else {
            Err(EndpointRefusal::HostForbidden)
        }
    }

    /// Builds a `reqwest::Client` with redirects disabled and the endpoint's exact TLS trust
    /// configuration (including explicit leaf certificate pins via `use_preconfigured_tls`).
    pub fn build_http_client(&self, timeout: Duration) -> Result<reqwest::Client, ChannelError> {
        let mut builder = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(timeout);
        let tls_cfg = tls::client_config(&self.trust).map_err(|_| {
            ChannelError::simple(
                ChannelErrorCode::UpstreamUnavailable,
                RetryDirective::Backoff,
                ErrorScope::Connection,
            )
        })?;
        if let Some(cfg) = tls_cfg {
            builder = builder.use_preconfigured_tls((*cfg).clone());
        }
        builder.build().map_err(|_| {
            ChannelError::simple(
                ChannelErrorCode::InternalError,
                RetryDirective::Never,
                ErrorScope::Connection,
            )
        })
    }

    /// Same-origin HTTP(S) base derived strictly from the WebSocket URL (`wss` -> `https`,
    /// `ws` -> `http`).
    pub fn media_origin(&self) -> String {
        let (scheme, rest) = match self.url.split_once("://") {
            Some(("ws", r)) => ("http", r),
            Some((_, r)) => ("https", r),
            None => ("https", self.url.as_str()),
        };
        let authority = rest.split('/').next().unwrap_or(rest);
        format!("{scheme}://{authority}")
    }

    /// Builds `<origin>/v2/media/<escaped asset_id>?space_id=...&source_id=...&platform_id=...`.
    pub fn media_download_url(
        &self,
        locator: &MessageLocator,
        asset_id: &AssetId,
    ) -> Result<url::Url, ChannelError> {
        if !is_valid_path_segment_id(asset_id.as_str()) {
            return Err(ChannelError::invalid_field(
                "asset_id",
                "invalid_path_segment",
            ));
        }
        let mut u = url::Url::parse(&self.media_origin())
            .map_err(|_| ChannelError::invalid_field("url", "media_origin"))?;
        u.path_segments_mut()
            .map_err(|_| ChannelError::invalid_field("url", "media_path"))?
            .push("v2")
            .push("media")
            .push(asset_id.as_str());
        {
            let mut q = u.query_pairs_mut();
            q.append_pair("space_id", locator.space_id.as_str());
            if let Some(src) = &locator.source_id {
                q.append_pair("source_id", src.as_str());
            }
            if let Some(plat) = &locator.platform_id {
                q.append_pair("platform_id", plat.as_str());
            }
        }
        Ok(u)
    }

    /// Builds `<origin>/v2/media`.
    pub fn media_upload_url(&self) -> Result<url::Url, ChannelError> {
        let mut u = url::Url::parse(&self.media_origin())
            .map_err(|_| ChannelError::invalid_field("url", "media_origin"))?;
        u.path_segments_mut()
            .map_err(|_| ChannelError::invalid_field("url", "media_path"))?
            .push("v2")
            .push("media");
        Ok(u)
    }
}

fn is_loopback_or_test_host(host: &str) -> bool {
    let trimmed = host.trim_matches(['[', ']']);
    if trimmed.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback()) {
        return true;
    }
    let low = trimmed.to_ascii_lowercase();
    low == "localhost"
        || low.ends_with(".localhost")
        || low.ends_with(".invalid")
        || low.ends_with(".test")
        || low.ends_with(".example")
        || low == "example.com"
}

#[cfg(test)]
mod tests {
    use super::*;
    use steve_channel_api::RemoteSpaceId;

    #[test]
    fn media_download_url_rejects_dot_segments_and_separators() {
        let ep = WsEndpoint::parse("ws://127.0.0.1:9000/ws", None).expect("loopback ws");
        let loc = MessageLocator {
            space_id: RemoteSpaceId::new("sp_1"),
            source_id: None,
            platform_id: None,
        };
        let ok_url = ep
            .media_download_url(&loc, &AssetId::new("a.c.sp_1.key123"))
            .expect("valid asset id");
        assert_eq!(ok_url.path(), "/v2/media/a.c.sp_1.key123");

        for bad in [
            ".", "..", "../admin", "a/b", "a\\b", "a?x=1", "a#frag", "a%2fb",
        ] {
            let err = ep
                .media_download_url(&loc, &AssetId::new(bad))
                .expect_err("must reject invalid asset_id path segment");
            assert_eq!(err.code, ChannelErrorCode::InvalidRequest, "for {bad:?}");
        }
    }
}
