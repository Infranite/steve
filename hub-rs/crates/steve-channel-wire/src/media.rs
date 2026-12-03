//! Out-of-band media transfer for `channel.v2`:
//! - Local Unix Domain Socket `SMV2` binary side-channel (client & server, timeout-bounded, SHA-256
//!   verified).
//! - Remote same-origin HTTP `/v2/media` (pinned TLS, zero redirects, `Content-Length` pre-check,
//!   streaming byte cap, `X-Content-Sha256` verification, and structured `ChannelError` passthrough).

#[cfg(unix)]
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use serde::de::DeserializeOwned;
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
/// Per-read chunk size for incremental `SMV2` payload reads (64 KiB).
const SMV2_READ_CHUNK_BYTES: usize = 64 * 1024;
/// Ceiling on initial `Vec::with_capacity` derived from an untrusted `SMV2` `size_bytes` header
/// (256 KiB) so a tiny header frame can never trigger a multi-MiB OOM allocation before data arrives.
const SMV2_INITIAL_CAPACITY_CAP: usize = 256 * 1024;
/// Maximum byte size accepted for HTTP JSON control responses (`MediaUploadRes` / `ChannelError`).
pub(crate) const MAX_HTTP_JSON_RESPONSE_BYTES: usize = 64 * 1024;
/// Prefix used for RFC 5987 UTF-8 percent-encoded `x-media-name` HTTP headers.
const RFC5987_UTF8_PREFIX: &str = "UTF-8''";

/// Encodes a filename into an ASCII-safe RFC 5987 `x-media-name` header value (`UTF-8''...`) so
/// non-ASCII (e.g. CJK or emoji) filenames never fail HTTP header serialization.
pub(crate) fn encode_media_name_header(name: &str) -> String {
    let mut out = String::with_capacity(RFC5987_UTF8_PREFIX.len() + name.len());
    out.push_str(RFC5987_UTF8_PREFIX);
    for b in name.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(b as char);
        } else {
            out.push('%');
            let hi = b >> 4;
            let lo = b & 0x0f;
            out.push(hex_upper(hi));
            out.push(hex_upper(lo));
        }
    }
    out
}

const fn hex_upper(nibble: u8) -> char {
    match nibble {
        0..=9 => (b'0' + nibble) as char,
        10..=15 => (b'A' + (nibble - 10)) as char,
        _ => '0',
    }
}

#[cfg(any(test, feature = "ws-server"))]
const fn from_hex_digit(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Decodes an `x-media-name` HTTP header value (accepting either RFC 5987 `UTF-8''<pct>` or plain
/// printable ASCII), rejecting malformed percent escapes, invalid UTF-8, or ASCII control chars.
#[cfg(any(test, feature = "ws-server"))]
pub(crate) fn decode_media_name_header(raw: &str) -> Result<String, ChannelError> {
    let decoded = if raw.len() >= RFC5987_UTF8_PREFIX.len()
        && raw[..RFC5987_UTF8_PREFIX.len()].eq_ignore_ascii_case(RFC5987_UTF8_PREFIX)
    {
        let encoded = &raw[RFC5987_UTF8_PREFIX.len()..];
        let bytes = encoded.as_bytes();
        let mut buf = Vec::with_capacity(bytes.len());
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i] == b'%' {
                if i + 2 >= bytes.len() {
                    return Err(ChannelError::invalid_field(
                        "x-media-name",
                        "invalid_percent_encoding",
                    ));
                }
                let (Some(hi), Some(lo)) =
                    (from_hex_digit(bytes[i + 1]), from_hex_digit(bytes[i + 2]))
                else {
                    return Err(ChannelError::invalid_field(
                        "x-media-name",
                        "invalid_percent_encoding",
                    ));
                };
                buf.push((hi << 4) | lo);
                i += 3;
            } else {
                buf.push(bytes[i]);
                i += 1;
            }
        }
        String::from_utf8(buf)
            .map_err(|_| ChannelError::invalid_field("x-media-name", "invalid_utf8"))?
    } else {
        raw.to_owned()
    };
    if decoded.is_empty()
        || decoded.len() > MAX_MEDIA_HEADER_BYTES
        || decoded.bytes().any(|b| b < 0x20 || b == 0x7f)
    {
        return Err(ChannelError::invalid_field("x-media-name", "invalid_name"));
    }
    Ok(decoded)
}

/// Incrementally reads exactly `declared_size` bytes from `reader` without pre-allocating
/// `declared_size` upfront, enforcing `max_bytes` on both the header and streamed payload.
async fn read_exact_incremental<R: AsyncRead + Unpin>(
    reader: &mut R,
    declared_size: u64,
    max_bytes: u64,
) -> Result<Vec<u8>, ChannelError> {
    if declared_size > max_bytes {
        return Err(ChannelError::limit_exceeded(
            ChannelErrorCode::ContentTooLarge,
            "max_attachment_bytes",
            max_bytes,
            Some(declared_size),
        ));
    }
    let init_cap = usize::try_from(declared_size)
        .unwrap_or(SMV2_INITIAL_CAPACITY_CAP)
        .min(SMV2_INITIAL_CAPACITY_CAP);
    let mut out = Vec::with_capacity(init_cap);
    let mut chunk = vec![0u8; SMV2_READ_CHUNK_BYTES];
    let mut remaining = declared_size;
    while remaining > 0 {
        let want = usize::try_from(remaining)
            .unwrap_or(SMV2_READ_CHUNK_BYTES)
            .min(SMV2_READ_CHUNK_BYTES);
        let n = reader
            .read(&mut chunk[..want])
            .await
            .map_err(|_| connection_closed_error())?;
        if n == 0 {
            return Err(connection_closed_error());
        }
        if (out.len() as u64).saturating_add(n as u64) > max_bytes {
            return Err(ChannelError::limit_exceeded(
                ChannelErrorCode::ContentTooLarge,
                "max_attachment_bytes",
                max_bytes,
                None,
            ));
        }
        out.extend_from_slice(&chunk[..n]);
        remaining -= n as u64;
    }
    Ok(out)
}

/// Reads a bounded HTTP JSON body (streaming chunk-by-chunk up to `max_bytes`).
async fn read_bounded_json<T: DeserializeOwned>(
    mut resp: reqwest::Response,
    max_bytes: usize,
) -> Result<T, ()> {
    if let Some(len) = resp.content_length()
        && len > max_bytes as u64
    {
        return Err(());
    }
    let mut buf = Vec::new();
    while let Some(chunk) = resp.chunk().await.map_err(|_| ())? {
        if buf.len().saturating_add(chunk.len()) > max_bytes {
            return Err(());
        }
        buf.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&buf).map_err(|_| ())
}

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
        builder = builder.header("x-media-name", encode_media_name_header(name));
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
        return read_bounded_json::<MediaUploadRes>(resp, MAX_HTTP_JSON_RESPONSE_BYTES)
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
    if let Ok(err) = read_bounded_json::<ChannelError>(resp, MAX_HTTP_JSON_RESPONSE_BYTES).await {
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
            let bytes = read_exact_incremental(&mut reader, size_bytes, max_bytes).await?;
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
            let bytes = match read_exact_incremental(&mut reader, size_bytes, cap).await {
                Ok(b) => b,
                Err(error) => {
                    let _ = write_media_res(&mut write_half, &MediaStreamResHeader::Err { error })
                        .await;
                    return;
                }
            };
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

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncWriteExt;

    #[test]
    fn media_name_header_roundtrips_non_ascii_and_rejects_bad_escapes() {
        let chinese = "季度财报_2026 (最终版).pdf";
        let encoded = encode_media_name_header(chinese);
        assert!(encoded.is_ascii());
        assert_eq!(decode_media_name_header(&encoded).unwrap(), chinese);
        assert_eq!(
            decode_media_name_header("plain-name.png").unwrap(),
            "plain-name.png"
        );
        assert!(decode_media_name_header("UTF-8''bad%ZZ").is_err());
        assert!(decode_media_name_header("UTF-8''%FF").is_err());
        assert!(decode_media_name_header("has\nnewline").is_err());
        assert!(decode_media_name_header("").is_err());
    }

    #[tokio::test]
    async fn smv2_incremental_read_does_not_preallocate_forged_size_bytes() {
        // Peer advertises a 64 MiB payload (within a 100 MiB max_bytes cap) but closes after 4 bytes.
        // Incremental reading must fail cleanly on EOF without allocating 64 MiB upfront.
        let (mut writer, mut reader) = tokio::io::duplex(256);
        let write_task = tokio::spawn(async move {
            let _ = writer.write_all(b"tiny").await;
            let _ = writer.shutdown().await;
        });
        let err = read_exact_incremental(&mut reader, 64 * 1024 * 1024, 100 * 1024 * 1024)
            .await
            .expect_err("truncated stream must fail");
        assert_eq!(err.code, ChannelErrorCode::UpstreamUnavailable);
        let _ = write_task.await;
    }

    #[tokio::test]
    async fn smv2_incremental_read_rejects_declared_size_over_max_bytes() {
        let (_writer, mut reader) = tokio::io::duplex(64);
        let err = read_exact_incremental(&mut reader, 1025, 1024)
            .await
            .expect_err("declared size over max must fail");
        assert_eq!(err.code, ChannelErrorCode::ContentTooLarge);
    }
}
