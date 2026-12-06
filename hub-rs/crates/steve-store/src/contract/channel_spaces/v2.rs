//! Strongly-typed `channel.v2` metadata persistence on `spaces`: proxied avatar asset id, native
//! deep link, fail-closed [`ExternalBoundary`], `members_complete`, and human/bot member split
//! counts.

use std::collections::BTreeMap;

use sea_query::{Cond, Expr, ExprTrait, Query};
use steve_channel_api::ExternalBoundary;

use crate::contract::Q;
use crate::{Read, Result, W};

/// Maximum age of a non-DM space's live membership verification snapshot (`member_count` +
/// `bot_count`). Because providers like Feishu do not push third-party bot join/leave events and
/// transient disconnects can drop membership webhooks, non-DM spaces must re-verify within this
/// window or fail closed to `MembershipUnverified`.
pub const MEMBERSHIP_VERIFY_TTL_MS: i64 = 5 * 60 * 1000;
/// Silent verification renewal threshold (TTL / 2): refreshes `membership_verified_at` in place
/// once past half the TTL without bumping `spaces.updated` or emitting `ChannelsEvent::Space`.
const MEMBERSHIP_VERIFY_REFRESH_INTERVAL_MS: i64 = MEMBERSHIP_VERIFY_TTL_MS / 2;

/// Maps [`ExternalBoundary`] to its checked SQL column value.
pub const fn external_boundary_str(boundary: ExternalBoundary) -> &'static str {
    match boundary {
        ExternalBoundary::InternalOnly => "internal_only",
        ExternalBoundary::HasExternal => "has_external",
        ExternalBoundary::Unknown => "unknown",
    }
}

/// Parses a checked SQL `external_boundary` value back into [`ExternalBoundary`].
pub fn parse_external_boundary(raw: &str) -> ExternalBoundary {
    match raw {
        "internal_only" => ExternalBoundary::InternalOnly,
        "has_external" => ExternalBoundary::HasExternal,
        _ => ExternalBoundary::Unknown,
    }
}

/// Hydrated `channel.v2` metadata fields of a `spaces` row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpaceV2Meta {
    pub avatar_asset_id: Option<String>,
    pub native_url: Option<String>,
    pub external_boundary: ExternalBoundary,
    pub members_complete: bool,
    pub human_member_count: Option<u32>,
    pub bot_member_count: Option<u32>,
}

/// Upsert payload for `channel.v2` space metadata.
#[derive(Debug, Clone)]
pub struct SpaceV2MetaUpdate<'a> {
    pub avatar_asset_id: Option<&'a str>,
    pub native_url: Option<&'a str>,
    pub external_boundary: ExternalBoundary,
    pub members_complete: bool,
    pub member_count: Option<u32>,
    pub human_member_count: Option<u32>,
    pub bot_member_count: Option<u32>,
    /// Connection whose live `channel.v2` sync verified this space's complete internal membership.
    /// Written to `membership_verified_conn` / `membership_verified_at` ONLY when
    /// `members_complete == true && external_boundary == InternalOnly && verified_conn.is_some()`;
    /// cleared fail-closed otherwise.
    pub verified_conn: Option<&'a str>,
}

/// Persists `channel.v2` space metadata and keeps legacy `has_external` / `member_count` /
/// `membership_verified_conn` aligned.
///
/// Fail-closed rules:
/// - If `members_complete == false` and `external_boundary == InternalOnly`, the stored boundary is
///   downgraded to `ExternalBoundary::Unknown` so incomplete syncs can never claim internal-only
///   audience safety.
/// - `membership_verified_conn` / `membership_verified_at` are populated ONLY when
///   `members_complete && effective_boundary == InternalOnly && verified_conn.is_some()`, and
///   explicitly cleared (`NULL`) otherwise.
pub fn update_meta(
    w: &mut W<'_>,
    ws: &str,
    space_id: &str,
    u: &SpaceV2MetaUpdate<'_>,
    kind: steve_types::SpaceEventKind,
    updated_at: i64,
) -> Result<bool> {
    let effective_boundary =
        if !u.members_complete && u.external_boundary == ExternalBoundary::InternalOnly {
            ExternalBoundary::Unknown
        } else {
            u.external_boundary
        };

    let next_verified_conn = (u.members_complete
        && effective_boundary == ExternalBoundary::InternalOnly)
        .then_some(u.verified_conn)
        .flatten();

    let mut q = Query::update();
    q.table("spaces")
        .value("avatar_asset_id", u.avatar_asset_id)
        .value("native_url", u.native_url)
        .value(
            "external_boundary",
            external_boundary_str(effective_boundary),
        )
        .value("members_complete", i64::from(u.members_complete))
        .value("human_member_count", u.human_member_count.map(i64::from))
        .value("bot_count", u.bot_member_count.map(i64::from))
        .value(
            "has_external",
            i64::from(effective_boundary == ExternalBoundary::HasExternal),
        )
        .value("updated", updated_at)
        .and_where(Expr::col("workspace_id").eq(ws))
        .and_where(Expr::col("id").eq(space_id));

    if let Some(conn) = next_verified_conn {
        q.value("membership_verified_conn", Some(conn))
            .value("membership_verified_at", Some(updated_at));
    } else {
        q.value("membership_verified_conn", Option::<&str>::None)
            .value("membership_verified_at", Option::<i64>::None);
    }

    if let Some(total) = u.member_count {
        q.value("member_count", i64::from(total));
    }

    let d = w.db().dialect();
    let mut diff = Cond::any()
        .add(d.null_safe_ne(Expr::col("avatar_asset_id"), Expr::val(u.avatar_asset_id)))
        .add(d.null_safe_ne(Expr::col("native_url"), Expr::val(u.native_url)))
        .add(d.null_safe_ne(
            Expr::col("external_boundary"),
            Expr::val(external_boundary_str(effective_boundary)),
        ))
        .add(d.null_safe_ne(
            Expr::col("members_complete"),
            Expr::val(i64::from(u.members_complete)),
        ))
        .add(d.null_safe_ne(
            Expr::col("human_member_count"),
            Expr::val(u.human_member_count.map(i64::from)),
        ))
        .add(d.null_safe_ne(
            Expr::col("bot_count"),
            Expr::val(u.bot_member_count.map(i64::from)),
        ))
        .add(d.null_safe_ne(
            Expr::col("has_external"),
            Expr::val(i64::from(
                effective_boundary == ExternalBoundary::HasExternal,
            )),
        ));
    if let Some(total) = u.member_count {
        diff = diff.add(d.null_safe_ne(Expr::col("member_count"), Expr::val(i64::from(total))));
    }
    if let Some(conn) = next_verified_conn {
        diff = diff
            .add(d.null_safe_ne(Expr::col("membership_verified_conn"), Expr::val(Some(conn))))
            .add(Expr::col("membership_verified_at").is_null());
    } else {
        diff = diff
            .add(Expr::col("membership_verified_conn").is_not_null())
            .add(Expr::col("membership_verified_at").is_not_null());
    }
    q.cond_where(diff);

    let changed = w.exec(&q)?;
    if changed == 0 {
        if let Some(conn) = next_verified_conn {
            let refresh_before = updated_at.saturating_sub(MEMBERSHIP_VERIFY_REFRESH_INTERVAL_MS);
            let mut renew = Query::update();
            renew
                .table("spaces")
                .value("membership_verified_at", Some(updated_at))
                .and_where(Expr::col("workspace_id").eq(ws))
                .and_where(Expr::col("id").eq(space_id))
                .and_where(Expr::col("membership_verified_conn").eq(conn))
                .and_where(Expr::col("membership_verified_at").lte(refresh_before));
            let _ = w.exec(&renew)?;
        }
        return Ok(false);
    }
    w.emit(steve_types::ChannelsEvent::Space {
        id: space_id.into(),
        ws: ws.into(),
        kind,
    });
    Ok(true)
}

/// Updates only presentation metadata (`avatar_asset_id`, `native_url`) without modifying
/// membership completeness, counts, external boundary, or `membership_verified_*` timestamps.
pub fn update_presentation_meta(
    w: &mut W<'_>,
    ws: &str,
    space_id: &str,
    avatar_asset_id: Option<&str>,
    native_url: Option<&str>,
    kind: steve_types::SpaceEventKind,
    updated_at: i64,
) -> Result<bool> {
    let d = w.db().dialect();
    let changed = w.exec(
        Query::update()
            .table("spaces")
            .value("avatar_asset_id", avatar_asset_id)
            .value("native_url", native_url)
            .value("updated", updated_at)
            .and_where(Expr::col("workspace_id").eq(ws))
            .and_where(Expr::col("id").eq(space_id))
            .cond_where(
                Cond::any()
                    .add(d.null_safe_ne(Expr::col("avatar_asset_id"), Expr::val(avatar_asset_id)))
                    .add(d.null_safe_ne(Expr::col("native_url"), Expr::val(native_url))),
            ),
    )?;
    if changed == 0 {
        return Ok(false);
    }
    w.emit(steve_types::ChannelsEvent::Space {
        id: space_id.into(),
        ws: ws.into(),
        kind,
    });
    Ok(true)
}

/// Reads `channel.v2` metadata for a single space.
pub fn get_meta(r: &mut impl Read, space_id: &str) -> Result<Option<SpaceV2Meta>> {
    r.one(
        Query::select()
            .columns([
                "avatar_asset_id",
                "native_url",
                "external_boundary",
                "members_complete",
                "human_member_count",
                "bot_count",
            ])
            .from("spaces")
            .and_where(Expr::col("id").eq(space_id)),
        |row| {
            let boundary_raw: String = row.get(2)?;
            let human: Option<i64> = row.get(4)?;
            let bot: Option<i64> = row.get(5)?;
            Ok(SpaceV2Meta {
                avatar_asset_id: row.get(0)?,
                native_url: row.get(1)?,
                external_boundary: parse_external_boundary(&boundary_raw),
                members_complete: row.get::<i64>(3)? != 0,
                human_member_count: human.and_then(|v| u32::try_from(v).ok()),
                bot_member_count: bot.and_then(|v| u32::try_from(v).ok()),
            })
        },
    )
}

/// Batch-reads `channel.v2` metadata for a set of spaces.
pub fn list_meta(r: &mut impl Read, space_ids: &[String]) -> Result<BTreeMap<String, SpaceV2Meta>> {
    if space_ids.is_empty() {
        return Ok(BTreeMap::new());
    }
    let sub = r.db().dialect().text_array(space_ids)?;
    let rows = r.all(
        Query::select()
            .columns([
                "id",
                "avatar_asset_id",
                "native_url",
                "external_boundary",
                "members_complete",
                "human_member_count",
                "bot_count",
            ])
            .from("spaces")
            .and_where(Expr::col("id").in_subquery(sub)),
        |row| {
            let id: String = row.get(0)?;
            let boundary_raw: String = row.get(3)?;
            let human: Option<i64> = row.get(5)?;
            let bot: Option<i64> = row.get(6)?;
            Ok((
                id,
                SpaceV2Meta {
                    avatar_asset_id: row.get(1)?,
                    native_url: row.get(2)?,
                    external_boundary: parse_external_boundary(&boundary_raw),
                    members_complete: row.get::<i64>(4)? != 0,
                    human_member_count: human.and_then(|v| u32::try_from(v).ok()),
                    bot_member_count: bot.and_then(|v| u32::try_from(v).ok()),
                },
            ))
        },
    )?;
    Ok(rows.into_iter().collect())
}

/// Returns `true` when `space_id` belongs to (or was ever observed by) a `channel.v2` connection,
/// remaining true even after `spaces.connection_id` is cleared on disconnect.
pub fn is_v2_space(
    r: &mut impl Read,
    ws: &str,
    space_id: &str,
    connection_id: &str,
) -> Result<bool> {
    if !connection_id.is_empty()
        && crate::contract::connections::v2::load_state(r, ws, connection_id)?
            .is_some_and(|s| s.account_mode.is_some())
    {
        return Ok(true);
    }
    let id_conns: Vec<String> = r.all(
        Query::select()
            .column("connection_id")
            .from("space_identities")
            .and_where(Expr::col("space_id").eq(space_id)),
        |row| row.get(0),
    )?;
    for conn in id_conns {
        if !conn.is_empty()
            && crate::contract::connections::v2::load_state(r, ws, &conn)?
                .is_some_and(|s| s.account_mode.is_some())
        {
            return Ok(true);
        }
    }
    Ok(false)
}
