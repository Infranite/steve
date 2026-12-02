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
    ChannelDriver, ChannelError, ChannelErrorCode, ErrorScope, MAX_FRAME_BYTES_CEILING,
    MAX_INFLIGHT_REQUESTS_CEILING, RetryDirective, SubscribeReq,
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
                                if let Ok(note) = codec::encode_notification(
                                    METHOD_CHANGES_BATCH,
                                    &batch,
                                    max_frame_bytes,
                                ) && out_sub.send(ServerOut::Text(note)).await.is_err()
                                {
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

/// Reusable Unix Domain Socket server speaking `channel.v2` NDJSON + `SMV2` binary media on a
/// caller-owned socket path (used by Rust plugins and wire conformance tests).
#[cfg(unix)]
pub struct UnixChannelServer {
    socket_path: PathBuf,
    cancel: CancellationToken,
}

#[cfg(unix)]
impl UnixChannelServer {
    pub fn bind(
        socket_path: impl Into<PathBuf>,
        driver: Arc<dyn ChannelDriver>,
    ) -> std::io::Result<Self> {
        let socket_path = socket_path.into();
        let listener = tokio::net::UnixListener::bind(&socket_path)?;
        let cancel = CancellationToken::new();
        let cancel_bg = cancel.clone();
        tokio::spawn(async move {
            loop {
                let accepted = tokio::select! {
                    _ = cancel_bg.cancelled() => break,
                    r = listener.accept() => r,
                };
                let Ok((stream, _)) = accepted else { break };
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
        });
        Ok(Self {
            socket_path,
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
        self.cancel.cancel();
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
