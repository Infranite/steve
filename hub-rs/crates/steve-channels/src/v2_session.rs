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
    AccountMode, AckBatchReq, AuthState, ChannelDriver, ChannelError, ChannelErrorCode,
    ChannelHello, DepartmentRef, EventId, GapScope, HistoryOrder, HistoryReq, IdentityKeyKind,
    InboundEnvelope, InboundEvent, MAX_DIRECT_REPORTS_SEED, MAX_REPORTING_CHAIN_HOPS,
    OrgMemberProfile, OrgPersonRecord, RemoteSpaceId, StreamGapEvent, SubscribeFrom, SubscribeReq,
    SyncCursor, TenantInfo, TenantKind, TimestampMs,
};
use steve_modules::accounts::{
    CHANNEL_TENANT_SYSTEM, Enrichment, ExtraHandle, TenantHint, enrich, tenant_org_in_system,
};
use steve_store::channel_positions;
use steve_store::connections::v2::{self as conn_v2, SaveConnectionV2Outcome};
use tokio_util::sync::CancellationToken;

use crate::Channels;
use crate::channel::HandleRef;
use crate::drivers::BoundDriver;
use crate::inbound::{facts_system, identify_handle_as};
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
    #[error("channel transport closed on connection {connection_id}: {reason}")]
    TransportClosed {
        connection_id: String,
        reason: String,
    },
}

/// Label recorded on directory-enriched accounts and enterprise tenant records.
const V2_DIRECTORY_SOURCE_LABEL: &str = "企业目录";
const V2_TENANT_SYSTEM_LABEL: &str = "渠道企业组织";
const V2_TENANT_SOURCE_LABEL: &str = "渠道企业租户";

fn format_dept_chain(chain: &[DepartmentRef]) -> Option<String> {
    let joined = chain
        .iter()
        .map(|d| d.name.trim())
        .filter(|n| !n.is_empty())
        .collect::<Vec<_>>()
        .join(" / ");
    (!joined.is_empty()).then_some(joined)
}

fn enterprise_tenant_key(platform_code: &str, realm: &str, tenant: &TenantInfo) -> String {
    let scope = tenant
        .tenant_key
        .as_ref()
        .map(|k| k.as_str().trim())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| realm.trim());
    format!("{}:{scope}", platform_code.trim())
}

fn sync_enterprise_handshake_org(
    w: &mut steve_store::W<'_>,
    ch: &Channels,
    ws: &str,
    connection_id: &str,
    hello: &ChannelHello,
) -> Option<String> {
    if hello.tenant.kind != TenantKind::Enterprise {
        return None;
    }
    let owner = match steve_store::connections::owner(w, ws, connection_id) {
        Ok(Some(o)) => o,
        Ok(None) => return None,
        Err(e) => {
            tracing::warn!(
                connection = connection_id,
                "v2 org sync: owner lookup failed: {e}"
            );
            return None;
        }
    };
    let hint = TenantHint {
        key: enterprise_tenant_key(
            hello.platform_code.as_str(),
            hello.realm.as_str(),
            &hello.tenant,
        ),
        own: true,
        name: hello.tenant.name.clone(),
        seen_in: None,
    };
    let org_id = match tenant_org_in_system(
        w,
        ws,
        &owner.user,
        CHANNEL_TENANT_SYSTEM,
        V2_TENANT_SYSTEM_LABEL,
        V2_TENANT_SOURCE_LABEL,
        &hint,
        &hello.tenant.verified_domains,
    ) {
        Ok(id) => id,
        Err(e) => {
            tracing::warn!(
                connection = connection_id,
                "v2 org sync: tenant_org failed: {e}"
            );
            return None;
        }
    };
    enrich_owner_org_profile(
        w,
        ch,
        ws,
        &owner.user,
        &owner.account,
        &org_id,
        hello.self_org_profile.as_ref(),
    );
    Some(org_id)
}

fn enrich_owner_org_profile(
    w: &mut steve_store::W<'_>,
    ch: &Channels,
    ws: &str,
    actor: &str,
    account_id: &str,
    org_id: &str,
    profile: Option<&OrgMemberProfile>,
) {
    let dept = profile.and_then(|p| format_dept_chain(&p.department_chain));
    let title = profile
        .and_then(|p| p.title.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let e = Enrichment {
        org_id: Some(org_id.to_owned()),
        dept,
        title,
        directory: true,
        source_label: Some(V2_DIRECTORY_SOURCE_LABEL.to_owned()),
        ..Default::default()
    };
    if let Err(err) = enrich(w, ch.party_hooks(), ws, actor, account_id, &e) {
        tracing::warn!(
            account = account_id,
            "v2 owner org enrichment failed: {err}"
        );
    }
}

fn enrich_org_person(
    w: &mut steve_store::W<'_>,
    ch: &Channels,
    ws: &str,
    connection_id: &str,
    actor: &str,
    system_id: &str,
    realm: &str,
    own_tenant_key: Option<&str>,
    org_id: &str,
    person: &OrgPersonRecord,
) -> bool {
    if !person.active {
        return false;
    }
    if let (Some(expected), Some(actual)) = (
        own_tenant_key,
        person.tenant_key.as_ref().map(|k| k.as_str()),
    ) && expected != actual
    {
        return false;
    }
    let handle = inbound_v2::principal_to_handle(system_id, realm, &person.principal);
    let name = person
        .principal
        .display_name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let is_bot = person.principal.kind == steve_channel_api::PrincipalKind::Bot;
    let Some(identified) = identify_handle_as(
        w,
        ws,
        connection_id,
        actor,
        &handle,
        name,
        V2_DIRECTORY_SOURCE_LABEL,
        is_bot,
    ) else {
        return false;
    };
    let mut extra_handles = Vec::new();
    let mut email = None;
    for key in &person.principal.cross_app_keys {
        match key.kind {
            IdentityKeyKind::Email => {
                if email.is_none() {
                    email = Some(key.value.trim().to_ascii_lowercase());
                }
            }
            IdentityKeyKind::UnionId
            | IdentityKeyKind::GlobalHandle
            | IdentityKeyKind::TenantUserId => {
                let h = if system_id == crate::adapters::ext_ws::SYSTEM {
                    format!("{realm}:stable:{}", key.value)
                } else {
                    key.value.clone()
                };
                extra_handles.push(ExtraHandle {
                    handle: h,
                    connection_id: None,
                });
            }
        }
    }
    let _ = HandleRef::new(system_id, handle.handle.clone());
    let e = Enrichment {
        name: name.map(str::to_owned),
        handles: extra_handles,
        email,
        avatar_url: person.principal.avatar_url.clone(),
        org_id: Some(org_id.to_owned()),
        dept: format_dept_chain(&person.department_chain),
        title: person
            .title
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned),
        directory: true,
        source_label: Some(V2_DIRECTORY_SOURCE_LABEL.to_owned()),
    };
    match enrich(w, ch.party_hooks(), ws, actor, &identified.account_id, &e) {
        Ok(_) => true,
        Err(err) => {
            tracing::warn!(
                connection = connection_id,
                account = %identified.account_id,
                "v2 directory person enrichment failed: {err}"
            );
            false
        }
    }
}

/// Performs the `channel.v2` `hello` handshake, validates & persists locked `AccountMode` +
/// `TenantInfo` + enterprise `org_party_id` + `ChannelCapabilities`, and registers the
/// [`BoundDriver`] in `ch.drivers()`.
///
/// Fails closed with [`V2SessionError::AccountModeConflict`] if the connection previously locked
/// a different `AccountMode`. Non-enterprise (`Personal` / `Community` / `Unknown`) accounts NEVER
/// create or bind an organization party.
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
        let Some(existing) = conn_v2::load_state(w, ws, connection_id)? else {
            return Ok(SaveConnectionV2Outcome::NotFound);
        };
        if let Some(locked) = existing.account_mode
            && locked != hello.account_mode
        {
            return Ok(SaveConnectionV2Outcome::AccountModeConflict {
                locked,
                attempted: hello.account_mode,
            });
        }
        let org_party_id = sync_enterprise_handshake_org(w, ch, ws, connection_id, &hello);
        conn_v2::save_state(
            w,
            ws,
            connection_id,
            hello.account_mode,
            &hello.tenant,
            org_party_id.as_deref(),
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
            // Guarded by `hello.tenant.kind == TenantKind::Enterprise` above.
        }
    }

    let bound = ch.drivers().register(connection_id, driver, hello);
    Ok(bound)
}

/// Synchronizes Layer-1 bounded organization context (`directory.self_context`: own enterprise
/// org, self profile, upward reporting chain capped at [`MAX_REPORTING_CHAIN_HOPS`], and direct
/// reports capped at [`MAX_DIRECT_REPORTS_SEED`]).
///
/// Strictly skipped for non-enterprise accounts (`Personal` / `Community` / `Unknown`) and never
/// bulk-enumerates the whole organization directory.
pub async fn sync_enterprise_directory_anchor(
    ch: &Channels,
    ws: &str,
    connection_id: &str,
    bound: &BoundDriver,
    timeout: Duration,
) -> usize {
    let hello = bound.hello();
    if hello.tenant.kind != TenantKind::Enterprise {
        metrics::counter!(
            "steve_channel_v2_directory_sync_total",
            "result" => "skipped_non_enterprise",
        )
        .increment(1);
        return 0;
    }
    if !hello.capabilities.directory.is_usable() {
        metrics::counter!(
            "steve_channel_v2_directory_sync_total",
            "result" => "unsupported",
        )
        .increment(1);
        return 0;
    }

    let ctx = match tokio::time::timeout(timeout, bound.driver().directory_self_context()).await {
        Ok(Ok(c)) => c,
        Ok(Err(err)) if err.code == ChannelErrorCode::CapabilityUnsupported => {
            metrics::counter!(
                "steve_channel_v2_directory_sync_total",
                "result" => "unsupported",
            )
            .increment(1);
            return 0;
        }
        Ok(Err(err)) => {
            tracing::warn!(
                connection = connection_id,
                code = err.code.as_code(),
                "channel.v2 directory.self_context failed: {err}"
            );
            metrics::counter!(
                "steve_channel_v2_directory_sync_total",
                "result" => "error",
            )
            .increment(1);
            return 0;
        }
        Err(_) => {
            tracing::warn!(
                connection = connection_id,
                "channel.v2 directory.self_context timed out"
            );
            metrics::counter!(
                "steve_channel_v2_directory_sync_total",
                "result" => "error",
            )
            .increment(1);
            return 0;
        }
    };

    if ctx.tenant.kind != TenantKind::Enterprise {
        metrics::counter!(
            "steve_channel_v2_directory_sync_total",
            "result" => "skipped_non_enterprise",
        )
        .increment(1);
        return 0;
    }

    let now = ch.now();
    let synced = ch
        .store()
        .write(|w| -> steve_store::Result<usize> {
            let Some(owner) = steve_store::connections::owner(w, ws, connection_id)? else {
                return Ok(0);
            };
            let system_id = facts_system(w, &owner.account)
                .unwrap_or_else(|_| crate::adapters::ext_ws::SYSTEM.to_owned());
            let hint = TenantHint {
                key: enterprise_tenant_key(
                    hello.platform_code.as_str(),
                    hello.realm.as_str(),
                    &ctx.tenant,
                ),
                own: true,
                name: ctx
                    .tenant
                    .name
                    .clone()
                    .or_else(|| hello.tenant.name.clone()),
                seen_in: None,
            };
            let org_id = match tenant_org_in_system(
                w,
                ws,
                &owner.user,
                CHANNEL_TENANT_SYSTEM,
                V2_TENANT_SYSTEM_LABEL,
                V2_TENANT_SOURCE_LABEL,
                &hint,
                &ctx.tenant.verified_domains,
            ) {
                Ok(id) => id,
                Err(e) => {
                    tracing::warn!(
                        connection = connection_id,
                        "v2 directory anchor: tenant_org failed: {e}"
                    );
                    return Ok(0);
                }
            };
            let _ = conn_v2::save_state(
                w,
                ws,
                connection_id,
                hello.account_mode,
                &ctx.tenant,
                Some(&org_id),
                &hello.capabilities,
                now,
            )?;
            enrich_owner_org_profile(
                w,
                ch,
                ws,
                &owner.user,
                &owner.account,
                &org_id,
                Some(&ctx.self_profile),
            );
            let own_key = ctx
                .tenant
                .tenant_key
                .as_ref()
                .or(hello.tenant.tenant_key.as_ref())
                .map(|k| k.as_str());
            let realm = hello.realm.as_str();
            let mut count = 1usize; // owner self_profile applied
            for mgr in ctx.manager_chain.iter().take(MAX_REPORTING_CHAIN_HOPS) {
                if enrich_org_person(
                    w,
                    ch,
                    ws,
                    connection_id,
                    &owner.user,
                    &system_id,
                    realm,
                    own_key,
                    &org_id,
                    mgr,
                ) {
                    count += 1;
                }
            }
            for rep in ctx.direct_reports.iter().take(MAX_DIRECT_REPORTS_SEED) {
                if enrich_org_person(
                    w,
                    ch,
                    ws,
                    connection_id,
                    &owner.user,
                    &system_id,
                    realm,
                    own_key,
                    &org_id,
                    rep,
                ) {
                    count += 1;
                }
            }
            Ok(count)
        })
        .unwrap_or_else(|e| {
            tracing::warn!(
                connection = connection_id,
                "v2 directory anchor write failed: {e}"
            );
            0
        });

    metrics::counter!(
        "steve_channel_v2_directory_sync_total",
        "result" => "ok",
    )
    .increment(1);
    synced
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
    run_v2_session_with_liveness(ch, ws, connection_id, driver, cfg, cancel, || None).await
}

/// Runs one `channel.v2` session on a wire-backed transport (such as [`steve_channel_wire::WireChannelDriver`]).
///
/// Whenever `transport_closed()` returns `Some(reason)`, the loop exits cleanly with
/// [`V2SessionError::TransportClosed`] and unregisters the stale driver so the caller can redial
/// a fresh transport connection.
pub async fn run_v2_session_with_liveness(
    ch: Channels,
    ws: String,
    connection_id: String,
    driver: Arc<dyn ChannelDriver>,
    cfg: V2SessionConfig,
    cancel: CancellationToken,
    transport_closed: impl Fn() -> Option<String>,
) -> Result<(), V2SessionError> {
    let bound = register_v2_driver(
        &ch,
        &ws,
        &connection_id,
        Arc::clone(&driver),
        cfg.call_timeout,
    )
    .await?;

    if !cancel.is_cancelled() {
        let _ =
            sync_enterprise_directory_anchor(&ch, &ws, &connection_id, &bound, cfg.call_timeout)
                .await;
    }

    let result = run_subscription_loop(
        &ch,
        &ws,
        &connection_id,
        &bound,
        cfg,
        &cancel,
        &transport_closed,
    )
    .await;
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
    transport_closed: &(impl Fn() -> Option<String> + ?Sized),
) -> Result<(), V2SessionError> {
    let mut backoff = cfg.reconnect_base;

    loop {
        if cancel.is_cancelled() {
            return Ok(());
        }
        if let Some(reason) = transport_closed() {
            return Err(V2SessionError::TransportClosed {
                connection_id: connection_id.to_owned(),
                reason,
            });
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
                        if let Some(reason) = transport_closed() {
                            return Err(V2SessionError::TransportClosed {
                                connection_id: connection_id.to_owned(),
                                reason,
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
                if let Some(reason) = transport_closed() {
                    return Err(V2SessionError::TransportClosed {
                        connection_id: connection_id.to_owned(),
                        reason,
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

        if let Some(reason) = transport_closed() {
            return Err(V2SessionError::TransportClosed {
                connection_id: connection_id.to_owned(),
                reason,
            });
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
