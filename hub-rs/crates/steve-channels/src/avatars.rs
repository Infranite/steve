//! Group and DM space avatar persistence and authenticated proxy download (`channel.v2`).
//!
//! Security model (fail-closed, zero external URL blocklist):
//! - Steve Hub core is platform-agnostic and NEVER forwards arbitrary external third-party URLs
//!   from `SpaceMetadata.avatar_url` to browsers (preventing SSRF, browser IP/tracking-pixel
//!   leaks, non-standard ports, and internal DNS probes).
//! - Space avatars are served exclusively from the same-origin authenticated Hub proxy endpoint
//!   `/api/spaces/{id}/avatar`, backed by the validated opaque `channel.v2` `avatar_asset_id`
//!   (such as gateway media refs `a.c.<chat>.<key>` / `a.u.<user>.<key>`) fetched through the
//!   space's bound [`steve_channel_api::ChannelDriver::download_media`].
//! - Proxied downloads enforce workspace membership + space visibility before AND after fetching,
//!   bound concurrency/timeout/size, and magic-byte sniff the response to allow ONLY raster image
//!   types (`image/png`, `image/jpeg`, `image/gif`, `image/webp`) — failing closed on SVG/HTML.

use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

use steve_channel_api::{
    AssetId, ChannelError, ChannelErrorCode, MediaDownloadReq, MessageLocator, RemoteSpaceId,
    SpaceMetadata, is_valid_opaque_id,
};
use steve_store::base::Viewer;
use steve_store::channel_spaces::v2::{self as space_v2, SpaceV2Meta, SpaceV2MetaUpdate};
use steve_store::{W, channel_spaces, settings};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use crate::{ChannelResult, Channels};

/// Maximum accepted byte size of one proxied space avatar download (2 MiB).
pub const MAX_AVATAR_BYTES: u64 = 2 * 1024 * 1024;

/// Maximum wall-clock time for a single proxied space avatar download.
pub const AVATAR_FETCH_TIMEOUT: Duration = Duration::from_secs(10);

/// Maximum concurrent proxied avatar fetches across one Hub instance.
pub const AVATAR_PER_HUB_CONCURRENCY: usize = 8;

/// Maximum time an avatar fetch waits for a Hub concurrency slot before returning `busy`.
pub const AVATAR_QUEUE_WAIT: Duration = Duration::from_secs(5);

static AVATAR_SEMAPHORE: LazyLock<Arc<Semaphore>> =
    LazyLock::new(|| Arc::new(Semaphore::new(AVATAR_PER_HUB_CONCURRENCY)));

/// True when `raw` is a valid opaque `channel.v2` [`AssetId`] safe for URL path segments
/// (no whitespace, path separators, query/fragment delimiters, or percent escapes).
pub fn is_valid_avatar_asset_id(raw: &str) -> bool {
    is_valid_opaque_id(raw)
        && !raw
            .chars()
            .any(|c| c.is_whitespace() || matches!(c, '/' | '\\' | '?' | '#' | '%'))
}

/// Validates a proxied avatar [`AssetId`] using the `channel.v2` opaque identifier contract.
pub fn sanitize_avatar_asset_id(raw: Option<&AssetId>) -> Option<String> {
    let trimmed = raw?.as_str().trim();
    is_valid_avatar_asset_id(trimmed).then(|| trimmed.to_owned())
}

/// Relative same-origin Hub API path serving a space's proxied raster avatar bytes.
pub fn space_avatar_api_url(space_id: &str) -> String {
    format!("/api/spaces/{space_id}/avatar")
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
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or_else(|| existing.and_then(|prev| prev.native_url));

    Ok(space_v2::update_meta(
        w,
        ws,
        space_id,
        &SpaceV2MetaUpdate {
            avatar_url: None,
            avatar_asset_id: avatar_asset_id.as_deref(),
            native_url: native_url.as_deref(),
            external_boundary: meta.external_boundary,
            members_complete,
            member_count: meta.member_count.and_then(|v| u32::try_from(v).ok()),
            human_member_count: meta.human_member_count,
            bot_member_count: meta.bot_member_count,
            verified_conn,
        },
        updated_at,
    )?)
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
                let mut candidate_connections = Vec::new();
                if !space.connection_id.is_empty() {
                    candidate_connections.push(space.connection_id.clone());
                }
                for id in channel_spaces::rows::identities(db, &space.id)? {
                    if !id.connection_id.is_empty()
                        && !candidate_connections.iter().any(|c| c == &id.connection_id)
                    {
                        candidate_connections.push(id.connection_id);
                    }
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

async fn acquire_slot() -> Result<OwnedSemaphorePermit, AvatarError> {
    tokio::time::timeout(
        AVATAR_QUEUE_WAIT,
        Arc::clone(&AVATAR_SEMAPHORE).acquire_owned(),
    )
    .await
    .map_err(|_| AvatarError::Busy)?
    .map_err(|_| AvatarError::Busy)
}

/// Proxies one space avatar via its bound `channel.v2` driver (`media.download`).
///
/// Enforces workspace membership + space access before and after fetching, caps concurrency,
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
    let plan = plan_space_avatar(ch, viewer, space_id)?;
    let bound = plan
        .candidate_connections
        .iter()
        .find_map(|conn_id| ch.drivers().get(conn_id))
        .ok_or(AvatarError::Disconnected)?;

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
    let payload = tokio::time::timeout(AVATAR_FETCH_TIMEOUT, bound.driver().download_media(req))
        .await
        .map_err(|_| AvatarError::Timeout)?
        .map_err(|err| AvatarError::from_channel_error(&err))?;

    // Re-check visibility & asset binding after download so lost access fails closed.
    let rechecked = plan_space_avatar(ch, viewer, space_id)?;
    if rechecked.asset_id != plan.asset_id || rechecked.remote_space_id != plan.remote_space_id {
        return Err(AvatarError::NotFound);
    }

    if (payload.bytes.len() as u64) > MAX_AVATAR_BYTES {
        return Err(AvatarError::TooLarge);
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

#[cfg(test)]
mod tests {
    use super::*;
    use steve_channel_api::ExternalBoundary;

    #[test]
    fn resolve_space_avatar_url_uses_hub_proxy_only_and_never_forwards_external_urls() {
        let with_asset_and_url = SpaceV2Meta {
            avatar_url: Some("https://evil.example/pixel.png".into()),
            avatar_asset_id: Some("a.c.oc_1.a2V5".into()),
            native_url: None,
            external_boundary: ExternalBoundary::Unknown,
            members_complete: false,
            human_member_count: None,
            bot_member_count: None,
        };
        assert_eq!(
            resolve_space_avatar_url("spc_1", Some(&with_asset_and_url)).as_deref(),
            Some("/api/spaces/spc_1/avatar")
        );

        let url_only = SpaceV2Meta {
            avatar_url: Some("https://metadata.google.internal/computeMetadata/v1".into()),
            avatar_asset_id: None,
            ..with_asset_and_url.clone()
        };
        assert_eq!(resolve_space_avatar_url("spc_1", Some(&url_only)), None);

        let invalid_asset = SpaceV2Meta {
            avatar_url: None,
            avatar_asset_id: Some("bad asset id with spaces".into()),
            ..with_asset_and_url
        };
        assert_eq!(
            resolve_space_avatar_url("spc_1", Some(&invalid_asset)),
            None
        );
        assert_eq!(resolve_space_avatar_url("spc_1", None), None);
    }
}
