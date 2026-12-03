//! Spaces and members following the provider's own events:
//! the bot added to a group creates the space and opens the “新群” decision, removed or
//! disbanded sets `status=left|archived`, people joining or leaving update `space_members` and
//! `has_external`, a renamed group gets its new name. [`Channels::sync_spaces`] creates the spaces
//! of the groups a bot is already in when it is connected (`configured=0`, no decision).
//!
//! Adapter calls (`space_info`, `members`) are best effort, as in the inbound pipeline: a failure
//! falls back to what the event says.

use steve_store::channel_spaces::{members as member_repo, registration};
use steve_store::{Read, W};

use crate::channel::{HandleRef, MemberInfo, SpaceEvent, SpaceInfo, SpaceKind};
use crate::inbound::{ConnFacts, facts_system, identify_with_aliases};
use crate::spaces::{self, Mode, NewSpace, SpaceRow};
use crate::{ChannelResult, Channels};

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
) -> Option<Vec<MemberInfo>> {
    match adapter.members(cx, ext_id).await {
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
    ) -> (Option<SpaceInfo>, Option<Vec<MemberInfo>>, bool) {
        let Some(a) = self.adapter(adapter) else {
            return (None, None, false);
        };
        let tracks_membership = a.features().membership_events;
        let Some(cx) = conn_cx else {
            return (None, None, tracks_membership);
        };
        let info = match a.space_info(cx, ext_id).await {
            Ok(i) => Some(i),
            Err(e) => {
                tracing::warn!(conn, "channel space event: space_info failed: {e}");
                None
            }
        };
        let members = if with_members && a.features().members {
            described_members(a.as_ref(), cx, conn, ext_id).await
        } else {
            None
        };
        (info, members, tracks_membership)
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
        let (info, members, tracks_membership) = self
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
        info.has_external |= has_external == Some(true);
        let members = members.unwrap_or_default();
        self.blocking(move |ch| {
            ch.store()
                .write(|w| {
                    ch.joined(
                        w,
                        &cx.ws,
                        &cx.conn,
                        &cx.facts,
                        &cx.ext,
                        &info,
                        &members,
                        fresh_info,
                        tracks_membership,
                        cx.now,
                    )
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
        let (info, _, tracks_membership) = self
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
                    let (n, humans_added) =
                        add_members(w, &cx.ws, &cx.conn, &cx.facts, s, &members, cx.now)?;
                    match &info {
                        Some(i) => {
                            // a newcomer of another organization makes it external whatever
                            // the (possibly older) read says
                            let mut i = i.clone();
                            i.has_external |=
                                members.iter().any(|m| m.external) || has_external == Some(true);
                            let verified_conn =
                                (tracks_membership && i.member_count > 0 && i.bot_count.is_some())
                                    .then_some(cx.conn.as_str());
                            apply_info(w, &s.id, &i, verified_conn, cx.now)?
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
        let (info, _, tracks_membership) = self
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
                            let verified_conn =
                                (tracks_membership && i.member_count > 0 && i.bot_count.is_some())
                                    .then_some(cx.conn.as_str());
                            apply_info(w, &s.id, &i, verified_conn, cx.now)?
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
        let (info, _, tracks_membership) = self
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
        let verified =
            fresh_info && tracks_membership && info.member_count > 0 && info.bot_count.is_some();
        self.blocking(move |ch| {
            let verified_conn = verified.then_some(cx.conn.as_str());
            ch.store()
                .write(|w| {
                    let s = cx
                        .existing
                        .as_ref()
                        .ok_or_else(|| steve_modules::ApiError::not_found("空间"))?;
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
