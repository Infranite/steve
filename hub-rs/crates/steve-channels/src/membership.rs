//! Spaces and members following the provider's own events:
//! the bot added to a group creates the space and opens the “新群” decision, removed or
//! disbanded sets `status=left|archived`, people joining or leaving update `space_members` and
//! `has_external`, a renamed group gets its new name. [`Channels::sync_spaces`] creates the spaces
//! of the groups a bot is already in when it is connected (`configured=0`, no decision).
//!
//! Adapter calls (`space_info`, `members`) are best effort, as in the inbound pipeline: a failure
//! falls back to what the event says.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use steve_channel_api::{
    ExternalBoundary, MemberListReq, RemoteSpaceId, SpaceKind as V2SpaceKind, SpaceMetadata,
};
use steve_modules::contacts::PartyHooks;
use steve_store::channel_spaces::{members as member_repo, registration, v2 as space_v2};
use steve_store::{Read, W};

use crate::channel::{
    HandleRef, MemberInfo, MemberSnapshot, SpaceEvent, SpaceInfo, SpaceKind, SpaceV2Snapshot,
};
use crate::inbound::{ConnFacts, facts_system, identify_with_aliases};
use crate::spaces::{self, Mode, NewSpace, SpaceRow};
use crate::{ChannelResult, Channels};

/// Page size requested during full `channel.v2` member synchronization.
pub const V2_MEMBER_SYNC_PAGE_LIMIT: u32 = 100;

/// Maximum pages fetched during full `channel.v2` member synchronization; hitting this cap with a
/// non-empty `next_page_token` fails closed (`members_complete = false`).
pub const V2_MEMBER_SYNC_MAX_PAGES: usize = 20;

/// Maximum member rows loaded in a single stale-member pruning pass after a complete v2 snapshot.
const MEMBER_PRUNE_PAGE_LIMIT: u64 = 10_000;

/// What [`Channels::on_space_event`] did. `None` from it: the space is not known and the event
/// does not create it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpaceChange {
    /// `spc_…`
    pub space_id: String,
    /// Created by this event.
    pub created: bool,
    /// The “新群” decision opened (or already open) for it.
    pub decision_id: Option<String>,
    /// `spaces.status` afterwards.
    pub status: String,
    pub has_external: bool,
    /// Members added (`MembersAdded`, `Joined`) or removed (`MembersRemoved`).
    pub members_changed: usize,
}

impl SpaceChange {
    fn of(s: &SpaceRow) -> Self {
        Self {
            space_id: s.id.clone(),
            created: false,
            decision_id: None,
            status: s.status.clone(),
            has_external: s.has_external,
            members_changed: 0,
        }
    }
}

fn mode_of(
    w: &mut W<'_>,
    ws: &str,
    conn: &str,
    facts: &ConnFacts,
    now: i64,
) -> ChannelResult<Mode> {
    let mode = match spaces::channel_settings(w, ws, conn)? {
        Some(s) => s.mode,
        None if facts.owner_user.is_some() => Mode::Own,
        None => Mode::Bot,
    };
    spaces::ensure_channel_settings(w, ws, conn, mode, now)?;
    Ok(mode)
}

/// Classifies a channel sender's principal kind from their account and party rows.
///
/// Defaults to [`steve_channel_api::PrincipalKind::Human`] when neither row carries a
/// `"bot"` / `"app_bot"` / `"system"` marker.
pub(crate) fn classify_sender_kind(
    r: &mut impl Read,
    account_id: Option<&str>,
    party_id: Option<&str>,
) -> ChannelResult<steve_channel_api::PrincipalKind> {
    let mut resolved_party_id = None;
    if let Some(aid) = account_id
        && let Some(acc) = steve_store::Accounts(r).get(aid)?
    {
        if matches!(acc.kind.as_str(), "bot" | "app_bot") {
            return Ok(steve_channel_api::PrincipalKind::Bot);
        }
        if acc.kind == "system" {
            return Ok(steve_channel_api::PrincipalKind::System);
        }
        if !acc.party_id.trim().is_empty() {
            resolved_party_id = Some(acc.party_id);
        }
    }
    let mut contacts = steve_store::Contacts::new(r);
    let second_party = party_id.filter(|pid| resolved_party_id.as_deref() != Some(*pid));
    for pid in [resolved_party_id.as_deref(), second_party]
        .into_iter()
        .flatten()
    {
        let Some(party) = contacts.party(pid)? else {
            continue;
        };
        if party.kind == "bot" || party.contact_kind.as_deref() == Some("bot") {
            return Ok(steve_channel_api::PrincipalKind::Bot);
        }
        if party.kind == "system" || party.contact_kind.as_deref() == Some("system") {
            return Ok(steve_channel_api::PrincipalKind::System);
        }
    }
    Ok(steve_channel_api::PrincipalKind::Human)
}

/// Returns `true` when `account_id` is a bot account or belongs to a bot party.
pub(crate) fn is_bot_account(r: &mut impl Read, account_id: &str) -> ChannelResult<bool> {
    Ok(classify_sender_kind(r, Some(account_id), None)? == steve_channel_api::PrincipalKind::Bot)
}

/// Returns `true` when the optional `(account_id, party_id)` sender resolves to a bot.
pub(crate) fn is_bot_sender(
    r: &mut impl Read,
    account_id: Option<&str>,
    party_id: Option<&str>,
) -> ChannelResult<bool> {
    Ok(classify_sender_kind(r, account_id, party_id)? == steve_channel_api::PrincipalKind::Bot)
}

/// Returns `true` when `message_id` in `ws` was sent by a bot account or bot party.
pub(crate) fn is_bot_message_sender(
    r: &mut impl Read,
    ws: &str,
    message_id: &str,
) -> ChannelResult<bool> {
    let Some(source) = steve_store::channel_message_repo::ingress::source(r, ws, message_id)?
    else {
        return Ok(false);
    };
    is_bot_sender(r, source.account.as_deref(), source.party.as_deref())
}

/// Returns `true` when `message_id` in `ws` was authored by a principal outside
/// `Human | ExternalGuest` (for example `Bot` or `System`).
pub(crate) fn is_non_human_message_sender(
    r: &mut impl Read,
    ws: &str,
    message_id: &str,
) -> ChannelResult<bool> {
    let Some(source) = steve_store::channel_message_repo::ingress::source(r, ws, message_id)?
    else {
        return Ok(false);
    };
    Ok(!matches!(
        classify_sender_kind(r, source.account.as_deref(), source.party.as_deref())?,
        steve_channel_api::PrincipalKind::Human | steve_channel_api::PrincipalKind::ExternalGuest
    ))
}

/// The space's row after an update.
fn reload(w: &mut W<'_>, id: &str) -> ChannelResult<SpaceRow> {
    steve_store::channel_spaces::rows::get(w, id)?
        .ok_or_else(|| steve_modules::ApiError::not_found("空间"))
}

/// Name, counts, external flag and live tracking connection from a fresh `space_info` (empty names are not written).
fn apply_info(
    w: &mut W<'_>,
    id: &str,
    info: &SpaceInfo,
    verified_conn: Option<&str>,
    now: i64,
) -> ChannelResult<()> {
    registration::describe(
        w,
        id,
        info.name.trim(),
        info.member_count,
        info.bot_count,
        info.has_external,
        verified_conn,
        now,
    )?;
    Ok(())
}

/// Adds identified members; returns `(total_added, humans_added)`.
#[allow(clippy::too_many_arguments)]
fn add_members(
    w: &mut W<'_>,
    hooks: &[Arc<dyn PartyHooks>],
    ws: &str,
    conn: &str,
    facts: &ConnFacts,
    space: &SpaceRow,
    members: &[MemberInfo],
    now: i64,
) -> ChannelResult<(usize, usize)> {
    let actor = facts.owner_user.as_deref().unwrap_or(&facts.created_by);
    let label = if space.name.is_empty() {
        "渠道成员".to_string()
    } else {
        space.name.clone()
    };
    let mut total = 0;
    let mut humans = 0;
    for m in members {
        if let Some(id) = identify_with_aliases(
            w,
            ws,
            conn,
            actor,
            &m.handle,
            &m.aliases,
            Some(&m.name),
            &label,
            m.role == "bot",
        ) {
            crate::avatars::persist_v2_account_avatar(
                w,
                hooks,
                ws,
                actor,
                conn,
                &id.account_id,
                m.avatar_asset_id.as_deref(),
            );
            if id.account_id != facts.account_id
                && member_repo::add(w, ws, &space.id, &id.account_id, &m.role, now)?
            {
                total += 1;
                if m.role != "bot" && !is_bot_account(w, &id.account_id)? {
                    humans += 1;
                }
            }
        }
    }
    Ok((total, humans))
}

/// The account of a handle already known in `ws` (people leaving are not identified anew).
fn known_account(r: &mut impl Read, ws: &str, h: &HandleRef) -> ChannelResult<Option<String>> {
    for x in std::iter::once(&h.handle).chain(h.extra.iter()) {
        let x = x.trim();
        if x.is_empty() {
            continue;
        }
        if let Some(account) = steve_store::accounts::by_any_handle(r, ws, x)? {
            return Ok(Some(account));
        }
    }
    Ok(None)
}

struct SpaceEventCx {
    ws: String,
    conn: String,
    facts: ConnFacts,
    ext: String,
    existing: Option<SpaceRow>,
    conn_cx: Option<steve_modules::accounts::connections::ConnCx>,
    now: i64,
}

async fn described_members(
    adapter: &dyn crate::channel::ChannelAdapter,
    cx: &steve_modules::accounts::connections::ConnCx,
    conn: &str,
    ext_id: &str,
) -> Option<MemberSnapshot> {
    match adapter.members_snapshot(cx, ext_id).await {
        Ok(m) => Some(m),
        Err(e) => {
            tracing::warn!(conn, "channel space event: members failed: {e}");
            None
        }
    }
}

/// Metadata update payload carried into a single-transaction `channel.v2` membership change.
pub(crate) struct V2MembershipMetaFinalize {
    pub external_boundary: Option<ExternalBoundary>,
    pub member_count: Option<u32>,
    pub has_external_member: bool,
    pub now: i64,
}

/// Member delta applied through [`Channels::apply_v2_membership_change`].
pub(crate) enum V2MembershipMutation {
    Added(Vec<MemberInfo>),
    Removed(Vec<HandleRef>),
}

/// Persists fail-closed `channel.v2` metadata invalidation inside the caller's write transaction.
///
/// Clears `members_complete`, `human_member_count`, `bot_count`, and `membership_verified_*` while
/// preserving sticky `ExternalBoundary::HasExternal`, `avatar_asset_id`, and `native_url`.
pub(crate) fn finalize_v2_membership_meta(
    w: &mut W<'_>,
    ws: &str,
    space_id: &str,
    prev: Option<&space_v2::SpaceV2Meta>,
    described_has_external: bool,
    fin: &V2MembershipMetaFinalize,
) -> ChannelResult<bool> {
    let boundary = if fin.external_boundary == Some(ExternalBoundary::HasExternal)
        || prev.is_some_and(|p| p.external_boundary == ExternalBoundary::HasExternal)
        || fin.has_external_member
        || described_has_external
    {
        ExternalBoundary::HasExternal
    } else {
        ExternalBoundary::Unknown
    };
    Ok(space_v2::update_meta(
        w,
        ws,
        space_id,
        &space_v2::SpaceV2MetaUpdate {
            avatar_asset_id: prev.and_then(|p| p.avatar_asset_id.as_deref()),
            native_url: prev.and_then(|p| p.native_url.as_deref()),
            external_boundary: boundary,
            members_complete: false,
            member_count: fin.member_count,
            human_member_count: None,
            bot_member_count: None,
            verified_conn: None,
        },
        steve_types::SpaceEventKind::Data,
        fin.now,
    )?)
}

/// Persists fail-closed `channel.v2` metadata invalidation, emits the space update when
/// metadata changed (or falls back to `registration::emit`), and invalidates in-flight member
/// syncs for all active connections on `space_id` within the caller's write transaction.
fn finish_member_delta_in_write(
    w: &mut W<'_>,
    ch: &Channels,
    cx: &SpaceEventCx,
    space_id: &str,
    prev_v2_meta: Option<&space_v2::SpaceV2Meta>,
    described_has_external: bool,
    v2_finalize: Option<&V2MembershipMetaFinalize>,
) -> ChannelResult<()> {
    let emitted = match v2_finalize {
        Some(fin) => finalize_v2_membership_meta(
            w,
            &cx.ws,
            space_id,
            prev_v2_meta,
            described_has_external,
            fin,
        )?,
        None => false,
    };
    if !emitted {
        registration::emit(w, &cx.ws, space_id, steve_types::SpaceEventKind::Data);
    }
    // Invalidate inside the same `store.write` transaction as member row mutations
    // (lock order: `store.write -> MemberSyncState`) so an in-flight sync sees
    // `is_stale()` immediately with zero two-phase prune/resurrect window.
    crate::inbound_v2::invalidate_space_member_syncs(w, ch, space_id, &cx.conn, &cx.ext)?;
    Ok(())
}

impl Channels {
    /// What the adapter of `conn` says about a space and its members (best effort), plus whether
    /// the adapter pushes live membership events.
    async fn describe(
        &self,
        adapter: &str,
        conn: &str,
        conn_cx: Option<&steve_modules::accounts::connections::ConnCx>,
        ext_id: &str,
        with_members: bool,
    ) -> (
        Option<SpaceInfo>,
        Option<SpaceMetadata>,
        Option<MemberSnapshot>,
        bool,
    ) {
        let Some(a) = self.adapter(adapter) else {
            return (None, None, None, false);
        };
        let tracks_membership = a.features().membership_events;
        let Some(cx) = conn_cx else {
            return (None, None, None, tracks_membership);
        };
        let (info, v2_meta) = match a.space_info_v2(cx, ext_id).await {
            Ok(Some(SpaceV2Snapshot { info, metadata })) => (Some(info), Some(metadata)),
            Ok(None) => match a.space_info(cx, ext_id).await {
                Ok(i) => (Some(i), None),
                Err(e) => {
                    tracing::warn!(conn, "channel space event: space_info failed: {e}");
                    (None, None)
                }
            },
            Err(e) => {
                tracing::warn!(conn, "channel space event: space_info_v2 failed: {e}");
                (None, None)
            }
        };
        let members = if with_members && a.features().members {
            described_members(a.as_ref(), cx, conn, ext_id).await
        } else {
            None
        };
        (info, v2_meta, members, tracks_membership)
    }

    /// Performs a full paginated `channel.v2` member & metadata sync for `(ws, conn, space_ext_id)`
    /// and persists `members_complete`, `human_member_count`, `bot_count`, `external_boundary`, and
    /// `membership_verified_conn` fail-closed.
    ///
    /// Returns `Ok(true)` only when full pagination completed (`complete == true` on every page and
    /// not truncated at [`V2_MEMBER_SYNC_MAX_PAGES`]).
    pub async fn sync_space_members_v2(
        &self,
        ws: &str,
        conn: &str,
        space_ext_id: &str,
    ) -> ChannelResult<bool> {
        self.sync_space_members_v2_with_timeout(
            ws,
            conn,
            space_ext_id,
            "member_sync",
            crate::v2_session::V2_CALL_TIMEOUT,
            None,
        )
        .await
    }

    pub(crate) async fn sync_space_members_v2_with_timeout(
        &self,
        ws: &str,
        conn: &str,
        space_ext_id: &str,
        source: &'static str,
        call_timeout: Duration,
        prefetched_meta: Option<steve_channel_api::SpaceMetadata>,
    ) -> ChannelResult<bool> {
        if let Some(bound) = self.drivers().get(conn) {
            return Ok(matches!(
                sync_space_members_v2_with_bound(
                    &self.downgrade(),
                    ws,
                    conn,
                    &bound,
                    space_ext_id,
                    source,
                    call_timeout,
                    prefetched_meta,
                    None,
                )
                .await?,
                MemberSyncOutcome::Complete
            ));
        }
        let facts = self.facts(ws, conn)?;
        let now = self.now();
        let conn_cx = self.connections().cx(ws, conn).ok();
        let (_, v2_meta, snap, tracks_membership) = self
            .describe(&facts.adapter, conn, conn_cx.as_ref(), space_ext_id, true)
            .await;
        let (Some(meta), Some(snapshot)) = (v2_meta, snap) else {
            tracing::warn!(
                conn,
                space = space_ext_id,
                "v2 member sync: adapter describe returned incomplete snapshot"
            );
            metrics::counter!(
                "steve_channel_v2_member_sync_failures_total",
                "source" => source,
                "reason" => "describe_unavailable",
            )
            .increment(1);
            return Ok(false);
        };
        let mut failure_recorded = false;
        if !snapshot.complete {
            metrics::counter!(
                "steve_channel_v2_member_sync_failures_total",
                "source" => source,
                "reason" => "incomplete",
            )
            .increment(1);
            failure_recorded = true;
        }
        let store = self.store().clone();
        let hooks = self.party_hooks();
        let completed = store.write(|w| -> ChannelResult<bool> {
            let Some(space) =
                spaces::find_as(w, ws, conn, space_ext_id, facts.platform.as_deref())?
            else {
                return Ok(false);
            };
            let (members_complete, _) = reconcile_v2_member_snapshot(
                w,
                hooks,
                ws,
                conn,
                &facts,
                &space,
                &meta,
                &snapshot,
                tracks_membership,
                false,
                0,
                now,
            )?;
            Ok(members_complete)
        })?;
        if !completed && !failure_recorded {
            metrics::counter!(
                "steve_channel_v2_member_sync_failures_total",
                "source" => source,
                "reason" => "incomplete",
            )
            .increment(1);
        }
        Ok(completed)
    }

    async fn prepare_space_event(
        &self,
        ws: &str,
        conn: &str,
        ext: &str,
        is_joined: bool,
    ) -> ChannelResult<Option<SpaceEventCx>> {
        let mut c = steve_modules::Check::new();
        c.len("space_ext_id", ext, 1, 500);
        c.done()?;
        let (ws_owned, conn_owned, ext_owned) = (ws.to_string(), conn.to_string(), ext.to_string());
        let pre = self
            .blocking(move |ch| {
                let facts = ch.facts(&ws_owned, &conn_owned)?;
                let existing = ch.store().read(|r| {
                    spaces::find_as(
                        r,
                        &ws_owned,
                        &conn_owned,
                        &ext_owned,
                        facts.platform.as_deref(),
                    )
                })?;
                if existing.is_none() && !is_joined {
                    return Ok(None);
                }
                let conn_cx = ch.adapter(&facts.adapter).and_then(|_| {
                    match ch.connections().cx(&ws_owned, &conn_owned) {
                        Ok(cx) => Some(cx),
                        Err(e) => {
                            tracing::warn!(
                                conn = conn_owned,
                                "channel space event: no connection context: {e}"
                            );
                            None
                        }
                    }
                });
                let now = ch.now();
                Ok(Some(SpaceEventCx {
                    ws: ws_owned,
                    conn: conn_owned,
                    facts,
                    ext: ext_owned,
                    existing,
                    conn_cx,
                    now,
                }))
            })
            .await?;
        if pre.is_none() {
            tracing::debug!(
                conn,
                space = ext,
                "channel space event for an unknown space"
            );
        }
        Ok(pre)
    }

    /// Applies one space event received through connection `conn` of `ws`. `Ok(None)` when the
    /// space is unknown and the event is not one that creates it (only `Joined` does).
    pub async fn on_space_event(
        &self,
        ws: &str,
        conn: &str,
        ev: SpaceEvent,
    ) -> ChannelResult<Option<SpaceChange>> {
        let ext = ev.space_ext_id().to_string();
        let is_joined = matches!(ev, SpaceEvent::Joined { .. });
        let Some(cx) = self.prepare_space_event(ws, conn, &ext, is_joined).await? else {
            return Ok(None);
        };
        match ev {
            SpaceEvent::Joined {
                name, has_external, ..
            } => self.space_joined(cx, name, has_external).await,
            SpaceEvent::Left { archived, .. } => self.space_left(cx, archived).await,
            SpaceEvent::MembersAdded {
                members,
                has_external,
                ..
            } => {
                self.space_members_added(cx, members, has_external, None)
                    .await
            }
            SpaceEvent::MembersRemoved {
                members,
                has_external,
                ..
            } => {
                self.space_members_removed(cx, members, has_external, None)
                    .await
            }
            SpaceEvent::Updated {
                name, has_external, ..
            } => self.space_updated(cx, name, has_external).await,
        }
    }

    /// Applies a `channel.v2` member add/remove delta together with v2 metadata invalidation and
    /// cross-connection member-sync cache invalidation in a single SQLite write transaction.
    pub(crate) async fn apply_v2_membership_change(
        &self,
        ws: &str,
        conn: &str,
        space_ext_id: &str,
        mutation: V2MembershipMutation,
        has_external: Option<bool>,
        finalize: V2MembershipMetaFinalize,
    ) -> ChannelResult<Option<SpaceChange>> {
        let Some(cx) = self
            .prepare_space_event(ws, conn, space_ext_id, false)
            .await?
        else {
            return Ok(None);
        };
        match mutation {
            V2MembershipMutation::Added(members) => {
                self.space_members_added(cx, members, has_external, Some(finalize))
                    .await
            }
            V2MembershipMutation::Removed(handles) => {
                self.space_members_removed(cx, handles, has_external, Some(finalize))
                    .await
            }
        }
    }

    async fn space_joined(
        &self,
        cx: SpaceEventCx,
        name: Option<String>,
        has_external: Option<bool>,
    ) -> ChannelResult<Option<SpaceChange>> {
        let (info, v2_meta, members_snap, tracks_membership) = self
            .describe(
                &cx.facts.adapter,
                &cx.conn,
                cx.conn_cx.as_ref(),
                &cx.ext,
                true,
            )
            .await;
        let fresh_info = info.is_some();
        let mut info = info.unwrap_or_else(|| SpaceInfo {
            name: name.clone().unwrap_or_default(),
            kind: SpaceKind::Group,
            member_count: 0,
            bot_count: None,
            has_external: has_external.unwrap_or(false),
        });
        let (members, snap_complete) = match members_snap {
            Some(snap) => (snap.members, snap.complete),
            None => (Vec::new(), false),
        };
        info.has_external |= has_external == Some(true) || members.iter().any(|m| m.external);
        self.blocking(move |ch| {
            ch.store()
                .write(|w| {
                    let is_v2 = v2_meta.is_some();
                    let mut change = ch.joined(
                        w,
                        &cx.ws,
                        &cx.conn,
                        &cx.facts,
                        &cx.ext,
                        &info,
                        if is_v2 { &[] } else { &members },
                        fresh_info && !is_v2,
                        tracks_membership,
                        cx.now,
                    )?;
                    if let Some(meta) = v2_meta {
                        let space = reload(w, &change.space_id)?;
                        let snapshot = MemberSnapshot {
                            members,
                            complete: snap_complete,
                        };
                        let (_, reconciled_count) = reconcile_v2_member_snapshot(
                            w,
                            ch.party_hooks(),
                            &cx.ws,
                            &cx.conn,
                            &cx.facts,
                            &space,
                            &meta,
                            &snapshot,
                            tracks_membership,
                            info.has_external,
                            0,
                            cx.now,
                        )?;
                        let updated = reload(w, &change.space_id)?;
                        change = SpaceChange {
                            created: change.created,
                            decision_id: change.decision_id,
                            members_changed: reconciled_count,
                            ..SpaceChange::of(&updated)
                        };
                    }
                    crate::inbound_v2::invalidate_space_avatar_backfills(
                        w,
                        ch,
                        &change.space_id,
                        &cx.conn,
                        &cx.ext,
                    )?;
                    crate::inbound_v2::invalidate_space_member_syncs(
                        w,
                        ch,
                        &change.space_id,
                        &cx.conn,
                        &cx.ext,
                    )?;
                    Ok(change)
                })
                .map(Some)
        })
        .await
    }

    async fn space_left(
        &self,
        cx: SpaceEventCx,
        archived: bool,
    ) -> ChannelResult<Option<SpaceChange>> {
        self.blocking(move |ch| {
            ch.store()
                .write(|w| {
                    let s = cx
                        .existing
                        .as_ref()
                        .ok_or_else(|| steve_modules::ApiError::not_found("空间"))?;
                    if !archived {
                        // Mark this connection's identity as left and remove its bot member row so
                        // `own_active_bot_count` drops immediately and cannot mask a silent third-party bot.
                        // Archiving/disbanding is chat-level (`spaces.status = "archived"`) and preserves
                        // per-connection `left_at` so unarchiving neither resurrects departed connections
                        // nor strands active sibling connections.
                        registration::leave_identity(w, &s.id, &cx.conn, cx.now)?;
                        member_repo::remove(w, &s.id, &cx.facts.account_id)?;
                    }
                    if s.kind != "dm" {
                        registration::reset_membership(w, &s.id, cx.now)?;
                    }
                    if archived || s.kind != "dm" {
                        crate::inbound_v2::invalidate_space_member_syncs(
                            w, ch, &s.id, &cx.conn, &cx.ext,
                        )?;
                    } else {
                        ch.member_sync_cache().clear_cooldown(&cx.conn, &cx.ext);
                    }
                    let still_active = !archived && registration::has_active_identity(w, &s.id)?;
                    if !still_active {
                        let status = if archived {
                            registration::State::Archived
                        } else {
                            registration::State::Left
                        };
                        if registration::set_state(w, &s.id, status, cx.now)? {
                            w.emit(steve_types::ChannelsEvent::Space {
                                id: s.id.clone().into(),
                                ws: cx.ws.as_str().into(),
                                kind: steve_types::SpaceEventKind::Config,
                            });
                        }
                        // nothing left to set up there: an open “新群” card goes away
                        crate::space_decisions::expire_for_space(
                            w,
                            &cx.ws,
                            &s.id,
                            if archived { "disbanded" } else { "left" },
                        )?;
                    } else {
                        registration::emit(w, &cx.ws, &s.id, steve_types::SpaceEventKind::Config);
                    }
                    Ok(SpaceChange::of(
                        &steve_store::channel_spaces::rows::get(w, &s.id)?
                            .ok_or_else(|| steve_modules::ApiError::not_found("空间"))?,
                    ))
                })
                .map(Some)
        })
        .await
    }

    async fn space_members_added(
        &self,
        cx: SpaceEventCx,
        members: Vec<MemberInfo>,
        has_external: Option<bool>,
        v2_finalize: Option<V2MembershipMetaFinalize>,
    ) -> ChannelResult<Option<SpaceChange>> {
        let (info, v2_meta, _, tracks_membership) = self
            .describe(
                &cx.facts.adapter,
                &cx.conn,
                cx.conn_cx.as_ref(),
                &cx.ext,
                false,
            )
            .await;
        self.blocking(move |ch| {
            ch.store()
                .write(|w| {
                    let s = cx
                        .existing
                        .as_ref()
                        .ok_or_else(|| steve_modules::ApiError::not_found("空间"))?;
                    // Capture v2 metadata before `clear_membership_verified` resets
                    // `external_boundary = "unknown"` so sticky `HasExternal` is preserved.
                    let prev_v2_meta = if v2_finalize.is_some() {
                        space_v2::get_meta(w, &s.id)?
                    } else {
                        None
                    };
                    let is_v2 = v2_finalize.is_some()
                        || v2_meta.is_some()
                        || space_v2::is_v2_space(w, &cx.ws, &s.id, &s.connection_id)?;
                    let (n, humans_added) = add_members(
                        w,
                        ch.party_hooks(),
                        &cx.ws,
                        &cx.conn,
                        &cx.facts,
                        s,
                        &members,
                        cx.now,
                    )?;
                    match &info {
                        Some(i) => {
                            // a newcomer of another organization makes it external whatever
                            // the (possibly older) read says
                            let mut i = i.clone();
                            i.has_external |=
                                members.iter().any(|m| m.external) || has_external == Some(true);
                            let verified_conn = (!is_v2
                                && tracks_membership
                                && i.member_count > 0
                                && i.bot_count.is_some())
                            .then_some(cx.conn.as_str());
                            apply_info(w, &s.id, &i, verified_conn, cx.now)?;
                            if is_v2 {
                                registration::clear_membership_verified(w, &s.id, cx.now)?;
                            }
                        }
                        None => {
                            // no fresh count: only increment human count when already known (> 0)
                            // and fail closed by clearing live verification and bot_count on non-DM spaces.
                            let ext_now = has_external.unwrap_or(s.has_external)
                                || members.iter().any(|m| m.external);
                            registration::count_members(
                                w,
                                &s.id,
                                registration::MembershipChange::Add(humans_added as i64),
                                ext_now,
                                cx.now,
                            )?;
                            if s.kind != "dm" {
                                registration::clear_membership_verified(w, &s.id, cx.now)?;
                                registration::clear_bot_count(w, &s.id, cx.now)?;
                            } else if members.iter().any(|m| m.role == "bot") {
                                registration::clear_bot_count(w, &s.id, cx.now)?;
                            }
                        }
                    }
                    finish_member_delta_in_write(
                        w,
                        ch,
                        &cx,
                        &s.id,
                        prev_v2_meta.as_ref(),
                        info.as_ref().is_some_and(|i| i.has_external),
                        v2_finalize.as_ref(),
                    )?;
                    let mut out = SpaceChange::of(&reload(w, &s.id)?);
                    out.members_changed = n;
                    Ok(out)
                })
                .map(Some)
        })
        .await
    }

    async fn space_members_removed(
        &self,
        cx: SpaceEventCx,
        members: Vec<HandleRef>,
        has_external: Option<bool>,
        v2_finalize: Option<V2MembershipMetaFinalize>,
    ) -> ChannelResult<Option<SpaceChange>> {
        let (info, v2_meta, _, tracks_membership) = self
            .describe(
                &cx.facts.adapter,
                &cx.conn,
                cx.conn_cx.as_ref(),
                &cx.ext,
                false,
            )
            .await;
        self.blocking(move |ch| {
            ch.store()
                .write(|w| {
                    let s = cx
                        .existing
                        .as_ref()
                        .ok_or_else(|| steve_modules::ApiError::not_found("空间"))?;
                    // Capture v2 metadata before `clear_membership_verified` resets
                    // `external_boundary = "unknown"` so sticky `HasExternal` is preserved.
                    let prev_v2_meta = if v2_finalize.is_some() {
                        space_v2::get_meta(w, &s.id)?
                    } else {
                        None
                    };
                    let is_v2 = v2_finalize.is_some()
                        || v2_meta.is_some()
                        || space_v2::is_v2_space(w, &cx.ws, &s.id, &s.connection_id)?;
                    let mut n = 0;
                    let mut humans_removed = 0;
                    for h in &members {
                        if let Some(account) = known_account(w, &cx.ws, h)?
                            && account != cx.facts.account_id
                        {
                            let bot = is_bot_account(w, &account)?;
                            if member_repo::remove(w, &s.id, &account)? {
                                n += 1;
                                if !bot {
                                    humans_removed += 1;
                                }
                            }
                        }
                    }
                    match &info {
                        Some(i) => {
                            let mut i = i.clone();
                            i.has_external |= has_external == Some(true);
                            let verified_conn = (!is_v2
                                && tracks_membership
                                && i.member_count > 0
                                && i.bot_count.is_some())
                            .then_some(cx.conn.as_str());
                            apply_info(w, &s.id, &i, verified_conn, cx.now)?;
                            if is_v2 {
                                registration::clear_membership_verified(w, &s.id, cx.now)?;
                            }
                        }
                        None => {
                            // Never count removed bots against human `member_count`, and fail closed
                            // by clearing verification and `bot_count` on non-DM spaces until refreshed.
                            registration::count_members(
                                w,
                                &s.id,
                                registration::MembershipChange::Remove(humans_removed as i64),
                                has_external.unwrap_or(s.has_external),
                                cx.now,
                            )?;
                            if s.kind != "dm" {
                                registration::clear_membership_verified(w, &s.id, cx.now)?;
                                registration::clear_bot_count(w, &s.id, cx.now)?;
                            }
                        }
                    }
                    finish_member_delta_in_write(
                        w,
                        ch,
                        &cx,
                        &s.id,
                        prev_v2_meta.as_ref(),
                        info.as_ref().is_some_and(|i| i.has_external),
                        v2_finalize.as_ref(),
                    )?;
                    let mut out = SpaceChange::of(&reload(w, &s.id)?);
                    out.members_changed = n;
                    Ok(out)
                })
                .map(Some)
        })
        .await
    }

    async fn space_updated(
        &self,
        cx: SpaceEventCx,
        name: Option<String>,
        has_external: Option<bool>,
    ) -> ChannelResult<Option<SpaceChange>> {
        let (info, v2_meta, _, tracks_membership) = self
            .describe(
                &cx.facts.adapter,
                &cx.conn,
                cx.conn_cx.as_ref(),
                &cx.ext,
                false,
            )
            .await;
        let fresh_info = info.is_some();
        let mut info = info.unwrap_or_else(|| SpaceInfo {
            name: String::new(),
            kind: SpaceKind::Group,
            member_count: 0,
            bot_count: None,
            has_external: has_external
                .unwrap_or_else(|| cx.existing.as_ref().is_some_and(|s| s.has_external)),
        });
        // the event's new name wins over a read that may predate the change
        if let Some(n) = name.filter(|n| !n.trim().is_empty()) {
            info.name = n;
        }
        info.has_external |= has_external == Some(true);
        let verified_base =
            fresh_info && tracks_membership && info.member_count > 0 && info.bot_count.is_some();
        self.blocking(move |ch| {
            ch.store()
                .write(|w| {
                    let s = cx
                        .existing
                        .as_ref()
                        .ok_or_else(|| steve_modules::ApiError::not_found("空间"))?;
                    let is_v2 = v2_meta.is_some()
                        || space_v2::is_v2_space(w, &cx.ws, &s.id, &s.connection_id)?;
                    let verified_conn = (!is_v2 && verified_base).then_some(cx.conn.as_str());
                    apply_info(w, &s.id, &info, verified_conn, cx.now)?;
                    registration::emit(w, &cx.ws, &s.id, steve_types::SpaceEventKind::Config);
                    Ok(SpaceChange::of(&reload(w, &s.id)?))
                })
                .map(Some)
        })
        .await
    }

    #[allow(clippy::too_many_arguments)]
    fn joined(
        &self,
        w: &mut W<'_>,
        ws: &str,
        conn: &str,
        facts: &ConnFacts,
        ext: &str,
        info: &SpaceInfo,
        members: &[MemberInfo],
        fresh_info: bool,
        tracks_membership: bool,
        now: i64,
    ) -> ChannelResult<SpaceChange> {
        let mode = mode_of(w, ws, conn, facts, now)?;
        let system = facts_system(w, &facts.account_id)?;
        // Never backfill an unknown `member_count == 0` from `members.len()` (fail-closed).
        let member_count = info.member_count;
        let has_external = info.has_external || members.iter().any(|m| m.external);
        let verified_conn =
            (fresh_info && tracks_membership && member_count > 0 && info.bot_count.is_some())
                .then_some(conn);
        let (space, created) = spaces::locate_or_create(
            w,
            &NewSpace {
                ws,
                system_id: &system,
                connection_id: conn,
                kind: info.kind,
                external_id: ext,
                name: &info.name,
                member_count,
                bot_count: info.bot_count,
                membership_verified_conn: verified_conn,
                has_external,
                participation_mode: spaces::default_new_space_participation_mode(mode, info.kind),
                now,
                platform: facts.platform.as_deref(),
            },
        )?;
        if !created {
            // added back after leaving (or a space first seen through a message): refresh it
            let rejoined = registration::rejoin_identity(w, &space.id, conn)?;
            let attached = space.via.is_empty()
                && registration::restore_connection(
                    w,
                    ws,
                    &space.id,
                    conn,
                    &space.external_id,
                    now,
                )?;
            let reactivated = space.status != "active"
                && registration::set_state(w, &space.id, registration::State::Active, now)?;
            if (!fresh_info || rejoined || attached || reactivated) && space.kind != "dm" {
                registration::reset_membership(w, &space.id, now)?;
            }
            apply_info(
                w,
                &space.id,
                &SpaceInfo {
                    name: info.name.clone(),
                    kind: info.kind,
                    member_count,
                    bot_count: info.bot_count,
                    has_external,
                },
                verified_conn,
                now,
            )?;
        }
        member_repo::add(w, ws, &space.id, &facts.account_id, "bot", now)?;
        let (n, _) = add_members(w, self.party_hooks(), ws, conn, facts, &space, members, now)?;
        let space = reload(w, &space.id)?;
        // New bot groups default to silent record (`participation_mode = record`, `configured = false`) instead of
        // opening a 4-choice ask decision in Inbox (#213); users can change the rule with one click on
        // the space page.
        registration::emit(w, ws, &space.id, steve_types::SpaceEventKind::Config);
        Ok(SpaceChange {
            created,
            decision_id: None,
            members_changed: n,
            ..SpaceChange::of(&space)
        })
    }

    /// Creates the spaces of the groups connection `conn` is already in:
    /// `configured=0`, default silent record for bot groups, no Inbox ask decision each.
    /// Known spaces are left as they are, with prior live membership verification cleared so
    /// offline membership changes cannot leak stale `Private` / `Workspace` scopes.
    pub async fn sync_spaces(
        &self,
        ws: &str,
        conn: &str,
        chats: &[(String, SpaceInfo)],
    ) -> ChannelResult<usize> {
        let (ws, conn, chats) = (ws.to_string(), conn.to_string(), chats.to_vec());
        self.blocking(move |ch| {
            let facts = ch.facts(&ws, &conn)?;
            let now = ch.now();
            ch.store().write(|w| {
                // Re-syncing chats after connect/reconnect invalidates pre-disconnect verification
                // and any in-flight background member syncs until each space gets a fresh snapshot.
                registration::clear_membership_verified_for_connection(w, &conn, now)?;
                ch.member_sync_cache().invalidate_connection(&conn);
                let mode = mode_of(w, &ws, &conn, &facts, now)?;
                let system = facts_system(w, &facts.account_id)?;
                let mut n = 0;
                for (ext, info) in &chats {
                    if ext.trim().is_empty() {
                        continue;
                    }
                    let (s, created) = spaces::locate_or_create(
                        w,
                        &NewSpace {
                            ws: &ws,
                            system_id: &system,
                            connection_id: &conn,
                            kind: info.kind,
                            external_id: ext,
                            name: &info.name,
                            member_count: info.member_count,
                            bot_count: info.bot_count,
                            membership_verified_conn: None,
                            has_external: info.has_external,
                            participation_mode: spaces::default_new_space_participation_mode(
                                mode, info.kind,
                            ),
                            now,
                            platform: facts.platform.as_deref(),
                        },
                    )?;
                    if created {
                        member_repo::add(w, &ws, &s.id, &facts.account_id, "bot", now)?;
                        n += 1;
                    }
                }
                Ok(n)
            })
        })
        .await
    }
}

/// Authoritatively reconciles a `channel.v2` [`MemberSnapshot`] + [`SpaceMetadata`] into
/// `space_members` and `spaces` (`members_complete`, `external_boundary`, `human_member_count`,
/// `membership_verified_conn`).
///
/// Used by BOTH [`Channels::sync_space_members_v2`] and [`Channels::space_joined`] so every v2
/// roster update applies identical fail-closed guarantees:
/// - Never fabricates `bot_member_count`, `member_count`, or `InternalOnly` from `None`/`Unknown`.
/// - Any member that fails [`identify_with_aliases`] (including `PrincipalKind::Unknown` or blank
///   IDs) marks the snapshot incomplete (`false`).
/// - Stale member rows absent from the snapshot are pruned ONLY when the snapshot is complete.
/// - Distinct humans are deduplicated by `party_id` (falling back to `account_id`), matching
///   `disclosure::evaluate_space_audience`.
/// - `membership_verified_conn` is granted ONLY when `members_complete`, `InternalOnly`,
///   `bot_member_count.is_some()`, and either verified DM (`space.kind == "dm"` and `meta.kind` in
///   `{Direct, SelfNote}`) or live-tracked (`tracks_membership`).
#[allow(clippy::too_many_arguments)]
fn reconcile_v2_member_snapshot(
    w: &mut W<'_>,
    hooks: &[Arc<dyn PartyHooks>],
    ws: &str,
    conn: &str,
    facts: &ConnFacts,
    space: &SpaceRow,
    meta: &SpaceMetadata,
    snapshot: &MemberSnapshot,
    tracks_membership: bool,
    force_external: bool,
    skipped_self_bots: u32,
    now: i64,
) -> ChannelResult<(bool, usize)> {
    let actor = facts.owner_user.as_deref().unwrap_or(&facts.created_by);
    let label = if space.name.is_empty() {
        "渠道成员".to_string()
    } else {
        space.name.clone()
    };
    let mut present_accounts: HashSet<String> = HashSet::new();
    let mut human_keys: HashSet<String> = HashSet::new();
    let mut bot_accounts: HashSet<String> = HashSet::new();
    let mut synced_humans: u32 = 0;
    let mut synced_bots: u32 = 0;
    let mut any_external = force_external;
    let mut members_changed = false;
    let mut unidentified_members = false;
    for m in &snapshot.members {
        if m.external {
            any_external = true;
        }
        if let Some(id) = identify_with_aliases(
            w,
            ws,
            conn,
            actor,
            &m.handle,
            &m.aliases,
            Some(&m.name),
            &label,
            m.role == "bot",
        ) {
            crate::avatars::persist_v2_account_avatar(
                w,
                hooks,
                ws,
                actor,
                conn,
                &id.account_id,
                m.avatar_asset_id.as_deref(),
            );
            let member_is_bot = m.role == "bot" || is_bot_account(w, &id.account_id)?;
            if (id.account_id != facts.account_id || !member_is_bot)
                && member_repo::add(w, ws, &space.id, &id.account_id, &m.role, now)?
            {
                members_changed = true;
            }
            present_accounts.insert(id.account_id.clone());
            if member_is_bot {
                if bot_accounts.insert(id.account_id) {
                    synced_bots = synced_bots.saturating_add(1);
                }
            } else {
                let key = if !id.party_id.is_empty() {
                    format!("p:{}", id.party_id)
                } else {
                    format!("a:{}", id.account_id)
                };
                if human_keys.insert(key) {
                    synced_humans = synced_humans.saturating_add(1);
                }
            }
        } else {
            // Fail closed: an unidentifiable member means our recorded roster is incomplete.
            unidentified_members = true;
        }
    }
    let snapshot_complete = snapshot.complete && !unidentified_members;
    // When full pagination completed cleanly and every member was identified, prune stale member
    // rows absent from the snapshot.
    if snapshot_complete {
        let existing_members = member_repo::page(w, &space.id, 0, MEMBER_PRUNE_PAGE_LIMIT)?;
        for existing in existing_members {
            if existing.account_id != facts.account_id
                && !present_accounts.contains(&existing.account_id)
                && member_repo::remove(w, &space.id, &existing.account_id)?
            {
                members_changed = true;
            }
        }
    }
    let effective_boundary =
        if any_external || meta.external_boundary == ExternalBoundary::HasExternal {
            ExternalBoundary::HasExternal
        } else if snapshot_complete {
            meta.external_boundary
        } else {
            ExternalBoundary::Unknown
        };
    let mut effective_meta = meta.clone();
    effective_meta.external_boundary = effective_boundary;
    let reported_humans = meta.human_member_count;
    let effective_humans = if snapshot_complete {
        Some(reported_humans.map_or(synced_humans, |h| h.max(synced_humans)))
    } else {
        None
    };
    effective_meta.human_member_count = effective_humans;
    let total_synced_bots = synced_bots.saturating_add(skipped_self_bots);
    // Only tighten a provider-supplied bot count upward; never synthesize `Some(_)` from `None`.
    effective_meta.bot_member_count = meta.bot_member_count.map(|b| b.max(total_synced_bots));
    let is_dm =
        space.kind == "dm" && matches!(meta.kind, V2SpaceKind::Direct | V2SpaceKind::SelfNote);
    // Fail closed if provider reports more humans (or for Mode::Own DMs, more total participants)
    // than we received and verified in the snapshot.
    let humans_consistent = match (snapshot_complete, reported_humans) {
        (true, Some(reported)) => synced_humans >= reported,
        (true, None) => true,
        (false, _) => false,
    };
    let dm_total_consistent = if snapshot_complete && is_dm && facts.owner_user.is_some() {
        meta.member_count.is_none_or(|reported_total| {
            u64::from(synced_humans) + u64::from(total_synced_bots) >= reported_total
        })
    } else {
        true
    };
    let members_complete = snapshot_complete && humans_consistent && dm_total_consistent;
    let verified_conn = (members_complete
        && effective_boundary == ExternalBoundary::InternalOnly
        && effective_meta.bot_member_count.is_some()
        && (is_dm || tracks_membership))
        .then_some(conn);
    let renamed = !effective_meta.name.trim().is_empty()
        && registration::rename_only(w, &space.id, effective_meta.name.trim(), now)?;
    let sync_kind = if renamed {
        steve_types::SpaceEventKind::Config
    } else {
        steve_types::SpaceEventKind::Data
    };
    let meta_emitted = crate::avatars::sync_space_v2_metadata(
        w,
        ws,
        &space.id,
        &effective_meta,
        members_complete,
        verified_conn,
        sync_kind,
        now,
    )?;
    if (renamed || members_changed) && !meta_emitted {
        registration::emit(w, ws, &space.id, sync_kind);
    }
    metrics::counter!(
        "steve_channel_v2_member_sync_total",
        "complete" => if members_complete { "true" } else { "false" },
        "boundary" => match effective_boundary {
            ExternalBoundary::InternalOnly => "internal_only",
            ExternalBoundary::HasExternal => "has_external",
            ExternalBoundary::Unknown => "unknown",
        }
    )
    .increment(1);
    Ok((members_complete, present_accounts.len()))
}

/// Outcome of a bounded `channel.v2` `get_space` + `list_members` sync pass.
#[doc(hidden)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MemberSyncOutcome {
    /// Complete roster reconciled and persisted.
    Complete,
    /// Fetch or pagination failed/incomplete; caller should arm the retry cooldown unless stale.
    Incomplete,
    /// Local capability/circuit pre-check reported `Unavailable`; do not arm failure cooldown.
    Unavailable,
    /// Sync was invalidated, cancelled, or the space disappeared/left before commit; drop silently.
    Stale,
}

/// Runs a bounded paginated `channel.v2` `get_space` + `list_members` sync holding only a
/// [`crate::service::WeakChannels`] handle across `.await` points so dropping the last external
/// [`Channels`] owner immediately cancels in-flight RPCs via `closed_token()`. Also enforces an
/// overall wall-clock deadline (`min(call_timeout * 2, V2_MEMBER_SYNC_TOTAL_TIMEOUT)`) across all
/// `list_members` pages so a slow multi-page group cannot hold a concurrency slot indefinitely.
///
/// When `stale_check` is provided, checks it inside the final `store.write` transaction (consistent
/// lock order: `store.write -> MemberSyncState`) and verifies `space.status == "active"`, aborting
/// without committing, arming cooldown, or recording failure metrics if invalidated concurrently.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn sync_space_members_v2_with_bound(
    ch_weak: &crate::service::WeakChannels,
    ws: &str,
    conn: &str,
    bound: &crate::drivers::BoundDriver,
    space_ext_id: &str,
    source: &'static str,
    call_timeout: Duration,
    prefetched_meta: Option<steve_channel_api::SpaceMetadata>,
    stale_check: Option<&crate::inbound_v2::MemberSyncStaleCheck>,
) -> ChannelResult<MemberSyncOutcome> {
    let is_stale = || stale_check.is_some_and(crate::inbound_v2::MemberSyncStaleCheck::is_stale);
    let hello = bound.effective_hello();
    let can_list = hello
        .capabilities
        .audience
        .spec()
        .is_some_and(|a| a.can_list_members);
    if !can_list {
        return Ok(MemberSyncOutcome::Unavailable);
    }
    let tracks_membership = hello
        .capabilities
        .audience
        .spec()
        .is_some_and(|a| a.receives_membership_events);

    let (facts, system_id, initial_name, initial_avatar, avatar_rev) = {
        let Some(ch) = ch_weak.upgrade() else {
            return Ok(MemberSyncOutcome::Stale);
        };
        let avatar_rev = ch.group_avatar_backfill().revision(conn, space_ext_id);
        let facts = ch.facts(ws, conn)?;
        let (system_id, initial_name, initial_avatar) = ch.store().read(|r| {
            let sys = facts_system(r, &facts.account_id)?;
            let existing = spaces::find_as(r, ws, conn, space_ext_id, facts.platform.as_deref())?;
            let init_name = existing.as_ref().map(|s| s.name.clone());
            let init_avatar = match existing.as_ref() {
                Some(s) => space_v2::get_meta(r, &s.id)?.and_then(|m| m.avatar_asset_id),
                None => None,
            };
            Ok::<_, crate::ChannelError>((sys, init_name, init_avatar))
        })?;
        (facts, system_id, initial_name, initial_avatar, avatar_rev)
    };

    let total_budget = call_timeout
        .saturating_mul(2)
        .min(crate::v2_session::V2_MEMBER_SYNC_TOTAL_TIMEOUT);
    let total_deadline = std::time::Instant::now() + total_budget;

    let meta = match prefetched_meta {
        Some(m) => m,
        None => {
            let remaining = total_deadline.saturating_duration_since(std::time::Instant::now());
            match crate::inbound_v2::fetch_space_metadata(
                bound,
                &RemoteSpaceId::from(space_ext_id),
                source,
                call_timeout.min(remaining),
            )
            .await
            {
                crate::inbound_v2::SpaceMetaFetch::Ok(m) => {
                    if is_stale() {
                        return Ok(MemberSyncOutcome::Stale);
                    }
                    let m = *m;
                    // Record group avatar presence/absence immediately after our own fresh
                    // `get_space` using the pre-fetch revision guard (never after up to 30 s of
                    // `list_members` pagination, and never from caller-reused `prefetched_meta`).
                    if matches!(
                        m.kind,
                        V2SpaceKind::Group | V2SpaceKind::Channel | V2SpaceKind::Forum
                    ) && let Some(ch) = ch_weak.upgrade()
                    {
                        if crate::avatars::sanitize_avatar_asset_id(m.avatar_asset_id.as_ref())
                            .is_none()
                        {
                            if is_stale() {
                                return Ok(MemberSyncOutcome::Stale);
                            }
                            ch.group_avatar_backfill().record_absent_if_unchanged(
                                conn,
                                space_ext_id,
                                avatar_rev,
                            );
                        } else {
                            ch.group_avatar_backfill()
                                .remove_cooldown_only(conn, space_ext_id);
                        }
                    }
                    m
                }
                crate::inbound_v2::SpaceMetaFetch::Unavailable => {
                    return Ok(if is_stale() {
                        MemberSyncOutcome::Stale
                    } else {
                        MemberSyncOutcome::Unavailable
                    });
                }
                crate::inbound_v2::SpaceMetaFetch::Mismatch => {
                    if is_stale() {
                        return Ok(MemberSyncOutcome::Stale);
                    }
                    metrics::counter!(
                        "steve_channel_v2_member_sync_failures_total",
                        "source" => source,
                        "reason" => "space_id_mismatch",
                    )
                    .increment(1);
                    return Ok(MemberSyncOutcome::Incomplete);
                }
                crate::inbound_v2::SpaceMetaFetch::Timeout => {
                    if is_stale() {
                        return Ok(MemberSyncOutcome::Stale);
                    }
                    metrics::counter!(
                        "steve_channel_v2_member_sync_failures_total",
                        "source" => source,
                        "reason" => "get_space_timeout",
                    )
                    .increment(1);
                    return Ok(MemberSyncOutcome::Incomplete);
                }
                crate::inbound_v2::SpaceMetaFetch::Unsupported => {
                    if is_stale() {
                        return Ok(MemberSyncOutcome::Stale);
                    }
                    metrics::counter!(
                        "steve_channel_v2_member_sync_failures_total",
                        "source" => source,
                        "reason" => "get_space_unsupported",
                    )
                    .increment(1);
                    return Ok(MemberSyncOutcome::Incomplete);
                }
                crate::inbound_v2::SpaceMetaFetch::Error => {
                    if is_stale() {
                        return Ok(MemberSyncOutcome::Stale);
                    }
                    metrics::counter!(
                        "steve_channel_v2_member_sync_failures_total",
                        "source" => source,
                        "reason" => "get_space_error",
                    )
                    .increment(1);
                    return Ok(MemberSyncOutcome::Incomplete);
                }
            }
        }
    };

    let realm = hello.realm.as_str();
    let mut members_out = Vec::new();
    let mut seen_self_bots: HashSet<String> = HashSet::new();
    let mut page_token: Option<String> = None;
    let mut seen_tokens: HashSet<String> = HashSet::new();
    // `chat_members.v1` semantics: intermediate pages report `complete: false`; ONLY the
    // terminal page (`next_page_token` absent/empty) establishes completeness via
    // `page.complete`. Any error, repeating cursor, deadline expiry, or page cap fails closed.
    let mut complete = false;
    let mut failure_recorded = false;
    for page_idx in 0..V2_MEMBER_SYNC_MAX_PAGES {
        if is_stale() {
            return Ok(MemberSyncOutcome::Stale);
        }
        let remaining = total_deadline.saturating_duration_since(std::time::Instant::now());
        if remaining.is_zero() {
            tracing::warn!(
                conn,
                space = space_ext_id,
                page = page_idx,
                total_budget_ms = u64::try_from(total_budget.as_millis()).unwrap_or(u64::MAX),
                "v2 member sync: overall pagination budget exhausted"
            );
            metrics::counter!(
                "steve_channel_v2_member_sync_failures_total",
                "source" => source,
                "reason" => "list_members_timeout",
            )
            .increment(1);
            failure_recorded = true;
            complete = false;
            break;
        }
        let page_timeout = call_timeout.min(remaining);
        let page = match tokio::time::timeout(
            page_timeout,
            bound.driver().list_members(MemberListReq {
                space_id: RemoteSpaceId::from(space_ext_id),
                limit: Some(V2_MEMBER_SYNC_PAGE_LIMIT),
                page_token: page_token.clone(),
            }),
        )
        .await
        {
            Ok(Ok(p)) => p,
            Ok(Err(err)) => {
                if is_stale() {
                    return Ok(MemberSyncOutcome::Stale);
                }
                tracing::warn!(
                    conn,
                    space = space_ext_id,
                    code = err.code.as_code(),
                    "v2 member sync: list_members failed: {err}"
                );
                metrics::counter!(
                    "steve_channel_v2_member_sync_failures_total",
                    "source" => source,
                    "reason" => "list_members_error",
                )
                .increment(1);
                failure_recorded = true;
                complete = false;
                break;
            }
            Err(_) => {
                if is_stale() {
                    return Ok(MemberSyncOutcome::Stale);
                }
                tracing::warn!(
                    conn,
                    space = space_ext_id,
                    timeout_ms = u64::try_from(page_timeout.as_millis()).unwrap_or(u64::MAX),
                    "v2 member sync: list_members timed out"
                );
                metrics::counter!(
                    "steve_channel_v2_member_sync_failures_total",
                    "source" => source,
                    "reason" => "list_members_timeout",
                )
                .increment(1);
                failure_recorded = true;
                complete = false;
                break;
            }
        };
        for m in page.members {
            if crate::inbound_v2::is_self_bot_principal(&hello, &m.principal) {
                seen_self_bots.insert(m.principal.id.as_str().to_owned());
                continue;
            }
            let sender = crate::inbound_v2::principal_to_sender(&system_id, realm, &m.principal);
            let role = crate::inbound_v2::map_principal_member_role(&m.principal, m.role);
            members_out.push(MemberInfo {
                handle: sender.handle,
                aliases: sender.aliases,
                name: m
                    .principal
                    .display_name
                    .unwrap_or_else(|| m.principal.id.as_str().to_owned()),
                avatar_asset_id: crate::avatars::sanitize_avatar_asset_id(
                    m.principal.avatar_asset_id.as_ref(),
                ),
                role: role.to_owned(),
                external: sender.external,
            });
        }
        match page
            .next_page_token
            .as_deref()
            .map(str::trim)
            .filter(|t| !t.is_empty())
        {
            Some(tok) => {
                if !seen_tokens.insert(tok.to_owned()) || page_idx + 1 >= V2_MEMBER_SYNC_MAX_PAGES {
                    if is_stale() {
                        return Ok(MemberSyncOutcome::Stale);
                    }
                    tracing::warn!(
                        conn,
                        space = space_ext_id,
                        page = page_idx,
                        "v2 member sync: pagination truncated or cursor repeated"
                    );
                    metrics::counter!(
                        "steve_channel_v2_member_sync_failures_total",
                        "source" => source,
                        "reason" => "truncated",
                    )
                    .increment(1);
                    failure_recorded = true;
                    complete = false;
                    break;
                }
                page_token = Some(tok.to_owned());
            }
            None => {
                complete = page.complete;
                break;
            }
        }
    }
    if is_stale() {
        return Ok(MemberSyncOutcome::Stale);
    }
    let skipped_self_bots = u32::try_from(seen_self_bots.len()).unwrap_or(u32::MAX);
    let snapshot = MemberSnapshot {
        members: members_out,
        complete,
    };

    let Some(ch) = ch_weak.upgrade() else {
        return Ok(MemberSyncOutcome::Stale);
    };
    let write_now = ch.now();
    let store = ch.store().clone();
    let hooks = ch.party_hooks();
    let committed = store.write(|w| -> ChannelResult<Option<bool>> {
        if is_stale() {
            return Ok(None);
        }
        let Some(space) = spaces::find_as(w, ws, conn, space_ext_id, facts.platform.as_deref())?
        else {
            return Ok(None);
        };
        if space.status != "active"
            || !steve_store::channel_spaces::is_active_connection(w, &space.id, conn)?
        {
            return Ok(None);
        }
        let mut write_meta = meta.clone();
        // Preserve any concurrent `SpaceUpdated(Renamed)` that changed `space.name` while this
        // sync was running off-loop.
        if initial_name
            .as_deref()
            .is_some_and(|orig| space.name != orig)
        {
            write_meta.name.clear();
        }
        // Preserve any concurrent `SpaceUpdated(AvatarChanged)` update or cold-start row creation
        // (`initial_name.is_none()`, `initial_avatar == None`) that established a newer or
        // explicitly cleared `avatar_asset_id` so pre-pagination metadata never rolls it back.
        let cur_avatar = space_v2::get_meta(w, &space.id)?.and_then(|m| m.avatar_asset_id);
        if ch
            .group_avatar_backfill()
            .has_changed_since(conn, space_ext_id, avatar_rev)
            || cur_avatar != initial_avatar
        {
            write_meta.avatar_asset_id = None;
        }
        let (members_complete, _) = reconcile_v2_member_snapshot(
            w,
            hooks,
            ws,
            conn,
            &facts,
            &space,
            &write_meta,
            &snapshot,
            tracks_membership,
            false,
            skipped_self_bots,
            write_now,
        )?;
        Ok(Some(members_complete))
    })?;
    let Some(completed) = committed else {
        tracing::debug!(
            conn,
            space = space_ext_id,
            source,
            "v2 member sync discarded stale snapshot before commit"
        );
        return Ok(MemberSyncOutcome::Stale);
    };
    if !completed && !failure_recorded {
        metrics::counter!(
            "steve_channel_v2_member_sync_failures_total",
            "source" => source,
            "reason" => "incomplete",
        )
        .increment(1);
    }
    Ok(if completed {
        MemberSyncOutcome::Complete
    } else {
        MemberSyncOutcome::Incomplete
    })
}
