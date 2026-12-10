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

use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use steve_channel_api::{
    AccountMode, AckBatchReq, AuthState, CapabilityKey, ChannelDriver, ChannelError,
    ChannelErrorCode, ChannelHello, ConfigureCapabilitiesReq, DepartmentRef, GapScope,
    IdentityKeyKind, MAX_DEPT_CHAIN_DEPTH, MAX_DIRECT_REPORTS_SEED, MAX_REPORTING_CHAIN_HOPS,
    OrgMemberProfile, OrgPersonRecord, RemoteSpaceId, StreamGapEvent, StreamGapReason,
    SubscribeFrom, SubscribeReq, SyncCursor, TenantInfo, TenantKind, TimestampMs,
};
use steve_modules::accounts::{
    AvatarAsset, CHANNEL_TENANT_SYSTEM, Enrichment, ExtraHandle, TenantHint, enrich,
    tenant_org_in_system,
};
use steve_store::connections::v2::{self as conn_v2, SaveConnectionV2Outcome};
use steve_store::profile::{ProfileFactKey, ProfileFactRow, ProfileFacts};
use steve_store::{Accounts, channel_positions, channel_spaces, connections};
use steve_types::{ProfileFactOrigin, ProfileFieldClass, ProfileFieldWriter, ProfileWorkLocation};
use tokio_util::sync::CancellationToken;

use crate::Channels;
use crate::channel::HandleRef;
use crate::drivers::BoundDriver;
use crate::inbound::{facts_system, identify_handle_as};
use crate::inbound_v2::{self, InboundV2Outcome};

/// Connection capability flag gating `channel.v2` organization/directory sync (`connections.caps`).
pub const DIRECTORY_READ_CAP: &str = "directory.read";

/// Minimum cooldown between automatic `directory.self_context` syncs across reconnects on the same
/// connection (5 minutes).
pub const V2_DIRECTORY_SYNC_COOLDOWN: Duration = Duration::from_secs(300);

/// HTTP status threshold at or above which typed API errors are treated as transient/recoverable.
const HTTP_SERVER_ERROR_MIN: u16 = 500;
/// HTTP status for rate limiting, treated as transient/recoverable for inbound delivery.
const HTTP_TOO_MANY_REQUESTS: u16 = 429;

static LAST_DIRECTORY_SYNC: LazyLock<Mutex<HashMap<String, Instant>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn lock_dir_sync() -> std::sync::MutexGuard<'static, HashMap<String, Instant>> {
    LAST_DIRECTORY_SYNC
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

fn directory_sync_in_cooldown(connection_id: &str) -> bool {
    lock_dir_sync()
        .get(connection_id)
        .is_some_and(|last| last.elapsed() < V2_DIRECTORY_SYNC_COOLDOWN)
}

fn mark_directory_sync_ran(connection_id: &str) {
    lock_dir_sync().insert(connection_id.to_owned(), Instant::now());
}

/// Maps Hub-managed `connections.caps` flags into the `channel.v2` [`CapabilityKey`] allowlist
/// enforced on [`BoundDriver`] and pushed via `capabilities.configure`.
pub fn enabled_capabilities_from_connection_caps(caps: &[String]) -> BTreeSet<CapabilityKey> {
    let mut allow = BTreeSet::from([
        CapabilityKey::Threads,
        CapabilityKey::ReplyQuote,
        CapabilityKey::RichText,
        CapabilityKey::Attachments,
        CapabilityKey::Cards,
        CapabilityKey::Editing,
        CapabilityKey::Deletion,
        CapabilityKey::Reactions,
        CapabilityKey::ReadState,
        CapabilityKey::History,
        CapabilityKey::Audience,
        CapabilityKey::Interactivity,
        CapabilityKey::Signals,
        CapabilityKey::NativeLinks,
        CapabilityKey::LiveTurn,
    ]);
    if caps.iter().any(|c| c == DIRECTORY_READ_CAP) {
        allow.insert(CapabilityKey::Directory);
    }
    allow
}

/// Synchronizes a live [`BoundDriver`]'s capability allowlist from persisted `connections.caps`
/// and pushes `capabilities.configure` to the remote plugin (best-effort within `timeout`).
pub async fn sync_connection_capabilities(
    ch: &Channels,
    ws: &str,
    connection_id: &str,
    timeout: Duration,
) -> Result<(), V2SessionError> {
    let Some(bound) = ch.drivers().get(connection_id) else {
        return Ok(());
    };
    let conn_caps = ch.store().read(|r| {
        Ok::<_, steve_store::StoreError>(
            steve_store::Connections(r)
                .get(connection_id)?
                .filter(|rc| rc.workspace_id == ws)
                .map(|rc| rc.caps)
                .unwrap_or_default(),
        )
    })?;
    apply_connection_capabilities(&bound, connection_id, &conn_caps, timeout).await;
    Ok(())
}

async fn push_connection_capabilities(
    bound: &BoundDriver,
    connection_id: &str,
    allow: BTreeSet<CapabilityKey>,
    timeout: Duration,
) {
    let req = ConfigureCapabilitiesReq {
        enabled_capabilities: allow.into_iter().collect(),
    };
    match tokio::time::timeout(timeout, bound.driver().configure_capabilities(req)).await {
        Ok(Ok(updated)) => {
            bound.update_capabilities(updated);
        }
        Ok(Err(err)) => {
            tracing::debug!(
                connection = connection_id,
                code = err.code.as_code(),
                "channel.v2 capabilities.configure skipped by plugin: {err}"
            );
        }
        Err(_) => {
            tracing::warn!(
                connection = connection_id,
                "channel.v2 capabilities.configure timed out"
            );
        }
    }
}

async fn apply_connection_capabilities(
    bound: &BoundDriver,
    connection_id: &str,
    conn_caps: &[String],
    timeout: Duration,
) {
    let allow = enabled_capabilities_from_connection_caps(conn_caps);
    bound.set_enabled_capabilities(Some(allow.clone()));
    push_connection_capabilities(bound, connection_id, allow, timeout).await;
}

/// Stable `chan_cursors.container` key storing the `channel.v2` opaque stream `SyncCursor`.
pub const V2_CURSOR_CONTAINER: &str = "channel_v2_stream";

/// Initial reconnect delay after a transient stream or RPC failure.
pub const V2_RECONNECT_BASE: Duration = Duration::from_secs(1);

/// Maximum reconnect backoff ceiling.
pub const V2_RECONNECT_MAX: Duration = Duration::from_secs(60);

/// Per-RPC deadline for handshake, subscribe, ack, and history backfill calls.
pub const V2_CALL_TIMEOUT: Duration = Duration::from_secs(15);

/// Bounded per-call timeout for inline `channel.v2` inbound `get_space` metadata prefetches so a
/// stalled remote gateway cannot stall a connection's serial event stream by multiples of `V2_CALL_TIMEOUT`.
pub const V2_SPACE_PREFETCH_TIMEOUT: Duration = Duration::from_secs(3);

/// Short negative/empty-name cooldown TTL keyed by `(connection_id, space_id)` after a failed,
/// timed-out, mismatched, unsupported, or empty-name inbound `get_space` prefetch.
pub const V2_SPACE_PREFETCH_COOLDOWN: Duration = Duration::from_secs(60);

/// Long negative cooldown TTL keyed by `(connection_id, space_id)` after a `get_space` call
/// succeeds (`Ok`) for a group space that carries no valid `avatar_asset_id`. Cleared immediately
/// on `SpaceUpdated(AvatarChanged | Joined | MetadataChanged | Unarchived)`.
pub const V2_GROUP_AVATAR_ABSENT_TTL: Duration = Duration::from_secs(6 * 60 * 60);

/// Maximum concurrent background `channel.v2` group-avatar `get_space` backfill tasks across all
/// connections so multi-group message bursts cannot queue unbounded RPC fan-out.
pub const V2_GROUP_AVATAR_BACKFILL_CONCURRENCY: usize = 4;

/// Failure/incomplete cooldown TTL keyed by `(connection_id, space_id)` after a `channel.v2`
/// `list_members` sync fails, times out, or returns an incomplete/truncated snapshot (10 minutes
/// rather than 60 s so large or flapping groups do not repeatedly storm the gateway). Cleared
/// immediately on `MembershipChanged` and `SpaceUpdated(Joined | Unarchived |
/// ExternalBoundaryChanged | MetadataChanged)`.
pub const V2_MEMBER_SYNC_FAILURE_COOLDOWN: Duration = Duration::from_secs(10 * 60);

/// Maximum concurrent background `channel.v2` member-sync tasks for non-DM spaces (groups,
/// channels, forums) across all connections.
pub const V2_MEMBER_SYNC_CONCURRENCY: usize = 4;

/// Separate bounded concurrency pool for `channel.v2` DM member-sync tasks so saturated
/// multi-page big-group syncs cannot starve urgent 1:1 DM audience verification.
pub const V2_DM_MEMBER_SYNC_CONCURRENCY: usize = 2;

/// Maximum time the serial live `channel.v2` inbound loop may wait for an in-flight DM member
/// sync before proceeding fail-closed (`SpaceOnly`) for the current message while the single-flight
/// task finishes in the background.
pub const V2_MEMBER_SYNC_INLINE_WAIT: Duration = Duration::from_secs(2);

/// Overall wall-clock deadline across `get_space` + all paginated `list_members` RPCs in one
/// `channel.v2` member sync so a slow multi-page group cannot hold a concurrency slot for
/// `V2_MEMBER_SYNC_MAX_PAGES * V2_CALL_TIMEOUT` (300 s).
pub const V2_MEMBER_SYNC_TOTAL_TIMEOUT: Duration = Duration::from_secs(30);

/// Maximum messages requested per `list_history` page during bounded `StreamGap` backfill.
pub const V2_GAP_BACKFILL_PAGE_LIMIT: u32 = 50;

/// Maximum `list_history` pages fetched per space per `StreamGap` event.
pub const V2_GAP_BACKFILL_MAX_PAGES: usize = 5;

/// Maximum spaces backfilled for a single `GapScope::All` stream gap or `cursor_reset` event.
/// Sized at 500 so personal accounts with 200–300+ active groups/DMs are all covered rather than
/// truncating past the 20th most recent space.
pub const V2_GAP_BACKFILL_MAX_SPACES: usize = 500;

/// Pacing pause between consecutive spaces inside a background gap backfill run (50ms) so multi-hundred-space catch-ups avoid bursting upstream plugin/platform rate limits.
pub const V2_GAP_BACKFILL_SPACE_PACING: Duration = Duration::from_millis(50);

/// Total `list_history` RPC budget across a single background gap backfill run (1,000 requests), preventing runaway page loops on `GapScope::All`.
pub const V2_GAP_BACKFILL_MAX_REQUESTS: usize = 1_000;

/// Total wall-clock time budget for one background gap backfill run (5 minutes).
pub const V2_GAP_BACKFILL_MAX_DURATION: Duration = Duration::from_secs(5 * 60);

/// Initial exponential backoff when background gap backfill hits `RateLimited` (2 seconds).
pub const V2_GAP_BACKFILL_RATE_LIMIT_BACKOFF_BASE: Duration = Duration::from_secs(2);

/// Maximum exponential backoff ceiling for consecutive `RateLimited` responses during gap backfill (30 seconds).
pub const V2_GAP_BACKFILL_RATE_LIMIT_BACKOFF_MAX: Duration = Duration::from_secs(30);

/// Consecutive `RateLimited` space failures tolerated before circuit-breaking the current gap backfill run (3).
pub const V2_GAP_BACKFILL_MAX_CONSECUTIVE_RATE_LIMITS: usize = 3;

/// Minimum elapsed outage since an initial `NULL`-token connection baseline was saved before a reconnect triggers `cursor_reset` gap backfill (60 seconds). Prevents short config/pause reconnects on fresh/quiet connections from issuing unneeded `list_history` scans.
pub const V2_BASELINE_RECONNECT_MIN_GAP: Duration = Duration::from_secs(60);

/// Fallback lookback window used when `subscribe(Resume)` fails with `CursorUnknown`/`CursorTooOld`
/// and no prior `chan_cursors.updated` baseline exists (15 minutes).
pub const V2_CURSOR_RESET_DEFAULT_LOOKBACK_MS: i64 = 15 * 60_000;

/// Safety overlap subtracted from `chan_cursors.updated` on `cursor_reset` backfill (60 seconds)
/// to absorb clock skew and event-delivery boundaries.
pub const V2_CURSOR_RESET_OVERLAP_MS: i64 = 60_000;

/// Hard upper bound on `cursor_reset` lookback depth (24 hours) so long-dormant connections
/// bound reconnect backfill work while relying on on-demand space sync for older openings.
pub const V2_CURSOR_RESET_MAX_LOOKBACK_MS: i64 = 24 * 60 * 60_000;

/// Computes the inclusive start timestamp (`from_ms`) for `cursor_reset` gap backfill from the
/// persisted cursor's previous `updated` timestamp, bounded by [`V2_CURSOR_RESET_MAX_LOOKBACK_MS`].
pub fn compute_cursor_reset_from_ms(last_cursor_updated_ms: Option<i64>, now_ms: i64) -> i64 {
    let floor = now_ms
        .saturating_sub(V2_CURSOR_RESET_MAX_LOOKBACK_MS)
        .max(0);
    match last_cursor_updated_ms {
        Some(ts) if ts > 0 && ts <= now_ms => {
            ts.saturating_sub(V2_CURSOR_RESET_OVERLAP_MS).max(floor)
        }
        _ => now_ms
            .saturating_sub(V2_CURSOR_RESET_DEFAULT_LOOKBACK_MS)
            .max(floor),
    }
}

/// Tunable bounds for [`run_v2_session`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct V2SessionConfig {
    pub reconnect_base: Duration,
    pub reconnect_max: Duration,
    pub call_timeout: Duration,
    pub gap_page_limit: u32,
    pub gap_max_pages: usize,
    pub gap_max_spaces: usize,
    pub gap_space_pacing: Duration,
    pub gap_max_requests: usize,
    pub gap_max_duration: Duration,
    pub gap_rate_limit_backoff_base: Duration,
    pub gap_rate_limit_backoff_max: Duration,
    pub gap_max_consecutive_rate_limits: usize,
    pub baseline_reconnect_min_gap: Duration,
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
            gap_space_pacing: V2_GAP_BACKFILL_SPACE_PACING,
            gap_max_requests: V2_GAP_BACKFILL_MAX_REQUESTS,
            gap_max_duration: V2_GAP_BACKFILL_MAX_DURATION,
            gap_rate_limit_backoff_base: V2_GAP_BACKFILL_RATE_LIMIT_BACKOFF_BASE,
            gap_rate_limit_backoff_max: V2_GAP_BACKFILL_RATE_LIMIT_BACKOFF_MAX,
            gap_max_consecutive_rate_limits: V2_GAP_BACKFILL_MAX_CONSECUTIVE_RATE_LIMITS,
            baseline_reconnect_min_gap: V2_BASELINE_RECONNECT_MIN_GAP,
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
    #[error("channel account changed on connection {connection_id}: {detail}")]
    AccountChanged {
        connection_id: String,
        detail: String,
    },
    #[error("channel transport closed on connection {connection_id}: {reason}")]
    TransportClosed {
        connection_id: String,
        reason: String,
    },
}

/// Fallback labels recorded on directory-enriched accounts and enterprise tenant records when a
/// plugin omits `platform_code`.
const V2_DIRECTORY_SOURCE_LABEL: &str = "企业目录";
const V2_TENANT_SYSTEM_LABEL: &str = "渠道企业组织";
const V2_TENANT_SOURCE_LABEL: &str = "渠道企业租户";

fn v2_directory_source_label(platform_code: &str) -> String {
    let code = platform_code.trim();
    if code.is_empty() {
        V2_DIRECTORY_SOURCE_LABEL.to_owned()
    } else {
        format!("{code} {V2_DIRECTORY_SOURCE_LABEL}")
    }
}

fn v2_tenant_source_label(platform_code: &str) -> String {
    let code = platform_code.trim();
    if code.is_empty() {
        V2_TENANT_SOURCE_LABEL.to_owned()
    } else {
        format!("{code} {V2_TENANT_SOURCE_LABEL}")
    }
}

fn format_dept_chain(chain: &[DepartmentRef]) -> Option<String> {
    let joined = chain
        .iter()
        .take(MAX_DEPT_CHAIN_DEPTH)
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
    now_ms: i64,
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
    let tenant_source_label = v2_tenant_source_label(hello.platform_code.as_str());
    let org_id = match tenant_org_in_system(
        w,
        ws,
        &owner.user,
        CHANNEL_TENANT_SYSTEM,
        V2_TENANT_SYSTEM_LABEL,
        &tenant_source_label,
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
    let provides_work_location = hello
        .capabilities
        .directory
        .spec()
        .is_some_and(|d| d.provides_work_location);
    enrich_owner_org_profile(
        w,
        ch,
        ws,
        &owner.user,
        &owner.account,
        &org_id,
        hello.self_org_profile.as_ref(),
        provides_work_location,
        None,
        now_ms,
    );
    Some(org_id)
}

#[allow(clippy::too_many_arguments)]
fn enrich_owner_org_profile(
    w: &mut steve_store::W<'_>,
    ch: &Channels,
    ws: &str,
    actor: &str,
    account_id: &str,
    org_id: &str,
    profile: Option<&OrgMemberProfile>,
    provides_work_location: bool,
    manager_name: Option<&str>,
    now_ms: i64,
) {
    let dept = profile.and_then(|p| format_dept_chain(&p.department_chain));
    let title = profile
        .and_then(|p| p.title.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let has_title_or_dept = title.is_some() || dept.is_some();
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

    let is_owner_contact = Accounts(w)
        .get(account_id)
        .ok()
        .flatten()
        .and_then(|acc| w.contacts().current_party(&acc.party_id).ok().flatten())
        .is_some_and(|party| party.status == "active" && party.kind == "contact");
    if !is_owner_contact {
        return;
    }

    if has_title_or_dept {
        metrics::counter!(
            "steve_profile_field_updates_total",
            "class" => ProfileFieldClass::Deterministic.as_str(),
            "writer" => ProfileFieldWriter::DirectorySync.as_str(),
        )
        .increment(1);
    }

    if let Some(p) = profile {
        let dept_chain: Vec<String> = p
            .department_chain
            .iter()
            .map(|d| d.name.trim())
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect();
        if !dept_chain.is_empty()
            && let Ok(value_json) = serde_json::to_string(&dept_chain)
        {
            match ProfileFacts(w).upsert_if_not_owner_explicit(&ProfileFactRow {
                workspace_id: ws.to_owned(),
                user_id: actor.to_owned(),
                field: ProfileFactKey::DirectoryDepartmentChain,
                origin_class: ProfileFactOrigin::DirectorySync,
                value_json,
                computed_at: now_ms,
                sample_days: 0,
                updated_at: now_ms,
            }) {
                Ok(true) => {
                    metrics::counter!(
                        "steve_profile_field_updates_total",
                        "class" => ProfileFieldClass::Deterministic.as_str(),
                        "writer" => ProfileFieldWriter::DirectorySync.as_str(),
                    )
                    .increment(1);
                }
                Ok(false) => {}
                Err(err) => tracing::warn!("directory dept chain profile fact failed: {err}"),
            }
        }

        if provides_work_location {
            let clean_loc = p.work_location.as_ref().and_then(|loc| {
                let converted = ProfileWorkLocation {
                    city: loc
                        .city
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned),
                    region: loc
                        .region
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned),
                    country_code: loc
                        .country_code
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned),
                    site: loc
                        .site
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned),
                };
                (!converted.is_empty()).then_some(converted)
            });
            match clean_loc {
                Some(loc) => {
                    if let Ok(value_json) = serde_json::to_string(&loc) {
                        match ProfileFacts(w).upsert_if_not_owner_explicit(&ProfileFactRow {
                            workspace_id: ws.to_owned(),
                            user_id: actor.to_owned(),
                            field: ProfileFactKey::DirectoryWorkLocation,
                            origin_class: ProfileFactOrigin::DirectorySync,
                            value_json,
                            computed_at: now_ms,
                            sample_days: 0,
                            updated_at: now_ms,
                        }) {
                            Ok(true) => {
                                metrics::counter!(
                                    "steve_profile_field_updates_total",
                                    "class" => ProfileFieldClass::Deterministic.as_str(),
                                    "writer" => ProfileFieldWriter::DirectorySync.as_str(),
                                )
                                .increment(1);
                            }
                            Ok(false) => {}
                            Err(err) => {
                                tracing::warn!("directory work_location fact failed: {err}")
                            }
                        }
                    }
                }
                None => {
                    match ProfileFacts(w).delete_if_not_owner_explicit(
                        ws,
                        actor,
                        ProfileFactKey::DirectoryWorkLocation,
                    ) {
                        Ok(true) => {
                            metrics::counter!(
                                "steve_profile_field_updates_total",
                                "class" => ProfileFieldClass::Deterministic.as_str(),
                                "writer" => ProfileFieldWriter::DirectorySync.as_str(),
                            )
                            .increment(1);
                        }
                        Ok(false) => {}
                        Err(err) => {
                            tracing::warn!("clear directory work_location fact failed: {err}")
                        }
                    }
                }
            }
        } else if p.work_location.is_some() {
            tracing::warn!(
                account = account_id,
                "directory plugin emitted work_location without provides_work_location capability; ignoring"
            );
        }
    }

    if let Some(mgr) = manager_name.map(str::trim).filter(|s| !s.is_empty())
        && let Ok(value_json) = serde_json::to_string(mgr)
    {
        match ProfileFacts(w).upsert_if_not_owner_explicit(&ProfileFactRow {
            workspace_id: ws.to_owned(),
            user_id: actor.to_owned(),
            field: ProfileFactKey::DirectoryManager,
            origin_class: ProfileFactOrigin::DirectorySync,
            value_json,
            computed_at: now_ms,
            sample_days: 0,
            updated_at: now_ms,
        }) {
            Ok(true) => {
                metrics::counter!(
                    "steve_profile_field_updates_total",
                    "class" => ProfileFieldClass::Deterministic.as_str(),
                    "writer" => ProfileFieldWriter::DirectorySync.as_str(),
                )
                .increment(1);
            }
            Ok(false) => {}
            Err(err) => tracing::warn!("directory manager profile fact failed: {err}"),
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn enrich_org_person(
    w: &mut steve_store::W<'_>,
    ch: &Channels,
    ws: &str,
    connection_id: &str,
    actor: &str,
    system_id: &str,
    realm: &str,
    source_label: &str,
    own_tenant_key: &str,
    org_id: &str,
    person: &OrgPersonRecord,
) -> bool {
    if !person.active {
        return false;
    }
    if person.validate().is_err() {
        tracing::warn!(
            connection = connection_id,
            principal = %person.principal.id,
            "v2 directory person failed contract validation; skipping"
        );
        return false;
    }
    // B9: Always verify `person.tenant_key` against the connection's authoritative tenant key
    // (which falls back to `hello.realm` when `tenant_key` is omitted), rejecting both mismatched
    // and missing tenant keys so cross-tenant records cannot slip in.
    if person.tenant_key.as_ref().map(|k| k.as_str()) != Some(own_tenant_key) {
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
        source_label,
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
    // B6: Persist validated opaque `avatar_asset_id` for same-origin Hub proxying
    // (`/api/parties/{id}/avatar`); never persist raw third-party `avatar_url`.
    let avatar_asset = crate::avatars::sanitize_avatar_asset_id(
        person.principal.avatar_asset_id.as_ref(),
    )
    .map(|asset_id| AvatarAsset {
        asset_id,
        connection_id: connection_id.to_owned(),
        space_id: None,
    });
    let e = Enrichment {
        name: name.map(str::to_owned),
        handles: extra_handles,
        email,
        avatar_url: None,
        avatar_asset,
        org_id: Some(org_id.to_owned()),
        dept: format_dept_chain(&person.department_chain),
        title: person
            .title
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned),
        directory: true,
        source_label: Some(source_label.to_owned()),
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
/// `TenantInfo` + enterprise `org_party_id` (gated by `directory.read`) + `ChannelCapabilities`,
/// registers the [`BoundDriver`] in `ch.drivers()`, and applies the Hub capability allowlist.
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
    hello.validate().map_err(|source| V2SessionError::Driver {
        op: "hello",
        source,
    })?;

    let now = ch.now();
    let (outcome, conn_caps, is_ext_ws) = ch.store().write(
        |w| -> steve_store::Result<(SaveConnectionV2Outcome, Vec<String>, bool)> {
            let Some(existing) = conn_v2::load_state(w, ws, connection_id)? else {
                return Ok((SaveConnectionV2Outcome::NotFound, Vec::new(), false));
            };
            if let Some(locked) = existing.account_mode
                && locked != hello.account_mode
            {
                return Ok((
                    SaveConnectionV2Outcome::AccountModeConflict {
                        locked,
                        attempted: hello.account_mode,
                    },
                    Vec::new(),
                    false,
                ));
            }
            let conn_row = steve_store::Connections(w)
                .get(connection_id)?
                .filter(|rc| rc.workspace_id == ws);
            let is_ext_ws = conn_row.as_ref().is_some_and(|rc| {
                matches!(
                    rc.adapter.as_str(),
                    crate::adapters::ext_ws::ADAPTER | crate::adapters::ext_ws::BOT_ADAPTER
                )
            });
            let conn_caps = conn_row.map(|rc| rc.caps).unwrap_or_default();
            let directory_enabled = conn_caps.iter().any(|c| c == DIRECTORY_READ_CAP);
            let org_party_id = if directory_enabled {
                sync_enterprise_handshake_org(w, ch, ws, connection_id, &hello, now)
            } else if hello.tenant.kind == TenantKind::Enterprise {
                existing.org_party_id.clone()
            } else {
                None
            };
            let saved = conn_v2::save_state(
                w,
                ws,
                connection_id,
                hello.account_mode,
                &hello.tenant,
                org_party_id.as_deref(),
                &hello.capabilities,
                now,
            )?;
            Ok((saved, conn_caps, is_ext_ws))
        },
    )?;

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

    let allow = enabled_capabilities_from_connection_caps(&conn_caps);
    let bound = Arc::new(BoundDriver::new(connection_id, driver, hello));
    bound.set_enabled_capabilities(Some(allow.clone()));
    ch.drivers().register_bound(Arc::clone(&bound));

    struct RegisterRollbackGuard<'a> {
        drivers: &'a crate::drivers::DriverRegistry,
        connection_id: &'a str,
        bound: Arc<BoundDriver>,
        armed: bool,
    }
    impl Drop for RegisterRollbackGuard<'_> {
        fn drop(&mut self) {
            if self.armed {
                self.drivers.unregister_if(self.connection_id, &self.bound);
            }
        }
    }

    let mut rollback = RegisterRollbackGuard {
        drivers: ch.drivers(),
        connection_id,
        bound: Arc::clone(&bound),
        armed: true,
    };
    push_connection_capabilities(&bound, connection_id, allow, timeout).await;
    let effective_hello = bound.effective_hello();
    if effective_hello.auth_state == steve_channel_api::AuthState::Ready {
        if is_ext_ws && let Ok(cx) = ch.connections().cx_for(ws, connection_id, None) {
            crate::adapters::ext_ws::ExtWs::remember_write_policy_if_ready(
                &cx,
                effective_hello.auth_state,
                effective_hello.write_policy,
            )
            .await;
        }
        crate::adapters::ext_ws::lift_connection_refusals_if_ready(
            ch,
            connection_id,
            effective_hello.auth_state,
            effective_hello.write_policy,
        )
        .await;
        ch.wake_outbox_deferred();
    }
    rollback.armed = false;
    Ok(bound)
}

/// Synchronizes Layer-1 bounded organization context (`directory.self_context`: own enterprise
/// org, self profile, upward reporting chain capped at [`MAX_REPORTING_CHAIN_HOPS`], and direct
/// reports capped at [`MAX_DIRECT_REPORTS_SEED`]).
///
/// Strictly gated by `connections.caps` (`directory.read`), `bound.effective_hello()`,
/// `TenantKind::Enterprise`, `supports_self_context`, and full contract validation
/// (`validate_directory_self_context` locking `ctx.tenant.tenant_key == hello.tenant.tenant_key`).
pub async fn sync_enterprise_directory_anchor(
    ch: &Channels,
    ws: &str,
    connection_id: &str,
    bound: &BoundDriver,
    timeout: Duration,
) -> usize {
    let dir_enabled = ch
        .store()
        .read(|r| connections::lifecycle::has_enabled_cap(r, connection_id, DIRECTORY_READ_CAP))
        .unwrap_or(false);
    if !dir_enabled {
        metrics::counter!(
            "steve_channel_v2_directory_sync_total",
            "result" => "disabled",
        )
        .increment(1);
        return 0;
    }

    let hello = bound.effective_hello();
    if hello.tenant.kind != TenantKind::Enterprise {
        metrics::counter!(
            "steve_channel_v2_directory_sync_total",
            "result" => "skipped_non_enterprise",
        )
        .increment(1);
        return 0;
    }
    if !hello
        .capabilities
        .directory
        .spec()
        .is_some_and(|d| d.supports_self_context)
    {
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

    if let Err(err) = steve_channel_wire::validate_directory_self_context(&ctx, &hello) {
        tracing::warn!(
            connection = connection_id,
            code = err.code.as_code(),
            "channel.v2 directory.self_context rejected by contract validation: {err}"
        );
        metrics::counter!(
            "steve_channel_v2_directory_sync_total",
            "result" => "invalid",
        )
        .increment(1);
        return 0;
    }

    if ctx.tenant.kind != TenantKind::Enterprise {
        metrics::counter!(
            "steve_channel_v2_directory_sync_total",
            "result" => "skipped_non_enterprise",
        )
        .increment(1);
        return 0;
    }

    let now = ch.now();
    let write_res = ch.store().write(|w| -> steve_store::Result<usize> {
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
        let tenant_source_label = v2_tenant_source_label(hello.platform_code.as_str());
        let dir_source_label = v2_directory_source_label(hello.platform_code.as_str());
        let org_id = match tenant_org_in_system(
            w,
            ws,
            &owner.user,
            CHANNEL_TENANT_SYSTEM,
            V2_TENANT_SYSTEM_LABEL,
            &tenant_source_label,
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
            &bound.hello().capabilities,
            now,
        )?;
        let provides_work_location = bound
            .hello()
            .capabilities
            .directory
            .spec()
            .is_some_and(|d| d.provides_work_location);
        let manager_name = ctx
            .manager_chain
            .first()
            .and_then(|m| m.principal.display_name.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty());
        enrich_owner_org_profile(
            w,
            ch,
            ws,
            &owner.user,
            &owner.account,
            &org_id,
            Some(&ctx.self_profile),
            provides_work_location,
            manager_name,
            now,
        );
        let own_key = ctx
            .tenant
            .tenant_key
            .as_ref()
            .or(hello.tenant.tenant_key.as_ref())
            .map(|k| k.as_str())
            .filter(|k| !k.trim().is_empty())
            .unwrap_or_else(|| hello.realm.as_str());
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
                &dir_source_label,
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
                &dir_source_label,
                own_key,
                &org_id,
                rep,
            ) {
                count += 1;
            }
        }
        Ok(count)
    });

    match write_res {
        Ok(synced) => {
            mark_directory_sync_ran(connection_id);
            metrics::counter!(
                "steve_channel_v2_directory_sync_total",
                "result" => "ok",
            )
            .increment(1);
            synced
        }
        Err(e) => {
            tracing::warn!(
                connection = connection_id,
                "v2 directory anchor write failed: {e}"
            );
            metrics::counter!(
                "steve_channel_v2_directory_sync_total",
                "result" => "error",
            )
            .increment(1);
            0
        }
    }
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

fn clear_connection_membership_verified(ch: &Channels, connection_id: &str) {
    let now = ch.now();
    if let Err(err) = ch.store().write(|w| {
        channel_spaces::registration::clear_membership_verified_for_connection(
            w,
            connection_id,
            now,
        )?;
        // Invalidate inside the SQLite write lock (lock order: store.write -> MemberSyncState)
        // so no pre-reset background member sync can commit a stale snapshot afterward.
        ch.member_sync_cache().invalidate_connection(connection_id);
        Ok::<_, steve_store::StoreError>(())
    }) {
        ch.member_sync_cache().invalidate_connection(connection_id);
        tracing::warn!(
            connection = connection_id,
            "channel.v2 failed to clear membership verification on connection reset: {err}"
        );
    }
}

fn is_recoverable_inbound_error(err: &crate::ChannelError) -> bool {
    match err {
        steve_modules::ApiError::Internal(_) | steve_modules::ApiError::Gateway(_) => true,
        steve_modules::ApiError::Typed(e) => {
            let status = e.code.http_status();
            status >= HTTP_SERVER_ERROR_MIN || status == HTTP_TOO_MANY_REQUESTS
        }
        steve_modules::ApiError::Invalid(_)
        | steve_modules::ApiError::Rule(_)
        | steve_modules::ApiError::NotFound(_)
        | steve_modules::ApiError::Forbidden(_)
        | steve_modules::ApiError::Conflict(_)
        | steve_modules::ApiError::Unauthenticated => false,
    }
}

fn dead_letter_reason(err: &crate::ChannelError) -> &'static str {
    match err {
        steve_modules::ApiError::Invalid(_) => "invalid_envelope",
        steve_modules::ApiError::Rule(_) => "rule_rejected",
        steve_modules::ApiError::NotFound(_) => "target_not_found",
        steve_modules::ApiError::Forbidden(_) => "forbidden",
        steve_modules::ApiError::Conflict(_) => "conflict",
        steve_modules::ApiError::Unauthenticated => "unauthenticated",
        steve_modules::ApiError::Typed(_) => "typed_rejected",
        steve_modules::ApiError::Internal(_) | steve_modules::ApiError::Gateway(_) => "internal",
    }
}

fn terminal_subscribe_error(connection_id: &str, err: &ChannelError) -> Option<V2SessionError> {
    match err.code {
        ChannelErrorCode::AuthRevoked | ChannelErrorCode::AuthExpired => {
            Some(V2SessionError::AuthRevoked {
                connection_id: connection_id.to_owned(),
            })
        }
        ChannelErrorCode::AccountChanged => Some(V2SessionError::AccountChanged {
            connection_id: connection_id.to_owned(),
            detail: err.to_string(),
        }),
        _ => None,
    }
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

    struct SessionExitGuard {
        ch: Channels,
        connection_id: String,
        bound: Arc<BoundDriver>,
        session_cancel: CancellationToken,
    }
    impl Drop for SessionExitGuard {
        fn drop(&mut self) {
            self.session_cancel.cancel();
            let removed_self = self
                .ch
                .drivers()
                .unregister_if(&self.connection_id, &self.bound)
                .is_some();
            self.ch
                .member_sync_cache()
                .invalidate_connection(&self.connection_id);
            if removed_self {
                self.ch.live_turns().drop_connection(&self.connection_id);
            }
        }
    }

    let session_cancel = cancel.child_token();
    let _cleanup_on_exit = SessionExitGuard {
        ch: ch.clone(),
        connection_id: connection_id.clone(),
        bound: Arc::clone(&bound),
        session_cancel: session_cancel.clone(),
    };

    if !cancel.is_cancelled() {
        let _ = ch
            .live_turns()
            .recover_orphaned_turns_for_connection(
                ch.store(),
                ch.drivers(),
                Some(&connection_id),
                ch.now(),
            )
            .await;
    }

    if !cancel.is_cancelled() && !directory_sync_in_cooldown(&connection_id) {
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
        &session_cancel,
        &transport_closed,
    )
    .await;
    drop(_cleanup_on_exit);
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
    let mut attempt: u64 = 0;
    let gap_worker = GapBackfillCoordinator::default();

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
        // S6: On every reconnect attempt, invalidate previously verified membership counts for
        // this connection so stale audience facts cannot survive a live-event disconnect gap.
        if attempt > 0 {
            clear_connection_membership_verified(ch, connection_id);
        }
        attempt = attempt.saturating_add(1);

        let saved_cursor = ch
            .store()
            .read(|r| channel_positions::external_cursor(r, connection_id, V2_CURSOR_CONTAINER))?;
        let resume_token = saved_cursor
            .as_ref()
            .and_then(|c| c.token.as_deref())
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .map(str::to_owned);
        let req = SubscribeReq {
            from: match resume_token {
                Some(ref tok) => SubscribeFrom::Resume {
                    cursor: SyncCursor::new(tok.clone()),
                },
                None => SubscribeFrom::Now,
            },
        };

        let mut backfill_baseline: Option<i64> = None;
        let sub_res = tokio::select! {
            _ = cancel.cancelled() => return Ok(()),
            res = tokio::time::timeout(cfg.call_timeout, bound.driver().subscribe(req)) => res,
        };

        let (sub, mut rx) = match sub_res {
            Ok(Ok(pair)) => {
                backoff = cfg.reconnect_base;
                if resume_token.is_none() {
                    let baseline_min_gap_ms =
                        i64::try_from(cfg.baseline_reconnect_min_gap.as_millis())
                            .unwrap_or(i64::MAX);
                    match saved_cursor {
                        None => {
                            let now = ch.now();
                            let _ = ch.store().write(|w| {
                                channel_positions::save_external_baseline(
                                    w,
                                    ws,
                                    connection_id,
                                    V2_CURSOR_CONTAINER,
                                    now,
                                )
                            });
                        }
                        // Cleared live cursor tokens (`""`) from `CursorUnknown`/`CursorTooOld`
                        // must always backfill on reconnect retries regardless of short retry delay.
                        Some(ref cur) if cur.token.as_deref() == Some("") && cur.updated > 0 => {
                            backfill_baseline = Some(cur.updated);
                        }
                        // Initial SQL `NULL` baseline (no live cursor token ever observed) only
                        // triggers gap backfill after an actual outage >= `baseline_reconnect_min_gap`,
                        // avoiding spurious `list_history` calls during sub-minute PATCH/pause cycles.
                        Some(ref cur)
                            if cur.updated > 0
                                && ch.now().saturating_sub(cur.updated) >= baseline_min_gap_ms =>
                        {
                            backfill_baseline = Some(cur.updated);
                        }
                        Some(_) => {}
                    }
                }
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
                // S6: Invalidate membership verification and clear the expired token (via CAS) while
                // preserving `chan_cursors.updated` so interrupted retries still know when live
                // streaming last succeeded.
                clear_connection_membership_verified(ch, connection_id);
                let prior_updated = saved_cursor.as_ref().map(|c| c.updated).unwrap_or(0);
                if let Some(ref stale) = resume_token
                    && let Ok(false) = ch.store().write(|w| {
                        channel_positions::clear_external_token_preserving_updated(
                            w,
                            connection_id,
                            V2_CURSOR_CONTAINER,
                            stale,
                        )
                    })
                {
                    tracing::debug!(
                        connection = connection_id,
                        "channel.v2 cursor clear CAS skipped because cursor row changed concurrently"
                    );
                }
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
                        backfill_baseline = Some(prior_updated);
                        pair
                    }
                    Ok(Err(e)) => {
                        if let Some(terminal) = terminal_subscribe_error(connection_id, &e) {
                            return Err(terminal);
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
                if let Some(terminal) = terminal_subscribe_error(connection_id, &err) {
                    return Err(terminal);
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

        if let Some(baseline_ts) = backfill_baseline {
            let now = ch.now();
            let prior = (baseline_ts > 0).then_some(baseline_ts);
            let from_ms = compute_cursor_reset_from_ms(prior, now);
            metrics::histogram!("steve_channel_v2_cursor_reset_lookback_seconds")
                .record(now.saturating_sub(from_ms) as f64 / 1000.0);
            let gap = StreamGapEvent {
                reason: steve_channel_api::StreamGapReason::CursorExpired,
                affected_spaces: GapScope::All,
                from_ms: TimestampMs::new(from_ms),
                to_ms: TimestampMs::new(now),
            };
            gap_worker.enqueue(
                ch,
                ws,
                connection_id,
                bound,
                cfg,
                cancel,
                PendingGapJob {
                    gap,
                    source: "cursor_reset",
                    advance_baseline_from: (baseline_ts > 0).then_some(baseline_ts),
                },
            );
        }

        let mut stream_reason = "stream_closed";
        let mut prev_handle_ms: Option<u64> = None;
        loop {
            let maybe_batch = tokio::select! {
                _ = cancel.cancelled() => return Ok(()),
                batch = rx.recv() => batch,
            };
            let Some(batch) = maybe_batch else {
                break;
            };

            let mut auth_revoked = false;
            let mut recoverable_failed = false;
            let batch_size = batch.events.len();
            for env in batch.events {
                let event_id = env.event_id.as_str().to_owned();
                let batch_meta = inbound_v2::InboundBatchMeta {
                    seq: batch.seq,
                    size: batch_size,
                    prev_handle_ms,
                };
                let (outcome, handle_ms) = inbound_v2::handle_envelope_with_batch(
                    ch,
                    ws,
                    bound,
                    env,
                    cfg.call_timeout,
                    Some(batch_meta),
                )
                .await;
                prev_handle_ms = Some(handle_ms);
                match outcome {
                    Ok(InboundV2Outcome::StreamGapRequested(gap)) => {
                        clear_connection_membership_verified(ch, connection_id);
                        gap_worker.enqueue(
                            ch,
                            ws,
                            connection_id,
                            bound,
                            cfg,
                            cancel,
                            PendingGapJob {
                                gap,
                                source: "stream_gap",
                                advance_baseline_from: None,
                            },
                        );
                    }
                    Ok(InboundV2Outcome::AuthStateUpdated(AuthState::AuthRequired)) => {
                        auth_revoked = true;
                    }
                    Ok(_) => {}
                    Err(err) => {
                        if is_recoverable_inbound_error(&err) {
                            tracing::warn!(
                                connection = connection_id,
                                event_id = %event_id,
                                seq = batch.seq,
                                "channel.v2 recoverable inbound failure; skipping cursor & ack for replay: {err}"
                            );
                            recoverable_failed = true;
                            break;
                        }
                        tracing::error!(
                            connection = connection_id,
                            event_id = %event_id,
                            seq = batch.seq,
                            reason = dead_letter_reason(&err),
                            "channel.v2 dead-lettering unrecoverable inbound envelope: {err}"
                        );
                        metrics::counter!(
                            "steve_channel_ext_ws_dead_letters_total",
                            "reason" => dead_letter_reason(&err),
                        )
                        .increment(1);
                    }
                }
            }

            if recoverable_failed {
                if auth_revoked {
                    return Err(V2SessionError::AuthRevoked {
                        connection_id: connection_id.to_owned(),
                    });
                }
                stream_reason = "inbound_error";
                break;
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
            let ack_outcome =
                tokio::time::timeout(cfg.call_timeout, bound.driver().ack(ack_req)).await;

            // S6: Never drop `AuthStateChanged(AuthRequired)` even if `ack` fails or times out.
            if auth_revoked {
                return Err(V2SessionError::AuthRevoked {
                    connection_id: connection_id.to_owned(),
                });
            }

            match ack_outcome {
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

async fn sleep_with_cancel(cancel: &CancellationToken, delay: Duration) -> bool {
    if delay.is_zero() {
        return !cancel.is_cancelled();
    }
    tokio::select! {
        _ = cancel.cancelled() => false,
        _ = tokio::time::sleep(delay) => true,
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
    sleep_with_cancel(cancel, delay).await
}

#[derive(Debug, Clone)]
struct PendingGapJob {
    gap: StreamGapEvent,
    source: &'static str,
    advance_baseline_from: Option<i64>,
}

impl PendingGapJob {
    fn merge(self, newer: Self, max_spaces: usize) -> Self {
        let from_ms = TimestampMs::new(self.gap.from_ms.as_i64().min(newer.gap.from_ms.as_i64()));
        let to_ms = TimestampMs::new(self.gap.to_ms.as_i64().max(newer.gap.to_ms.as_i64()));
        let reason = if matches!(self.gap.reason, StreamGapReason::CursorExpired)
            || matches!(newer.gap.reason, StreamGapReason::CursorExpired)
        {
            StreamGapReason::CursorExpired
        } else {
            newer.gap.reason
        };
        let affected_spaces = match (self.gap.affected_spaces, newer.gap.affected_spaces) {
            (GapScope::All, _) | (_, GapScope::All) => GapScope::All,
            (GapScope::List { spaces: a }, GapScope::List { spaces: b }) => {
                let mut seen = HashSet::with_capacity(a.len() + b.len());
                let mut merged = Vec::with_capacity((a.len() + b.len()).min(max_spaces));
                for sp in a.into_iter().chain(b) {
                    if merged.len() >= max_spaces {
                        break;
                    }
                    if seen.insert(sp.as_str().to_owned()) {
                        merged.push(sp);
                    }
                }
                GapScope::List { spaces: merged }
            }
        };
        let source = if self.source == "cursor_reset" || newer.source == "cursor_reset" {
            "cursor_reset"
        } else {
            newer.source
        };
        let advance_baseline_from = match (self.advance_baseline_from, newer.advance_baseline_from)
        {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        Self {
            gap: StreamGapEvent {
                reason,
                affected_spaces,
                from_ms,
                to_ms,
            },
            source,
            advance_baseline_from,
        }
    }
}

#[derive(Default)]
struct GapBackfillState {
    running: bool,
    pending: Option<PendingGapJob>,
}

#[derive(Clone, Default)]
struct GapBackfillCoordinator {
    state: Arc<Mutex<GapBackfillState>>,
}

impl GapBackfillCoordinator {
    fn lock_state(&self) -> std::sync::MutexGuard<'_, GapBackfillState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    #[allow(clippy::too_many_arguments)]
    fn enqueue(
        &self,
        ch: &Channels,
        ws: &str,
        connection_id: &str,
        bound: &Arc<BoundDriver>,
        cfg: V2SessionConfig,
        cancel: &CancellationToken,
        job: PendingGapJob,
    ) {
        if cancel.is_cancelled() {
            return;
        }
        if !crate::history_sync::driver_supports_history(bound) {
            tracing::debug!(
                connection = connection_id,
                source = job.source,
                "channel.v2 gap backfill skipped: driver lacks space history capability"
            );
            metrics::counter!(
                "steve_channel_history_sync_total",
                "source" => job.source,
                "outcome" => "unsupported",
            )
            .increment(1);
            return;
        }

        let mut guard = self.lock_state();
        if guard.running {
            guard.pending = Some(match guard.pending.take() {
                Some(prev) => prev.merge(job.clone(), cfg.gap_max_spaces),
                None => job.clone(),
            });
            metrics::counter!(
                "steve_channel_history_sync_total",
                "source" => job.source,
                "outcome" => "coalesced",
            )
            .increment(1);
            return;
        }
        guard.running = true;
        drop(guard);

        let coord = self.clone();
        let ch = ch.clone();
        let ws = ws.to_owned();
        let connection_id = connection_id.to_owned();
        let bound = Arc::clone(bound);
        let cancel = cancel.clone();

        tokio::spawn(async move {
            struct RunningResetGuard {
                coord: GapBackfillCoordinator,
                disarmed: bool,
            }
            impl Drop for RunningResetGuard {
                fn drop(&mut self) {
                    if !self.disarmed {
                        let mut st = self.coord.lock_state();
                        st.running = false;
                        st.pending = None;
                    }
                }
            }

            let mut reset_guard = RunningResetGuard {
                coord: coord.clone(),
                disarmed: false,
            };
            let mut current = job;
            loop {
                let outcome = backfill_gap_with_source(
                    &ch,
                    &ws,
                    &connection_id,
                    &bound,
                    &current.gap,
                    cfg,
                    &cancel,
                    current.source,
                )
                .await;

                // S1: Advance the persisted baseline ONLY when every space completed cleanly.
                let new_now = current.gap.to_ms.as_i64();
                if let Some(baseline_ts) = current.advance_baseline_from
                    && outcome.completed_cleanly()
                    && !cancel.is_cancelled()
                    && baseline_ts > 0
                    && new_now > baseline_ts
                    && let Err(err) = ch.store().write(|w| {
                        channel_positions::advance_external_baseline(
                            w,
                            &connection_id,
                            V2_CURSOR_CONTAINER,
                            baseline_ts,
                            new_now,
                        )
                    })
                {
                    tracing::warn!(
                        connection = connection_id,
                        "channel.v2 failed to advance cursor baseline after gap backfill: {err}"
                    );
                }

                let mut st = coord.lock_state();
                if cancel.is_cancelled() {
                    st.pending = None;
                    st.running = false;
                    reset_guard.disarmed = true;
                    break;
                }
                if let Some(next) = st.pending.take() {
                    current = next;
                } else {
                    st.running = false;
                    reset_guard.disarmed = true;
                    break;
                }
            }
        });
    }
}

#[derive(Debug, Clone, Default)]
struct GapBackfillOutcome {
    recovered: usize,
    failed_spaces: usize,
    truncated_spaces: usize,
    budget_exhausted: bool,
    cancelled: bool,
    skipped_unsupported: bool,
    aborted_reason: Option<&'static str>,
}

impl GapBackfillOutcome {
    const fn completed_cleanly(&self) -> bool {
        self.failed_spaces == 0
            && self.truncated_spaces == 0
            && !self.budget_exhausted
            && !self.cancelled
            && !self.skipped_unsupported
            && self.aborted_reason.is_none()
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
    let never = CancellationToken::new();
    backfill_gap_cancellable(ch, ws, connection_id, bound, gap, cfg, &never).await
}

/// Cancellable variant of [`backfill_gap`], honoring `cancel` across spaces/pages and
/// stopping immediately if a plugin repeats `next_page_token`.
pub async fn backfill_gap_cancellable(
    ch: &Channels,
    ws: &str,
    connection_id: &str,
    bound: &BoundDriver,
    gap: &StreamGapEvent,
    cfg: V2SessionConfig,
    cancel: &CancellationToken,
) -> usize {
    backfill_gap_with_source(ch, ws, connection_id, bound, gap, cfg, cancel, "stream_gap")
        .await
        .recovered
}

#[allow(clippy::too_many_arguments)]
async fn backfill_gap_with_source(
    ch: &Channels,
    ws: &str,
    connection_id: &str,
    bound: &BoundDriver,
    gap: &StreamGapEvent,
    cfg: V2SessionConfig,
    cancel: &CancellationToken,
    source: &'static str,
) -> GapBackfillOutcome {
    if cancel.is_cancelled() {
        return GapBackfillOutcome {
            cancelled: true,
            ..GapBackfillOutcome::default()
        };
    }
    if !crate::history_sync::driver_supports_history(bound) {
        tracing::debug!(
            connection = connection_id,
            source,
            "channel.v2 gap backfill skipped: driver does not support space history"
        );
        metrics::counter!(
            "steve_channel_history_sync_total",
            "source" => source,
            "outcome" => "unsupported",
        )
        .increment(1);
        return GapBackfillOutcome {
            skipped_unsupported: true,
            ..GapBackfillOutcome::default()
        };
    }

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
    let mut failed_spaces = 0usize;
    let mut truncated_spaces = 0usize;
    let mut requests_made = 0usize;
    let mut budget_exhausted = false;
    let mut cancelled = false;
    let mut aborted_reason: Option<&'static str> = None;
    let mut consecutive_rate_limits = 0usize;
    let mut rate_backoff = cfg.gap_rate_limit_backoff_base;
    let deadline = Instant::now() + cfg.gap_max_duration;

    for (idx, space_id) in target_spaces.iter().enumerate() {
        if cancel.is_cancelled() {
            cancelled = true;
            break;
        }
        if idx > 0 && !cfg.gap_space_pacing.is_zero() {
            let remaining_before_pace = deadline.saturating_duration_since(Instant::now());
            if remaining_before_pace.is_zero() {
                let remaining_spaces = target_spaces.len().saturating_sub(idx);
                truncated_spaces = truncated_spaces.saturating_add(remaining_spaces);
                budget_exhausted = true;
                metrics::counter!(
                    "steve_channel_history_sync_total",
                    "source" => source,
                    "outcome" => "budget_exhausted",
                )
                .increment(1);
                break;
            }
            if !sleep_with_cancel(cancel, cfg.gap_space_pacing.min(remaining_before_pace)).await {
                cancelled = true;
                break;
            }
        }

        let remaining_requests = cfg.gap_max_requests.saturating_sub(requests_made);
        let remaining_time = deadline.saturating_duration_since(Instant::now());
        if remaining_requests == 0 || remaining_time.is_zero() {
            let remaining_spaces = target_spaces.len().saturating_sub(idx);
            truncated_spaces = truncated_spaces.saturating_add(remaining_spaces);
            budget_exhausted = true;
            metrics::counter!(
                "steve_channel_history_sync_total",
                "source" => source,
                "outcome" => "budget_exhausted",
            )
            .increment(1);
            break;
        }

        let outcome = crate::history_sync::backfill_single_space(
            ch,
            ws,
            connection_id,
            bound,
            space_id,
            gap.from_ms.as_i64(),
            gap.to_ms.as_i64(),
            steve_channel_api::HistoryOrder::Asc,
            cfg.gap_page_limit,
            cfg.gap_max_pages.min(remaining_requests),
            cfg.call_timeout.min(remaining_time),
            cancel,
            source,
        )
        .await;
        requests_made = requests_made.saturating_add(outcome.rpc_attempts);
        total_recovered = total_recovered.saturating_add(outcome.recovered);
        if outcome.recovered > 0
            && let Some(ref sid) = outcome.space_id
        {
            crate::history_sync::publish_space_event(ch, ws, sid);
        }

        match outcome.status {
            crate::history_sync::SpaceBackfillStatus::Ok => {
                consecutive_rate_limits = 0;
                rate_backoff = cfg.gap_rate_limit_backoff_base;
            }
            crate::history_sync::SpaceBackfillStatus::Truncated => {
                truncated_spaces = truncated_spaces.saturating_add(1);
                consecutive_rate_limits = 0;
                rate_backoff = cfg.gap_rate_limit_backoff_base;
            }
            crate::history_sync::SpaceBackfillStatus::Cancelled => {
                cancelled = true;
                failed_spaces = failed_spaces.saturating_add(1);
                break;
            }
            crate::history_sync::SpaceBackfillStatus::Failed => {
                failed_spaces = failed_spaces.saturating_add(1);
                match outcome.error_code {
                    Some(
                        ChannelErrorCode::AuthExpired
                        | ChannelErrorCode::AuthRevoked
                        | ChannelErrorCode::SessionLocked
                        | ChannelErrorCode::AccountChanged,
                    ) => {
                        aborted_reason = Some("auth");
                        metrics::counter!(
                            "steve_channel_history_sync_total",
                            "source" => source,
                            "outcome" => "auth_aborted",
                        )
                        .increment(1);
                        break;
                    }
                    Some(ChannelErrorCode::CapabilityUnsupported) => {
                        aborted_reason = Some("unsupported");
                        metrics::counter!(
                            "steve_channel_history_sync_total",
                            "source" => source,
                            "outcome" => "unsupported",
                        )
                        .increment(1);
                        break;
                    }
                    Some(ChannelErrorCode::RateLimited) => {
                        consecutive_rate_limits = consecutive_rate_limits.saturating_add(1);
                        if cfg.gap_max_consecutive_rate_limits == 0
                            || consecutive_rate_limits >= cfg.gap_max_consecutive_rate_limits
                        {
                            aborted_reason = Some("rate_limit");
                            metrics::counter!(
                                "steve_channel_history_sync_total",
                                "source" => source,
                                "outcome" => "rate_limit_aborted",
                            )
                            .increment(1);
                            break;
                        }
                        let wait_for =
                            rate_backoff.min(deadline.saturating_duration_since(Instant::now()));
                        if !sleep_with_cancel(cancel, wait_for).await {
                            cancelled = true;
                            break;
                        }
                        rate_backoff = rate_backoff
                            .saturating_mul(2)
                            .min(cfg.gap_rate_limit_backoff_max);
                    }
                    _ => {
                        consecutive_rate_limits = 0;
                        rate_backoff = cfg.gap_rate_limit_backoff_base;
                    }
                }
            }
        }
    }

    if failed_spaces > 0 || truncated_spaces > 0 || budget_exhausted || aborted_reason.is_some() {
        tracing::warn!(
            connection = connection_id,
            source,
            spaces = target_spaces.len(),
            requests = requests_made,
            recovered = total_recovered,
            failed = failed_spaces,
            truncated = truncated_spaces,
            budget_exhausted,
            aborted_reason = aborted_reason.unwrap_or("none"),
            "channel.v2 gap backfill finished incomplete"
        );
    }

    if total_recovered > 0 {
        metrics::counter!("steve_channel_v2_gap_backfill_messages_total")
            .increment(total_recovered as u64);
    }
    GapBackfillOutcome {
        recovered: total_recovered,
        failed_spaces,
        truncated_spaces,
        budget_exhausted,
        cancelled,
        skipped_unsupported: false,
        aborted_reason,
    }
}
