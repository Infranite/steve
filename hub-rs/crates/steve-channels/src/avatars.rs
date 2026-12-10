//! Space and contact avatar persistence and authenticated proxy download (`channel.v2`).
//!
//! Security model (fail-closed, zero external URL blocklist):
//! - Steve Hub core is platform-agnostic and NEVER forwards arbitrary external third-party URLs
//!   from `SpaceMetadata.avatar_url` or `PrincipalRef.avatar_url` to browsers (preventing SSRF,
//!   browser IP/tracking-pixel leaks, non-standard ports, and internal DNS probes).
//! - Space avatars are served exclusively from `/api/spaces/{id}/avatar` and `channel.v2` contact
//!   avatars from `/api/parties/{id}/avatar`, backed by validated opaque `channel.v2`
//!   `avatar_asset_id` values fetched through the bound [`steve_channel_api::ChannelDriver::download_media`].
//! - Proxied downloads enforce workspace membership + visibility (`mode=self` space owner isolation
//!   for spaces; `Viewer::sees` + connection ownership for contacts) before AND after fetching,
//!   bound concurrency/timeout/size with in-memory TTL/LRU caching and singleflight coalescing,
//!   and magic-byte sniff the response to allow ONLY raster image types
//!   (`image/png`, `image/jpeg`, `image/gif`, `image/webp`) — failing closed on SVG/HTML.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use serde_json::Value;
use steve_channel_api::{
    AssetId, ChannelError, ChannelErrorCode, MediaDownloadReq, MessageLocator, RemoteSpaceId,
    SpaceMetadata, is_valid_path_segment_id,
};
use steve_store::base::Viewer;
use steve_store::channel_spaces::v2::{self as space_v2, SpaceV2Meta, SpaceV2MetaUpdate};
use steve_store::{W, channel_spaces, connections, settings};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, watch};

use crate::{ChannelResult, Channels};

/// Maximum accepted byte size of one proxied avatar download (2 MiB).
pub const MAX_AVATAR_BYTES: u64 = 2 * 1024 * 1024;

/// Maximum wall-clock time for a single proxied avatar download.
pub const AVATAR_FETCH_TIMEOUT: Duration = Duration::from_secs(10);

/// Maximum concurrent proxied avatar fetches across one Hub instance.
pub const AVATAR_PER_HUB_CONCURRENCY: usize = 8;

/// Maximum time an avatar fetch waits for a Hub concurrency slot before returning `busy`.
pub const AVATAR_QUEUE_WAIT: Duration = Duration::from_secs(5);

/// Maximum number of raster avatars retained in the bounded Hub in-memory cache.
pub const AVATAR_CACHE_MAX_ENTRIES: usize = 256;

/// Maximum total payload bytes retained in the bounded Hub in-memory cache (32 MiB).
pub const AVATAR_CACHE_MAX_BYTES: usize = 32 * 1024 * 1024;

/// In-memory TTL for cached proxied avatars (5 minutes, aligned with browser `Cache-Control`).
pub const AVATAR_CACHE_TTL: Duration = Duration::from_secs(300);

/// `Cache-Control: private, max-age=...` lifetime emitted by avatar proxy endpoints.
pub const AVATAR_HTTP_MAX_AGE_SECS: u32 = 300;

static AVATAR_SEMAPHORE: LazyLock<Arc<Semaphore>> =
    LazyLock::new(|| Arc::new(Semaphore::new(AVATAR_PER_HUB_CONCURRENCY)));

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct AvatarCacheKey {
    ws: String,
    connection_id: String,
    remote_space_id: String,
    asset_id: String,
}

#[derive(Debug, Clone)]
struct CachedAvatar {
    avatar: FetchedAvatar,
    stored_at: Instant,
}

#[derive(Default)]
struct AvatarCache {
    entries: HashMap<AvatarCacheKey, CachedAvatar>,
    order: VecDeque<AvatarCacheKey>,
    total_bytes: usize,
}

impl AvatarCache {
    fn get(&mut self, key: &AvatarCacheKey) -> Option<FetchedAvatar> {
        let expired = self
            .entries
            .get(key)
            .is_some_and(|e| e.stored_at.elapsed() >= AVATAR_CACHE_TTL);
        if expired {
            self.remove(key);
            return None;
        }
        let avatar = self.entries.get(key)?.avatar.clone();
        if let Some(pos) = self.order.iter().position(|k| k == key) {
            self.order.remove(pos);
        }
        self.order.push_back(key.clone());
        Some(avatar)
    }

    fn insert(&mut self, key: AvatarCacheKey, avatar: FetchedAvatar) {
        let size = avatar.bytes.len();
        if size > AVATAR_CACHE_MAX_BYTES {
            return;
        }
        self.remove(&key);
        while (self.entries.len() >= AVATAR_CACHE_MAX_ENTRIES
            || self.total_bytes.saturating_add(size) > AVATAR_CACHE_MAX_BYTES)
            && let Some(oldest) = self.order.pop_front()
        {
            if let Some(evicted) = self.entries.remove(&oldest) {
                self.total_bytes = self.total_bytes.saturating_sub(evicted.avatar.bytes.len());
            }
        }
        self.total_bytes = self.total_bytes.saturating_add(size);
        self.order.push_back(key.clone());
        self.entries.insert(
            key,
            CachedAvatar {
                avatar,
                stored_at: Instant::now(),
            },
        );
    }

    fn remove(&mut self, key: &AvatarCacheKey) {
        if let Some(prev) = self.entries.remove(key) {
            self.total_bytes = self.total_bytes.saturating_sub(prev.avatar.bytes.len());
        }
        if let Some(pos) = self.order.iter().position(|k| k == key) {
            self.order.remove(pos);
        }
    }
}

type InflightTx = Arc<watch::Sender<Option<Result<FetchedAvatar, AvatarError>>>>;

static AVATAR_CACHE: LazyLock<Mutex<AvatarCache>> =
    LazyLock::new(|| Mutex::new(AvatarCache::default()));

static AVATAR_INFLIGHT: LazyLock<Mutex<HashMap<AvatarCacheKey, InflightTx>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn lock_mutex<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

struct InflightGuard {
    key: AvatarCacheKey,
    tx: InflightTx,
    settled: bool,
}

impl InflightGuard {
    fn settle(&mut self, result: Result<FetchedAvatar, AvatarError>) {
        self.settled = true;
        lock_mutex(&AVATAR_INFLIGHT).remove(&self.key);
        let _ = self.tx.send(Some(result));
    }
}

impl Drop for InflightGuard {
    fn drop(&mut self) {
        if !self.settled {
            lock_mutex(&AVATAR_INFLIGHT).remove(&self.key);
            let _ = self.tx.send(Some(Err(AvatarError::Provider)));
        }
    }
}

/// True when `raw` is a valid opaque `channel.v2` [`AssetId`] safe for URL path segments
/// (no `.`, `..`, whitespace, path separators, query/fragment delimiters, or percent escapes).
pub fn is_valid_avatar_asset_id(raw: &str) -> bool {
    is_valid_path_segment_id(raw)
}

/// Validates a proxied avatar [`AssetId`] using the `channel.v2` path-segment identifier contract.
pub fn sanitize_avatar_asset_id(raw: Option<&AssetId>) -> Option<String> {
    let trimmed = raw?.as_str().trim();
    is_valid_avatar_asset_id(trimmed).then(|| trimmed.to_owned())
}

/// Relative same-origin Hub API path serving a space's proxied raster avatar bytes.
pub fn space_avatar_api_url(space_id: &str) -> String {
    format!("/api/spaces/{space_id}/avatar")
}

/// Relative same-origin Hub API path serving a contact party's proxied raster avatar bytes.
pub fn party_avatar_api_url(party_id: &str) -> String {
    format!("/api/parties/{party_id}/avatar")
}

/// Resolves the browser-facing avatar URL for a space from its persisted `channel.v2` metadata.
///
/// Strictly proxy-only: returns `/api/spaces/{space_id}/avatar` when a valid opaque
/// `avatar_asset_id` is stored, and never exposes raw external `avatar_url` values directly.
pub fn resolve_space_avatar_url(space_id: &str, meta: Option<&SpaceV2Meta>) -> Option<String> {
    let meta = meta?;
    if meta
        .avatar_asset_id
        .as_deref()
        .is_some_and(is_valid_avatar_asset_id)
    {
        return Some(space_avatar_api_url(space_id));
    }
    None
}

/// Persists `channel.v2` [`SpaceMetadata`] onto an existing `spaces` row.
///
/// Only validated opaque `avatar_asset_id` values are persisted (never external third-party
/// `avatar_url` strings). When a partial metadata update omits `avatar_asset_id`, any previously
/// stored `avatar_asset_id` is preserved so lightweight updates do not wipe known space avatars.
#[allow(clippy::too_many_arguments)]
pub fn sync_space_v2_metadata(
    w: &mut W<'_>,
    ws: &str,
    space_id: &str,
    meta: &SpaceMetadata,
    members_complete: bool,
    verified_conn: Option<&str>,
    kind: steve_types::SpaceEventKind,
    updated_at: i64,
) -> ChannelResult<bool> {
    let existing = space_v2::get_meta(w, space_id)?;
    let incoming_asset = sanitize_avatar_asset_id(meta.avatar_asset_id.as_ref());
    let avatar_asset_id = incoming_asset.or_else(|| {
        existing
            .as_ref()
            .and_then(|prev| prev.avatar_asset_id.clone())
    });
    let native_url = meta
        .native_url
        .as_deref()
        .map(str::trim)
        .filter(|s| s.starts_with("https://"))
        .map(str::to_owned)
        .or_else(|| existing.and_then(|prev| prev.native_url));

    Ok(space_v2::update_meta(
        w,
        ws,
        space_id,
        &SpaceV2MetaUpdate {
            avatar_asset_id: avatar_asset_id.as_deref(),
            native_url: native_url.as_deref(),
            external_boundary: meta.external_boundary,
            members_complete,
            member_count: meta.member_count.and_then(|v| u32::try_from(v).ok()),
            human_member_count: meta.human_member_count,
            bot_member_count: meta.bot_member_count,
            verified_conn,
        },
        kind,
        updated_at,
    )?)
}

/// Persists a validated opaque `channel.v2` avatar asset onto an identified account's party
/// (`space_id: None`, served only via `/api/parties/{id}/avatar`). Fails open with a warning so
/// inbound message or member sync transactions never fail on avatar metadata updates.
pub(crate) fn persist_v2_account_avatar(
    w: &mut W<'_>,
    hooks: &[Arc<dyn steve_modules::contacts::PartyHooks>],
    ws: &str,
    actor: &str,
    conn: &str,
    account_id: &str,
    avatar_asset_id: Option<&str>,
) -> bool {
    let conn = conn.trim();
    let account_id = account_id.trim();
    let Some(asset_id) = avatar_asset_id
        .map(str::trim)
        .filter(|id| is_valid_avatar_asset_id(id))
    else {
        return false;
    };
    if conn.is_empty() || account_id.is_empty() {
        return false;
    }
    let e = steve_modules::accounts::Enrichment {
        avatar_asset: Some(steve_modules::accounts::AvatarAsset {
            asset_id: asset_id.to_owned(),
            connection_id: conn.to_owned(),
            space_id: None,
        }),
        ..Default::default()
    };
    match steve_modules::accounts::enrich(w, hooks, ws, actor, account_id, &e) {
        Ok(res) => res.avatar_updated,
        Err(err) => {
            tracing::warn!(
                ws,
                conn,
                account_id,
                "channel.v2 account avatar enrichment failed: {err}"
            );
            false
        }
    }
}

/// Checks via a read transaction whether `account_id`'s party avatar needs updating for
/// `(conn, avatar_asset_id)` and only opens a write transaction when an update is needed.
pub(crate) fn sync_v2_account_avatar_if_changed(
    ch: &Channels,
    ws: &str,
    actor: &str,
    conn: &str,
    account_id: &str,
    avatar_asset_id: Option<&str>,
) -> bool {
    let conn = conn.trim();
    let account_id = account_id.trim();
    let Some(asset_id) = avatar_asset_id
        .map(str::trim)
        .filter(|id| is_valid_avatar_asset_id(id))
    else {
        return false;
    };
    if conn.is_empty() || account_id.is_empty() {
        return false;
    }
    let needs_write = ch
        .store()
        .read(|r| -> steve_store::Result<bool> {
            let Some(acc) = steve_store::Accounts(r).get(account_id)? else {
                return Ok(false);
            };
            let Some(party) = r.contacts().current_party(&acc.party_id)? else {
                return Ok(false);
            };
            if party.status != "active" || !matches!(party.kind.as_str(), "contact" | "bot") {
                return Ok(false);
            }
            let proxy_url = party_avatar_api_url(&party.id);
            let cur_asset = party.avatar.get("asset_id").and_then(Value::as_str);
            let cur_conn = party.avatar.get("connection_id").and_then(Value::as_str);
            let cur_url = party.avatar.get("url").and_then(Value::as_str);
            let keep_conn = cur_conn.filter(|c| !c.is_empty()).is_some_and(|c| {
                c == conn
                    || steve_store::Connections(r)
                        .get(c)
                        .ok()
                        .flatten()
                        .is_some_and(|rc| rc.workspace_id == ws && rc.status != "revoked")
            });
            Ok(cur_asset != Some(asset_id) || !keep_conn || cur_url != Some(proxy_url.as_str()))
        })
        .unwrap_or(false);
    if !needs_write {
        return false;
    }
    let hooks = ch.party_hooks();
    ch.store()
        .write(|w| {
            Ok::<_, steve_modules::ApiError>(persist_v2_account_avatar(
                w,
                hooks,
                ws,
                actor,
                conn,
                account_id,
                Some(asset_id),
            ))
        })
        .unwrap_or(false)
}

/// Successfully fetched and raster-verified space avatar bytes.
#[derive(Debug, Clone)]
pub struct FetchedAvatar {
    pub bytes: Vec<u8>,
    /// Magic-byte sniffed raster MIME (`image/png`, `image/jpeg`, `image/gif`, or `image/webp`).
    pub mime: &'static str,
}

/// Typed failure taxonomy for `GET /api/spaces/{id}/avatar`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum AvatarError {
    #[error("没有这个空间头像")]
    NotFound,
    #[error("这个空间的接入账号当前未连接")]
    Disconnected,
    #[error("这个渠道不支持拉取空间头像")]
    Unsupported,
    #[error("头像文件超过大小限制")]
    TooLarge,
    #[error("拉取头像超时，请稍后重试")]
    Timeout,
    #[error("当前拉取头像请求过多，请稍后重试")]
    Busy,
    #[error("上游返回的头像不是受支持的图片格式")]
    InvalidImage,
    #[error("接入账号缺少读取头像所需权限")]
    NoPermission,
    #[error("上游限流，请稍后重试")]
    RateLimited,
    #[error("暂时无法获取空间头像")]
    Provider,
}

impl AvatarError {
    /// Bounded low-cardinality outcome label for metrics and JSON `reason`.
    pub const fn outcome_label(self) -> &'static str {
        match self {
            Self::NotFound => "not_found",
            Self::Disconnected => "disconnected",
            Self::Unsupported => "unsupported",
            Self::TooLarge => "too_large",
            Self::Timeout => "timeout",
            Self::Busy => "busy",
            Self::InvalidImage => "invalid_image",
            Self::NoPermission => "no_permission",
            Self::RateLimited => "rate_limited",
            Self::Provider => "provider",
        }
    }

    /// HTTP status code corresponding to this typed failure.
    pub const fn status(self) -> u16 {
        match self {
            Self::NotFound => 404,
            Self::NoPermission => 403,
            Self::TooLarge => 413,
            Self::Busy | Self::RateLimited => 429,
            Self::Unsupported => 501,
            Self::InvalidImage | Self::Provider => 502,
            Self::Disconnected => 503,
            Self::Timeout => 504,
        }
    }

    fn from_channel_error(err: &ChannelError) -> Self {
        match err.code {
            ChannelErrorCode::SpaceNotFound | ChannelErrorCode::MessageNotFound => Self::NotFound,
            ChannelErrorCode::AuthExpired
            | ChannelErrorCode::AuthRevoked
            | ChannelErrorCode::NotReady => Self::Disconnected,
            ChannelErrorCode::CapabilityUnsupported => Self::Unsupported,
            ChannelErrorCode::ContentTooLarge => Self::TooLarge,
            ChannelErrorCode::NetworkTimeout => Self::Timeout,
            ChannelErrorCode::PermissionDenied
            | ChannelErrorCode::NotSpaceMember
            | ChannelErrorCode::TargetForbidden => Self::NoPermission,
            ChannelErrorCode::RateLimited | ChannelErrorCode::SessionLocked => Self::RateLimited,
            ChannelErrorCode::AttachmentInvalid | ChannelErrorCode::UnsupportedContent => {
                Self::InvalidImage
            }
            _ => Self::Provider,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct AvatarPlan {
    remote_space_id: String,
    asset_id: String,
    candidate_connections: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ConnectionRouteKey {
    adapter: String,
    platform: Option<String>,
    realm: Option<String>,
}

fn connection_route_key(
    db: &mut impl steve_store::Read,
    ws: &str,
    conn_id: &str,
) -> steve_store::Result<Option<ConnectionRouteKey>> {
    let Some(rc) = steve_store::Connections(db).get(conn_id)? else {
        return Ok(None);
    };
    if rc.workspace_id != ws {
        return Ok(None);
    }
    let platform = rc
        .config
        .get("platform")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let realm = rc
        .config
        .get("realm")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    Ok(Some(ConnectionRouteKey {
        adapter: rc.adapter,
        platform,
        realm,
    }))
}

fn connection_allows_viewer(
    db: &mut impl steve_store::Read,
    ws: &str,
    viewer_user: &str,
    conn_id: &str,
    known_owner: Option<Option<&str>>,
) -> steve_store::Result<bool> {
    let owner = match known_owner {
        Some(Some(u)) => Some(u.to_owned()),
        Some(None) => None,
        None => connections::lifecycle::personal_user(db, ws, conn_id)?,
    };
    Ok(owner.is_none() || owner.as_deref() == Some(viewer_user))
}

fn plan_space_avatar(
    ch: &Channels,
    viewer: &Viewer,
    space_id: &str,
) -> Result<AvatarPlan, AvatarError> {
    ch.store()
        .read(
            |db| -> steve_store::Result<Result<AvatarPlan, AvatarError>> {
                if !settings::user_is_member(db, &viewer.ws, &viewer.user)? {
                    return Ok(Err(AvatarError::NotFound));
                }
                let Some(space) = channel_spaces::rows::get_in_workspace(db, &viewer.ws, space_id)?
                else {
                    return Ok(Err(AvatarError::NotFound));
                };

                // S4: Enforce `mode=self` personal space isolation via `space_identities.owner_user`.
                // A space seen solely through personal connections belongs strictly to those owners;
                // other workspace members receive 404 NotFound.
                let receivers = channel_spaces::registration::receivers(db, &space.id)?;
                let active_identities = channel_spaces::rows::identities(db, &space.id)?;
                let mut owner_by_conn: HashMap<String, Option<String>> = HashMap::new();
                for r in &receivers {
                    owner_by_conn.insert(r.connection.clone(), r.user.clone());
                }

                let viewer_can_see_space = if !active_identities.is_empty() {
                    let mut saw_allowed = false;
                    for id in &active_identities {
                        // S4: `space_identities.owner_user` is authoritative for `mode=self`
                        // isolation regardless of whether the backing account row is marked
                        // personal; when `owner_user` is NULL on a personal identity, fall back
                        // to `connections::lifecycle::personal_user`.
                        let resolved_owner = match owner_by_conn
                            .get(&id.connection_id)
                            .and_then(|o| o.as_deref())
                        {
                            Some(u) => Some(u.to_owned()),
                            None if id.personal => connections::lifecycle::personal_user(
                                db,
                                &viewer.ws,
                                &id.connection_id,
                            )?,
                            None => None,
                        };
                        if resolved_owner.is_none()
                            || resolved_owner.as_deref() == Some(viewer.user.as_str())
                        {
                            saw_allowed = true;
                            break;
                        }
                    }
                    saw_allowed
                } else if !receivers.is_empty() {
                    let mut saw_allowed = false;
                    for r in &receivers {
                        let resolved_owner = match r.user.as_deref() {
                            Some(u) => Some(u.to_owned()),
                            None => connections::lifecycle::personal_user(
                                db,
                                &viewer.ws,
                                &r.connection,
                            )?,
                        };
                        if resolved_owner.is_none()
                            || resolved_owner.as_deref() == Some(viewer.user.as_str())
                        {
                            saw_allowed = true;
                            break;
                        }
                    }
                    saw_allowed
                } else {
                    let fallback_conn = if !space.connection_id.is_empty() {
                        Some(space.connection_id.as_str())
                    } else if !space.via.is_empty() {
                        Some(space.via.as_str())
                    } else {
                        None
                    };
                    match fallback_conn {
                        Some(conn_id) => {
                            connection_allows_viewer(db, &viewer.ws, &viewer.user, conn_id, None)?
                        }
                        None => false,
                    }
                };
                if !viewer_can_see_space {
                    return Ok(Err(AvatarError::NotFound));
                }

                let Some(meta) = space_v2::get_meta(db, &space.id)? else {
                    return Ok(Err(AvatarError::NotFound));
                };
                let Some(asset_id) = meta
                    .avatar_asset_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|id| is_valid_avatar_asset_id(id))
                    .map(str::to_owned)
                else {
                    return Ok(Err(AvatarError::NotFound));
                };

                // S4: Only route `space.external_id` + `avatar_asset_id` through connections that
                // are (1) authorized for this viewer and (2) match the space's owning connection
                // route (`adapter`, `platform`, `realm`) so opaque IDs are never sent to an
                // unrelated connection.
                let primary_conn = if !space.connection_id.is_empty() {
                    Some(space.connection_id.as_str())
                } else if !space.via.is_empty() {
                    Some(space.via.as_str())
                } else {
                    None
                };
                let primary_route = match primary_conn {
                    Some(cid) => connection_route_key(db, &viewer.ws, cid)?,
                    None => None,
                };

                let mut candidate_connections = Vec::new();
                if !space.connection_id.is_empty() {
                    let known_owner = owner_by_conn
                        .get(&space.connection_id)
                        .map(|o| o.as_deref());
                    if connection_allows_viewer(
                        db,
                        &viewer.ws,
                        &viewer.user,
                        &space.connection_id,
                        known_owner,
                    )? {
                        candidate_connections.push(space.connection_id.clone());
                    }
                }
                for id in active_identities {
                    if id.connection_id.is_empty()
                        || candidate_connections.iter().any(|c| c == &id.connection_id)
                    {
                        continue;
                    }
                    let known_owner = match owner_by_conn
                        .get(&id.connection_id)
                        .and_then(|o| o.as_deref())
                    {
                        Some(u) => Some(Some(u)),
                        None if !id.personal => Some(None),
                        None => None,
                    };
                    if !connection_allows_viewer(
                        db,
                        &viewer.ws,
                        &viewer.user,
                        &id.connection_id,
                        known_owner,
                    )? {
                        continue;
                    }
                    if let Some(ref expected) = primary_route {
                        let candidate_route =
                            connection_route_key(db, &viewer.ws, &id.connection_id)?;
                        if candidate_route.as_ref() != Some(expected) {
                            continue;
                        }
                    }
                    candidate_connections.push(id.connection_id);
                }

                Ok(Ok(AvatarPlan {
                    remote_space_id: space.external_id,
                    asset_id,
                    candidate_connections,
                }))
            },
        )
        .map_err(|_| AvatarError::Provider)?
}

fn plan_party_avatar(
    ch: &Channels,
    viewer: &Viewer,
    party_id: &str,
) -> Result<AvatarPlan, AvatarError> {
    ch.store()
        .read(
            |db| -> steve_store::Result<Result<AvatarPlan, AvatarError>> {
                if !settings::user_is_member(db, &viewer.ws, &viewer.user)? {
                    return Ok(Err(AvatarError::NotFound));
                }
                let Some(party) = db.contacts().current_party(party_id)? else {
                    return Ok(Err(AvatarError::NotFound));
                };
                if party.workspace_id != viewer.ws
                    || party.status != "active"
                    || !viewer.sees(&party.visibility, &party.created_by)
                {
                    return Ok(Err(AvatarError::NotFound));
                }
                let Some(asset_id) = party
                    .avatar
                    .get("asset_id")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|id| is_valid_avatar_asset_id(id))
                    .map(str::to_owned)
                else {
                    return Ok(Err(AvatarError::NotFound));
                };
                let Some(connection_id) = party
                    .avatar
                    .get("connection_id")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|c| !c.is_empty())
                    .map(str::to_owned)
                else {
                    return Ok(Err(AvatarError::NotFound));
                };
                let Some(rc) = steve_store::Connections(db).get(&connection_id)? else {
                    return Ok(Err(AvatarError::Disconnected));
                };
                if rc.workspace_id != viewer.ws {
                    return Ok(Err(AvatarError::NotFound));
                }
                // Never allow another workspace member to drive downloads over a user's personal
                // delegated connection.
                if !connection_allows_viewer(db, &viewer.ws, &viewer.user, &connection_id, None)? {
                    return Ok(Err(AvatarError::NotFound));
                }
                let remote_space_id = party
                    .avatar
                    .get("space_id")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .unwrap_or_default()
                    .to_owned();
                Ok(Ok(AvatarPlan {
                    remote_space_id,
                    asset_id,
                    candidate_connections: vec![connection_id],
                }))
            },
        )
        .map_err(|_| AvatarError::Provider)?
}

async fn acquire_slot() -> Result<OwnedSemaphorePermit, AvatarError> {
    tokio::time::timeout(
        AVATAR_QUEUE_WAIT,
        Arc::clone(&AVATAR_SEMAPHORE).acquire_owned(),
    )
    .await
    .map_err(|_| AvatarError::Busy)?
    .map_err(|_| AvatarError::Busy)
}

async fn fetch_cached_or_singleflight(
    ch: &Channels,
    ws: &str,
    plan: &AvatarPlan,
) -> Result<FetchedAvatar, AvatarError> {
    let (conn_id, bound) = plan
        .candidate_connections
        .iter()
        .find_map(|cid| ch.drivers().get(cid).map(|b| (cid.clone(), b)))
        .ok_or(AvatarError::Disconnected)?;

    let cache_key = AvatarCacheKey {
        ws: ws.to_owned(),
        connection_id: conn_id,
        remote_space_id: plan.remote_space_id.clone(),
        asset_id: plan.asset_id.clone(),
    };

    if let Some(hit) = lock_mutex(&AVATAR_CACHE).get(&cache_key) {
        return Ok(hit);
    }

    enum SingleflightRole {
        Leader(InflightTx),
        Follower(watch::Receiver<Option<Result<FetchedAvatar, AvatarError>>>),
    }

    let role = {
        let mut inflight = lock_mutex(&AVATAR_INFLIGHT);
        if let Some(existing) = inflight.get(&cache_key) {
            SingleflightRole::Follower(existing.subscribe())
        } else {
            let (tx, _rx) = watch::channel(None);
            let tx = Arc::new(tx);
            inflight.insert(cache_key.clone(), Arc::clone(&tx));
            SingleflightRole::Leader(tx)
        }
    };

    let tx = match role {
        SingleflightRole::Follower(mut rx) => {
            let awaited = tokio::time::timeout(
                AVATAR_FETCH_TIMEOUT + AVATAR_QUEUE_WAIT,
                rx.wait_for(|v| v.is_some()),
            )
            .await
            .map_err(|_| AvatarError::Timeout)?
            .map_err(|_| AvatarError::Provider)?;
            return awaited.clone().unwrap_or(Err(AvatarError::Provider));
        }
        SingleflightRole::Leader(tx) => tx,
    };

    let mut guard = InflightGuard {
        key: cache_key.clone(),
        tx,
        settled: false,
    };

    let fetch_res = async {
        let _slot = acquire_slot().await?;
        let req = MediaDownloadReq {
            locator: MessageLocator {
                space_id: RemoteSpaceId::new(plan.remote_space_id.clone()),
                source_id: None,
                platform_id: None,
            },
            asset_id: AssetId::new(plan.asset_id.clone()),
            max_bytes: MAX_AVATAR_BYTES,
        };
        let payload =
            tokio::time::timeout(AVATAR_FETCH_TIMEOUT, bound.driver().download_media(req))
                .await
                .map_err(|_| AvatarError::Timeout)?
                .map_err(|err| AvatarError::from_channel_error(&err))?;

        if (payload.bytes.len() as u64) > MAX_AVATAR_BYTES {
            return Err(AvatarError::TooLarge);
        }
        let expected_sha = payload.sha256_hex.trim();
        if !expected_sha.is_empty() {
            use sha2::Digest;
            use std::fmt::Write as _;
            let digest = sha2::Sha256::digest(&payload.bytes);
            let mut actual_sha = String::with_capacity(digest.len() * 2);
            for b in digest {
                let _ = write!(&mut actual_sha, "{b:02x}");
            }
            if !actual_sha.eq_ignore_ascii_case(expected_sha) {
                return Err(AvatarError::InvalidImage);
            }
        }
        let mime = crate::media::sniff(&payload.bytes);
        if !mime.starts_with("image/") {
            return Err(AvatarError::InvalidImage);
        }
        Ok(FetchedAvatar {
            bytes: payload.bytes,
            mime,
        })
    }
    .await;

    if let Ok(ref fetched) = fetch_res {
        lock_mutex(&AVATAR_CACHE).insert(cache_key, fetched.clone());
    }
    guard.settle(fetch_res.clone());
    fetch_res
}

async fn run_avatar_plan<F>(f: F) -> Result<AvatarPlan, AvatarError>
where
    F: FnOnce() -> Result<AvatarPlan, AvatarError> + Send + 'static,
{
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|_| AvatarError::Provider)?
}

/// Proxies one space avatar via its bound `channel.v2` driver (`media.download`).
///
/// Enforces workspace membership + `mode=self` space isolation before and after fetching,
/// coalesces concurrent requests via singleflight + bounded LRU/TTL cache, caps concurrency,
/// size, and wall-clock time, and fails closed unless the payload magic-sniffs as a raster image.
pub async fn fetch_space_avatar(
    ch: &Channels,
    viewer: &Viewer,
    space_id: &str,
) -> Result<FetchedAvatar, AvatarError> {
    let started = Instant::now();
    let result = fetch_space_avatar_inner(ch, viewer, space_id).await;
    let outcome = match &result {
        Ok(_) => "ok",
        Err(err) => err.outcome_label(),
    };
    metrics::counter!("steve_channel_avatar_fetch_total", "outcome" => outcome).increment(1);
    metrics::histogram!("steve_channel_avatar_fetch_seconds", "outcome" => outcome)
        .record(started.elapsed().as_secs_f64());
    result
}

async fn fetch_space_avatar_inner(
    ch: &Channels,
    viewer: &Viewer,
    space_id: &str,
) -> Result<FetchedAvatar, AvatarError> {
    let ch_pre = ch.clone();
    let viewer_pre = viewer.clone();
    let sid_pre = space_id.to_owned();
    let plan = run_avatar_plan(move || plan_space_avatar(&ch_pre, &viewer_pre, &sid_pre)).await?;
    let fetched = fetch_cached_or_singleflight(ch, &viewer.ws, &plan).await?;
    // Re-check visibility & asset binding after download/cache hit so lost access fails closed.
    let ch_post = ch.clone();
    let viewer_post = viewer.clone();
    let sid_post = space_id.to_owned();
    let rechecked =
        run_avatar_plan(move || plan_space_avatar(&ch_post, &viewer_post, &sid_post)).await?;
    if rechecked.asset_id != plan.asset_id || rechecked.remote_space_id != plan.remote_space_id {
        return Err(AvatarError::NotFound);
    }
    Ok(fetched)
}

/// Proxies one `channel.v2` contact party avatar via its bound driver (`media.download`).
///
/// Shares the exact same security model as [`fetch_space_avatar`]: workspace membership +
/// `Viewer::sees` + connection ownership before and after fetching, bounded cache + singleflight,
/// size/timeout/concurrency caps, and magic-byte raster sniffing.
pub async fn fetch_party_avatar(
    ch: &Channels,
    viewer: &Viewer,
    party_id: &str,
) -> Result<FetchedAvatar, AvatarError> {
    let started = Instant::now();
    let result = fetch_party_avatar_inner(ch, viewer, party_id).await;
    let outcome = match &result {
        Ok(_) => "ok",
        Err(err) => err.outcome_label(),
    };
    metrics::counter!("steve_channel_avatar_fetch_total", "outcome" => outcome).increment(1);
    metrics::histogram!("steve_channel_avatar_fetch_seconds", "outcome" => outcome)
        .record(started.elapsed().as_secs_f64());
    result
}

async fn fetch_party_avatar_inner(
    ch: &Channels,
    viewer: &Viewer,
    party_id: &str,
) -> Result<FetchedAvatar, AvatarError> {
    let ch_pre = ch.clone();
    let viewer_pre = viewer.clone();
    let pid_pre = party_id.to_owned();
    let plan = run_avatar_plan(move || plan_party_avatar(&ch_pre, &viewer_pre, &pid_pre)).await?;
    let fetched = fetch_cached_or_singleflight(ch, &viewer.ws, &plan).await?;
    // Re-check visibility & asset binding after download/cache hit so lost access fails closed.
    let ch_post = ch.clone();
    let viewer_post = viewer.clone();
    let pid_post = party_id.to_owned();
    let rechecked =
        run_avatar_plan(move || plan_party_avatar(&ch_post, &viewer_post, &pid_post)).await?;
    if rechecked.asset_id != plan.asset_id
        || rechecked.candidate_connections != plan.candidate_connections
    {
        return Err(AvatarError::NotFound);
    }
    Ok(fetched)
}

#[cfg(test)]
mod tests {
    use super::*;
    use steve_channel_api::ExternalBoundary;

    #[test]
    fn resolve_space_avatar_url_uses_hub_proxy_only_and_never_forwards_external_urls() {
        let with_asset = SpaceV2Meta {
            avatar_asset_id: Some("asset_space_1".into()),
            native_url: None,
            external_boundary: ExternalBoundary::Unknown,
            members_complete: false,
            human_member_count: None,
            bot_member_count: None,
        };
        assert_eq!(
            resolve_space_avatar_url("spc_1", Some(&with_asset)).as_deref(),
            Some("/api/spaces/spc_1/avatar")
        );

        let url_only = SpaceV2Meta {
            avatar_asset_id: None,
            ..with_asset.clone()
        };
        assert_eq!(resolve_space_avatar_url("spc_1", Some(&url_only)), None);

        for bad in [
            ".",
            "..",
            "../admin",
            "a/b",
            "a\\b",
            "a?b",
            "a#b",
            "a%2Fb",
            "bad asset",
        ] {
            assert!(
                !is_valid_avatar_asset_id(bad),
                "avatar asset id {bad:?} must be rejected"
            );
            let invalid_asset = SpaceV2Meta {
                avatar_asset_id: Some(bad.into()),
                ..with_asset.clone()
            };
            assert_eq!(
                resolve_space_avatar_url("spc_1", Some(&invalid_asset)),
                None
            );
        }
        assert_eq!(resolve_space_avatar_url("spc_1", None), None);
        assert_eq!(party_avatar_api_url("ct_1"), "/api/parties/ct_1/avatar");
    }
}
