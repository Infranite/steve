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
use axum::extract::{DefaultBodyLimit, Path as AxumPath, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use futures_util::{SinkExt, StreamExt};
use sha2::{Digest, Sha256};
use steve_channel_api::{
    AccountMode, AssetId, ChannelDriver, ChannelError, ChannelErrorCode,
    DEFAULT_MAX_ATTACHMENT_BYTES, MAX_FRAME_BYTES_CEILING, MediaDownloadReq, MediaKind,
    MediaUploadReq, MessageLocator, MessageSourceId, PlatformMessageId, PrincipalId, RemoteSpaceId,
    is_valid_opaque_id, is_valid_path_segment_id,
};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::media::decode_media_name_header;
use crate::server::{DEFAULT_SERVER_HELLO_TIMEOUT, ServerOut, serve_frame_connection};

/// Default bearer token for local test servers.
pub const DEFAULT_TEST_WS_TOKEN: &str = "channel-v2-fake-token-0123456789";

/// Default maximum media payload size (upload body & download `x-max-bytes` default/ceiling):
/// 25 MiB, matching `DEFAULT_MAX_ATTACHMENT_BYTES` and overriding Axum's 2 MiB default body limit.
pub const DEFAULT_WS_MEDIA_MAX_BYTES: u64 = DEFAULT_MAX_ATTACHMENT_BYTES;

/// Hard upper bound for configurable WS HTTP `/v2/media` upload/download byte caps (100 MiB).
pub const MAX_WS_MEDIA_BYTES_CEILING: u64 = 100 * 1024 * 1024;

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
    max_media_bytes: u64,
}

impl WsChannelServer {
    /// Builds the `axum::Router` serving `/ws`, `GET /v2/media/{asset_id}`, and `POST /v2/media`
    /// with [`DEFAULT_WS_MEDIA_MAX_BYTES`] as the explicit upload body & download cap.
    pub fn router(token: impl Into<String>, driver: Arc<dyn ChannelDriver>) -> Router {
        Self::router_with_media_limit(token, driver, DEFAULT_WS_MEDIA_MAX_BYTES)
    }

    /// Builds the `axum::Router` with an explicit media byte cap clamped to
    /// `1..=MAX_WS_MEDIA_BYTES_CEILING`.
    pub fn router_with_media_limit(
        token: impl Into<String>,
        driver: Arc<dyn ChannelDriver>,
        max_media_bytes: u64,
    ) -> Router {
        let clamped_max = max_media_bytes.clamp(1, MAX_WS_MEDIA_BYTES_CEILING);
        let body_limit = usize::try_from(clamped_max).unwrap_or(usize::MAX);
        let state = WsState {
            token: token.into(),
            driver,
            max_media_bytes: clamped_max,
        };
        Router::new()
            .route("/ws", get(ws_upgrade))
            .route("/v2/media/{asset_id}", get(http_media_download))
            .route(
                "/v2/media",
                post(http_media_upload).layer(DefaultBodyLimit::max(body_limit)),
            )
            .with_state(state)
    }

    pub async fn start(
        token: impl Into<String>,
        driver: Arc<dyn ChannelDriver>,
    ) -> std::io::Result<Self> {
        Self::start_with_media_limit(token, driver, DEFAULT_WS_MEDIA_MAX_BYTES).await
    }

    pub async fn start_with_media_limit(
        token: impl Into<String>,
        driver: Arc<dyn ChannelDriver>,
        max_media_bytes: u64,
    ) -> std::io::Result<Self> {
        let token = token.into();
        let app = Self::router_with_media_limit(token.clone(), driver, max_media_bytes);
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

/// Constant-time comparison of bearer secrets via fixed-length SHA-256 digests so neither byte
/// prefixes nor token length leak through early-exit timing.
fn ct_eq_secret(expected: &str, actual: &str) -> bool {
    if expected.is_empty() {
        return false;
    }
    let a = Sha256::digest(expected.as_bytes());
    let b = Sha256::digest(actual.as_bytes());
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    std::hint::black_box(diff) == 0
}

fn check_bearer(expected: &str, headers: &HeaderMap) -> bool {
    let Some(raw) = headers.get("authorization").and_then(|v| v.to_str().ok()) else {
        return false;
    };
    let Some(token) = raw.strip_prefix("Bearer ") else {
        return false;
    };
    ct_eq_secret(expected, token)
}

fn bad_request_response(err: ChannelError) -> Response {
    (StatusCode::BAD_REQUEST, axum::Json(err)).into_response()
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
    if !is_valid_path_segment_id(&asset_id) {
        return bad_request_response(ChannelError::invalid_field(
            "asset_id",
            "invalid_path_segment",
        ));
    }
    let max_bytes = match headers.get("x-max-bytes") {
        None => state.max_media_bytes,
        Some(raw) => match raw.to_str().ok().and_then(|v| v.parse::<u64>().ok()) {
            Some(v) if v > 0 => v.min(state.max_media_bytes),
            _ => {
                return bad_request_response(ChannelError::invalid_field(
                    "x-max-bytes",
                    "invalid_u64",
                ));
            }
        },
    };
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
    if (body.len() as u64) > state.max_media_bytes {
        let err = ChannelError::limit_exceeded(
            ChannelErrorCode::ContentTooLarge,
            "max_attachment_bytes",
            state.max_media_bytes,
            Some(body.len() as u64),
        );
        return (StatusCode::PAYLOAD_TOO_LARGE, axum::Json(err)).into_response();
    }
    let mime = match headers.get("content-type") {
        None => "application/octet-stream".to_owned(),
        Some(raw) => match raw.to_str() {
            Ok(s) if !s.trim().is_empty() && !s.bytes().any(|b| b < 0x20 || b == 0x7f) => {
                s.trim().to_owned()
            }
            _ => {
                return bad_request_response(ChannelError::invalid_field(
                    "content-type",
                    "invalid_mime",
                ));
            }
        },
    };
    let kind = match headers.get("x-media-kind").and_then(|v| v.to_str().ok()) {
        Some("image") => MediaKind::Image,
        Some("audio") => MediaKind::Audio,
        Some("video") => MediaKind::Video,
        Some("sticker") => MediaKind::Sticker,
        Some("file") => MediaKind::File,
        _ => {
            return bad_request_response(ChannelError::invalid_field(
                "x-media-kind",
                "invalid_media_kind",
            ));
        }
    };
    let Some(sender_id) = headers
        .get("x-expected-sender")
        .and_then(|v| v.to_str().ok())
        .filter(|s| is_valid_opaque_id(s))
    else {
        return bad_request_response(ChannelError::invalid_field(
            "x-expected-sender",
            "invalid_expected_sender",
        ));
    };
    let expected_mode = match headers.get("x-expected-mode").and_then(|v| v.to_str().ok()) {
        Some("bot") => AccountMode::Bot,
        Some("delegated_user") => AccountMode::DelegatedUser,
        _ => {
            return bad_request_response(ChannelError::invalid_field(
                "x-expected-mode",
                "invalid_expected_mode",
            ));
        }
    };
    let name = match headers.get("x-media-name") {
        None => None,
        Some(raw) => match raw.to_str() {
            Ok(s) => match decode_media_name_header(s) {
                Ok(decoded) => Some(decoded),
                Err(err) => return bad_request_response(err),
            },
            Err(_) => {
                return bad_request_response(ChannelError::invalid_field(
                    "x-media-name",
                    "invalid_header_utf8",
                ));
            }
        },
    };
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media::encode_media_name_header;
    use std::sync::Mutex;
    use steve_channel_api::{
        AckBatchReq, ChannelHello, DeleteMessageReq, DisconnectReq, DisconnectRes, DriverHealth,
        EditMessageReq, EditReceipt, ExpandForwardReq, ForwardedBundle, GetMessagesReq,
        HistoryPage, HistoryReq, InboundBatch, InteractionAck, InteractionId, MarkReadReq,
        MediaPayload, MediaUploadRes, MemberListPage, MemberListReq, MessageCreatedEvent,
        MessageReceipt, OpenDirectSpaceReq, ProfileLookupReq, ProfileLookupRes, ReactionReceipt,
        ReactionReq, SearchReq, SendMessageReq, SpaceListPage, SpaceListReq, SpaceMetadata,
        SubscribeReq, SubscribeRes, ThreadHistoryReq, TimestampMs, TypingReq,
    };

    type RecordedUpload = (MediaKind, AccountMode, String, Option<String>, usize);

    #[derive(Default)]
    struct CaptureDriver {
        last_download_max: Mutex<Option<u64>>,
        last_upload: Mutex<Option<RecordedUpload>>,
    }

    #[async_trait::async_trait]
    impl ChannelDriver for CaptureDriver {
        async fn hello(&self) -> Result<ChannelHello, ChannelError> {
            Err(ChannelError::invalid_field("hello", "noop"))
        }
        async fn ping(&self) -> Result<TimestampMs, ChannelError> {
            Ok(TimestampMs::now_utc())
        }
        async fn health(&self) -> Result<DriverHealth, ChannelError> {
            Err(ChannelError::invalid_field("health", "noop"))
        }
        async fn disconnect(&self, _: DisconnectReq) -> Result<DisconnectRes, ChannelError> {
            Err(ChannelError::invalid_field("disconnect", "noop"))
        }
        async fn subscribe(
            &self,
            _: SubscribeReq,
        ) -> Result<(SubscribeRes, mpsc::Receiver<InboundBatch>), ChannelError> {
            Err(ChannelError::invalid_field("subscribe", "noop"))
        }
        async fn ack(&self, _: AckBatchReq) -> Result<(), ChannelError> {
            Ok(())
        }
        async fn get_space(&self, _: &RemoteSpaceId) -> Result<SpaceMetadata, ChannelError> {
            Err(ChannelError::invalid_field("space", "noop"))
        }
        async fn list_spaces(&self, _: SpaceListReq) -> Result<SpaceListPage, ChannelError> {
            Err(ChannelError::invalid_field("spaces", "noop"))
        }
        async fn list_members(&self, _: MemberListReq) -> Result<MemberListPage, ChannelError> {
            Err(ChannelError::invalid_field("members", "noop"))
        }
        async fn lookup_principals(
            &self,
            _: ProfileLookupReq,
        ) -> Result<ProfileLookupRes, ChannelError> {
            Err(ChannelError::invalid_field("people", "noop"))
        }
        async fn open_direct_space(
            &self,
            _: OpenDirectSpaceReq,
        ) -> Result<SpaceMetadata, ChannelError> {
            Err(ChannelError::invalid_field("dm", "noop"))
        }
        async fn directory_self_context(
            &self,
        ) -> Result<steve_channel_api::DirectorySelfContext, ChannelError> {
            Err(ChannelError::invalid_field("dir", "noop"))
        }
        async fn directory_lookup_people(
            &self,
            _: steve_channel_api::DirectoryLookupReq,
        ) -> Result<steve_channel_api::DirectoryLookupRes, ChannelError> {
            Err(ChannelError::invalid_field("dir", "noop"))
        }
        async fn directory_list_departments(
            &self,
            _: steve_channel_api::DepartmentListReq,
        ) -> Result<steve_channel_api::DepartmentListPage, ChannelError> {
            Err(ChannelError::invalid_field("dir", "noop"))
        }
        async fn directory_list_department_members(
            &self,
            _: steve_channel_api::DepartmentMembersReq,
        ) -> Result<steve_channel_api::OrgPersonPage, ChannelError> {
            Err(ChannelError::invalid_field("dir", "noop"))
        }
        async fn directory_search_people(
            &self,
            _: steve_channel_api::DirectorySearchReq,
        ) -> Result<steve_channel_api::OrgPersonPage, ChannelError> {
            Err(ChannelError::invalid_field("dir", "noop"))
        }
        async fn get_messages(
            &self,
            _: GetMessagesReq,
        ) -> Result<Vec<Option<MessageCreatedEvent>>, ChannelError> {
            Err(ChannelError::invalid_field("get", "noop"))
        }
        async fn list_history(&self, _: HistoryReq) -> Result<HistoryPage, ChannelError> {
            Err(ChannelError::invalid_field("history", "noop"))
        }
        async fn list_thread_messages(
            &self,
            _: ThreadHistoryReq,
        ) -> Result<HistoryPage, ChannelError> {
            Err(ChannelError::invalid_field("thread", "noop"))
        }
        async fn expand_forward(
            &self,
            _: ExpandForwardReq,
        ) -> Result<ForwardedBundle, ChannelError> {
            Err(ChannelError::invalid_field("forward", "noop"))
        }
        async fn search_messages(&self, _: SearchReq) -> Result<HistoryPage, ChannelError> {
            Err(ChannelError::invalid_field("search", "noop"))
        }
        async fn send_message(&self, _: SendMessageReq) -> Result<MessageReceipt, ChannelError> {
            Err(ChannelError::invalid_field("send", "noop"))
        }
        async fn edit_message(&self, _: EditMessageReq) -> Result<EditReceipt, ChannelError> {
            Err(ChannelError::invalid_field("edit", "noop"))
        }
        async fn delete_message(&self, _: DeleteMessageReq) -> Result<(), ChannelError> {
            Err(ChannelError::invalid_field("delete", "noop"))
        }
        async fn mutate_reaction(
            &self,
            _: ReactionReq,
        ) -> Result<Option<ReactionReceipt>, ChannelError> {
            Err(ChannelError::invalid_field("reaction", "noop"))
        }
        async fn mark_read(&self, _: MarkReadReq) -> Result<(), ChannelError> {
            Err(ChannelError::invalid_field("read", "noop"))
        }
        async fn send_typing(&self, _: TypingReq) -> Result<(), ChannelError> {
            Err(ChannelError::invalid_field("typing", "noop"))
        }
        async fn ack_interaction(
            &self,
            _: &InteractionId,
            _: InteractionAck,
        ) -> Result<(), ChannelError> {
            Err(ChannelError::invalid_field("ack", "noop"))
        }
        async fn download_media(
            &self,
            req: MediaDownloadReq,
        ) -> Result<MediaPayload, ChannelError> {
            *self.last_download_max.lock().unwrap() = Some(req.max_bytes);
            let bytes = b"hello-media".to_vec();
            let sha = hex::encode(Sha256::digest(&bytes));
            Ok(MediaPayload {
                bytes,
                mime: "application/octet-stream".to_owned(),
                sha256_hex: sha,
            })
        }
        async fn upload_media(&self, req: MediaUploadReq) -> Result<MediaUploadRes, ChannelError> {
            let len = req.bytes.len();
            *self.last_upload.lock().unwrap() = Some((
                req.kind,
                req.expected_mode,
                req.expected_sender.as_str().to_owned(),
                req.name,
                len,
            ));
            Ok(MediaUploadRes {
                asset_id: AssetId::from("asset_ok"),
                sha256_hex: hex::encode(Sha256::digest(&req.bytes)),
                size_bytes: len as u64,
            })
        }
    }

    #[test]
    fn bearer_check_uses_constant_time_compare() {
        let mut h = HeaderMap::new();
        assert!(!check_bearer("secret", &h));
        h.insert("authorization", "Bearer wrong".parse().unwrap());
        assert!(!check_bearer("secret", &h));
        h.insert("authorization", "Bearer secret".parse().unwrap());
        assert!(check_bearer("secret", &h));
        assert!(!check_bearer("", &h));
    }

    #[tokio::test]
    async fn ws_server_enforces_media_validation_limits_and_rfc5987_names() {
        let drv = Arc::new(CaptureDriver::default());
        let srv = WsChannelServer::start(DEFAULT_TEST_WS_TOKEN, drv.clone())
            .await
            .expect("start ws server");
        let base = srv.ws_url().replace("ws://", "http://").replace("/ws", "");
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let auth = format!("Bearer {}", srv.token());

        // 1. Download without x-max-bytes caps at DEFAULT_WS_MEDIA_MAX_BYTES (never u64::MAX).
        let res = client
            .get(format!("{base}/v2/media/img_1?space_id=sp_1"))
            .header("authorization", &auth)
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(
            *drv.last_download_max.lock().unwrap(),
            Some(DEFAULT_WS_MEDIA_MAX_BYTES)
        );

        // 2. Download with invalid x-max-bytes returns 400 InvalidRequest.
        let bad_max = client
            .get(format!("{base}/v2/media/img_1?space_id=sp_1"))
            .header("authorization", &auth)
            .header("x-max-bytes", "not-a-number")
            .send()
            .await
            .unwrap();
        assert_eq!(bad_max.status(), StatusCode::BAD_REQUEST);

        // 3. Upload missing/invalid headers returns 400 InvalidRequest.
        let bad_upload = client
            .post(format!("{base}/v2/media"))
            .header("authorization", &auth)
            .header("x-media-kind", "bogus")
            .header("x-expected-sender", "u_1")
            .header("x-expected-mode", "bot")
            .body(b"abc".to_vec())
            .send()
            .await
            .unwrap();
        assert_eq!(bad_upload.status(), StatusCode::BAD_REQUEST);

        let missing_mode = client
            .post(format!("{base}/v2/media"))
            .header("authorization", &auth)
            .header("x-media-kind", "file")
            .header("x-expected-sender", "u_1")
            .body(b"abc".to_vec())
            .send()
            .await
            .unwrap();
        assert_eq!(missing_mode.status(), StatusCode::BAD_REQUEST);

        // 4. Upload > 2 MiB (overrides Axum's 2 MiB default) with Chinese RFC 5987 filename works.
        let payload = vec![0x5Au8; 3 * 1024 * 1024];
        let name = "汇报材料_2026.pdf";
        let ok_upload = client
            .post(format!("{base}/v2/media"))
            .header("authorization", &auth)
            .header("content-type", "application/pdf")
            .header("x-media-kind", "file")
            .header("x-expected-sender", "u_1")
            .header("x-expected-mode", "delegated_user")
            .header("x-media-name", encode_media_name_header(name))
            .body(payload)
            .send()
            .await
            .unwrap();
        assert_eq!(ok_upload.status(), StatusCode::OK);
        let captured = drv.last_upload.lock().unwrap().clone().unwrap();
        assert_eq!(captured.0, MediaKind::File);
        assert_eq!(captured.1, AccountMode::DelegatedUser);
        assert_eq!(captured.2, "u_1");
        assert_eq!(captured.3.as_deref(), Some(name));
        assert_eq!(captured.4, 3 * 1024 * 1024);
    }
}
