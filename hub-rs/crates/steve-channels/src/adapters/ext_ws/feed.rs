//! [`ExtWsHook`]: long-lived `channel.v2` session supervisor for every receiving `ext_ws` /
//! `ext_ws.bot` connection.
//!
//! Dials the connection's validated transport (local Hub-supervised Unix Domain Socket or remote
//! WebSocket gateway) via [`ExtWs::open`], verifies identity stability, synchronizes `hello`
//! metadata (`platform`, `connector`, `channel_messaging`, `write_policy`), registers the live
//! driver on both [`ExtWs`] and [`crate::Channels::drivers`], and delegates event consumption,
//! durable cursor persistence, cumulative ack, and bounded gap backfill to
//! [`crate::v2_session::run_v2_session_with_liveness`].

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde_json::Value;
use steve_channel_api::{AuthState, ChannelHello, WritePolicy};
use steve_flow::AdapterError;
use steve_modules::ApiError;
use steve_modules::accounts::connections::{
    ConnectionProvider, Health, LiveHealthOutcome, ProviderError,
};
use steve_runtime::policy::{Backoff, Jitter};
use tokio::time::Instant;

use super::provider::{
    self, ExtWs, LiveV2Session, OpenFail, fetch_connector_manifest, hello_has_messaging,
    same_identity,
};
use crate::Channels;
use crate::lifecycle::{ConnRun, ConnState, ConnectionHook, default_fingerprint};
use crate::v2_session::{V2_CURSOR_CONTAINER, V2SessionConfig, V2SessionError};

/// The `chan_cursors` container holding the durable `channel.v2` opaque stream cursor.
pub const CURSOR: &str = V2_CURSOR_CONTAINER;

/// Initial reconnect delay after a dropped session or failed dial.
const RECONNECT_BASE: Duration = Duration::from_secs(1);
/// Maximum reconnect delay ceiling.
const RECONNECT_MAX: Duration = Duration::from_secs(60);
/// Session duration considered settled (resets reconnect backoff).
const RECONNECT_SETTLED: Duration = Duration::from_secs(60);
/// Consecutive dial failures before reporting connection health as `Failed`.
const DIAL_FAIL_HEALTH_THRESHOLD: u32 = 3;

/// Long-lived `channel.v2` feed hook for every receiving `ext_ws` / `ext_ws.bot` connection.
pub struct ExtWsHook {
    channels: Channels,
    ext: Arc<ExtWs>,
}

impl ExtWsHook {
    /// `ext`: the same provider registered on the channel side so live sessions are shared.
    pub fn new(channels: Channels, ext: Arc<ExtWs>) -> Self {
        Self { channels, ext }
    }
}

enum End {
    Stopped,
    Auth(ProviderError),
    Fatal(ProviderError),
    Failed(ProviderError),
    Lost(String),
}

#[async_trait]
impl ConnectionHook for ExtWsHook {
    fn fingerprint(&self, s: &ConnState) -> String {
        let mut caps = s.caps.clone();
        caps.sort();
        caps.dedup();
        format!(
            "{}\n{}\n{}\n{}",
            default_fingerprint(s),
            s.config
                .get(provider::URL)
                .and_then(Value::as_str)
                .unwrap_or_default(),
            s.config
                .get(provider::PIN)
                .and_then(Value::as_str)
                .unwrap_or_default(),
            caps.join(","),
        )
    }

    async fn run(&self, run: ConnRun) -> Result<(), AdapterError> {
        let conn = run.state.id.clone();
        let backoff = Backoff {
            base: RECONNECT_BASE,
            max: RECONNECT_MAX,
            factor: 2,
            jitter: Jitter::None,
            attempts: None,
            reset_after: Some(RECONNECT_SETTLED),
        };
        let mut attempt = 0u32;
        let mut failed = 0u32;
        loop {
            if run.stop.is_cancelled() {
                return Ok(());
            }
            let started = Instant::now();
            let end = self.once(&run).await;
            self.ext.set_live(&conn, None);
            let wait = match end {
                End::Stopped => return Ok(()),
                End::Auth(e) => {
                    tracing::warn!(conn, "ext_ws: re-authorization needed: {e}");
                    return Err(e.into());
                }
                End::Fatal(e) => {
                    tracing::warn!(conn, "ext_ws: cannot use channel.v2 service: {e}");
                    if run
                        .cx
                        .report_while_live(Health::Failed(e.to_string()))
                        .await
                        == LiveHealthOutcome::SkippedNotLive
                    {
                        return Ok(());
                    }
                    RECONNECT_MAX
                }
                End::Failed(e) => {
                    failed += 1;
                    tracing::info!(conn, failed, "ext_ws: dial failed: {e}");
                    if failed >= DIAL_FAIL_HEALTH_THRESHOLD
                        && run
                            .cx
                            .report_while_live(Health::Failed(e.to_string()))
                            .await
                            == LiveHealthOutcome::SkippedNotLive
                    {
                        return Ok(());
                    }
                    Jitter::Full.milliseconds(
                        backoff.supervised(&mut attempt, Duration::ZERO, &mut rand::rng()),
                        &mut rand::rng(),
                    )
                }
                End::Lost(why) => {
                    tracing::info!(conn, "ext_ws: channel.v2 session ended: {why}");
                    failed = 0;
                    Jitter::Full.milliseconds(
                        backoff.supervised(&mut attempt, started.elapsed(), &mut rand::rng()),
                        &mut rand::rng(),
                    )
                }
            };
            tokio::select! {
                _ = tokio::time::sleep(wait) => {}
                _ = run.stop.cancelled() => return Ok(()),
            }
        }
    }
}

impl ExtWsHook {
    async fn name_account(&self, run: &ConnRun, hello: &ChannelHello) {
        let display = hello
            .self_principal
            .display_name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let avatar_asset =
            crate::avatars::sanitize_avatar_asset_id(hello.self_principal.avatar_asset_id.as_ref())
                .map(|asset_id| steve_modules::accounts::AvatarAsset {
                    asset_id,
                    connection_id: run.state.id.clone(),
                    space_id: None,
                });
        if display.is_none() && avatar_asset.is_none() {
            return;
        }
        let (ws, conn) = (run.state.ws.clone(), run.state.id.clone());
        let conn_log = conn.clone();
        let e = steve_modules::accounts::Enrichment {
            name: display,
            avatar_asset,
            ..Default::default()
        };
        let r = self
            .channels
            .blocking(move |ch| {
                let hooks = ch.party_hooks();
                ch.store().write(|w| {
                    let Some(owner) = steve_store::connections::owner(w, &ws, &conn)? else {
                        return Ok(());
                    };
                    steve_modules::accounts::enrich(
                        w,
                        hooks,
                        &ws,
                        &owner.user,
                        &owner.account,
                        &e,
                    )?;
                    Ok::<_, ApiError>(())
                })
            })
            .await;
        if let Err(e) = r {
            tracing::warn!(conn = %conn_log, "ext_ws: account name enrichment failed: {e}");
        }
    }

    async fn keep_hello_meta(
        &self,
        run: &ConnRun,
        hello: &ChannelHello,
        manifest: Option<&crate::connector::Manifest>,
    ) {
        let platform = {
            let p = hello.platform_code.as_str().trim();
            if p.is_empty() || p == super::SYSTEM {
                Value::Null
            } else {
                Value::String(p.to_owned())
            }
        };
        let connector = manifest
            .and_then(|m| serde_json::to_value(m).ok())
            .unwrap_or(Value::Null);
        let messaging = Value::Bool(hello_has_messaging(hello));
        let cfg = run.cx.config();
        if cfg.get(provider::PLATFORM).unwrap_or(&Value::Null) == &platform
            && cfg.get("connector").unwrap_or(&Value::Null) == &connector
            && cfg.get(provider::CHANNEL_MESSAGING).unwrap_or(&Value::Null) == &messaging
        {
            return;
        }
        run.cx
            .connections()
            .update_config(&run.state.ws, &run.state.id, move |c| {
                c[provider::PLATFORM] = platform;
                c["connector"] = connector;
                c[provider::CHANNEL_MESSAGING] = messaging;
                true
            })
            .await;
    }

    async fn once(&self, run: &ConnRun) -> End {
        let driver = match self.ext.open(&run.cx).await {
            Ok(d) => d,
            Err(OpenFail::Auth(e)) => return End::Auth(e),
            Err(OpenFail::Fatal(e)) => return End::Fatal(e),
            Err(OpenFail::Transient(e)) => return End::Failed(e),
        };
        let hello = driver.handshake().clone();
        if let Err(e) = same_identity(run.cx.config(), &hello) {
            driver.close();
            return End::Auth(e);
        }

        if self.ext.claims_self() && hello.auth_state == AuthState::Ready {
            let info = self.ext.self_identity(&hello);
            if let Err(error) = run
                .cx
                .connections()
                .reclaim_self(&run.state.ws, &run.state.id, info)
                .await
            {
                tracing::debug!(
                    conn = %run.state.id,
                    %error,
                    "ext_ws: reclaim_self failed during reconnect (logged by connections service)"
                );
            }
        }

        let manifest = match fetch_connector_manifest(&driver, &hello).await {
            Ok(m) => m,
            Err(why) => {
                tracing::warn!(conn = %run.state.id, "ext_ws: connector manifest sync failed: {why}");
                None
            }
        };

        self.name_account(run, &hello).await;
        self.keep_hello_meta(run, &hello, manifest.as_ref()).await;
        ExtWs::remember_write_policy_if_ready(&run.cx, hello.auth_state, hello.write_policy).await;
        lift_connection_refusals_if_ready(
            &self.channels,
            &run.state.id,
            hello.auth_state,
            hello.write_policy,
        )
        .await;
        if hello.auth_state == AuthState::Ready {
            self.channels.wake_outbox_deferred();
        }

        let now = self.channels.now();
        let conn_id = run.state.id.clone();
        let _ = self
            .channels
            .blocking(move |ch| {
                if let Err(err) = ch.store().write(|w| {
                    steve_store::channel_spaces::registration::clear_membership_verified_for_connection(
                        w,
                        &conn_id,
                        now,
                    )?;
                    // Invalidate inside SQLite write lock (`store.write -> MemberSyncState`)
                    // before live inbound events flow on this fresh handshake.
                    ch.member_sync_cache().invalidate_connection(&conn_id);
                    Ok::<_, steve_store::StoreError>(())
                }) {
                    ch.member_sync_cache().invalidate_connection(&conn_id);
                    tracing::warn!(
                        conn = %conn_id,
                        "ext_ws: failed to clear membership verification before handshake: {err}"
                    );
                    return Err(err.into());
                }
                Ok(())
            })
            .await;

        if run.stop.is_cancelled() {
            driver.close();
            return End::Stopped;
        }

        // Report handshake health while the connection is still live before exposing `live` for
        // RPC reuse, and abort without publishing `live` if a concurrent `reauth` / `paused` /
        // `revoked` transition landed while opening or fetching the connector manifest.
        let outcome = match hello.auth_state {
            AuthState::Ready => run.cx.report_while_live(Health::Ok).await,
            AuthState::AuthRequired => {
                driver.close();
                return End::Auth(ProviderError::Auth(steve_i18n::t!(
                    "channels.ext_ws.unauthorized"
                )));
            }
            AuthState::Locked => {
                run.cx
                    .report_while_live(Health::Failed(steve_i18n::t!(
                        "channels.ext_ws.session_locked"
                    )))
                    .await
            }
            AuthState::Degraded => {
                run.cx
                    .report_while_live(Health::Failed(steve_i18n::t!(
                        "channels.ext_ws.session_degraded"
                    )))
                    .await
            }
        };
        if outcome == LiveHealthOutcome::SkippedNotLive || run.stop.is_cancelled() {
            driver.close();
            return End::Stopped;
        }

        let live = Arc::new(LiveV2Session::new(driver.clone(), manifest));
        self.ext.set_live(&run.state.id, Some(live));

        let session_cfg = V2SessionConfig {
            call_timeout: self.ext.timing.call,
            ..V2SessionConfig::default()
        };
        let driver_for_check = driver.clone();
        let res = crate::v2_session::run_v2_session_with_liveness(
            self.channels.clone(),
            run.state.ws.clone(),
            run.state.id.clone(),
            driver.clone(),
            session_cfg,
            run.stop.clone(),
            move || {
                driver_for_check.is_closed().then(|| {
                    driver_for_check
                        .close_reason()
                        .unwrap_or_else(|| "transport closed".to_owned())
                })
            },
        )
        .await;

        driver.close();
        if run.stop.is_cancelled() {
            return End::Stopped;
        }
        match res {
            Ok(()) => End::Stopped,
            Err(V2SessionError::AuthRevoked { .. }) => End::Auth(ProviderError::Auth(
                steve_i18n::t!("channels.ext_ws.unauthorized"),
            )),
            Err(V2SessionError::AccountModeConflict { .. })
            | Err(V2SessionError::AccountChanged { .. }) => End::Auth(ProviderError::Auth(
                steve_i18n::t!("channels.ext_ws.account_changed"),
            )),
            Err(V2SessionError::ConnectionNotFound { .. }) => End::Stopped,
            Err(V2SessionError::TransportClosed { reason, .. }) => End::Lost(reason),
            Err(err) => End::Lost(err.to_string()),
        }
    }
}

/// Lifts connection-wide (and for `Allowed`, per-target) `chan_write_blocks` only once the driver
/// reports an authoritative `AuthState::Ready` snapshot.
pub(crate) fn lift_connection_refusals_in_store(
    store: &steve_store::Store,
    conn: &str,
    auth_state: AuthState,
    policy: WritePolicy,
) {
    if auth_state != AuthState::Ready {
        tracing::debug!(
            conn = %conn,
            auth_state = ?auth_state,
            policy = provider::write_policy_name(policy),
            "ext_ws: keeping chan_write_blocks intact while auth_state is not ready"
        );
        return;
    }
    if policy == WritePolicy::Forbidden {
        return;
    }
    let every = policy == WritePolicy::Allowed;
    match store.write(|w| -> crate::ChannelResult<bool> {
        Ok(crate::write_blocks::lift_connection(w, conn, every)?)
    }) {
        Ok(true) => tracing::info!(
            conn = %conn,
            policy = provider::write_policy_name(policy),
            lifted_target_blocks = every,
            "ext_ws: writes allowed again"
        ),
        Ok(false) => {}
        Err(e) => {
            tracing::warn!(conn = %conn, "ext_ws: refused writes not lifted: {e}")
        }
    }
}

pub(crate) async fn lift_connection_refusals_if_ready(
    channels: &Channels,
    conn: &str,
    auth_state: AuthState,
    policy: WritePolicy,
) {
    if auth_state != AuthState::Ready {
        tracing::debug!(
            conn = %conn,
            auth_state = ?auth_state,
            policy = provider::write_policy_name(policy),
            "ext_ws: keeping chan_write_blocks intact while auth_state is not ready"
        );
        return;
    }
    if policy == WritePolicy::Forbidden {
        return;
    }
    let conn_owned = conn.to_owned();
    if let Err(e) = channels
        .blocking(move |ch| {
            lift_connection_refusals_in_store(ch.store(), &conn_owned, auth_state, policy);
            Ok(())
        })
        .await
    {
        tracing::warn!(conn = %conn, "ext_ws: refused writes task failed: {e}");
    }
}
