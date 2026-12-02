//! Unified `channel.v2` per-connection session runner (`hello`, `subscribe`, cursor persistence,
//! cumulative `ack`, bounded `StreamGap` backfill, and exponential-backoff reconnect).
//!
//! Durability invariant:
//! - Every batch's `next_cursor` is persisted into `chan_cursors` (`kind = 'ext'`,
//!   `container = "channel_v2_stream"`) **after** all envelopes in the batch are handled and
//!   **before** calling `ChannelDriver::ack`.
//! - Handshake state (`AccountMode`, `TenantInfo`, `ChannelCapabilities`) is persisted via
//!   [`steve_store::connections::v2::save_state`]; an [`AccountModeConflict`] fails closed
//!   immediately without subscribing or registering the driver.

use std::sync::Arc;
use std::time::Duration;

use steve_channel_api::{
    AccountMode, AckBatchReq, AuthState, ChannelDriver, ChannelError, ChannelErrorCode, EventId,
    GapScope, HistoryOrder, HistoryReq, InboundEnvelope, InboundEvent, RemoteSpaceId,
    StreamGapEvent, SubscribeFrom, SubscribeReq, SyncCursor, TimestampMs,
};
use steve_store::channel_positions;
use steve_store::connections::v2::{self as conn_v2, SaveConnectionV2Outcome};
use tokio_util::sync::CancellationToken;

use crate::Channels;
use crate::drivers::BoundDriver;
use crate::inbound_v2::{self, InboundV2Outcome};

/// Stable `chan_cursors.container` key storing the `channel.v2` opaque stream `SyncCursor`.
pub const V2_CURSOR_CONTAINER: &str = "channel_v2_stream";

/// Initial reconnect delay after a transient stream or RPC failure.
pub const V2_RECONNECT_BASE: Duration = Duration::from_secs(1);

/// Maximum reconnect backoff ceiling.
pub const V2_RECONNECT_MAX: Duration = Duration::from_secs(60);

/// Per-RPC deadline for handshake, subscribe, ack, and history backfill calls.
pub const V2_CALL_TIMEOUT: Duration = Duration::from_secs(15);

/// Maximum messages requested per `list_history` page during bounded `StreamGap` backfill.
pub const V2_GAP_BACKFILL_PAGE_LIMIT: u32 = 50;

/// Maximum `list_history` pages fetched per space per `StreamGap` event.
pub const V2_GAP_BACKFILL_MAX_PAGES: usize = 5;

/// Maximum spaces backfilled for a single `GapScope::All` stream gap event.
pub const V2_GAP_BACKFILL_MAX_SPACES: usize = 20;

/// Default lookback window used when `subscribe(Resume)` fails with `CursorUnknown`/`CursorTooOld`.
pub const V2_CURSOR_RESET_LOOKBACK_MS: i64 = 15 * 60_000;

/// Tunable bounds for [`run_v2_session`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct V2SessionConfig {
    pub reconnect_base: Duration,
    pub reconnect_max: Duration,
    pub call_timeout: Duration,
    pub gap_page_limit: u32,
    pub gap_max_pages: usize,
    pub gap_max_spaces: usize,
}

impl Default for V2SessionConfig {
    fn default() -> Self {
        Self {
            reconnect_base: V2_RECONNECT_BASE,
            reconnect_max: V2_RECONNECT_MAX,
            call_timeout: V2_CALL_TIMEOUT,
            gap_page_limit: V2_GAP_BACKFILL_PAGE_LIMIT,
            gap_max_pages: V2_GAP_BACKFILL_MAX_PAGES,
            gap_max_spaces: V2_GAP_BACKFILL_MAX_SPACES,
        }
    }
}

/// Typed terminal errors returned by [`register_v2_driver`] and [`run_v2_session`].
#[derive(Debug, thiserror::Error)]
pub enum V2SessionError {
    #[error("connection {connection_id} was not found in workspace {ws}")]
    ConnectionNotFound { ws: String, connection_id: String },
    #[error(
        "connection {connection_id} locked account_mode {locked:?}, refusing handshake as {attempted:?}"
    )]
    AccountModeConflict {
        connection_id: String,
        locked: AccountMode,
        attempted: AccountMode,
    },
    #[error("driver RPC timed out during {op}")]
    Timeout { op: &'static str },
    #[error("driver RPC failed during {op}: {source}")]
    Driver {
        op: &'static str,
        #[source]
        source: ChannelError,
    },
    #[error("channel store failed: {0}")]
    Store(#[from] steve_store::StoreError),
    #[error("channel auth revoked on connection {connection_id}")]
    AuthRevoked { connection_id: String },
}

/// Performs the `channel.v2` `hello` handshake, validates & persists locked `AccountMode` +
/// `TenantInfo` + `ChannelCapabilities`, and registers the [`BoundDriver`] in `ch.drivers()`.
///
/// Fails closed with [`V2SessionError::AccountModeConflict`] if the connection previously locked
/// a different `AccountMode`.
pub async fn register_v2_driver(
    ch: &Channels,
    ws: &str,
    connection_id: &str,
    driver: Arc<dyn ChannelDriver>,
    timeout: Duration,
) -> Result<Arc<BoundDriver>, V2SessionError> {
    let hello = tokio::time::timeout(timeout, driver.hello())
        .await
        .map_err(|_| V2SessionError::Timeout { op: "hello" })?
        .map_err(|source| V2SessionError::Driver {
            op: "hello",
            source,
        })?;

    let now = ch.now();
    let outcome = ch.store().write(|w| {
        conn_v2::save_state(
            w,
            ws,
            connection_id,
            hello.account_mode,
            &hello.tenant,
            None,
            &hello.capabilities,
            now,
        )
    })?;

    match outcome {
        SaveConnectionV2Outcome::Saved => {}
        SaveConnectionV2Outcome::NotFound => {
            return Err(V2SessionError::ConnectionNotFound {
                ws: ws.to_owned(),
                connection_id: connection_id.to_owned(),
            });
        }
        SaveConnectionV2Outcome::AccountModeConflict { locked, attempted } => {
            return Err(V2SessionError::AccountModeConflict {
                connection_id: connection_id.to_owned(),
                locked,
                attempted,
            });
        }
        SaveConnectionV2Outcome::NonEnterpriseCannotBindOrg { .. } => {
            // `org_party_id` is `None` during handshake; unreachable in practice.
        }
    }

    let bound = ch.drivers().register(connection_id, driver, hello);
    Ok(bound)
}

/// Runs the long-lived `channel.v2` subscription loop for one connection until `cancel` is
/// triggered or a terminal error (`AccountModeConflict`, `AuthRevoked`, missing connection) occurs.
pub async fn run_v2_session(
    ch: Channels,
    ws: String,
    connection_id: String,
    driver: Arc<dyn ChannelDriver>,
    cfg: V2SessionConfig,
    cancel: CancellationToken,
) -> Result<(), V2SessionError> {
    let bound = register_v2_driver(
        &ch,
        &ws,
        &connection_id,
        Arc::clone(&driver),
        cfg.call_timeout,
    )
    .await?;

    let result = run_subscription_loop(&ch, &ws, &connection_id, &bound, cfg, &cancel).await;
    ch.drivers().unregister(&connection_id);
    result
}

async fn run_subscription_loop(
    ch: &Channels,
    ws: &str,
    connection_id: &str,
    bound: &Arc<BoundDriver>,
    cfg: V2SessionConfig,
    cancel: &CancellationToken,
) -> Result<(), V2SessionError> {
    let mut backoff = cfg.reconnect_base;

    loop {
        if cancel.is_cancelled() {
            return Ok(());
        }

        let saved_cursor = ch
            .store()
            .read(|r| channel_positions::external_token(r, connection_id, V2_CURSOR_CONTAINER))?;
        let req = SubscribeReq {
            from: match saved_cursor {
                Some(ref raw) if !raw.trim().is_empty() => SubscribeFrom::Resume {
                    cursor: SyncCursor::new(raw.clone()),
                },
                _ => SubscribeFrom::Now,
            },
        };

        let mut cursor_reset = false;
        let sub_res = tokio::select! {
            _ = cancel.cancelled() => return Ok(()),
            res = tokio::time::timeout(cfg.call_timeout, bound.driver().subscribe(req)) => res,
        };

        let (sub, mut rx) = match sub_res {
            Ok(Ok(pair)) => {
                backoff = cfg.reconnect_base;
                pair
            }
            Ok(Err(err))
                if matches!(
                    err.code,
                    ChannelErrorCode::CursorUnknown | ChannelErrorCode::CursorTooOld
                ) =>
            {
                metrics::counter!(
                    "steve_channel_v2_session_reconnects_total",
                    "reason" => "cursor_reset",
                )
                .increment(1);
                cursor_reset = true;
                let fallback_res = tokio::select! {
                    _ = cancel.cancelled() => return Ok(()),
                    res = tokio::time::timeout(
                        cfg.call_timeout,
                        bound.driver().subscribe(SubscribeReq {
                            from: SubscribeFrom::Now,
                        }),
                    ) => res,
                };
                match fallback_res {
                    Ok(Ok(pair)) => {
                        backoff = cfg.reconnect_base;
                        pair
                    }
                    Ok(Err(e)) => {
                        if matches!(e.code, ChannelErrorCode::AuthRevoked) {
                            return Err(V2SessionError::AuthRevoked {
                                connection_id: connection_id.to_owned(),
                            });
                        }
                        if !sleep_backoff(
                            cancel,
                            &mut backoff,
                            cfg.reconnect_max,
                            "subscribe_error",
                        )
                        .await
                        {
                            return Ok(());
                        }
                        continue;
                    }
                    Err(_) => {
                        if !sleep_backoff(cancel, &mut backoff, cfg.reconnect_max, "timeout").await
                        {
                            return Ok(());
                        }
                        continue;
                    }
                }
            }
            Ok(Err(err)) => {
                if matches!(err.code, ChannelErrorCode::AuthRevoked) {
                    return Err(V2SessionError::AuthRevoked {
                        connection_id: connection_id.to_owned(),
                    });
                }
                tracing::warn!(
                    connection = connection_id,
                    code = err.code.as_code(),
                    "channel.v2 subscribe failed: {err}"
                );
                if !sleep_backoff(cancel, &mut backoff, cfg.reconnect_max, "subscribe_error").await
                {
                    return Ok(());
                }
                continue;
            }
            Err(_) => {
                tracing::warn!(connection = connection_id, "channel.v2 subscribe timed out");
                if !sleep_backoff(cancel, &mut backoff, cfg.reconnect_max, "timeout").await {
                    return Ok(());
                }
                continue;
            }
        };

        if cursor_reset {
            let now = ch.now();
            let gap = StreamGapEvent {
                reason: steve_channel_api::StreamGapReason::CursorExpired,
                affected_spaces: GapScope::All,
                from_ms: TimestampMs::new(now.saturating_sub(V2_CURSOR_RESET_LOOKBACK_MS)),
                to_ms: TimestampMs::new(now),
            };
            let _ = backfill_gap(ch, ws, connection_id, bound, &gap, cfg).await;
        }

        let mut stream_reason = "stream_closed";
        loop {
            let maybe_batch = tokio::select! {
                _ = cancel.cancelled() => return Ok(()),
                batch = rx.recv() => batch,
            };
            let Some(batch) = maybe_batch else {
                break;
            };

            let mut auth_revoked = false;
            for env in batch.events {
                match inbound_v2::handle_envelope(ch, ws, bound, env).await {
                    Ok(InboundV2Outcome::StreamGapRequested(gap)) => {
                        let _ = backfill_gap(ch, ws, connection_id, bound, &gap, cfg).await;
                    }
                    Ok(InboundV2Outcome::AuthStateUpdated(AuthState::AuthRequired)) => {
                        auth_revoked = true;
                    }
                    Ok(_) => {}
                    Err(err) => {
                        tracing::warn!(
                            connection = connection_id,
                            "channel.v2 envelope handling failed: {err}"
                        );
                    }
                }
            }

            // Persist durable cursor BEFORE sending cumulative ack to the plugin/gateway.
            let cursor_str = batch.cursor.as_str().to_owned();
            if !cursor_str.trim().is_empty() {
                let now = ch.now();
                ch.store().write(|w| {
                    channel_positions::save_external_token(
                        w,
                        ws,
                        connection_id,
                        V2_CURSOR_CONTAINER,
                        &cursor_str,
                        now,
                    )
                })?;
            }

            let ack_req = AckBatchReq {
                subscription: sub.subscription.clone(),
                seq: batch.seq,
            };
            match tokio::time::timeout(cfg.call_timeout, bound.driver().ack(ack_req)).await {
                Ok(Ok(())) => {}
                Ok(Err(err)) => {
                    tracing::warn!(
                        connection = connection_id,
                        seq = batch.seq,
                        "channel.v2 ack failed: {err}"
                    );
                    stream_reason = "ack_error";
                    break;
                }
                Err(_) => {
                    tracing::warn!(
                        connection = connection_id,
                        seq = batch.seq,
                        "channel.v2 ack timed out"
                    );
                    stream_reason = "timeout";
                    break;
                }
            }

            if auth_revoked {
                return Err(V2SessionError::AuthRevoked {
                    connection_id: connection_id.to_owned(),
                });
            }
        }

        if !sleep_backoff(cancel, &mut backoff, cfg.reconnect_max, stream_reason).await {
            return Ok(());
        }
    }
}

async fn sleep_backoff(
    cancel: &CancellationToken,
    backoff: &mut Duration,
    max_backoff: Duration,
    reason: &'static str,
) -> bool {
    metrics::counter!(
        "steve_channel_v2_session_reconnects_total",
        "reason" => reason,
    )
    .increment(1);
    let delay = *backoff;
    *backoff = (*backoff).saturating_mul(2).min(max_backoff);
    tokio::select! {
        _ = cancel.cancelled() => false,
        _ = tokio::time::sleep(delay) => true,
    }
}

/// Runs bounded history backfill for a [`StreamGapEvent`], feeding recovered messages into
/// [`inbound_v2::handle_envelope`] with `is_backfill = true` so rules/automation never refire.
pub async fn backfill_gap(
    ch: &Channels,
    ws: &str,
    connection_id: &str,
    bound: &BoundDriver,
    gap: &StreamGapEvent,
    cfg: V2SessionConfig,
) -> usize {
    let target_spaces: Vec<RemoteSpaceId> = match &gap.affected_spaces {
        GapScope::List { spaces } => spaces.iter().take(cfg.gap_max_spaces).cloned().collect(),
        GapScope::All => ch
            .store()
            .read(|r| {
                let rows =
                    steve_store::channel_spaces::rows::list(r, ws, Some(connection_id), None)?;
                Ok::<_, steve_store::StoreError>(
                    rows.into_iter()
                        .filter(|s| s.status == "active")
                        .take(cfg.gap_max_spaces)
                        .map(|s| RemoteSpaceId::new(s.external_id))
                        .collect::<Vec<_>>(),
                )
            })
            .unwrap_or_default(),
    };

    let mut total_recovered = 0usize;
    for space_id in target_spaces {
        let mut page_token: Option<String> = None;
        for page_idx in 0..cfg.gap_max_pages {
            let req = HistoryReq {
                space_id: space_id.clone(),
                from_ms: gap.from_ms,
                to_ms: gap.to_ms,
                limit: cfg.gap_page_limit,
                order: HistoryOrder::Asc,
                page_token: page_token.clone(),
            };
            let page = match tokio::time::timeout(
                cfg.call_timeout,
                bound.driver().list_history(req),
            )
            .await
            {
                Ok(Ok(p)) => p,
                Ok(Err(err)) => {
                    tracing::warn!(
                        connection = connection_id,
                        space = %space_id,
                        page = page_idx,
                        "channel.v2 gap backfill list_history failed: {err}"
                    );
                    break;
                }
                Err(_) => {
                    tracing::warn!(
                        connection = connection_id,
                        space = %space_id,
                        page = page_idx,
                        "channel.v2 gap backfill list_history timed out"
                    );
                    break;
                }
            };

            let received_at = TimestampMs::new(ch.now());
            for (idx, mut msg) in page.messages.into_iter().enumerate() {
                msg.is_backfill = true;
                let occurred_at = msg.created_at;
                let eid = msg
                    .locator
                    .platform_id
                    .as_ref()
                    .map(|p| format!("gap:{}:{}", space_id.as_str(), p.as_str()))
                    .or_else(|| {
                        msg.locator
                            .source_id
                            .as_ref()
                            .map(|s| format!("gap:{}:{}", space_id.as_str(), s.as_str()))
                    })
                    .unwrap_or_else(|| format!("gap:{}:{page_idx}:{idx}", space_id.as_str()));
                let env = InboundEnvelope {
                    event_id: EventId::new(eid),
                    cursor: None,
                    occurred_at,
                    time_precision_ms: 1000,
                    received_at,
                    payload: InboundEvent::MessageCreated(msg),
                };
                if let Ok(InboundV2Outcome::StoredMessage {
                    duplicate: false, ..
                }) = inbound_v2::handle_envelope(ch, ws, bound, env).await
                {
                    total_recovered += 1;
                }
            }

            match page.next_page_token {
                Some(tok) if !tok.trim().is_empty() => page_token = Some(tok),
                _ => break,
            }
        }
    }

    if total_recovered > 0 {
        metrics::counter!("steve_channel_v2_gap_backfill_messages_total")
            .increment(total_recovered as u64);
    }
    total_recovered
}
