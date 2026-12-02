//! Optional Axum WebSocket + same-origin HTTP `/v2/media` server adapter for `channel.v2`.
//!
//! Delegates all JSON-RPC 2.0 handshake, concurrent RPC dispatch, and subscription streaming to
//! [`crate::server::serve_frame_connection`] (zero duplicated protocol loop).

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;

use axum::Router;
use axum::body::Bytes;
use axum::extract::ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use futures_util::{SinkExt, StreamExt};
use steve_channel_api::{
    AccountMode, AssetId, ChannelDriver, ChannelError, ChannelErrorCode, MAX_FRAME_BYTES_CEILING,
    MediaDownloadReq, MediaKind, MediaUploadReq, MessageLocator, MessageSourceId,
    PlatformMessageId, PrincipalId, RemoteSpaceId,
};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::server::{DEFAULT_SERVER_HELLO_TIMEOUT, ServerOut, serve_frame_connection};

/// Default bearer token for local test servers.
pub const DEFAULT_TEST_WS_TOKEN: &str = "channel-v2-fake-token-0123456789";

const WS_SERVER_FRAME_CAP: usize = 64;

/// WebSocket + HTTP `/v2/media` server wrapping any [`ChannelDriver`].
pub struct WsChannelServer {
    addr: SocketAddr,
    token: String,
    cancel: CancellationToken,
}

#[derive(Clone)]
struct WsState {
    token: String,
    driver: Arc<dyn ChannelDriver>,
}

impl WsChannelServer {
    /// Builds the `axum::Router` serving `/ws`, `GET /v2/media/{asset_id}`, and `POST /v2/media`.
    pub fn router(token: impl Into<String>, driver: Arc<dyn ChannelDriver>) -> Router {
        let state = WsState {
            token: token.into(),
            driver,
        };
        Router::new()
            .route("/ws", get(ws_upgrade))
            .route("/v2/media/{asset_id}", get(http_media_download))
            .route("/v2/media", post(http_media_upload))
            .with_state(state)
    }

    pub async fn start(
        token: impl Into<String>,
        driver: Arc<dyn ChannelDriver>,
    ) -> std::io::Result<Self> {
        let token = token.into();
        let app = Self::router(token.clone(), driver);
        let listener = tokio::net::TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0))).await?;
        let addr = listener.local_addr()?;
        let cancel = CancellationToken::new();
        let cancel_bg = cancel.clone();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app)
                .with_graceful_shutdown(async move { cancel_bg.cancelled().await })
                .await;
        });
        Ok(Self {
            addr,
            token,
            cancel,
        })
    }

    pub fn ws_url(&self) -> String {
        format!("ws://{}/ws", self.addr)
    }

    pub fn token(&self) -> &str {
        &self.token
    }
}

impl Drop for WsChannelServer {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

fn check_bearer(expected: &str, headers: &HeaderMap) -> bool {
    headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v == format!("Bearer {expected}"))
}

async fn ws_upgrade(
    State(state): State<WsState>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Response {
    if !check_bearer(&state.token, &headers) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    ws.max_message_size(MAX_FRAME_BYTES_CEILING)
        .on_upgrade(move |socket| serve_ws_socket(socket, state.driver))
}

async fn serve_ws_socket(socket: WebSocket, driver: Arc<dyn ChannelDriver>) {
    let (mut sink, mut stream) = socket.split();
    let (out_tx, mut out_rx) = mpsc::channel::<ServerOut>(WS_SERVER_FRAME_CAP);
    let (in_tx, in_rx) = mpsc::channel::<Result<String, (u16, &'static str)>>(WS_SERVER_FRAME_CAP);

    let writer = tokio::spawn(async move {
        while let Some(frame) = out_rx.recv().await {
            match frame {
                ServerOut::Text(text) => {
                    if sink.send(Message::Text(text.into())).await.is_err() {
                        break;
                    }
                }
                ServerOut::Close { code, reason } => {
                    let _ = sink
                        .send(Message::Close(Some(CloseFrame {
                            code,
                            reason: reason.into(),
                        })))
                        .await;
                    break;
                }
            }
        }
        let _ = sink.close().await;
    });

    let reader = tokio::spawn(async move {
        while let Some(Ok(msg)) = stream.next().await {
            match msg {
                Message::Text(t) => {
                    if in_tx.send(Ok(t.to_string())).await.is_err() {
                        break;
                    }
                }
                Message::Binary(_) => {
                    let _ = in_tx.send(Err((1003, "binary frame"))).await;
                    break;
                }
                Message::Close(_) => break,
                _ => {}
            }
        }
    });

    serve_frame_connection(
        in_rx,
        out_tx,
        driver,
        MAX_FRAME_BYTES_CEILING,
        DEFAULT_SERVER_HELLO_TIMEOUT,
    )
    .await;
    reader.abort();
    let _ = writer.await;
}

async fn http_media_download(
    State(state): State<WsState>,
    AxumPath(asset_id): AxumPath<String>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    if !check_bearer(&state.token, &headers) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let max_bytes = headers
        .get("x-max-bytes")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(u64::MAX);
    let locator = MessageLocator {
        space_id: RemoteSpaceId::from(query.get("space_id").cloned().unwrap_or_default()),
        source_id: query.get("source_id").cloned().map(MessageSourceId::from),
        platform_id: query
            .get("platform_id")
            .cloned()
            .map(PlatformMessageId::from),
    };
    match state
        .driver
        .download_media(MediaDownloadReq {
            locator,
            asset_id: AssetId::from(asset_id),
            max_bytes,
        })
        .await
    {
        Ok(payload) => (
            StatusCode::OK,
            [
                ("content-type", payload.mime),
                ("x-content-sha256", payload.sha256_hex),
            ],
            payload.bytes,
        )
            .into_response(),
        Err(err) => (status_of_error(&err), axum::Json(err)).into_response(),
    }
}

async fn http_media_upload(
    State(state): State<WsState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if !check_bearer(&state.token, &headers) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let mime = headers
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("application/octet-stream")
        .to_owned();
    let kind = match headers.get("x-media-kind").and_then(|v| v.to_str().ok()) {
        Some("image") => MediaKind::Image,
        Some("audio") => MediaKind::Audio,
        Some("video") => MediaKind::Video,
        Some("sticker") => MediaKind::Sticker,
        _ => MediaKind::File,
    };
    let sender_id = headers
        .get("x-expected-sender")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();
    let expected_mode = match headers.get("x-expected-mode").and_then(|v| v.to_str().ok()) {
        Some("delegated_user") => AccountMode::DelegatedUser,
        _ => AccountMode::Bot,
    };
    let name = headers
        .get("x-media-name")
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    let req = MediaUploadReq {
        expected_sender: PrincipalId::from(sender_id),
        expected_mode,
        kind,
        name,
        mime,
        bytes: body.to_vec(),
    };
    match state.driver.upload_media(req).await {
        Ok(res) => (StatusCode::OK, axum::Json(res)).into_response(),
        Err(err) => (status_of_error(&err), axum::Json(err)).into_response(),
    }
}

fn status_of_error(err: &ChannelError) -> StatusCode {
    match err.code {
        ChannelErrorCode::AuthExpired | ChannelErrorCode::AuthRevoked => StatusCode::UNAUTHORIZED,
        ChannelErrorCode::PermissionDenied => StatusCode::FORBIDDEN,
        ChannelErrorCode::MessageNotFound | ChannelErrorCode::SpaceNotFound => {
            StatusCode::NOT_FOUND
        }
        ChannelErrorCode::ContentTooLarge => StatusCode::PAYLOAD_TOO_LARGE,
        ChannelErrorCode::RateLimited => StatusCode::TOO_MANY_REQUESTS,
        ChannelErrorCode::CapabilityUnsupported => StatusCode::NOT_IMPLEMENTED,
        ChannelErrorCode::InvalidRequest | ChannelErrorCode::AttachmentInvalid => {
            StatusCode::BAD_REQUEST
        }
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    }
}
