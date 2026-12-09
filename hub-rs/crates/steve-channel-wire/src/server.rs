//! Unified server-side `channel.v2` connection handler shared by NDJSON streams, Unix Domain
//! Sockets (`SMV2` demux + NDJSON), and the optional Axum WebSocket server.
//!
//! Dispatches post-`hello` RPC methods concurrently via `tokio::spawn` gated by
//! `Semaphore(max_inflight_requests)` so slow reads (`list_history`) never head-of-line block
//! deadline-sensitive calls (`interactions.ack`, `ping`).

#[cfg(unix)]
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use steve_channel_api::{
    ChannelDriver, ChannelError, ChannelErrorCode, ErrorScope, EventId, GapScope, InboundBatch,
    InboundEnvelope, InboundEvent, MAX_FRAME_BYTES_CEILING, MAX_INFLIGHT_REQUESTS_CEILING,
    RemoteSpaceId, RetryDirective, StreamGapEvent, StreamGapReason, SubscribeReq, SyncCursor,
    TimestampMs,
};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader, ReadBuf};
use tokio::sync::{Semaphore, mpsc};
use tokio_util::sync::CancellationToken;

use crate::codec::{
    self, IncomingFrame, METHOD_CHANGES_BATCH, METHOD_CHANGES_SUBSCRIBE, METHOD_HELLO,
    METHOD_SESSION_DISCONNECT, UNIX_MEDIA_MAGIC,
};
use crate::media::{read_bounded_line, serve_smv2_media};
use crate::session::{MediaChannel, WireChannelDriver, WireTiming};

/// Default server outbound frame channel capacity.
const SERVER_OUTBOUND_CAP: usize = 64;
/// Default in-memory duplex buffer size (256 KiB).
const DUPLEX_BUFFER_BYTES: usize = 256 * 1024;
/// Default server-side `hello` timeout when serving connections.
pub const DEFAULT_SERVER_HELLO_TIMEOUT: Duration = Duration::from_secs(10);
/// Default server-side `SMV2` media transfer timeout.
pub const DEFAULT_SERVER_MEDIA_TIMEOUT: Duration = Duration::from_secs(120);
/// Backoff after a transient `UnixListener::accept` error (e.g., `EMFILE`/`ECONNABORTED`) so the
/// accept loop never exits permanently on recoverable OS conditions.
#[cfg(unix)]
const UNIX_ACCEPT_ERROR_BACKOFF: Duration = Duration::from_millis(50);
/// Restrictive socket permissions required by `channel.v2` (`0600` owner-only).
#[cfg(unix)]
const UNIX_SOCKET_MODE: u32 = 0o600;
/// Default time precision attached to server-synthesized `StreamGap` notices (1 s).
const SYNTHETIC_GAP_PRECISION_MS: u32 = 1_000;

/// Outgoing server frame delivered to the concrete transport writer (NDJSON or WS).
pub(crate) enum ServerOut {
    Text(String),
    Close { code: u16, reason: &'static str },
}

/// Shared concurrent server state machine driven by any frame source/sink.
pub(crate) async fn serve_frame_connection(
    mut in_rx: mpsc::Receiver<Result<String, (u16, &'static str)>>,
    out_tx: mpsc::Sender<ServerOut>,
    driver: Arc<dyn ChannelDriver>,
    max_frame_bytes: usize,
    hello_timeout: Duration,
) {
    let mut said_hello = false;
    let mut sub_cancel: Option<CancellationToken> = None;
    let mut inflight = Arc::new(Semaphore::new(MAX_INFLIGHT_REQUESTS_CEILING));
    let hello_deadline = tokio::time::sleep(hello_timeout);
    tokio::pin!(hello_deadline);

    loop {
        let next = tokio::select! {
            item = in_rx.recv() => item,
            _ = &mut hello_deadline, if !said_hello => {
                let _ = out_tx.send(ServerOut::Close { code: 1008, reason: "hello timeout" }).await;
                break;
            }
        };
        let Some(frame_res) = next else { break };
        let line = match frame_res {
            Ok(l) => l,
            Err((code, reason)) => {
                let _ = out_tx.send(ServerOut::Close { code, reason }).await;
                break;
            }
        };
        let frame = match codec::parse_incoming_frame(&line, max_frame_bytes) {
            Ok(f) => f,
            Err(_) => {
                let _ = out_tx
                    .send(ServerOut::Close {
                        code: 1003,
                        reason: "malformed json-rpc",
                    })
                    .await;
                break;
            }
        };
        let IncomingFrame::Request { id, method, params } = frame else {
            continue;
        };

        if !said_hello {
            if method != METHOD_HELLO {
                let err = ChannelError::simple(
                    ChannelErrorCode::NotReady,
                    RetryDirective::Never,
                    ErrorScope::Connection,
                );
                let _ = out_tx
                    .send(ServerOut::Text(codec::encode_err_response(id, &err)))
                    .await;
                let _ = out_tx
                    .send(ServerOut::Close {
                        code: 1008,
                        reason: "hello first",
                    })
                    .await;
                break;
            }
            match codec::handle_hello(driver.as_ref(), params.as_deref()).await {
                Ok(hello) => {
                    said_hello = true;
                    let lim = hello.limits.clamped_to_ceiling();
                    inflight = Arc::new(Semaphore::new(lim.max_inflight_requests));
                    let reply = match codec::encode_ok_response(id, &hello, max_frame_bytes) {
                        Ok(f) => f,
                        Err(e) => codec::encode_err_response(id, &e),
                    };
                    if out_tx.send(ServerOut::Text(reply)).await.is_err() {
                        break;
                    }
                }
                Err(err) => {
                    let _ = out_tx
                        .send(ServerOut::Text(codec::encode_err_response(id, &err)))
                        .await;
                    let _ = out_tx
                        .send(ServerOut::Close {
                            code: 1008,
                            reason: "hello rejected",
                        })
                        .await;
                    break;
                }
            }
            continue;
        }

        if method == METHOD_CHANGES_SUBSCRIBE {
            match codec::decode_params::<SubscribeReq>(params.as_deref()) {
                Ok(req) => match driver.subscribe(req).await {
                    Ok((sub_res, mut rx)) => {
                        if let Some(prev) = sub_cancel.take() {
                            prev.cancel();
                        }
                        let reply = match codec::encode_ok_response(id, &sub_res, max_frame_bytes) {
                            Ok(f) => f,
                            Err(e) => codec::encode_err_response(id, &e),
                        };
                        if out_tx.send(ServerOut::Text(reply)).await.is_err() {
                            break;
                        }
                        let cancel = CancellationToken::new();
                        sub_cancel = Some(cancel.clone());
                        let out_sub = out_tx.clone();
                        tokio::spawn(async move {
                            while let Some(batch) = tokio::select! {
                                _ = cancel.cancelled() => None,
                                b = rx.recv() => b,
                            } {
                                let frames = encode_changes_batch_frames(batch, max_frame_bytes);
                                let mut closed = false;
                                for out_frame in frames {
                                    let is_close = matches!(out_frame, ServerOut::Close { .. });
                                    if out_sub.send(out_frame).await.is_err() || is_close {
                                        closed = true;
                                        break;
                                    }
                                }
                                if closed {
                                    break;
                                }
                            }
                        });
                    }
                    Err(e) => {
                        if out_tx
                            .send(ServerOut::Text(codec::encode_err_response(id, &e)))
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                },
                Err(e) => {
                    if out_tx
                        .send(ServerOut::Text(codec::encode_err_response(id, &e)))
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
            }
            continue;
        }

        if method == METHOD_SESSION_DISCONNECT {
            let reply = codec::dispatch_rpc_method(
                driver.as_ref(),
                id,
                &method,
                params.as_deref(),
                max_frame_bytes,
            )
            .await;
            let _ = out_tx.send(ServerOut::Text(reply)).await;
            let _ = out_tx
                .send(ServerOut::Close {
                    code: 1000,
                    reason: "disconnected",
                })
                .await;
            break;
        }

        // Concurrent bounded RPC dispatch (prevents head-of-line blocking between slow history reads
        // and deadline-bounded interaction acks or pings).
        let Ok(permit) = inflight.clone().acquire_owned().await else {
            break;
        };
        let drv = driver.clone();
        let out_rpc = out_tx.clone();
        tokio::spawn(async move {
            let _permit = permit;
            let reply = codec::dispatch_rpc_method(
                drv.as_ref(),
                id,
                &method,
                params.as_deref(),
                max_frame_bytes,
            )
            .await;
            let _ = out_rpc.send(ServerOut::Text(reply)).await;
        });
    }

    if let Some(prev) = sub_cancel {
        prev.cancel();
    }
}

/// Serves one `channel.v2` NDJSON JSON-RPC 2.0 connection over any `AsyncRead + AsyncWrite`.
pub async fn serve_ndjson_connection<S>(
    io: S,
    driver: Arc<dyn ChannelDriver>,
    max_frame_bytes: usize,
    hello_timeout: Duration,
) where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (read_half, mut write_half) = tokio::io::split(io);
    let (out_tx, mut out_rx) = mpsc::channel::<ServerOut>(SERVER_OUTBOUND_CAP);
    let (in_tx, in_rx) = mpsc::channel::<Result<String, (u16, &'static str)>>(SERVER_OUTBOUND_CAP);

    let writer = tokio::spawn(async move {
        while let Some(frame) = out_rx.recv().await {
            match frame {
                ServerOut::Text(line) => {
                    if write_half.write_all(line.as_bytes()).await.is_err()
                        || write_half.write_all(b"\n").await.is_err()
                        || write_half.flush().await.is_err()
                    {
                        break;
                    }
                }
                ServerOut::Close { code, reason } => {
                    tracing::debug!(code, reason, "channel.v2 ndjson server closing");
                    break;
                }
            }
        }
        let _ = write_half.shutdown().await;
    });

    let reader = tokio::spawn(async move {
        let mut r = BufReader::new(read_half);
        let mut buf = Vec::new();
        loop {
            buf.clear();
            match read_bounded_line(&mut r, &mut buf, max_frame_bytes + 1).await {
                Ok(Some(line)) => {
                    if in_tx.send(Ok(line)).await.is_err() {
                        break;
                    }
                }
                Ok(None) => break,
                Err(_) => {
                    let _ = in_tx.send(Err((1009, "frame too large"))).await;
                    break;
                }
            }
        }
    });

    serve_frame_connection(in_rx, out_tx, driver, max_frame_bytes, hello_timeout).await;
    reader.abort();
    let _ = writer.await;
}

/// Serves one bidirectional byte stream, demultiplexing `SMV2` binary media requests from NDJSON
/// JSON-RPC 2.0 control sessions based on the leading 4-byte magic prefix.
pub async fn serve_demux_connection<S>(
    mut stream: S,
    driver: Arc<dyn ChannelDriver>,
    max_frame_bytes: usize,
    hello_timeout: Duration,
) where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let mut prefix = Vec::with_capacity(UNIX_MEDIA_MAGIC.len());
    let deadline = tokio::time::Instant::now() + hello_timeout;
    while prefix.len() < UNIX_MEDIA_MAGIC.len() {
        let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
        if rem.is_zero() {
            return;
        }
        let mut byte = [0u8; 1];
        match tokio::time::timeout(rem, stream.read(&mut byte)).await {
            Ok(Ok(1)) => {
                prefix.push(byte[0]);
                if prefix[0] != UNIX_MEDIA_MAGIC[0] {
                    break;
                }
            }
            _ => return,
        }
    }
    if prefix.as_slice() == UNIX_MEDIA_MAGIC {
        serve_smv2_media(stream, driver, DEFAULT_SERVER_MEDIA_TIMEOUT).await;
    } else {
        let prefixed = PrefixedStream {
            prefix,
            pos: 0,
            inner: stream,
        };
        serve_ndjson_connection(prefixed, driver, max_frame_bytes, hello_timeout).await;
    }
}

/// Serves one accepted Unix Domain Socket connection, demultiplexing `SMV2` binary media requests
/// from NDJSON JSON-RPC 2.0 control sessions on the same socket.
#[cfg(unix)]
pub async fn serve_unix_connection(
    stream: tokio::net::UnixStream,
    driver: Arc<dyn ChannelDriver>,
    max_frame_bytes: usize,
    hello_timeout: Duration,
) {
    serve_demux_connection(stream, driver, max_frame_bytes, hello_timeout).await;
}

/// Connects a [`WireChannelDriver`] to `driver` across an in-memory `tokio::io::DuplexStream`
/// speaking full NDJSON JSON-RPC 2.0 (100% hermetic without OS sockets).
pub async fn connect_duplex_wire(
    driver: Arc<dyn ChannelDriver>,
    timing: WireTiming,
) -> Result<WireChannelDriver, ChannelError> {
    let (client_io, server_io) = tokio::io::duplex(DUPLEX_BUFFER_BYTES);
    let server_driver = driver.clone();
    tokio::spawn(async move {
        serve_ndjson_connection(
            server_io,
            server_driver,
            MAX_FRAME_BYTES_CEILING,
            DEFAULT_SERVER_HELLO_TIMEOUT,
        )
        .await;
    });
    WireChannelDriver::connect_ndjson_stream(client_io, MediaChannel::InProcess(driver), timing)
        .await
}

/// Encodes a `changes.batch` notification within `max_frame_bytes`.
///
/// Never drops a batch silently:
/// 1. Multi-event batches exceeding `max_frame_bytes` are recursively bisected; non-final splits
///    carry `seq = batch.seq.saturating_sub(1)` and an intermediate/empty cursor so the receiver
///    neither advances the durable cursor nor acknowledges `batch.seq` until the final chunk lands.
/// 2. Single oversized events are replaced with a bounded `StreamGap(BufferOverflow)` notice so the
///    Hub backfills the affected range via history.
/// 3. If even the gap frame cannot fit (e.g. oversized cursor or tiny cap), the server closes the
///    transport with `1009` instead of dropping data.
fn encode_changes_batch_frames(batch: InboundBatch, max_frame_bytes: usize) -> Vec<ServerOut> {
    let mut out = Vec::new();
    encode_changes_batch_into(batch, max_frame_bytes, &mut out);
    out
}

fn encode_changes_batch_into(
    batch: InboundBatch,
    max_frame_bytes: usize,
    out: &mut Vec<ServerOut>,
) {
    if let Ok(note) = codec::encode_notification(METHOD_CHANGES_BATCH, &batch, max_frame_bytes) {
        out.push(ServerOut::Text(note));
        return;
    }

    if batch.events.len() > 1 {
        let mut left_events = batch.events;
        let mid = left_events.len() / 2;
        let right_events = left_events.split_off(mid);
        let left_cursor = left_events
            .last()
            .and_then(|e| e.cursor.clone())
            .unwrap_or_else(|| SyncCursor::from(""));
        let left = InboundBatch {
            subscription: batch.subscription.clone(),
            seq: batch.seq.saturating_sub(1),
            cursor: left_cursor,
            events: left_events,
        };
        let right = InboundBatch {
            subscription: batch.subscription,
            seq: batch.seq,
            cursor: batch.cursor,
            events: right_events,
        };
        encode_changes_batch_into(left, max_frame_bytes, out);
        if out.iter().any(|f| matches!(f, ServerOut::Close { .. })) {
            return;
        }
        encode_changes_batch_into(right, max_frame_bytes, out);
        return;
    }

    let now = TimestampMs::now_utc();
    let (affected_spaces, from_ms, to_ms) = match batch.events.first() {
        Some(env) => {
            let scope =
                envelope_space_id(&env.payload).map_or(GapScope::All, |space| GapScope::List {
                    spaces: vec![space],
                });
            let from = env.occurred_at;
            let to = TimestampMs::new(env.received_at.as_i64().max(env.occurred_at.as_i64()));
            (scope, from, to)
        }
        None => (GapScope::All, now, now),
    };
    let gap_env = InboundEnvelope {
        event_id: EventId::from(format!("gap:oversized:{}", batch.seq)),
        cursor: None,
        occurred_at: now,
        time_precision_ms: SYNTHETIC_GAP_PRECISION_MS,
        received_at: now,
        payload: InboundEvent::StreamGap(StreamGapEvent {
            reason: StreamGapReason::BufferOverflow,
            affected_spaces,
            from_ms,
            to_ms,
        }),
    };
    let gap_batch = InboundBatch {
        subscription: batch.subscription,
        seq: batch.seq,
        cursor: batch.cursor,
        events: vec![gap_env],
    };
    match codec::encode_notification(METHOD_CHANGES_BATCH, &gap_batch, max_frame_bytes) {
        Ok(note) => {
            tracing::warn!(
                seq = gap_batch.seq,
                max_frame_bytes,
                "changes.batch single event exceeded max_frame_bytes; emitting StreamGap(BufferOverflow)"
            );
            out.push(ServerOut::Text(note));
        }
        Err(_) => {
            tracing::warn!(
                seq = gap_batch.seq,
                max_frame_bytes,
                "changes.batch gap fallback exceeded max_frame_bytes; closing stream"
            );
            out.push(ServerOut::Close {
                code: 1009,
                reason: "changes.batch exceeds max_frame_bytes",
            });
        }
    }
}

fn envelope_space_id(payload: &InboundEvent) -> Option<RemoteSpaceId> {
    match payload {
        InboundEvent::MessageCreated(e) => Some(e.locator.space_id.clone()),
        InboundEvent::MessageEdited(e) => Some(e.target.space_id.clone()),
        InboundEvent::MessageContentUpdated(e) => Some(e.target.space_id.clone()),
        InboundEvent::MessageDeleted(e) => Some(e.target.space_id.clone()),
        InboundEvent::ReactionChanged(e) => Some(e.target.space_id.clone()),
        InboundEvent::ReadUpdated(e) => Some(e.space_id.clone()),
        InboundEvent::PinChanged(e) => Some(e.target.space_id.clone()),
        InboundEvent::SpaceUpdated(e) => Some(e.space_id.clone()),
        InboundEvent::MembershipChanged(e) => Some(e.space_id.clone()),
        InboundEvent::ThreadUpdated(e) => Some(e.space_id.clone()),
        InboundEvent::SystemNotice(e) => Some(e.space_id.clone()),
        InboundEvent::InteractionTriggered(e) => Some(e.space_id.clone()),
        InboundEvent::CommandInvoked(e) => Some(e.space_id.clone()),
        InboundEvent::Typing(e) => Some(e.space_id.clone()),
        InboundEvent::StreamGap(_)
        | InboundEvent::AuthStateChanged(_)
        | InboundEvent::CapabilitiesChanged(_) => None,
    }
}

/// Reusable Unix Domain Socket server speaking `channel.v2` NDJSON + `SMV2` binary media on a
/// caller-owned socket path (used by Rust plugins and wire conformance tests).
#[cfg(unix)]
pub struct UnixChannelServer {
    socket_path: PathBuf,
    socket_id: Option<(u64, u64)>,
    cancel: CancellationToken,
}

#[cfg(unix)]
impl UnixChannelServer {
    pub fn bind(
        socket_path: impl Into<PathBuf>,
        driver: Arc<dyn ChannelDriver>,
    ) -> std::io::Result<Self> {
        use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};

        let socket_path = socket_path.into();
        match std::fs::symlink_metadata(&socket_path) {
            Ok(meta) => {
                if !meta.file_type().is_socket() {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::AlreadyExists,
                        "refusing to overwrite non-socket path",
                    ));
                }
                match std::os::unix::net::UnixStream::connect(&socket_path) {
                    Ok(_) => {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::AddrInUse,
                            "unix socket already has an active listener",
                        ));
                    }
                    Err(err)
                        if matches!(
                            err.kind(),
                            std::io::ErrorKind::ConnectionRefused | std::io::ErrorKind::NotFound
                        ) =>
                    {
                        if let Err(rm_err) = std::fs::remove_file(&socket_path)
                            && rm_err.kind() != std::io::ErrorKind::NotFound
                        {
                            return Err(rm_err);
                        }
                    }
                    Err(err) => return Err(err),
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(err),
        }

        let listener = tokio::net::UnixListener::bind(&socket_path)?;
        if let Err(err) = std::fs::set_permissions(
            &socket_path,
            std::fs::Permissions::from_mode(UNIX_SOCKET_MODE),
        ) {
            let _ = std::fs::remove_file(&socket_path);
            return Err(err);
        }
        let socket_id = std::fs::symlink_metadata(&socket_path)
            .ok()
            .map(|m| (m.dev(), m.ino()));

        let cancel = CancellationToken::new();
        let cancel_bg = cancel.clone();
        tokio::spawn(async move {
            loop {
                let accepted = tokio::select! {
                    _ = cancel_bg.cancelled() => break,
                    r = listener.accept() => r,
                };
                match accepted {
                    Ok((stream, _)) => {
                        let drv = driver.clone();
                        tokio::spawn(async move {
                            serve_unix_connection(
                                stream,
                                drv,
                                MAX_FRAME_BYTES_CEILING,
                                DEFAULT_SERVER_HELLO_TIMEOUT,
                            )
                            .await;
                        });
                    }
                    Err(err) => {
                        tracing::warn!(
                            error = %err,
                            backoff_ms = UNIX_ACCEPT_ERROR_BACKOFF.as_millis(),
                            "unix channel server accept error; backing off"
                        );
                        tokio::select! {
                            _ = cancel_bg.cancelled() => break,
                            _ = tokio::time::sleep(UNIX_ACCEPT_ERROR_BACKOFF) => {}
                        }
                    }
                }
            }
        });
        Ok(Self {
            socket_path,
            socket_id,
            cancel,
        })
    }

    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }
}

#[cfg(unix)]
impl Drop for UnixChannelServer {
    fn drop(&mut self) {
        use std::os::unix::fs::{FileTypeExt, MetadataExt};

        self.cancel.cancel();
        if let Some(expected_id) = self.socket_id
            && let Ok(meta) = std::fs::symlink_metadata(&self.socket_path)
            && meta.file_type().is_socket()
            && (meta.dev(), meta.ino()) == expected_id
        {
            let _ = std::fs::remove_file(&self.socket_path);
        }
    }
}

struct PrefixedStream<S> {
    prefix: Vec<u8>,
    pos: usize,
    inner: S,
}

impl<S: AsyncRead + Unpin> AsyncRead for PrefixedStream<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        if self.pos < self.prefix.len() {
            let remaining = &self.prefix[self.pos..];
            let take = remaining.len().min(buf.remaining());
            buf.put_slice(&remaining[..take]);
            self.pos += take;
            return Poll::Ready(Ok(()));
        }
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for PrefixedStream<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use steve_channel_api::{
        ActorOrigin, MessageContent, MessageCreatedEvent, MessageLocator, PrincipalRef,
        SubscriptionId,
    };

    fn make_msg_envelope(id: &str, text: &str, cursor: Option<&str>) -> InboundEnvelope {
        let now = TimestampMs::now_utc();
        InboundEnvelope {
            event_id: EventId::from(id),
            cursor: cursor.map(SyncCursor::from),
            occurred_at: now,
            time_precision_ms: 1_000,
            received_at: now,
            payload: InboundEvent::MessageCreated(MessageCreatedEvent {
                locator: MessageLocator {
                    space_id: RemoteSpaceId::from("sp_1"),
                    source_id: None,
                    platform_id: None,
                },
                thread_id: None,
                root_locator: None,
                reply_to: None,
                sender: PrincipalRef::human("u_1", "User One"),
                actor_origin: ActorOrigin::Peer,
                content: MessageContent::plain(text),
                created_at: now,
                edited_at: None,
                mentions_self: false,
                is_backfill: false,
                reactions: Vec::new(),
                deleted: None,
            }),
        }
    }

    #[test]
    fn oversized_multi_event_batch_is_split_without_dropping_events() {
        let batch = InboundBatch {
            subscription: SubscriptionId::from("sub_1"),
            seq: 10,
            cursor: SyncCursor::from("cur_final"),
            events: vec![
                make_msg_envelope("e1", &"a".repeat(600), Some("cur_1")),
                make_msg_envelope("e2", &"b".repeat(600), Some("cur_2")),
            ],
        };
        let frames = encode_changes_batch_frames(batch, 1_400);
        assert_eq!(frames.len(), 2, "must split 2-event oversized batch into 2");
        let parsed: Vec<InboundBatch> = frames
            .into_iter()
            .map(|f| match f {
                ServerOut::Text(t) => match codec::parse_incoming_frame(&t, 1_400).unwrap() {
                    IncomingFrame::Notification { params, .. } => {
                        serde_json::from_str(params.unwrap().get()).unwrap()
                    }
                    other => panic!("unexpected frame: {other:?}"),
                },
                ServerOut::Close { .. } => panic!("unexpected close"),
            })
            .collect();
        assert_eq!(parsed[0].seq, 9, "non-final split must not ack final seq");
        assert_eq!(parsed[0].cursor.as_str(), "cur_1");
        assert_eq!(parsed[0].events.len(), 1);
        assert_eq!(parsed[1].seq, 10, "final split carries original seq");
        assert_eq!(parsed[1].cursor.as_str(), "cur_final");
        assert_eq!(parsed[1].events.len(), 1);
    }

    #[test]
    fn oversized_single_event_emits_stream_gap_or_closes() {
        let single = InboundBatch {
            subscription: SubscriptionId::from("sub_1"),
            seq: 5,
            cursor: SyncCursor::from("cur_5"),
            events: vec![make_msg_envelope("e_big", &"x".repeat(2_000), None)],
        };
        let frames = encode_changes_batch_frames(single.clone(), 1_200);
        assert_eq!(frames.len(), 1);
        match &frames[0] {
            ServerOut::Text(t) => match codec::parse_incoming_frame(t, 1_200).unwrap() {
                IncomingFrame::Notification { params, .. } => {
                    let b: InboundBatch = serde_json::from_str(params.unwrap().get()).unwrap();
                    assert_eq!(b.events.len(), 1);
                    assert!(matches!(
                        &b.events[0].payload,
                        InboundEvent::StreamGap(g) if g.reason == StreamGapReason::BufferOverflow
                    ));
                }
                other => panic!("unexpected frame: {other:?}"),
            },
            other => panic!(
                "expected StreamGap text frame, got close: {}",
                matches!(other, ServerOut::Close { .. })
            ),
        }

        // When even the StreamGap frame exceeds max_frame_bytes, server emits Close(1009).
        let tiny_frames = encode_changes_batch_frames(single, 64);
        assert_eq!(tiny_frames.len(), 1);
        assert!(matches!(
            tiny_frames[0],
            ServerOut::Close { code: 1009, .. }
        ));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn unix_channel_server_sets_0600_cleans_stale_and_unlinks_on_drop() {
        use std::os::unix::fs::PermissionsExt;

        struct NoopDriver;
        #[async_trait::async_trait]
        impl ChannelDriver for NoopDriver {
            async fn hello(&self) -> Result<steve_channel_api::ChannelHello, ChannelError> {
                Err(ChannelError::invalid_field("hello", "noop"))
            }
            async fn ping(&self) -> Result<TimestampMs, ChannelError> {
                Ok(TimestampMs::now_utc())
            }
            async fn health(&self) -> Result<steve_channel_api::DriverHealth, ChannelError> {
                Err(ChannelError::invalid_field("health", "noop"))
            }
            async fn disconnect(
                &self,
                _: steve_channel_api::DisconnectReq,
            ) -> Result<steve_channel_api::DisconnectRes, ChannelError> {
                Err(ChannelError::invalid_field("disconnect", "noop"))
            }
            async fn subscribe(
                &self,
                _: SubscribeReq,
            ) -> Result<
                (
                    steve_channel_api::SubscribeRes,
                    mpsc::Receiver<InboundBatch>,
                ),
                ChannelError,
            > {
                Err(ChannelError::invalid_field("subscribe", "noop"))
            }
            async fn ack(&self, _: steve_channel_api::AckBatchReq) -> Result<(), ChannelError> {
                Ok(())
            }
            async fn get_space(
                &self,
                _: &RemoteSpaceId,
            ) -> Result<steve_channel_api::SpaceMetadata, ChannelError> {
                Err(ChannelError::invalid_field("space", "noop"))
            }
            async fn list_spaces(
                &self,
                _: steve_channel_api::SpaceListReq,
            ) -> Result<steve_channel_api::SpaceListPage, ChannelError> {
                Err(ChannelError::invalid_field("spaces", "noop"))
            }
            async fn list_members(
                &self,
                _: steve_channel_api::MemberListReq,
            ) -> Result<steve_channel_api::MemberListPage, ChannelError> {
                Err(ChannelError::invalid_field("members", "noop"))
            }
            async fn lookup_principals(
                &self,
                _: steve_channel_api::ProfileLookupReq,
            ) -> Result<steve_channel_api::ProfileLookupRes, ChannelError> {
                Err(ChannelError::invalid_field("people", "noop"))
            }
            async fn open_direct_space(
                &self,
                _: steve_channel_api::OpenDirectSpaceReq,
            ) -> Result<steve_channel_api::SpaceMetadata, ChannelError> {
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
                _: steve_channel_api::GetMessagesReq,
            ) -> Result<Vec<Option<MessageCreatedEvent>>, ChannelError> {
                Err(ChannelError::invalid_field("get", "noop"))
            }
            async fn list_history(
                &self,
                _: steve_channel_api::HistoryReq,
            ) -> Result<steve_channel_api::HistoryPage, ChannelError> {
                Err(ChannelError::invalid_field("history", "noop"))
            }
            async fn list_thread_messages(
                &self,
                _: steve_channel_api::ThreadHistoryReq,
            ) -> Result<steve_channel_api::HistoryPage, ChannelError> {
                Err(ChannelError::invalid_field("thread", "noop"))
            }
            async fn expand_forward(
                &self,
                _: steve_channel_api::ExpandForwardReq,
            ) -> Result<steve_channel_api::ForwardedBundle, ChannelError> {
                Err(ChannelError::invalid_field("forward", "noop"))
            }
            async fn search_messages(
                &self,
                _: steve_channel_api::SearchReq,
            ) -> Result<steve_channel_api::HistoryPage, ChannelError> {
                Err(ChannelError::invalid_field("search", "noop"))
            }
            async fn send_message(
                &self,
                _: steve_channel_api::SendMessageReq,
            ) -> Result<steve_channel_api::MessageReceipt, ChannelError> {
                Err(ChannelError::invalid_field("send", "noop"))
            }
            async fn edit_message(
                &self,
                _: steve_channel_api::EditMessageReq,
            ) -> Result<steve_channel_api::EditReceipt, ChannelError> {
                Err(ChannelError::invalid_field("edit", "noop"))
            }
            async fn delete_message(
                &self,
                _: steve_channel_api::DeleteMessageReq,
            ) -> Result<(), ChannelError> {
                Err(ChannelError::invalid_field("delete", "noop"))
            }
            async fn mutate_reaction(
                &self,
                _: steve_channel_api::ReactionReq,
            ) -> Result<Option<steve_channel_api::ReactionReceipt>, ChannelError> {
                Err(ChannelError::invalid_field("reaction", "noop"))
            }
            async fn mark_read(
                &self,
                _: steve_channel_api::MarkReadReq,
            ) -> Result<(), ChannelError> {
                Err(ChannelError::invalid_field("read", "noop"))
            }
            async fn send_typing(
                &self,
                _: steve_channel_api::TypingReq,
            ) -> Result<(), ChannelError> {
                Err(ChannelError::invalid_field("typing", "noop"))
            }
            async fn ack_interaction(
                &self,
                _: &steve_channel_api::InteractionId,
                _: steve_channel_api::InteractionAck,
            ) -> Result<(), ChannelError> {
                Err(ChannelError::invalid_field("ack", "noop"))
            }
            async fn download_media(
                &self,
                _: steve_channel_api::MediaDownloadReq,
            ) -> Result<steve_channel_api::MediaPayload, ChannelError> {
                Err(ChannelError::invalid_field("dl", "noop"))
            }
            async fn upload_media(
                &self,
                _: steve_channel_api::MediaUploadReq,
            ) -> Result<steve_channel_api::MediaUploadRes, ChannelError> {
                Err(ChannelError::invalid_field("ul", "noop"))
            }
        }

        let dir = std::env::temp_dir().join(format!("steve-uds-test-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let sock = dir.join("chan.sock");
        let _ = std::fs::remove_file(&sock);

        // 1. Refuse to overwrite a regular file.
        let reg = dir.join("not-a-sock");
        std::fs::write(&reg, b"keep").unwrap();
        let err = UnixChannelServer::bind(&reg, Arc::new(NoopDriver))
            .err()
            .expect("must refuse non-socket path");
        assert_eq!(err.kind(), std::io::ErrorKind::AlreadyExists);
        let _ = std::fs::remove_file(&reg);

        // 2. Create a stale socket (bind then drop std UnixListener without unlinking).
        {
            let stale = std::os::unix::net::UnixListener::bind(&sock).unwrap();
            drop(stale);
        }
        assert!(sock.exists());

        // 3. UnixChannelServer cleans stale socket and sets mode 0600.
        let srv = UnixChannelServer::bind(&sock, Arc::new(NoopDriver))
            .expect("stale socket must be replaced cleanly");
        let mode = std::fs::symlink_metadata(&sock)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "socket mode must be 0600");

        // 4. Binding a second server while active must fail with AddrInUse.
        let active_err = UnixChannelServer::bind(&sock, Arc::new(NoopDriver))
            .err()
            .expect("active socket must not be unlinked");
        assert_eq!(active_err.kind(), std::io::ErrorKind::AddrInUse);

        // 5. Dropping server unlinks its own socket.
        drop(srv);
        assert!(!sock.exists(), "Drop must unlink own socket");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn content_updated_passes_through_wire_and_scopes_oversized_stream_gap() {
        let ts = TimestampMs::new(1_796_455_745_121);
        let small = InboundEnvelope {
            event_id: EventId::from("ev_cu_direct"),
            cursor: Some(SyncCursor::from("cur_cu_1")),
            occurred_at: ts,
            time_precision_ms: 1,
            received_at: ts,
            payload: InboundEvent::MessageContentUpdated(
                steve_channel_api::MessageContentUpdatedEvent {
                    target: MessageLocator::from_source(RemoteSpaceId::from("sp_s8"), "m_1"),
                    updated_at: ts,
                    revision: Some(2),
                    actor: Some(PrincipalRef::human("u_card_bot", "Card Bot")),
                    actor_origin: ActorOrigin::Peer,
                    new_content: MessageContent::plain("Card snapshot"),
                },
            ),
        };
        let frames = encode_changes_batch_frames(
            InboundBatch {
                subscription: SubscriptionId::from("sub_s8"),
                seq: 1,
                cursor: SyncCursor::from("cur_cu_1"),
                events: vec![small],
            },
            MAX_FRAME_BYTES_CEILING,
        );
        assert_eq!(frames.len(), 1);
        let ServerOut::Text(raw) = &frames[0] else {
            panic!("expected single text frame");
        };
        let v: serde_json::Value = serde_json::from_str(raw).unwrap();
        assert_eq!(
            v["params"]["events"][0]["payload"]["type"].as_str(),
            Some("message_content_updated")
        );
        assert_eq!(
            v["params"]["events"][0]["payload"]["data"]["updated_at"].as_i64(),
            Some(ts.as_i64())
        );

        let oversized = InboundEnvelope {
            event_id: EventId::from("ev_cu_big"),
            cursor: Some(SyncCursor::from("cur_cu_2")),
            occurred_at: ts,
            time_precision_ms: 1,
            received_at: ts,
            payload: InboundEvent::MessageContentUpdated(
                steve_channel_api::MessageContentUpdatedEvent {
                    target: MessageLocator::from_source(RemoteSpaceId::from("sp_s8"), "m_2"),
                    updated_at: ts,
                    revision: None,
                    actor: None,
                    actor_origin: ActorOrigin::Peer,
                    new_content: MessageContent::plain("x".repeat(4096)),
                },
            ),
        };
        let gap_frames = encode_changes_batch_frames(
            InboundBatch {
                subscription: SubscriptionId::from("sub_s8"),
                seq: 2,
                cursor: SyncCursor::from("cur_cu_2"),
                events: vec![oversized],
            },
            1024,
        );
        assert_eq!(gap_frames.len(), 1);
        let ServerOut::Text(gap_raw) = &gap_frames[0] else {
            panic!("expected gap frame");
        };
        let gv: serde_json::Value = serde_json::from_str(gap_raw).unwrap();
        assert_eq!(
            gv["params"]["events"][0]["payload"]["type"].as_str(),
            Some("stream_gap")
        );
        assert_eq!(
            gv["params"]["events"][0]["payload"]["data"]["affected_spaces"],
            serde_json::json!({ "kind": "list", "spaces": ["sp_s8"] })
        );
    }
}
