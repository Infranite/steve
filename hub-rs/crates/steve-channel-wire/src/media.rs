//! Out-of-band media transfer for `channel.v2`:
//! - Local Unix Domain Socket `SMV2` binary side-channel (client & server, timeout-bounded, SHA-256
//!   verified).
//! - Remote same-origin HTTP `/v2/media` (pinned TLS, zero redirects, `Content-Length` pre-check,
//!   streaming byte cap, `X-Content-Sha256` verification, and structured `ChannelError` passthrough).

#[cfg(unix)]
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use sha2::{Digest, Sha256};
use steve_channel_api::{
    CapabilityGapReason, CapabilityKey, ChannelDriver, ChannelError, ChannelErrorCode, ErrorScope,
    MediaDownloadReq, MediaPayload, MediaUploadReq, MediaUploadRes, RetryDirective,
};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};

use crate::codec::{
    MAX_MEDIA_HEADER_BYTES, MediaStreamReqHeader, MediaStreamResHeader, UNIX_MEDIA_MAGIC,
};
use crate::endpoint::WsEndpoint;

/// Fallback upload cap when a plugin omits `ChannelLimits::max_attachment_bytes` (100 MiB).
const DEFAULT_MAX_MEDIA_UPLOAD_BYTES: u64 = 100 * 1024 * 1024;

pub(crate) fn connection_closed_error() -> ChannelError {
    ChannelError::simple(
        ChannelErrorCode::UpstreamUnavailable,
        RetryDirective::Backoff,
        ErrorScope::Connection,
    )
}

pub(crate) fn timeout_error(scope: ErrorScope) -> ChannelError {
    ChannelError::simple(
        ChannelErrorCode::NetworkTimeout,
        RetryDirective::Backoff,
        scope,
    )
}

/// Reads one `\n`-terminated UTF-8 line with a strict hard byte limit so an oversized frame never
/// causes unbounded memory growth.
pub(crate) async fn read_bounded_line<R: AsyncBufReadExt + Unpin>(
    reader: &mut R,
    buf: &mut Vec<u8>,
    max_bytes: usize,
) -> Result<Option<String>, std::io::Error> {
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            return if buf.is_empty() {
                Ok(None)
            } else {
                let text = String::from_utf8(std::mem::take(buf))
                    .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
                Ok(Some(text))
            };
        }
        if let Some(nl) = available.iter().position(|&b| b == b'\n') {
            if buf.len() + nl > max_bytes {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "frame_too_large",
                ));
            }
            buf.extend_from_slice(&available[..nl]);
            reader.consume(nl + 1);
            if buf.last() == Some(&b'\r') {
                buf.pop();
            }
            let text = String::from_utf8(std::mem::take(buf))
                .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
            return Ok(Some(text));
        }
        let len = available.len();
        if buf.len() + len > max_bytes {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "frame_too_large",
            ));
        }
        buf.extend_from_slice(available);
        reader.consume(len);
    }
}

// ---------------------------------------------------------------------------------------------
// Remote same-origin HTTP `/v2/media` client.

pub(crate) async fn http_download_media(
    endpoint: &WsEndpoint,
    token: &str,
    client: &reqwest::Client,
    req: MediaDownloadReq,
) -> Result<MediaPayload, ChannelError> {
    endpoint
        .check_host_guard()
        .map_err(|r| ChannelError::invalid_field("url", r.code()))?;
    let url = endpoint.media_download_url(&req.locator, &req.asset_id)?;
    let resp = client
        .get(url)
        .header("authorization", format!("Bearer {token}"))
        .header("x-max-bytes", req.max_bytes.to_string())
        .send()
        .await
        .map_err(|e| {
            if e.is_timeout() {
                timeout_error(ErrorScope::Operation)
            } else {
                ChannelError::simple(
                    ChannelErrorCode::UpstreamUnavailable,
                    RetryDirective::Backoff,
                    ErrorScope::Operation,
                )
            }
        })?;
    let status = resp.status().as_u16();
    if status != 200 {
        return Err(decode_http_error(resp, status, Some(req.max_bytes)).await);
    }
    if let Some(declared_len) = resp.content_length()
        && declared_len > req.max_bytes
    {
        return Err(ChannelError::limit_exceeded(
            ChannelErrorCode::ContentTooLarge,
            "max_attachment_bytes",
            req.max_bytes,
            Some(declared_len),
        ));
    }
    let mime = resp
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("application/octet-stream")
        .to_owned();
    let expected_sha = resp
        .headers()
        .get("x-content-sha256")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.trim().to_ascii_lowercase());

    let mut bytes = Vec::new();
    let mut resp = resp;
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|_| timeout_error(ErrorScope::Operation))?
    {
        if (bytes.len() as u64).saturating_add(chunk.len() as u64) > req.max_bytes {
            return Err(ChannelError::limit_exceeded(
                ChannelErrorCode::ContentTooLarge,
                "max_attachment_bytes",
                req.max_bytes,
                None,
            ));
        }
        bytes.extend_from_slice(&chunk);
    }
    let sha256_hex = hex::encode(Sha256::digest(&bytes));
    if let Some(expected) = expected_sha
        && expected != sha256_hex
    {
        return Err(ChannelError::simple(
            ChannelErrorCode::AttachmentInvalid,
            RetryDirective::Never,
            ErrorScope::Operation,
        ));
    }
    Ok(MediaPayload {
        bytes,
        mime,
        sha256_hex,
    })
}

pub(crate) async fn http_upload_media(
    endpoint: &WsEndpoint,
    token: &str,
    client: &reqwest::Client,
    req: MediaUploadReq,
) -> Result<MediaUploadRes, ChannelError> {
    endpoint
        .check_host_guard()
        .map_err(|r| ChannelError::invalid_field("url", r.code()))?;
    let url = endpoint.media_upload_url()?;
    let byte_len = req.bytes.len() as u64;
    let mut builder = client
        .post(url)
        .header("authorization", format!("Bearer {token}"))
        .header("content-type", &req.mime)
        .header("x-media-kind", req.kind.code())
        .header("x-expected-sender", req.expected_sender.as_str())
        .header("x-expected-mode", req.expected_mode.as_label());
    if let Some(name) = &req.name {
        builder = builder.header("x-media-name", name);
    }
    let resp = builder.body(req.bytes).send().await.map_err(|e| {
        if e.is_timeout() {
            timeout_error(ErrorScope::Operation)
        } else {
            ChannelError::simple(
                ChannelErrorCode::UpstreamUnavailable,
                RetryDirective::Backoff,
                ErrorScope::Operation,
            )
        }
    })?;
    let status = resp.status().as_u16();
    if resp.status().is_success() {
        return resp
            .json::<MediaUploadRes>()
            .await
            .map_err(|_| ChannelError::invalid_field("media_upload", "decode_failed"));
    }
    Err(decode_http_error(resp, status, Some(byte_len)).await)
}

async fn decode_http_error(
    resp: reqwest::Response,
    status: u16,
    limit_hint: Option<u64>,
) -> ChannelError {
    if let Ok(err) = resp.json::<ChannelError>().await {
        return err;
    }
    match status {
        401 => ChannelError::simple(
            ChannelErrorCode::AuthRevoked,
            RetryDirective::Never,
            ErrorScope::Connection,
        ),
        403 => ChannelError::simple(
            ChannelErrorCode::PermissionDenied,
            RetryDirective::Never,
            ErrorScope::Operation,
        ),
        404 | 410 => ChannelError::simple(
            ChannelErrorCode::MessageNotFound,
            RetryDirective::Never,
            ErrorScope::Operation,
        ),
        413 => ChannelError::limit_exceeded(
            ChannelErrorCode::ContentTooLarge,
            "max_attachment_bytes",
            limit_hint.unwrap_or(0),
            None,
        ),
        429 => ChannelError::rate_limited(None),
        501 => ChannelError::capability_unsupported(
            CapabilityKey::Attachments,
            CapabilityGapReason::PlatformUnsupported,
        ),
        400 => ChannelError::invalid_field("media", "bad_request"),
        _ => ChannelError::simple(
            ChannelErrorCode::UpstreamUnavailable,
            RetryDirective::Backoff,
            ErrorScope::Operation,
        ),
    }
}

// ---------------------------------------------------------------------------------------------
// Unix socket `SMV2` binary media client & server helpers.

#[cfg(unix)]
pub(crate) async fn unix_download_media(
    path: &Path,
    req: MediaDownloadReq,
    timeout: Duration,
) -> Result<MediaPayload, ChannelError> {
    tokio::time::timeout(timeout, async {
        let stream = tokio::net::UnixStream::connect(path)
            .await
            .map_err(|_| connection_closed_error())?;
        smv2_download_on_stream(stream, req).await
    })
    .await
    .map_err(|_| timeout_error(ErrorScope::Operation))?
}

#[cfg(unix)]
pub(crate) async fn unix_upload_media(
    path: &Path,
    req: MediaUploadReq,
    timeout: Duration,
) -> Result<MediaUploadRes, ChannelError> {
    tokio::time::timeout(timeout, async {
        let stream = tokio::net::UnixStream::connect(path)
            .await
            .map_err(|_| connection_closed_error())?;
        smv2_upload_on_stream(stream, req).await
    })
    .await
    .map_err(|_| timeout_error(ErrorScope::Operation))?
}

/// Executes one `SMV2` binary media download request over an already-connected byte stream.
pub async fn smv2_download_on_stream<S>(
    stream: S,
    req: MediaDownloadReq,
) -> Result<MediaPayload, ChannelError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let max_bytes = req.max_bytes;
    let (read_half, mut write_half) = tokio::io::split(stream);
    let header_json = serde_json::to_string(&MediaStreamReqHeader::Download { req })
        .map_err(|_| ChannelError::invalid_field("req", "serialize_failed"))?;
    write_half
        .write_all(UNIX_MEDIA_MAGIC)
        .await
        .map_err(|_| connection_closed_error())?;
    write_half
        .write_all(header_json.as_bytes())
        .await
        .map_err(|_| connection_closed_error())?;
    write_half
        .write_all(b"\n")
        .await
        .map_err(|_| connection_closed_error())?;
    write_half
        .flush()
        .await
        .map_err(|_| connection_closed_error())?;

    let mut reader = BufReader::new(read_half);
    let mut line_buf = Vec::new();
    let line = read_bounded_line(&mut reader, &mut line_buf, MAX_MEDIA_HEADER_BYTES)
        .await
        .map_err(|_| connection_closed_error())?
        .ok_or_else(connection_closed_error)?;
    let res_hdr: MediaStreamResHeader = serde_json::from_str(&line)
        .map_err(|_| ChannelError::invalid_field("media_header", "decode_failed"))?;
    match res_hdr {
        MediaStreamResHeader::Err { error } => Err(error),
        MediaStreamResHeader::DownloadOk {
            mime,
            size_bytes,
            sha256_hex,
        } => {
            if size_bytes > max_bytes {
                return Err(ChannelError::limit_exceeded(
                    ChannelErrorCode::ContentTooLarge,
                    "max_attachment_bytes",
                    max_bytes,
                    Some(size_bytes),
                ));
            }
            let mut bytes = vec![0u8; size_bytes as usize];
            reader
                .read_exact(&mut bytes)
                .await
                .map_err(|_| connection_closed_error())?;
            let actual_sha = hex::encode(Sha256::digest(&bytes));
            if actual_sha != sha256_hex {
                return Err(ChannelError::simple(
                    ChannelErrorCode::AttachmentInvalid,
                    RetryDirective::Never,
                    ErrorScope::Operation,
                ));
            }
            Ok(MediaPayload {
                bytes,
                mime,
                sha256_hex,
            })
        }
        MediaStreamResHeader::UploadOk { .. } => Err(ChannelError::invalid_field(
            "media_header",
            "unexpected_variant",
        )),
    }
}

/// Executes one `SMV2` binary media upload request over an already-connected byte stream.
pub async fn smv2_upload_on_stream<S>(
    stream: S,
    req: MediaUploadReq,
) -> Result<MediaUploadRes, ChannelError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let (read_half, mut write_half) = tokio::io::split(stream);
    let header_json = serde_json::to_string(&MediaStreamReqHeader::Upload {
        expected_sender: req.expected_sender,
        expected_mode: req.expected_mode,
        kind: req.kind,
        name: req.name,
        mime: req.mime,
        size_bytes: req.bytes.len() as u64,
    })
    .map_err(|_| ChannelError::invalid_field("req", "serialize_failed"))?;
    write_half
        .write_all(UNIX_MEDIA_MAGIC)
        .await
        .map_err(|_| connection_closed_error())?;
    write_half
        .write_all(header_json.as_bytes())
        .await
        .map_err(|_| connection_closed_error())?;
    write_half
        .write_all(b"\n")
        .await
        .map_err(|_| connection_closed_error())?;
    if write_half.write_all(&req.bytes).await.is_ok() {
        let _ = write_half.flush().await;
    }

    let mut reader = BufReader::new(read_half);
    let mut line_buf = Vec::new();
    let line = read_bounded_line(&mut reader, &mut line_buf, MAX_MEDIA_HEADER_BYTES)
        .await
        .map_err(|_| connection_closed_error())?
        .ok_or_else(connection_closed_error)?;
    let res_hdr: MediaStreamResHeader = serde_json::from_str(&line)
        .map_err(|_| ChannelError::invalid_field("media_header", "decode_failed"))?;
    match res_hdr {
        MediaStreamResHeader::UploadOk { res } => Ok(res),
        MediaStreamResHeader::Err { error } => Err(error),
        MediaStreamResHeader::DownloadOk { .. } => Err(ChannelError::invalid_field(
            "media_header",
            "unexpected_variant",
        )),
    }
}

/// Server-side `SMV2` binary media handler with full `media_timeout` enforcement.
pub(crate) async fn serve_smv2_media<S>(
    stream: S,
    driver: Arc<dyn ChannelDriver>,
    media_timeout: Duration,
) where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let _ = tokio::time::timeout(media_timeout, serve_smv2_media_inner(stream, driver)).await;
}

async fn serve_smv2_media_inner<S>(stream: S, driver: Arc<dyn ChannelDriver>)
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let (read_half, mut write_half) = tokio::io::split(stream);
    let mut reader = BufReader::new(read_half);
    let mut line_buf = Vec::new();
    let Ok(Some(line)) =
        read_bounded_line(&mut reader, &mut line_buf, MAX_MEDIA_HEADER_BYTES).await
    else {
        return;
    };
    let req_hdr: MediaStreamReqHeader = match serde_json::from_str(&line) {
        Ok(h) => h,
        Err(_) => {
            let _ = write_media_res(
                &mut write_half,
                &MediaStreamResHeader::Err {
                    error: ChannelError::invalid_field("media_header", "decode_failed"),
                },
            )
            .await;
            return;
        }
    };
    match req_hdr {
        MediaStreamReqHeader::Download { req } => match driver.download_media(req).await {
            Ok(payload) => {
                let hdr = MediaStreamResHeader::DownloadOk {
                    mime: payload.mime,
                    size_bytes: payload.bytes.len() as u64,
                    sha256_hex: payload.sha256_hex,
                };
                if write_media_res(&mut write_half, &hdr).await.is_ok() {
                    let _ = write_half.write_all(&payload.bytes).await;
                    let _ = write_half.flush().await;
                }
            }
            Err(error) => {
                let _ =
                    write_media_res(&mut write_half, &MediaStreamResHeader::Err { error }).await;
            }
        },
        MediaStreamReqHeader::Upload {
            expected_sender,
            expected_mode,
            kind,
            name,
            mime,
            size_bytes,
        } => {
            let cap = driver
                .hello()
                .await
                .ok()
                .and_then(|h| h.limits.max_attachment_bytes)
                .unwrap_or(DEFAULT_MAX_MEDIA_UPLOAD_BYTES);
            if size_bytes > cap {
                let _ = write_media_res(
                    &mut write_half,
                    &MediaStreamResHeader::Err {
                        error: ChannelError::limit_exceeded(
                            ChannelErrorCode::ContentTooLarge,
                            "max_attachment_bytes",
                            cap,
                            Some(size_bytes),
                        ),
                    },
                )
                .await;
                return;
            }
            let mut bytes = vec![0u8; size_bytes as usize];
            if reader.read_exact(&mut bytes).await.is_err() {
                return;
            }
            let res = driver
                .upload_media(MediaUploadReq {
                    expected_sender,
                    expected_mode,
                    kind,
                    name,
                    mime,
                    bytes,
                })
                .await;
            let hdr = match res {
                Ok(res) => MediaStreamResHeader::UploadOk { res },
                Err(error) => MediaStreamResHeader::Err { error },
            };
            let _ = write_media_res(&mut write_half, &hdr).await;
        }
    }
}

async fn write_media_res<W: AsyncWrite + Unpin>(
    writer: &mut W,
    hdr: &MediaStreamResHeader,
) -> std::io::Result<()> {
    let text = serde_json::to_string(hdr)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    writer.write_all(text.as_bytes()).await?;
    writer.write_all(b"\n").await?;
    writer.flush().await
}
