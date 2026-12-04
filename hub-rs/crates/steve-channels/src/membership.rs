//! Spaces and members following the provider's own events:
//! the bot added to a group creates the space and opens the “新群” decision, removed or
//! disbanded sets `status=left|archived`, people joining or leaving update `space_members` and
//! `has_external`, a renamed group gets its new name. [`Channels::sync_spaces`] creates the spaces
//! of the groups a bot is already in when it is connected (`configured=0`, no decision).
//!
//! Adapter calls (`space_info`, `members`) are best effort, as in the inbound pipeline: a failure
//! falls back to what the event says.

use std::collections::{BTreeSet, HashSet};
use std::time::Duration;

use steve_channel_api::{
    ExternalBoundary, MemberListReq, PrincipalKind as V2PrincipalKind, RemoteSpaceId,
    SpaceKind as V2SpaceKind, SpaceMetadata,
};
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

/// Minimum and maximum human participants permitted in a verified 1:1 DM (1 = owner self-chat or
/// 1:1 owner-to-bot DM; 2 = two human DM participants).
const DM_MIN_HUMANS: u32 = 1;
const DM_MAX_HUMANS: u32 = 2;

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

/// Returns `true` when `account_id` is a bot account or belongs to a bot party.
fn is_bot_account(r: &mut impl Read, account_id: &str) -> ChannelResult<bool> {
    let Some(acc) = steve_store::Accounts(r).get(account_id)? else {
        return Ok(false);
    };
    if matches!(acc.kind.as_str(), "bot" | "app_bot") {
        return Ok(true);
    }
    Ok(steve_store::Contacts::new(r)
        .party(&acc.party_id)?
        .is_some_and(|p| p.kind == "bot" || p.contact_kind.as_deref() == Some("bot")))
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
        ) && id.account_id != facts.account_id
            && member_repo::add(w, ws, &space.id, &id.account_id, &m.role, now)?
        {
            total += 1;
            if m.role != "bot" && !is_bot_account(w, &id.account_id)? {
                humans += 1;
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
        let facts = self.facts(ws, conn)?;
        let now = self.now();
        let (meta, snapshot, tracks_membership, skipped_self_bots, failure_recorded) =
            if let Some(bound) = self.drivers().get(conn) {
                let hello = bound.effective_hello();
                let can_list = hello
                    .capabilities
                    .audience
                    .spec()
                    .is_some_and(|a| a.can_list_members);
                let tracks = hello
                    .capabilities
                    .audience
                    .spec()
                    .is_some_and(|a| a.receives_membership_events);
                let meta = match prefetched_meta {
                    Some(m) => m,
                    None => match crate::inbound_v2::fetch_space_metadata(
                        &bound,
                        &RemoteSpaceId::from(space_ext_id),
                        source,
                        call_timeout,
                    )
                    .await
                    {
                        crate::inbound_v2::SpaceMetaFetch::Ok(m) => *m,
                        crate::inbound_v2::SpaceMetaFetch::Unavailable => return Ok(false),
                        crate::inbound_v2::SpaceMetaFetch::Mismatch => {
                            metrics::counter!(
                                "steve_channel_v2_member_sync_failures_total",
                                "source" => source,
                                "reason" => "space_id_mismatch",
                            )
                            .increment(1);
                            return Ok(false);
                        }
                        crate::inbound_v2::SpaceMetaFetch::Timeout => {
                            metrics::counter!(
                                "steve_channel_v2_member_sync_failures_total",
                                "source" => source,
                                "reason" => "get_space_timeout",
                            )
                            .increment(1);
                            return Ok(false);
                        }
                        crate::inbound_v2::SpaceMetaFetch::Unsupported => {
                            metrics::counter!(
                                "steve_channel_v2_member_sync_failures_total",
                                "source" => source,
                                "reason" => "get_space_unsupported",
                            )
                            .increment(1);
                            return Ok(false);
                        }
                        crate::inbound_v2::SpaceMetaFetch::Error => {
                            metrics::counter!(
                                "steve_channel_v2_member_sync_failures_total",
                                "source" => source,
                                "reason" => "get_space_error",
                            )
                            .increment(1);
                            return Ok(false);
                        }
                    },
                };
                if !can_list {
                    if !matches!(meta.kind, V2SpaceKind::Direct | V2SpaceKind::SelfNote) {
                        return Ok(false);
                    }
                    let completed = self.store().write(|w| -> ChannelResult<bool> {
                        let Some(space) =
                            spaces::find_as(w, ws, conn, space_ext_id, facts.platform.as_deref())?
                        else {
                            return Ok(false);
                        };
                        if space.kind != "dm" {
                            return Ok(false);
                        }
                        reconcile_v2_dm_metadata_without_list(
                            w, ws, conn, &facts, &space, &meta, now,
                        )
                    })?;
                    if !completed {
                        metrics::counter!(
                            "steve_channel_v2_member_sync_failures_total",
                            "source" => source,
                            "reason" => "incomplete",
                        )
                        .increment(1);
                    }
                    return Ok(completed);
                }
                let system_id = self.store().read(|r| facts_system(r, &facts.account_id))?;
                let realm = hello.realm.as_str();
                let mut members_out = Vec::new();
                let mut seen_self_bots: HashSet<String> = HashSet::new();
                let mut page_token: Option<String> = None;
                let mut seen_tokens: HashSet<String> = HashSet::new();
                // `chat_members.v1` semantics: intermediate pages report `complete: false`; ONLY the
                // terminal page (`next_page_token` absent/empty) establishes completeness via
                // `page.complete`. Any error, repeating cursor, or page cap hit fails closed (`false`).
                let mut complete = false;
                let mut failure_recorded = false;
                for page_idx in 0..V2_MEMBER_SYNC_MAX_PAGES {
                    let page = match tokio::time::timeout(
                        call_timeout,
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
                            tracing::warn!(
                                conn,
                                space = space_ext_id,
                                timeout_ms =
                                    u64::try_from(call_timeout.as_millis()).unwrap_or(u64::MAX),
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
                        if m.principal.kind == V2PrincipalKind::Unknown
                            || m.principal.id.as_str().trim().is_empty()
                        {
                            members_out.push(MemberInfo {
                                handle: HandleRef::new(&system_id, ""),
                                aliases: Vec::new(),
                                name: m.principal.display_name.unwrap_or_default(),
                                role: crate::inbound_v2::map_member_role(m.role).to_owned(),
                                external: m.principal.is_external,
                            });
                            continue;
                        }
                        let sender =
                            crate::inbound_v2::principal_to_sender(&system_id, realm, &m.principal);
                        members_out.push(MemberInfo {
                            handle: sender.handle,
                            aliases: sender.aliases,
                            name: m
                                .principal
                                .display_name
                                .unwrap_or_else(|| m.principal.id.as_str().to_owned()),
                            role: crate::inbound_v2::map_member_role(m.role).to_owned(),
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
                            if !seen_tokens.insert(tok.to_owned())
                                || page_idx + 1 >= V2_MEMBER_SYNC_MAX_PAGES
                            {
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
                if !complete && !failure_recorded {
                    metrics::counter!(
                        "steve_channel_v2_member_sync_failures_total",
                        "source" => source,
                        "reason" => "incomplete",
                    )
                    .increment(1);
                    failure_recorded = true;
                }
                let skipped_self_bots = u32::try_from(seen_self_bots.len()).unwrap_or(u32::MAX);
                (
                    meta,
                    MemberSnapshot {
                        members: members_out,
                        complete,
                    },
                    tracks,
                    skipped_self_bots,
                    failure_recorded,
                )
            } else {
                let conn_cx = self.connections().cx(ws, conn).ok();
                let (_, v2_meta, snap, tracks) = self
                    .describe(&facts.adapter, conn, conn_cx.as_ref(), space_ext_id, true)
                    .await;
                let (Some(meta), Some(snap)) = (v2_meta, snap) else {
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
                if !snap.complete {
                    metrics::counter!(
                        "steve_channel_v2_member_sync_failures_total",
                        "source" => source,
                        "reason" => "incomplete",
                    )
                    .increment(1);
                    failure_recorded = true;
                }
                (meta, snap, tracks, 0, failure_recorded)
            };

        let store = self.store().clone();
        let completed = store.write(|w| -> ChannelResult<bool> {
            let Some(space) =
                spaces::find_as(w, ws, conn, space_ext_id, facts.platform.as_deref())?
            else {
                return Ok(false);
            };
            let (members_complete, _) = reconcile_v2_member_snapshot(
                w,
                ws,
                conn,
                &facts,
                &space,
                &meta,
                &snapshot,
                tracks_membership,
                false,
                skipped_self_bots,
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

    /// Applies one space event received through connection `conn` of `ws`. `Ok(None)` when the
    /// space is unknown and the event is not one that creates it (only `Joined` does).
    pub async fn on_space_event(
        &self,
        ws: &str,
        conn: &str,
        ev: SpaceEvent,
    ) -> ChannelResult<Option<SpaceChange>> {
        let ext = ev.space_ext_id().to_string();
        let mut c = steve_modules::Check::new();
        c.len("space_ext_id", &ext, 1, 500);
        c.done()?;
        let is_joined = matches!(ev, SpaceEvent::Joined { .. });
        let (ws_owned, conn_owned, ext_owned) = (ws.to_string(), conn.to_string(), ext.clone());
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
        let Some(cx) = pre else {
            tracing::debug!(
                conn,
                space = ext,
                "channel space event for an unknown space"
            );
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
            } => self.space_members_added(cx, members, has_external).await,
            SpaceEvent::MembersRemoved {
                members,
                has_external,
                ..
            } => self.space_members_removed(cx, members, has_external).await,
            SpaceEvent::Updated {
                name, has_external, ..
            } => self.space_updated(cx, name, has_external).await,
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
                    // Mark this connection's identity as left and remove its bot member row so
                    // `own_active_bot_count` drops immediately and cannot mask a silent third-party bot.
                    registration::leave_identity(w, &s.id, &cx.conn, cx.now)?;
                    member_repo::remove(w, &s.id, &cx.facts.account_id)?;
                    if s.kind != "dm" {
                        registration::reset_membership(w, &s.id, cx.now)?;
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
                        registration::emit(w, &cx.ws, &s.id);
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
                    let is_v2 = v2_meta.is_some()
                        || space_v2::is_v2_space(w, &cx.ws, &s.id, &s.connection_id)?;
                    let (n, humans_added) =
                        add_members(w, &cx.ws, &cx.conn, &cx.facts, s, &members, cx.now)?;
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
                    registration::emit(w, &cx.ws, &s.id);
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
                    let is_v2 = v2_meta.is_some()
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
                    registration::emit(w, &cx.ws, &s.id);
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
                    registration::emit(w, &cx.ws, &s.id);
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
                muted: spaces::default_new_space_muted(mode, info.kind),
                now,
                platform: facts.platform.as_deref(),
            },
        )?;
        if !created {
            // added back after leaving (or a space first seen through a message): refresh it
            registration::set_state(w, &space.id, registration::State::Active, now)?;
            if !fresh_info && space.kind != "dm" {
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
        let (n, _) = add_members(w, ws, conn, facts, &space, members, now)?;
        let space = reload(w, &space.id)?;
        // New bot groups default to silent record (`muted = true`, `configured = false`) and never
        // push a 4-choice ask card into Inbox (#213); users can change the rule with one click on
        // the space page.
        registration::emit(w, ws, &space.id);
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
                // until each space gets a fresh `space_info` snapshot.
                registration::clear_membership_verified_for_connection(w, &conn, now)?;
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
                            muted: spaces::default_new_space_muted(mode, info.kind),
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

fn persist_reconciled_v2_meta(
    w: &mut W<'_>,
    ws: &str,
    space_id: &str,
    effective_meta: &SpaceMetadata,
    members_complete: bool,
    verified_conn: Option<&str>,
    now: i64,
) -> ChannelResult<()> {
    if !effective_meta.name.trim().is_empty() {
        registration::rename_only(w, space_id, effective_meta.name.trim(), now)?;
    }
    crate::avatars::sync_space_v2_metadata(
        w,
        ws,
        space_id,
        effective_meta,
        members_complete,
        verified_conn,
        now,
    )?;
    metrics::counter!(
        "steve_channel_v2_member_sync_total",
        "complete" => if members_complete { "true" } else { "false" },
        "boundary" => match effective_meta.external_boundary {
            ExternalBoundary::InternalOnly => "internal_only",
            ExternalBoundary::HasExternal => "has_external",
            ExternalBoundary::Unknown => "unknown",
        }
    )
    .increment(1);
    Ok(())
}

/// Reconciles an immutable 1:1 `channel.v2` DM (`Direct` / `SelfNote`) when the driver does not
/// support `can_list_members`, using verified provider counts (`human_member_count` +
/// `bot_member_count`) cross-checked against observed `space_members` and `own_active_bot_count`.
/// Fails closed whenever counts are missing, incomplete, mismatched, or belong to a foreign bot.
fn reconcile_v2_dm_metadata_without_list(
    w: &mut W<'_>,
    ws: &str,
    conn: &str,
    facts: &ConnFacts,
    space: &SpaceRow,
    meta: &SpaceMetadata,
    now: i64,
) -> ChannelResult<bool> {
    if facts.owner_user.is_some()
        && meta
            .human_member_count
            .is_some_and(|humans| humans >= DM_MIN_HUMANS)
    {
        member_repo::add(w, ws, &space.id, &facts.account_id, "member", now)?;
    }
    let people = member_repo::people(w, &space.id)?;
    let mut distinct_humans: BTreeSet<String> = BTreeSet::new();
    for member in &people {
        let key = match &member.party {
            Some(party) if !party.is_empty() => format!("p:{party}"),
            _ => format!("a:{}", member.account),
        };
        distinct_humans.insert(key);
    }
    let has_foreign = member_repo::has_foreign_bot(w, ws, &space.id, &facts.account_id)?;
    let own_bots = member_repo::own_active_bot_count(w, ws, &space.id)?;
    let observed_humans = u32::try_from(distinct_humans.len()).ok();
    let counts_ok = match (meta.human_member_count, meta.bot_member_count) {
        (Some(humans), Some(bots))
            if (DM_MIN_HUMANS..=DM_MAX_HUMANS).contains(&humans) && !has_foreign =>
        {
            let expected_total = u64::from(humans) + u64::from(bots);
            let total_matches = meta
                .member_count
                .is_none_or(|reported| reported == expected_total);
            let humans_match = observed_humans == Some(humans);
            let bots_allowed = if facts.owner_user.is_some() {
                people.iter().any(|p| p.account == facts.account_id)
                    && (bots == 0 || (humans == DM_MIN_HUMANS && i64::from(bots) <= own_bots))
            } else {
                humans == DM_MIN_HUMANS && i64::from(bots) <= own_bots
            };
            total_matches && humans_match && bots_allowed
        }
        _ => false,
    };

    let has_external =
        space.has_external || meta.external_boundary == ExternalBoundary::HasExternal;
    let verified_owner_self_chat = counts_ok
        && meta.external_boundary == ExternalBoundary::Unknown
        && facts.owner_user.is_some()
        && meta.human_member_count == Some(DM_MIN_HUMANS)
        && meta.bot_member_count == Some(0)
        && people.iter().all(|p| p.account == facts.account_id);
    let (effective_boundary, members_complete) = if has_external {
        (ExternalBoundary::HasExternal, counts_ok)
    } else if (counts_ok && meta.external_boundary == ExternalBoundary::InternalOnly)
        || verified_owner_self_chat
    {
        (ExternalBoundary::InternalOnly, true)
    } else {
        (ExternalBoundary::Unknown, false)
    };

    let mut effective_meta = meta.clone();
    effective_meta.external_boundary = effective_boundary;
    effective_meta.human_member_count = if members_complete {
        meta.human_member_count
    } else {
        None
    };
    if let (Some(humans), Some(bots)) = (meta.human_member_count, meta.bot_member_count) {
        effective_meta.member_count = meta
            .member_count
            .or_else(|| Some(u64::from(humans) + u64::from(bots)));
    }
    let verified_conn =
        (members_complete && effective_boundary == ExternalBoundary::InternalOnly).then_some(conn);
    persist_reconciled_v2_meta(
        w,
        ws,
        &space.id,
        &effective_meta,
        members_complete,
        verified_conn,
        now,
    )?;
    Ok(members_complete)
}

/// Authoritatively reconciles a `channel.v2` [`MemberSnapshot`] + [`SpaceMetadata`] into
/// `space_members` and `spaces` (`members_complete`, `external_boundary`, `human_member_count`,
/// `membership_verified_conn`).
///
/// Used by BOTH [`Channels::sync_space_members_v2`] and [`Channels::space_joined`] so every v2
/// roster update applies identical fail-closed guarantees:
/// - Any member that fails [`identify_with_aliases`] marks the snapshot incomplete (`false`).
/// - Stale member rows absent from the snapshot are pruned ONLY when the snapshot is complete.
/// - Provider-reported `human_member_count` must not exceed the verified `synced_humans` count.
/// - `membership_verified_conn` is granted ONLY when `members_complete`, `InternalOnly`, and
///   either DM or live-tracked with a known `bot_member_count`.
#[allow(clippy::too_many_arguments)]
fn reconcile_v2_member_snapshot(
    w: &mut W<'_>,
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
    let mut synced_humans: u32 = 0;
    let mut synced_bots: u32 = 0;
    let mut any_external = force_external;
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
            let member_is_bot = m.role == "bot" || is_bot_account(w, &id.account_id)?;
            if id.account_id != facts.account_id || !member_is_bot {
                member_repo::add(w, ws, &space.id, &id.account_id, &m.role, now)?;
            }
            if present_accounts.insert(id.account_id.clone()) {
                if member_is_bot {
                    synced_bots = synced_bots.saturating_add(1);
                } else {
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
            {
                let _ = member_repo::remove(w, &space.id, &existing.account_id)?;
            }
        }
    }
    let mut effective_boundary =
        if any_external || meta.external_boundary == ExternalBoundary::HasExternal {
            ExternalBoundary::HasExternal
        } else if snapshot_complete {
            meta.external_boundary
        } else {
            ExternalBoundary::Unknown
        };
    let mut effective_meta = meta.clone();
    let reported_humans = meta.human_member_count;
    let effective_humans = if snapshot_complete {
        Some(reported_humans.map_or(synced_humans, |h| h.max(synced_humans)))
    } else {
        None
    };
    effective_meta.human_member_count = effective_humans;
    let is_dm = space.kind == "dm";
    let total_synced_bots = synced_bots.saturating_add(skipped_self_bots);
    if snapshot_complete && is_dm {
        let effective_bots = meta
            .bot_member_count
            .map_or(total_synced_bots, |b| b.max(total_synced_bots));
        effective_meta.bot_member_count = Some(effective_bots);
        let derived_total = u64::from(effective_humans.unwrap_or(0)) + u64::from(effective_bots);
        effective_meta.member_count = Some(
            meta.member_count
                .map_or(derived_total, |reported| reported.max(derived_total)),
        );
    }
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
    // A confirmed 1-human Mode::Own self-chat cannot contain an external workspace peer even when
    // the provider omits `external_boundary`; never infer `InternalOnly` when any peer is present
    // or when a `Direct` chat lacks explicit single-participant confirmation.
    let verified_owner_self_chat = is_dm
        && facts.owner_user.is_some()
        && synced_humans == DM_MIN_HUMANS
        && effective_meta.bot_member_count == Some(0)
        && present_accounts.len() == 1
        && present_accounts.contains(&facts.account_id)
        && (meta.kind == V2SpaceKind::SelfNote
            || meta.human_member_count == Some(DM_MIN_HUMANS)
            || meta.member_count == Some(u64::from(DM_MIN_HUMANS)));
    if members_complete
        && effective_boundary == ExternalBoundary::Unknown
        && verified_owner_self_chat
    {
        effective_boundary = ExternalBoundary::InternalOnly;
    }
    effective_meta.external_boundary = effective_boundary;
    let verified_conn = (members_complete
        && effective_boundary == ExternalBoundary::InternalOnly
        && (is_dm || (tracks_membership && effective_meta.bot_member_count.is_some())))
    .then_some(conn);
    persist_reconciled_v2_meta(
        w,
        ws,
        &space.id,
        &effective_meta,
        members_complete,
        verified_conn,
        now,
    )?;
    Ok((members_complete, present_accounts.len()))
}
