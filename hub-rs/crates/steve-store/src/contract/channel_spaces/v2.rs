//! Strongly-typed `channel.v2` metadata persistence on `spaces`: avatar URL, native deep link,
//! fail-closed [`ExternalBoundary`], `members_complete`, and human/bot member split counts.

use std::collections::BTreeMap;

use sea_query::{Expr, ExprTrait, Query};
use steve_channel_api::ExternalBoundary;

use crate::{Read, Result, W};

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
    pub avatar_url: Option<String>,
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
    pub avatar_url: Option<&'a str>,
    pub avatar_asset_id: Option<&'a str>,
    pub native_url: Option<&'a str>,
    pub external_boundary: ExternalBoundary,
    pub members_complete: bool,
    pub member_count: Option<u32>,
    pub human_member_count: Option<u32>,
    pub bot_member_count: Option<u32>,
    /// Connection whose live `channel.v2` sync verified this space's complete internal membership.
    /// Written to `membership_verified_conn` / `membership_verified_at` ONLY when
    /// `members_complete == true && external_boundary == InternalOnly`; cleared fail-closed
    /// whenever membership is incomplete or not proven internal-only.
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
///   explicitly cleared (`NULL`) whenever `!members_complete || effective_boundary != InternalOnly`.
pub fn update_meta(
    w: &mut W<'_>,
    ws: &str,
    space_id: &str,
    u: &SpaceV2MetaUpdate<'_>,
    updated_at: i64,
) -> Result<bool> {
    let effective_boundary =
        if !u.members_complete && u.external_boundary == ExternalBoundary::InternalOnly {
            ExternalBoundary::Unknown
        } else {
            u.external_boundary
        };

    let mut q = Query::update();
    q.table("spaces")
        .value("avatar_url", u.avatar_url)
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

    if u.members_complete && effective_boundary == ExternalBoundary::InternalOnly {
        if let Some(conn) = u.verified_conn {
            q.value("membership_verified_conn", Some(conn))
                .value("membership_verified_at", Some(updated_at));
        }
    } else {
        q.value("membership_verified_conn", Option::<&str>::None)
            .value("membership_verified_at", Option::<i64>::None);
    }

    if let Some(total) = u.member_count {
        q.value("member_count", i64::from(total));
    }

    let changed = w.exec(&q)?;
    if changed == 0 {
        return Ok(false);
    }
    w.emit(steve_types::ChannelsEvent::Space {
        id: space_id.into(),
        ws: ws.into(),
    });
    Ok(true)
}

/// Reads `channel.v2` metadata for a single space.
pub fn get_meta(r: &mut impl Read, space_id: &str) -> Result<Option<SpaceV2Meta>> {
    r.one(
        Query::select()
            .columns([
                "avatar_url",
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
            let boundary_raw: String = row.get(3)?;
            let human: Option<i64> = row.get(5)?;
            let bot: Option<i64> = row.get(6)?;
            Ok(SpaceV2Meta {
                avatar_url: row.get(0)?,
                avatar_asset_id: row.get(1)?,
                native_url: row.get(2)?,
                external_boundary: parse_external_boundary(&boundary_raw),
                members_complete: row.get::<i64>(4)? != 0,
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
                "avatar_url",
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
            let boundary_raw: String = row.get(4)?;
            let human: Option<i64> = row.get(6)?;
            let bot: Option<i64> = row.get(7)?;
            Ok((
                id,
                SpaceV2Meta {
                    avatar_url: row.get(1)?,
                    avatar_asset_id: row.get(2)?,
                    native_url: row.get(3)?,
                    external_boundary: parse_external_boundary(&boundary_raw),
                    members_complete: row.get::<i64>(5)? != 0,
                    human_member_count: human.and_then(|v| u32::try_from(v).ok()),
                    bot_member_count: bot.and_then(|v| u32::try_from(v).ok()),
                },
            ))
        },
    )?;
    Ok(rows.into_iter().collect())
}
