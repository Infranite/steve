//! Creation of channel spaces and the identities that receive their messages.

use sea_query::{Cond, Expr, ExprTrait, JoinType, OnConflict, Order, Query};
use serde_json::json;

use crate::contract::Q;
use crate::{Read, Result, W, connections};

/// Identity ordinals are stored as bits in a signed BIGINT.
pub const MAX_IDENTITIES: i64 = 62;

pub struct Receiver {
    pub connection: String,
    pub user: Option<String>,
    pub platform: Option<String>,
}

pub fn receivers(r: &mut impl Read, space: &str) -> Result<Vec<Receiver>> {
    r.all(
        Query::select()
            .columns(["connection_id", "owner_user", "platform"])
            .from("space_identities")
            .and_where(Expr::col("space_id").eq(space))
            .order_by("connection_id", Order::Asc),
        |row| {
            Ok(Receiver {
                connection: row.get(0)?,
                user: row.get(1)?,
                platform: row.get(2)?,
            })
        },
    )
}

pub fn learned_platform(r: &mut impl Read, conn: &str) -> Result<Option<String>> {
    r.one(
        Query::select()
            .column("platform")
            .from("space_identities")
            .and_where(Expr::col("connection_id").eq(conn))
            .and_where(Expr::col("platform").is_not_null())
            .limit(1),
        |row| row.get(0),
    )
}

/// The platform a non-native account (such as `ext_ws`) was observed on through space membership,
/// used when the account has no active connection of its own.
pub fn account_platform(r: &mut impl Read, ws: &str, account: &str) -> Result<Option<String>> {
    r.one(
        Query::select()
            .column(("i", "platform"))
            .from_as("space_members", "m")
            .join_as(
                JoinType::InnerJoin,
                "space_identities",
                "i",
                Expr::col(("i", "space_id")).equals(("m", "space_id")),
            )
            .and_where(Expr::col(("m", "workspace_id")).eq(ws))
            .and_where(Expr::col(("m", "account_id")).eq(account))
            .and_where(Expr::col(("i", "workspace_id")).eq(ws))
            .and_where(Expr::col(("i", "platform")).is_not_null())
            .and_where(Expr::col(("i", "platform")).ne(""))
            .order_by(("i", "joined"), Order::Desc)
            .order_by(("i", "connection_id"), Order::Asc)
            .order_by(("i", "space_id"), Order::Asc)
            .limit(1),
        |row| row.get(0),
    )
}

pub struct Space<'a> {
    pub ws: &'a str,
    pub system: &'a str,
    pub connection: &'a str,
    pub kind: &'a str,
    pub external: &'a str,
    pub name: &'a str,
    pub member_count: i64,
    pub bot_count: Option<i64>,
    pub membership_verified_conn: Option<&'a str>,
    pub has_external: bool,
    pub disclosure: &'a str,
    pub participation_mode: steve_types::ParticipationMode,
    pub platform: Option<&'a str>,
    pub now: i64,
}

pub fn create(w: &mut W<'_>, n: &Space<'_>) -> Result<bool> {
    let id = crate::uid("spc");
    let inserted = w.exec(
        Query::insert()
            .into_table("spaces")
            .columns([
                "id",
                "workspace_id",
                "system_id",
                "connection_id",
                "kind",
                "external_id",
                "name",
                "member_count",
                "bot_count",
                "membership_verified_conn",
                "membership_verified_at",
                "has_external",
                "created",
                "updated",
            ])
            .values_panic([
                id.as_str().into(),
                n.ws.into(),
                n.system.into(),
                n.connection.into(),
                n.kind.into(),
                n.external.into(),
                n.name.into(),
                n.member_count.into(),
                n.bot_count.into(),
                n.membership_verified_conn.into(),
                n.membership_verified_conn.map(|_| n.now).into(),
                i64::from(n.has_external).into(),
                n.now.into(),
                n.now.into(),
            ])
            .on_conflict(
                OnConflict::columns(["workspace_id", "connection_id", "external_id"])
                    .do_nothing()
                    .to_owned(),
            ),
    )?;
    if inserted == 0 {
        if let Some(existing) = w.one(
            Query::select()
                .column("id")
                .from("spaces")
                .and_where(Expr::col("workspace_id").eq(n.ws))
                .and_where(Expr::col("connection_id").eq(n.connection))
                .and_where(Expr::col("external_id").eq(n.external)),
            |row| row.get::<String>(0),
        )? {
            see(w, n.ws, &existing, n.connection, n.platform, n.now)?;
            ensure_settings(
                w,
                n.ws,
                &existing,
                n.disclosure,
                n.participation_mode,
                n.now,
            )?;
        }
        return Ok(false);
    }
    see(w, n.ws, &id, n.connection, n.platform, n.now)?;
    ensure_settings(w, n.ws, &id, n.disclosure, n.participation_mode, n.now)?;
    w.emit(steve_types::ChannelsEvent::Space {
        id: id.into(),
        ws: n.ws.into(),
        kind: steve_types::SpaceEventKind::Config,
    });
    Ok(true)
}

/// Inserts default `space_settings` when absent (e.g. creating a space or rejoining an abandoned
/// historical space whose settings were removed when its previous connection disconnected).
pub fn ensure_settings(
    w: &mut W<'_>,
    ws: &str,
    space: &str,
    disclosure: &str,
    participation_mode: steve_types::ParticipationMode,
    now: i64,
) -> Result<bool> {
    Ok(w.exec(
        Query::insert()
            .into_table("space_settings")
            .columns([
                "space_id",
                "workspace_id",
                "disclosure",
                "participation_mode",
                "item_defaults",
                "updated",
            ])
            .values_panic([
                space.into(),
                ws.into(),
                disclosure.into(),
                participation_mode.code().into(),
                json!({"tags": [], "project_id": null, "bot_id": null})
                    .to_string()
                    .into(),
                now.into(),
            ])
            .on_conflict(OnConflict::column("space_id").do_nothing().to_owned()),
    )? > 0)
}

/// Backfills `spaces.connection_id` when it was cleared (`ON DELETE SET NULL`) by a prior
/// connection deletion. Only fills when `connection_id IS NULL` and no other space in the same
/// workspace already owns `(workspace_id, connection_id, external_id)`.
pub fn restore_connection(
    w: &mut W<'_>,
    ws: &str,
    space: &str,
    connection: &str,
    external_id: &str,
    now: i64,
) -> Result<bool> {
    let taken = w
        .one(
            Query::select()
                .column("id")
                .from("spaces")
                .and_where(Expr::col("workspace_id").eq(ws))
                .and_where(Expr::col("connection_id").eq(connection))
                .and_where(Expr::col("external_id").eq(external_id))
                .limit(1),
            |_| Ok(()),
        )?
        .is_some();
    if taken {
        return Ok(false);
    }
    Ok(w.exec(
        Query::update()
            .table("spaces")
            .value("connection_id", connection)
            .value("updated", now)
            .and_where(Expr::col("id").eq(space))
            .and_where(Expr::col("connection_id").is_null()),
    )? > 0)
}

/// Outcome of recording a passive connection sighting in `space_identities`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sighting {
    /// No prior row existed for `(space, connection)`; inserted a new active identity row.
    Inserted,
    /// An active row already existed and its `owner_user` or `platform` metadata was updated.
    MetadataUpdated,
    /// An active row already existed with matching metadata.
    Unchanged,
    /// A departed row (`left_at IS NOT NULL`) already existed; `left_at` was kept intact so
    /// delayed or backfilled messages do not reactivate a connection that left the space.
    Left,
}

pub fn see(
    w: &mut W<'_>,
    ws: &str,
    space: &str,
    connection: &str,
    platform: Option<&str>,
    now: i64,
) -> Result<Sighting> {
    let owner = connections::lifecycle::personal_user(w, ws, connection)?;
    let existing = w.one(
        Query::select()
            .columns(["left_at", "owner_user", "platform"])
            .from("space_identities")
            .and_where(Expr::col("space_id").eq(space))
            .and_where(Expr::col("connection_id").eq(connection)),
        |row| {
            Ok((
                row.get::<Option<i64>>(0)?,
                row.get::<Option<String>>(1)?,
                row.get::<Option<String>>(2)?,
            ))
        },
    )?;
    if let Some((left_at, old_owner, old_platform)) = existing {
        let owner = if left_at.is_some() {
            owner.or_else(|| old_owner.clone())
        } else {
            owner
        };
        let platform = platform.or(old_platform.as_deref());
        let meta_changed = old_owner != owner || platform != old_platform.as_deref();
        if meta_changed {
            w.exec(
                Query::update()
                    .table("space_identities")
                    .value("owner_user", owner)
                    .value("platform", platform)
                    .and_where(Expr::col("space_id").eq(space))
                    .and_where(Expr::col("connection_id").eq(connection)),
            )?;
        }
        return Ok(if left_at.is_some() {
            Sighting::Left
        } else if meta_changed {
            Sighting::MetadataUpdated
        } else {
            Sighting::Unchanged
        });
    }
    let (count, last): (i64, Option<i64>) = w
        .one(
            Query::select()
                .expr(Expr::cust("count(*)"))
                .expr(Expr::col("ordinal").max())
                .from("space_identities")
                .and_where(Expr::col("space_id").eq(space)),
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?
        .unwrap_or_default();
    let ordinal = (count < MAX_IDENTITIES).then(|| last.map_or(0, |last| last + 1));
    w.exec(
        Query::insert()
            .into_table("space_identities")
            .columns([
                "space_id",
                "connection_id",
                "workspace_id",
                "joined",
                "ordinal",
                "owner_user",
                "platform",
            ])
            .values_panic([
                space.into(),
                connection.into(),
                ws.into(),
                now.into(),
                ordinal.into(),
                owner.into(),
                platform.into(),
            ]),
    )?;
    Ok(Sighting::Inserted)
}

pub fn describe(
    w: &mut W<'_>,
    space: &str,
    name: &str,
    members: i64,
    bot_count: Option<i64>,
    has_external: bool,
    membership_verified_conn: Option<&str>,
    now: i64,
) -> Result<()> {
    let external = w.db().dialect().greatest(
        Expr::col("has_external"),
        Expr::val(i64::from(has_external)),
    );
    let verified_at = membership_verified_conn.map(|_| now);
    let mut update = Query::update();
    update
        .table("spaces")
        .value("has_external", external)
        .value("bot_count", bot_count)
        .value("membership_verified_conn", membership_verified_conn)
        .value("membership_verified_at", verified_at)
        .value("updated", now)
        .and_where(Expr::col("id").eq(space));
    if !name.is_empty() {
        update.value("name", name);
    }
    if members > 0 {
        update.value("member_count", members);
    }
    w.exec(&update)?;
    Ok(())
}

/// Resets stored membership counts and live verification state to unknown (fail-closed) when
/// leaving or rejoining a previously abandoned non-DM space.
pub fn reset_membership(w: &mut W<'_>, space: &str, now: i64) -> Result<()> {
    w.exec(
        Query::update()
            .table("spaces")
            .value("member_count", 0i64)
            .value("bot_count", Option::<i64>::None)
            .value("human_member_count", Option::<i64>::None)
            .value("members_complete", 0i64)
            .value("external_boundary", "unknown")
            .value("membership_verified_conn", Option::<String>::None)
            .value("membership_verified_at", Option::<i64>::None)
            .value("updated", now)
            .and_where(Expr::col("id").eq(space)),
    )?;
    Ok(())
}

/// Clears `membership_verified_conn`, `membership_verified_at`, and `channel.v2` membership
/// completeness/boundary state (fail-closed) when a live membership refresh fails or an unverified
/// change occurs.
pub fn clear_membership_verified(w: &mut W<'_>, space: &str, now: i64) -> Result<()> {
    w.exec(
        Query::update()
            .table("spaces")
            .value("human_member_count", Option::<i64>::None)
            .value("members_complete", 0i64)
            .value("external_boundary", "unknown")
            .value("membership_verified_conn", Option::<String>::None)
            .value("membership_verified_at", Option::<i64>::None)
            .value("updated", now)
            .and_where(Expr::col("id").eq(space)),
    )?;
    Ok(())
}

/// Clears live membership verification and `channel.v2` completeness/boundary state on every
/// non-DM space verified by `conn`, OR attached to `conn` without another connection's active
/// `membership_verified_conn` (so stale `external_boundary = 'internal_only'` rows with
/// `membership_verified_conn IS NULL` also fail closed to `'unknown'` on reconnect/disconnect).
pub fn clear_membership_verified_for_connection(
    w: &mut W<'_>,
    conn: &str,
    now: i64,
) -> Result<u64> {
    let attached_to_conn = Cond::any().add(Expr::col("connection_id").eq(conn)).add(
        Expr::col("id").in_subquery(
            Query::select()
                .column("space_id")
                .from("space_identities")
                .and_where(Expr::col("connection_id").eq(conn))
                .to_owned(),
        ),
    );
    let owned_or_unverified = Cond::any()
        .add(Expr::col("membership_verified_conn").eq(conn))
        .add(
            Cond::all()
                .add(Expr::col("membership_verified_conn").is_null())
                .add(attached_to_conn),
        );
    w.exec(
        Query::update()
            .table("spaces")
            .value("human_member_count", Option::<i64>::None)
            .value("members_complete", 0i64)
            .value("external_boundary", "unknown")
            .value("membership_verified_conn", Option::<String>::None)
            .value("membership_verified_at", Option::<i64>::None)
            .value("updated", now)
            .cond_where(owned_or_unverified)
            .and_where(Expr::col("kind").ne("dm")),
    )
}

/// Updates only the display name of `space` without altering membership counts or verification.
pub fn rename_only(w: &mut W<'_>, space: &str, name: &str, now: i64) -> Result<bool> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return Ok(false);
    }
    let updated = w.exec(
        Query::update()
            .table("spaces")
            .value("name", trimmed)
            .value("updated", now)
            .and_where(Expr::col("id").eq(space))
            .and_where(Expr::col("name").ne(trimmed)),
    )?;
    Ok(updated > 0)
}

/// Result of attempting a compare-and-swap backfill of an empty-name space row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EmptySpaceFill {
    Updated,
    Unchanged,
    Stale,
}

/// Snapshot and replacement fields for [`fill_empty_metadata_cas`].
pub struct EmptySpaceMetadataCas<'a> {
    pub ws: &'a str,
    pub space_id: &'a str,
    pub external_id: &'a str,
    pub expected_name: &'a str,
    pub expected_kind: &'a str,
    pub expected_status: &'a str,
    pub expected_updated: i64,
    pub name: &'a str,
    pub kind: &'a str,
    pub now: i64,
}

/// Fills `name` and `kind` on an existing empty-name space row only when identity, empty name,
/// kind, status, and `updated` timestamp still match the pre-RPC snapshot.
///
/// Uses a strictly monotonic `updated` timestamp (`now.max(expected_updated + 1)`) so concurrent
/// writes in the same millisecond cannot pass the CAS. Does not alter membership counts or live
/// membership verification state.
pub fn fill_empty_metadata_cas(
    w: &mut W<'_>,
    p: &EmptySpaceMetadataCas<'_>,
) -> Result<EmptySpaceFill> {
    if !p.expected_name.trim().is_empty() {
        return Ok(EmptySpaceFill::Stale);
    }
    let trimmed = p.name.trim();
    if trimmed.is_empty() && p.kind == p.expected_kind {
        return Ok(EmptySpaceFill::Unchanged);
    }
    let next_updated = std::cmp::max(p.now, p.expected_updated.saturating_add(1));
    let mut update = Query::update();
    update
        .table("spaces")
        .value("kind", p.kind)
        .value("updated", next_updated)
        .and_where(Expr::col("id").eq(p.space_id))
        .and_where(Expr::col("workspace_id").eq(p.ws))
        .and_where(Expr::col("external_id").eq(p.external_id))
        .and_where(Expr::col("name").eq(p.expected_name))
        .and_where(Expr::col("kind").eq(p.expected_kind))
        .and_where(Expr::col("status").eq(p.expected_status))
        .and_where(Expr::col("updated").eq(p.expected_updated));
    if !trimmed.is_empty() {
        update.value("name", trimmed);
    }
    if w.exec(&update)? == 0 {
        return Ok(EmptySpaceFill::Stale);
    }
    // Both `name` and `kind` belong to config-plane space identity (`kind` drives DM/group rules,
    // quiet-group heuristics, and empty-name fallback titles), and `:467` already skipped no-ops.
    emit(w, p.ws, p.space_id, steve_types::SpaceEventKind::Config);
    Ok(EmptySpaceFill::Updated)
}

/// Marks `conn` as having left `space` (`space_identities.left_at = now`).
pub fn leave_identity(w: &mut W<'_>, space: &str, conn: &str, now: i64) -> Result<bool> {
    Ok(w.exec(
        Query::update()
            .table("space_identities")
            .value("left_at", now)
            .and_where(Expr::col("space_id").eq(space))
            .and_where(Expr::col("connection_id").eq(conn))
            .and_where(Expr::col("left_at").is_null()),
    )? != 0)
}

/// Clears `space_identities.left_at` when `conn` explicitly rejoins `space`
/// (e.g. `SpaceEvent::Joined`).
pub fn rejoin_identity(w: &mut W<'_>, space: &str, conn: &str) -> Result<bool> {
    Ok(w.exec(
        Query::update()
            .table("space_identities")
            .value("left_at", Option::<i64>::None)
            .and_where(Expr::col("space_id").eq(space))
            .and_where(Expr::col("connection_id").eq(conn))
            .and_where(Expr::col("left_at").is_not_null()),
    )? != 0)
}

/// Whether any identity row still actively sees `space` (`left_at IS NULL`).
pub fn has_active_identity(r: &mut impl Read, space: &str) -> Result<bool> {
    Ok(r.one(
        Query::select()
            .column("space_id")
            .from("space_identities")
            .and_where(Expr::col("space_id").eq(space))
            .and_where(Expr::col("left_at").is_null())
            .limit(1),
        |_| Ok(()),
    )?
    .is_some())
}

/// Clears `bot_count` to unknown (`NULL`) when an unverified bot membership change occurs without
/// a fresh provider `space_info` snapshot.
pub fn clear_bot_count(w: &mut W<'_>, space: &str, now: i64) -> Result<()> {
    w.exec(
        Query::update()
            .table("spaces")
            .value("bot_count", Option::<i64>::None)
            .value("updated", now)
            .and_where(Expr::col("id").eq(space)),
    )?;
    Ok(())
}

pub enum MembershipChange {
    Add(i64),
    Remove(i64),
}

pub fn count_members(
    w: &mut W<'_>,
    space: &str,
    delta: MembershipChange,
    has_external: bool,
    now: i64,
) -> Result<()> {
    // Only apply incremental updates when `member_count > 0` (already known). Never turn an
    // unknown `0` into `1` on a partial `MembersAdded` event.
    let members = Expr::col("member_count");
    let next: Expr = match delta {
        MembershipChange::Add(count) => {
            Expr::case(Expr::col("member_count").gt(0i64), members.add(count))
                .finally(0i64)
                .into()
        }
        MembershipChange::Remove(count) => {
            let decreased = w
                .db()
                .dialect()
                .greatest(members.sub(count), Expr::cust("0"));
            Expr::case(Expr::col("member_count").gt(0i64), decreased)
                .finally(0i64)
                .into()
        }
    };
    let external = w.db().dialect().greatest(
        Expr::col("has_external"),
        Expr::val(i64::from(has_external)),
    );
    w.exec(
        Query::update()
            .table("spaces")
            .value("member_count", next)
            .value("has_external", external)
            .value("updated", now)
            .and_where(Expr::col("id").eq(space)),
    )?;
    Ok(())
}

#[derive(Clone, Copy)]
pub enum State {
    Active,
    Left,
    Archived,
}

pub fn set_state(w: &mut W<'_>, space: &str, state: State, now: i64) -> Result<bool> {
    let status = match state {
        State::Active => "active",
        State::Left => "left",
        State::Archived => "archived",
    };
    let mut update = Query::update();
    update
        .table("spaces")
        .value("status", status)
        .value("updated", now)
        .and_where(Expr::col("id").eq(space));
    if !matches!(state, State::Active) {
        update.and_where(Expr::col("status").ne(status));
    }
    Ok(w.exec(&update)? != 0)
}

pub fn name_direct_message(w: &mut W<'_>, ws: &str, space: &str, name: &str) -> Result<()> {
    w.exec(
        Query::update()
            .table("spaces")
            .value("name", name)
            .and_where(Expr::col("id").eq(space))
            .and_where(Expr::col("workspace_id").eq(ws)),
    )?;
    emit(w, ws, space, steve_types::SpaceEventKind::Config);
    Ok(())
}

pub fn emit(w: &mut W<'_>, ws: &str, space: &str, kind: steve_types::SpaceEventKind) {
    w.emit(steve_types::ChannelsEvent::Space {
        id: space.into(),
        ws: ws.into(),
        kind,
    });
}

pub fn routed_identity(r: &mut impl Read, ws: &str, space: &str, conn: &str) -> Result<bool> {
    let has_identity = r
        .one(
            Query::select()
                .column("space_id")
                .from("space_identities")
                .and_where(Expr::col("workspace_id").eq(ws))
                .and_where(Expr::col("space_id").eq(space))
                .and_where(Expr::col("connection_id").eq(conn))
                .and_where(Expr::col("left_at").is_null()),
            |_| Ok(()),
        )?
        .is_some();
    if !has_identity {
        return Ok(false);
    }
    Ok(connections::Connections::new(r)
        .source(ws, conn)?
        .is_some_and(|row| matches!(row.status.as_str(), "ok" | "error" | "paused" | "reauth")))
}

/// Whether `conn` still actively sees `space` (`left_at IS NULL`) and is in healthy `"ok"` status
/// so its live membership-event stream can be trusted for group audience verification.
pub fn live_tracking_identity(
    r: &mut impl Read,
    ws: &str,
    space: &str,
    conn: &str,
) -> Result<bool> {
    let has_identity = r
        .one(
            Query::select()
                .column("space_id")
                .from("space_identities")
                .and_where(Expr::col("workspace_id").eq(ws))
                .and_where(Expr::col("space_id").eq(space))
                .and_where(Expr::col("connection_id").eq(conn))
                .and_where(Expr::col("left_at").is_null()),
            |_| Ok(()),
        )?
        .is_some();
    if !has_identity {
        return Ok(false);
    }
    Ok(connections::Connections::new(r)
        .source(ws, conn)?
        .is_some_and(|row| row.status == "ok"))
}
