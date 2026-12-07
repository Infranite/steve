//! The inbound pipeline `on_inbound(ws, conn, msg)`, steps 1–3:
//!
//! 1. locate or create the space (a new one gets `space_settings(configured=0)`, its members, and —
//!    for a group a bot account just found itself in — the “新群” decision); `identify` the sender
//!    (`is_ours` = one of our own bots);
//! 2. store `chan_messages(direction=in)` and hand the event to S1 (`source=im`,
//!    `type=im.mention|im.dm|im.message|im.reply`, with `space_id` and `message_id`) so the signals
//!    page has it;
//! 3. loop guard: a message from the connection's own account is not processed (a self account's
//!    trigger words are C6's to check), one from another bot is only recorded unless the space has
//!    `collab`. Nothing here mutes a space by itself: a space is muted only when you set it so. A
//!    message from you (the owner's “我”, a contact merged into it, or one of its handles or aliases:
//!    [`crate::arbiter::from_owner`]) received on your own account is yours too, whatever the adapter
//!    made of its sender.
//!
//! The watermark ([`history_of`]) comes before all of that: a message written before the
//! connection was (last) turned on, or arriving more than the connection's lateness after it was
//! written, is stored as history (`chan_messages.history`) and only recorded — no trigger words,
//! rules, model calls, flows, cards or replies, whatever the adapter delivers.
//!
//! What comes back ([`Inbound::next`]) tells steps 4–7 whether to evaluate the rules;
//! [`Channels::on_message`] runs them (C3):
//!
//! 4. your own account's trigger words come first (handed to the responder, C6);
//! 5. a space with a live `flow_id` belongs to that flow: its `message` trigger took the event in
//!    step 2, so nothing more happens here;
//! 6. otherwise the space's rules (or the account's) decide ([`crate::rules`]); muted, everything but
//!    `handoff` becomes `record`;
//! 7. the action is carried out without sending anything ([`crate::respond`]).
//!
//! A chat is one space per installation whichever identities see it (`space_identities`), so the
//! same message coming in through two connections — your self poller and a bot's long connection —
//! is stored once: the second copy only fills in what the first lacked and triggers nothing
//! (`duplicate`). Steve's own sends read back are echoes, not messages ([`messages::our_echo`]).

use serde_json::{Value, json};
use steve_flow::{ActorRef, Ingested, RawEvent};
use steve_modules::ApiError;
use steve_modules::accounts::{AnyHandle, ExtraHandle, Hints, Identified, identify_any};
use steve_store::channel_message_repo::{
    duplicates,
    ingress::{self, ReplyAuthor},
};
use steve_store::{Accounts, Read, W};

use crate::channel::{HandleRef, InboundMessage, MemberInfo, Sender, SpaceInfo, SpaceKind};
use crate::ext::MessageIds;
use crate::respond::{self, Plan, Response};
use crate::rules::{self, ContextLine, Facts, GatewayJudge};
use crate::spaces::{self, Attention, Mode, NewSpace};
use crate::{ChannelResult, Channels, fallback, messages};

/// `ext_events.source` of channel messages.
pub const SOURCE: &str = "im";
/// `outcome_label` of a message from the connection's own account.
pub const LABEL_OWN: &str = "自己发出的消息";
/// `outcome_label` of a message from another bot (no `collab`).
pub const LABEL_BOT: &str = "来自机器人，只记录";
/// `outcome_label` of a bot's (or another identity of ours) message in a `collab` space when Steve already
/// answered that bot since a person last spoke: one answer per bot between people, so bots never loop.
pub const LABEL_BOT_ANSWERED: &str = "已经回应过这个机器人，等有人说话再回应，只记录";
/// `outcome_label` of a message stored before through another connection.
pub const LABEL_ELSEWHERE: &str = "已从另一个连接收到";
/// `outcome_label` of Steve's own outbound message read back in.
pub const LABEL_ECHO: &str = "Steve 发出的消息";
/// The space is set not to reply for you (`reply_as_you = record`): recorded, no rule or flow runs.
pub const LABEL_REPLY_RECORD: &str = "这里设为只记录：不替你回复";
/// … `off`: stored only.
pub const LABEL_REPLY_OFF: &str = "这里设为不处理：只保存";
/// `outcome_label` of a message in a space set to 不提醒.
pub const LABEL_QUIET: &str = "不提醒，只记录";
/// What happened to a message in a space set to 屏蔽 (not stored).
pub const LABEL_BLOCKED: &str = "已屏蔽，不处理";
/// How long an outbound message without its provider id yet can come back as an echo.
pub const ECHO_WINDOW_MS: i64 = 10 * 60_000;
/// `outcome_label` of a message written before the connection was turned on.
pub const LABEL_HISTORY_BEFORE: &str = "接入前的旧消息，只记录";
/// `outcome_label` of a message that arrived later than the connection's lateness.
pub const LABEL_HISTORY_LATE: &str = "到达太晚的旧消息，只记录";
/// `outcome_label` of a message read back to fill a gap ([`InboundMessage::backfill`]).
pub const LABEL_HISTORY_BACKFILL: &str = "补取的旧消息，只记录";
/// How late a message may arrive and still be acted on, by default ([`ConnFacts::late_ms`]).
pub const DEFAULT_LATE_MS: i64 = 30 * 60_000;
/// The lateness a connection may be set to (`late_minutes` 1 … 10080).
pub const LATE_MS: std::ops::RangeInclusive<i64> = 60_000..=7 * 24 * 3_600_000;
/// How far the provider's clock and the Hub's may disagree, on top of the adapter's create-time
/// precision ([`crate::ext::ChannelDecl::created_precision_ms`]): a message this close to the
/// watermark is live.
pub const CLOCK_SKEW_MS: i64 = 2 * 60_000;

/// Why a message is only history ([`history_of`]); `chan_messages.history`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum History {
    /// Written before the connection was (last) turned on.
    Before,
    /// Arrived later than the connection's lateness after it was written (or last edited).
    Late,
    /// Read back to fill a gap, not delivered live ([`InboundMessage::backfill`]). Counted with
    /// [`Self::Before`] on the connection's settings.
    Backfill,
}

impl History {
    pub fn code(self) -> &'static str {
        match self {
            Self::Before => "before",
            Self::Late => "late",
            Self::Backfill => "backfill",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Before => LABEL_HISTORY_BEFORE,
            Self::Late => LABEL_HISTORY_LATE,
            Self::Backfill => LABEL_HISTORY_BACKFILL,
        }
    }
}

/// Is a message history rather than news? `enabled_at`: when the connection was last turned on;
/// `late_ms`: how late it may arrive; `created` / `edited`: the provider's times; `now`: when it
/// was received; `precision_ms`: how precise the provider's times are.
///
/// - written more than the grace (clock skew plus precision) before `enabled_at` → [`History::Before`]
///   (an edit later does not make an old message new);
/// - received more than `late_ms` plus the grace after it was written, or after its last edit when
///   the remote says it was edited → [`History::Late`]; a time ahead of the Hub's clock counts as
///   now.
pub fn history_of(
    enabled_at: i64,
    late_ms: i64,
    created: i64,
    edited: Option<i64>,
    now: i64,
    precision_ms: i64,
) -> Option<History> {
    let grace = CLOCK_SKEW_MS + precision_ms.max(0);
    if created + grace < enabled_at {
        return Some(History::Before);
    }
    let last = edited.map_or(created, |e| e.max(created)).min(now);
    (now - last > late_ms + grace).then_some(History::Late)
}

/// What steps 4–7 do with the message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Next {
    /// Evaluate trigger words, flow and rules (C3).
    Handle,
    /// From the connection's own account: not processed, except a self account's trigger words
    /// (C6).
    Own,
    /// Only recorded, with this label (another bot, a duplicate, a dropped event).
    Record(&'static str),
}

/// What [`Channels::on_inbound`] did.
#[derive(Debug, Clone, PartialEq)]
pub struct Inbound {
    /// `cm_…`
    pub message_id: String,
    /// `spc_…`
    pub space_id: String,
    /// The message was already there (redelivery, or seen through the other path, or Steve's own
    /// outbound message read back), or its space is blocked: nothing else happened.
    pub duplicate: bool,
    /// The space is set to 屏蔽: the message was not stored (`message_id` is empty).
    pub blocked: bool,
    /// The space was created by this message.
    pub space_created: bool,
    /// The “新群” decision opened for it.
    pub decision_id: Option<String>,
    pub sender_account_id: Option<String>,
    pub sender_party_id: Option<String>,
    /// The sender is the own organization's (one of our bots).
    pub sender_is_ours: bool,
    /// `im.dm | im.mention | im.reply | im.message`
    pub type_key: String,
    /// S1's answer (`None` for a duplicate or when S1 failed: the message is stored regardless).
    pub event: Option<Ingested>,
    pub next: Next,
    /// What the conditions of the rules look at (not for duplicates).
    pub facts: Option<Facts>,
    /// Only history ([`history_of`]): stored and recorded, nothing else.
    pub history: Option<History>,
    /// The sender is you ([`crate::arbiter::from_owner`]): never answered as you.
    pub from_owner: bool,
    /// Steps 4–7 ([`Channels::on_message`]; `None` from [`Channels::on_inbound`] and for
    /// duplicates).
    pub response: Option<Response>,
}

/// The connection facts the pipeline needs.
#[derive(Debug, Clone)]
pub(crate) struct ConnFacts {
    pub adapter: String,
    pub account_id: String,
    pub created_by: String,
    /// The user whose “我” owns the account (a personal, `mode=self` connection).
    pub owner_user: Option<String>,
    /// When the connection was last turned on (`connections.enabled_at`, else `created`).
    pub enabled_at: i64,
    /// How late a message may arrive and still be acted on (`channel_settings.late_ms`).
    pub late_ms: i64,
    /// The platform its chats belong to ([`Channels::chat_platform`]); `None` from [`conn_facts`]
    /// alone until the pipeline fills it.
    pub platform: Option<String>,
}

fn conn_facts(r: &mut impl Read, ws: &str, conn: &str) -> ChannelResult<ConnFacts> {
    let connection = steve_store::connections::ingress(r, ws, conn)?
        .ok_or_else(|| ApiError::not_found("连接"))?;
    let account = Accounts(r)
        .get(&connection.account_id)?
        .ok_or_else(|| ApiError::not_found("连接"))?;
    let owner_user = steve_store::parties::user_id(r, &account.party_id)?;
    let late_ms = spaces::channel_settings(r, ws, conn)?
        .and_then(|settings| settings.late_ms)
        .filter(|late| LATE_MS.contains(late))
        .unwrap_or(DEFAULT_LATE_MS);
    Ok(ConnFacts {
        adapter: connection.adapter,
        account_id: connection.account_id,
        created_by: connection.created_by,
        owner_user,
        enabled_at: connection.enabled_at,
        late_ms,
        platform: connection.platform,
    })
}

impl Channels {
    /// The platform connection `adapter`'s chats belong to: what its service named
    /// (`config.platform`, `declared`), else its adapter's provider. A generic channel service
    /// that named none has none: its chat ids are only its own.
    pub(crate) fn chat_platform(&self, adapter: &str, declared: Option<String>) -> Option<String> {
        declared.or_else(|| {
            let p = self.connections().provider(adapter)?;
            let provider = p.integration().provider;
            (provider != crate::adapters::ext_ws::SYSTEM).then_some(provider)
        })
    }

    /// [`conn_facts`] with the platform filled in.
    pub(crate) fn facts(&self, ws: &str, conn: &str) -> ChannelResult<ConnFacts> {
        let mut f = self.store().read(|r| conn_facts(r, ws, conn))?;
        f.platform = self.chat_platform(&f.adapter, f.platform.take());
        Ok(f)
    }
}

/// Identifies a handle in a savepoint: a failure leaves no half-created contact and does not stop
/// the message.
pub(crate) fn identify(
    w: &mut W<'_>,
    ws: &str,
    conn: &str,
    actor: &str,
    h: &HandleRef,
    name: Option<&str>,
    label: &str,
) -> Option<Identified> {
    identify_handle_as(w, ws, conn, actor, h, name, label, false)
}

/// [`identify`] for a sender or member that may be a bot: a new bot becomes a bot party with
/// a `bot` account, not an unconfirmed person.
#[allow(clippy::too_many_arguments)]
pub(crate) fn identify_handle_as(
    w: &mut W<'_>,
    ws: &str,
    conn: &str,
    actor: &str,
    h: &HandleRef,
    name: Option<&str>,
    label: &str,
    bot: bool,
) -> Option<Identified> {
    identify_with_aliases(w, ws, conn, actor, h, &[], name, label, bot)
}

/// [`identify_handle_as`] for a sender known by more handles ([`crate::channel::Sender::aliases`]):
/// an existing contact holding the primary handle or any alias is the sender, and the handles it did
/// not have yet are attached to it; with none, a new contact gets them all.
#[allow(clippy::too_many_arguments)]
pub(crate) fn identify_with_aliases(
    w: &mut W<'_>,
    ws: &str,
    conn: &str,
    actor: &str,
    h: &HandleRef,
    aliases: &[HandleRef],
    name: Option<&str>,
    label: &str,
    bot: bool,
) -> Option<Identified> {
    if h.handle.trim().is_empty() {
        return None;
    }
    // handles valid only under this connection (Feishu `open_id`)
    let extra_of = |h: &HandleRef| -> Vec<ExtraHandle> {
        h.extra
            .iter()
            .map(|x| ExtraHandle {
                handle: x.clone(),
                connection_id: Some(conn.into()),
            })
            .collect()
    };
    let hints = Hints {
        display_name: name.map(String::from),
        extra: extra_of(h),
        source: Some("channel".into()),
        source_label: Some(label.chars().take(60).collect()),
        kind: bot.then(|| "bot".to_string()),
        ..Hints::default()
    };
    let aliases: Vec<AnyHandle> = aliases
        .iter()
        .filter(|a| !a.handle.trim().is_empty())
        .map(|a| AnyHandle {
            system: a.system.clone(),
            handle: a.handle.clone(),
            extra: extra_of(a),
        })
        .collect();
    match w.scope(|w| identify_any(w, ws, actor, &h.system, &h.handle, &aliases, &hints)) {
        Ok(id) => Some(id),
        Err(e) => {
            tracing::warn!(
                ws,
                system = h.system,
                "channel inbound: not identified: {e}"
            );
            None
        }
    }
}

/// Is any of the sender's handles known already (so its name need not be looked up)?

fn handle_known(r: &mut impl Read, ws: &str, sender: &Sender) -> ChannelResult<bool> {
    let all = std::iter::once(&sender.handle).chain(sender.aliases.iter());
    for x in all.flat_map(|h| std::iter::once(&h.handle).chain(h.extra.iter())) {
        if steve_store::accounts::by_any_handle(r, ws, x.trim())?.is_some() {
            return Ok(true);
        }
    }
    Ok(false)
}

/// The fallback when the adapter cannot describe the space.
fn info_from(msg: &InboundMessage) -> SpaceInfo {
    let kind = msg.space_kind.unwrap_or(SpaceKind::Group);
    let name = msg
        .space_name
        .clone()
        .filter(|n| !n.trim().is_empty())
        .unwrap_or_default();
    SpaceInfo {
        name,
        kind,
        member_count: 0,
        bot_count: None,
        has_external: msg.sender.external,
    }
}

fn summary(sender: &str, msg: &InboundMessage) -> String {
    let body = if msg.text.trim().is_empty() {
        match msg.attachments.first().and_then(|a| a["type"].as_str()) {
            Some("image") => "[图片]".to_string(),
            Some(_) => "[文件]".to_string(),
            None => "[消息]".to_string(),
        }
    } else {
        msg.text.split_whitespace().collect::<Vec<_>>().join(" ")
    };
    if sender.is_empty() {
        body
    } else {
        format!("{sender}：{body}")
    }
}

/// The transaction's result.
struct Written {
    inbound: Inbound,
    sender_name: String,
    space_ext: String,
}

enum InboundPreCheck {
    Blocked(Inbound),
    Continue {
        facts: ConnFacts,
        existing: Option<spaces::SpaceRow>,
        known: bool,
        cx: Option<steve_modules::accounts::connections::ConnCx>,
    },
}

enum InboundWriteStage {
    Duplicate(Inbound),
    Publish { inbound: Inbound, ev: RawEvent },
}

pub(crate) enum PrefetchedSpaceInfo {
    /// No `channel.v2` prefetch ran for this call (v1 adapters or existing named spaces).
    None,
    /// `channel.v2` already resolved space metadata for this new/empty space.
    Resolved(SpaceInfo),
    /// `channel.v2` already attempted or suppressed `get_space`; skip redundant `space_info`.
    SkippedOrFailed,
}

impl Channels {
    /// Steps 1–3 for one message received through connection `conn` of `ws`.
    pub async fn on_inbound(
        &self,
        ws: &str,
        conn: &str,
        msg: InboundMessage,
    ) -> ChannelResult<Inbound> {
        self.on_inbound_with_prefetched_space(ws, conn, msg, PrefetchedSpaceInfo::None)
            .await
    }

    /// Variant of [`Self::on_inbound`] carrying any `channel.v2` `get_space` prefetch outcome so
    /// adapters wrapping `v2` sessions (such as `ext_ws.bot`) do not call `get_space` twice.
    pub(crate) async fn on_inbound_with_prefetched_space(
        &self,
        ws: &str,
        conn: &str,
        msg: InboundMessage,
        prefetched: PrefetchedSpaceInfo,
    ) -> ChannelResult<Inbound> {
        let (ws_owned, conn_owned, msg_check) = (ws.to_string(), conn.to_string(), msg.clone());
        let pre = self
            .blocking(move |ch| {
                let facts = ch.facts(&ws_owned, &conn_owned)?;
                ch.validate_inbound(&facts, &msg_check)?;
                let (existing, known, blocked) = ch.store().read(|r| -> ChannelResult<_> {
                    let existing = spaces::find_as(
                        r,
                        &ws_owned,
                        &conn_owned,
                        &msg_check.space_ext_id,
                        facts.platform.as_deref(),
                    )?;
                    let known = handle_known(r, &ws_owned, &msg_check.sender)?;
                    let blocked = existing.as_ref().is_some_and(|sp| {
                        spaces::settings(r, &sp.id).is_ok_and(|s| s.attention == Attention::Blocked)
                    });
                    Ok((existing, known, blocked))
                })?;
                if blocked && let Some(sp) = existing {
                    return Ok(InboundPreCheck::Blocked(Inbound {
                        message_id: String::new(),
                        space_id: sp.id,
                        duplicate: true,
                        blocked: true,
                        space_created: false,
                        decision_id: None,
                        sender_account_id: None,
                        sender_party_id: None,
                        sender_is_ours: false,
                        type_key: String::new(),
                        event: None,
                        next: Next::Record(LABEL_BLOCKED),
                        facts: None,
                        history: None,
                        from_owner: false,
                        response: None,
                    }));
                }
                let cx = ch.adapter(&facts.adapter).and_then(|_| {
                    match ch.connections().cx(&ws_owned, &conn_owned) {
                        Ok(cx) => Some(cx),
                        Err(e) => {
                            tracing::warn!(
                                conn = conn_owned,
                                "channel inbound: no connection context: {e}"
                            );
                            None
                        }
                    }
                });
                Ok(InboundPreCheck::Continue {
                    facts,
                    existing,
                    known,
                    cx,
                })
            })
            .await?;

        let (facts, existing, known, cx) = match pre {
            InboundPreCheck::Blocked(inbound) => return Ok(inbound),
            InboundPreCheck::Continue {
                facts,
                existing,
                known,
                cx,
            } => (facts, existing, known, cx),
        };

        let described = self
            .describe_inbound(
                ws,
                conn,
                &facts,
                &msg,
                existing.as_ref(),
                known,
                cx,
                prefetched,
            )
            .await;

        let (ws_owned, conn_owned) = (ws.to_string(), conn.to_string());
        let stage = self
            .blocking(move |ch| {
                let now = ch.now();
                // the watermark: history is stored and recorded, never acted on, whoever delivers it
                let precision = ch
                    .decl(&facts.adapter)
                    .map_or(1000, |d| d.created_precision_ms);
                let history = history_of(
                    facts.enabled_at,
                    facts.late_ms,
                    msg.created,
                    msg.edited,
                    now,
                    precision,
                )
                .or(msg.backfill.then_some(History::Backfill));
                let written = ch.store().write(|w| {
                    ch.write(
                        w,
                        &ws_owned,
                        &conn_owned,
                        &facts,
                        &msg,
                        &described,
                        now,
                        history,
                    )
                })?;
                let mut inbound = written.inbound;
                if inbound.duplicate {
                    // another identity's copy of a message stored first from a bot's (or your own account's
                    // copy, again): only your own account's copy says whether it is meant for you
                    // (crate::starred; once per message and user)
                    if inbound.next != Next::Record(LABEL_ECHO) && history.is_none() {
                        let copy = crate::starred::OwnCopy::of(
                            &msg,
                            msg.space_kind.unwrap_or(described.info.kind),
                        );
                        ch.starred_elsewhere(&ws_owned, &conn_owned, &inbound, copy);
                    }
                    return Ok(InboundWriteStage::Duplicate(inbound));
                }
                ch.supersede_on_inbound_message(&ws_owned, &conn_owned, &inbound, &msg, now)?;
                // a sender known only by an id: the name job looks them up soon (crate::names)
                if steve_modules::accounts::looks_like_handle(&written.sender_name)
                    && !msg.sender.is_bot
                {
                    ch.kick_names(&ws_owned, false);
                }
                let ev = ch.prepare_inbound_event(
                    &ws_owned,
                    &conn_owned,
                    &facts,
                    &msg,
                    &written.sender_name,
                    written.space_ext,
                    &mut inbound,
                )?;
                Ok(InboundWriteStage::Publish { inbound, ev })
            })
            .await?;

        let (mut inbound, ev) = match stage {
            InboundWriteStage::Duplicate(inbound) => return Ok(inbound),
            InboundWriteStage::Publish { inbound, ev } => (inbound, ev),
        };

        let mut link_event_id: Option<String> = None;
        match self.sink().ingest(ws, Some(conn), ev).await {
            Ok(r) => {
                link_event_id = r.id().map(String::from);
                if matches!(r, Ingested::Dropped(_)) && inbound.next == Next::Handle {
                    // the source is paused or the type is off: keep the message, do not act on it
                    inbound.next = Next::Record("事件源已暂停或类型已关闭");
                }
                inbound.event = Some(r);
            }
            Err(e) => tracing::warn!(conn, "channel inbound: event not ingested: {e}"),
        }

        let needs_quiet_note = inbound.next == Next::Record(LABEL_QUIET);
        if link_event_id.is_some() || needs_quiet_note {
            let (ws_owned, conn_owned, mid, sid) = (
                ws.to_string(),
                conn.to_string(),
                inbound.message_id.clone(),
                inbound.space_id.clone(),
            );
            self.blocking(move |ch| {
                if let Some(eid) = &link_event_id {
                    ch.store().write(|w| ingress::link_event(w, &mid, eid))?;
                }
                if needs_quiet_note {
                    ch.note_quiet_message_row(
                        &ws_owned,
                        &conn_owned,
                        &sid,
                        link_event_id.as_deref(),
                    );
                }
                Ok(())
            })
            .await?;
        }
        Ok(inbound)
    }

    fn validate_inbound(&self, facts: &ConnFacts, msg: &InboundMessage) -> ChannelResult<()> {
        // a message without a provider id only from a side that has none; the Hub's own ids
        // (`fp:`) are never an adapter's
        let without_ids = self
            .decl(&facts.adapter)
            .is_some_and(|d| d.message_ids == MessageIds::None);
        let mut c = steve_modules::Check::new();
        c.len("space_ext_id", &msg.space_ext_id, 1, 500)
            .len(
                "external_id",
                &msg.external_id,
                if without_ids { 0 } else { 1 },
                500,
            )
            .len("source_id", msg.source_id.as_deref().unwrap_or(""), 0, 500);
        c.done()?;
        if fallback::is_fallback(&msg.external_id) {
            return Err(ApiError::rule(steve_i18n::t!(
                "channels.error.message_id_reserved"
            )));
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    async fn describe_inbound(
        &self,
        ws: &str,
        conn: &str,
        facts: &ConnFacts,
        msg: &InboundMessage,
        existing: Option<&spaces::SpaceRow>,
        known: bool,
        cx: Option<steve_modules::accounts::connections::ConnCx>,
        prefetched: PrefetchedSpaceInfo,
    ) -> DescribedInbound {
        // What the adapter can tell about a new space and its members (best effort: a failure
        // falls back to what the payload says).
        let now = self.now();
        let adapter = self.adapter(&facts.adapter);
        let mut info_conn = conn.to_string();
        let mut tracks_membership = adapter
            .as_ref()
            .is_some_and(|a| a.features().membership_events);
        let mut info: Option<SpaceInfo> = None;
        let mut info_supports_members = false;
        let mut members: Vec<MemberInfo> = Vec::new();
        let mut members_fetched = false;
        // Re-verify non-DM groups whose counts are unknown (`0`), single-member (`1`, Private
        // candidate that could silently admit a newcomer), missing `bot_count` or live tracking,
        // past the explicit verification TTL (covers 2+ member Workspace groups against silent
        // third-party bots), or rejoining after leaving/disconnecting.
        let refresh = existing.as_ref().is_some_and(|s| {
            s.kind != "dm"
                && (s.member_count <= 1
                    || s.bot_count.is_none()
                    || s.membership_verified_conn.is_none()
                    || s.membership_verified_at.is_none_or(|at| {
                        now.saturating_sub(at)
                            >= steve_store::channel_spaces::v2::MEMBERSHIP_VERIFY_TTL_MS
                    })
                    || s.status == "left"
                    || s.via.is_empty())
        });
        let need_members =
            existing.is_none() || refresh || (msg.sender.display_name.is_none() && !known);
        if let (Some(a), Some(cx)) = (&adapter, &cx) {
            if existing.is_none() || refresh {
                match prefetched {
                    PrefetchedSpaceInfo::Resolved(pre_info) => {
                        info = Some(pre_info);
                        info_supports_members = a.features().members;
                    }
                    PrefetchedSpaceInfo::SkippedOrFailed => {
                        // Prefetch already attempted or suppressed `get_space` for this space;
                        // fail open to payload metadata without calling `space_info` again.
                    }
                    PrefetchedSpaceInfo::None => match a.space_info(cx, &msg.space_ext_id).await {
                        Ok(i) => {
                            info = Some(i);
                            info_supports_members = a.features().members;
                        }
                        Err(e) => tracing::warn!(conn, "channel inbound: space_info failed: {e}"),
                    },
                }
            }
            if need_members && a.features().members {
                match a.members(cx, &msg.space_ext_id).await {
                    Ok(m) => {
                        members = m;
                        members_fetched = true;
                    }
                    Err(e) => tracing::warn!(conn, "channel inbound: members failed: {e}"),
                }
            }
        }
        // Dual-connection spaces (e.g. `feishu_app` + `feishu_user`): when the receiving connection
        // has no adapter or does not track live membership, try refreshing via the space's active
        // live-tracking connection so stale counts are either re-verified or cleared fail-closed.
        if refresh
            && (info.is_none() || !tracks_membership)
            && let Some(s) = existing
        {
            let (ws_owned, conn_owned, space_id, verified_conn, primary_conn) = (
                ws.to_string(),
                conn.to_string(),
                s.id.clone(),
                s.membership_verified_conn.clone(),
                s.connection_id.clone(),
            );
            let live_candidates = self
                .blocking(move |ch| {
                    let mut candidates: Vec<String> = Vec::new();
                    if let Some(vc) = verified_conn.as_deref()
                        && vc != conn_owned
                    {
                        candidates.push(vc.to_string());
                    }
                    if !primary_conn.is_empty()
                        && primary_conn != conn_owned
                        && !candidates.iter().any(|c| c == &primary_conn)
                    {
                        candidates.push(primary_conn);
                    }
                    if let Ok(recs) = ch.store().read(|r| {
                        steve_store::channel_spaces::registration::receivers(r, &space_id)
                    }) {
                        for rec in recs {
                            if rec.connection != conn_owned
                                && !candidates.iter().any(|c| c == &rec.connection)
                            {
                                candidates.push(rec.connection);
                            }
                        }
                    }
                    let mut out = Vec::new();
                    for alt_conn in candidates {
                        let live_ok = ch
                            .store()
                            .read(|r| {
                                steve_store::channel_spaces::registration::live_tracking_identity(
                                    r, &ws_owned, &space_id, &alt_conn,
                                )
                            })
                            .unwrap_or(false);
                        if !live_ok {
                            continue;
                        }
                        let Ok(alt_facts) = ch.facts(&ws_owned, &alt_conn) else {
                            continue;
                        };
                        let Some(alt_adapter) = ch.adapter(&alt_facts.adapter) else {
                            continue;
                        };
                        if !alt_adapter.features().membership_events {
                            continue;
                        }
                        let Ok(alt_cx) = ch.connections().cx(&ws_owned, &alt_conn) else {
                            continue;
                        };
                        out.push((alt_conn, alt_adapter, alt_cx));
                    }
                    Ok(out)
                })
                .await
                .unwrap_or_default();
            for (alt_conn, alt_adapter, alt_cx) in live_candidates {
                match alt_adapter.space_info(&alt_cx, &msg.space_ext_id).await {
                    Ok(i) => {
                        info = Some(i);
                        info_conn = alt_conn.clone();
                        tracks_membership = true;
                        info_supports_members = alt_adapter.features().members;
                        if !members_fetched && alt_adapter.features().members {
                            match alt_adapter.members(&alt_cx, &msg.space_ext_id).await {
                                Ok(m) => {
                                    members = m;
                                    members_fetched = true;
                                }
                                Err(e) => tracing::warn!(
                                    conn = alt_conn,
                                    "channel inbound: dual-conn members failed: {e}"
                                ),
                            }
                        }
                        break;
                    }
                    Err(e) => tracing::warn!(
                        conn = alt_conn,
                        "channel inbound: dual-conn space_info failed: {e}"
                    ),
                }
            }
        }
        let fresh_info = info.is_some();
        // When the adapter providing `space_info` also supports member enumeration, require
        // `members()` to succeed on the same snapshot before marking/renewing live verification;
        // otherwise fail closed so stale pre-disconnect `space_members` rows cannot grant Workspace.
        let members_verified = !info_supports_members || members_fetched;
        let mut info = info.unwrap_or_else(|| info_from(msg));
        info.has_external |= msg.sender.external;
        let sender_name = msg.sender.display_name.clone().or_else(|| {
            members
                .iter()
                .find(|m| {
                    m.handle.system == msg.sender.handle.system
                        && (m.handle.is(&msg.sender.handle.handle)
                            || msg.sender.handle.extra.iter().any(|x| m.handle.is(x)))
                })
                .map(|m| m.name.clone())
        });
        if info.kind == SpaceKind::Dm && info.name.trim().is_empty() {
            info.name = sender_name.clone().unwrap_or_else(|| "私聊".into());
        }
        // Never backfill an unknown `member_count == 0` from `members.len()`: partial/truncated or
        // visibility-filtered member lists must stay unknown so audience evaluation fails closed.

        DescribedInbound {
            info,
            members,
            sender_name,
            fresh_info,
            members_verified,
            refresh_attempted: refresh,
            tracks_membership,
            info_conn,
        }
    }

    fn supersede_on_inbound_message(
        &self,
        ws: &str,
        conn: &str,
        inbound: &Inbound,
        msg: &InboundMessage,
        now: i64,
    ) -> ChannelResult<()> {
        // Messages created before the connection was enabled (`History::Before`) predate any live
        // drafts or hand-off cards; skip supersession before touching the store (#939).
        // `History::Backfill` and `History::Late` messages were written after `enabled_at`
        // (e.g. reconnect gap repair or delayed delivery) and must still evaluate older live
        // drafts/ask cards via the indexed read-before-write path so stale cards cannot linger.
        if matches!(inbound.history, Some(History::Before)) {
            crate::presence::record_supersession_metric(
                crate::presence::SupersedeCaller::OwnerMessage,
                crate::presence::SupersedeOutcome::SkippedHistory,
                std::time::Duration::ZERO,
            );
            return Ok(());
        }
        let store = self.store();
        // Your own words or a peer's immediate follow-up in a group where your own account speaks
        // can supersede older drafts/ask cards (`crate::presence::supersede`). Not where a bot
        // speaks (its hand-offs stay), not Steve's own echo, and not another assistant's automatic
        // reply on your account.
        if inbound.next == Next::Record(crate::arbiter::LABEL_AUTOMATED)
            || inbound.next == Next::Record(LABEL_ECHO)
        {
            return Ok(());
        }
        let caller = store.read(
            |r| -> ChannelResult<Option<crate::presence::SupersedeCaller>> {
                let yours = inbound.from_owner
                    || (inbound.next == Next::Own
                        && spaces::channel_settings(r, ws, conn)?
                            .is_some_and(|s| s.mode == Mode::Own));
                if !spaces::speaks_as_you(r, ws, &inbound.space_id, Some(conn))? {
                    return Ok(None);
                }
                if yours {
                    return Ok(Some(crate::presence::SupersedeCaller::OwnerMessage));
                }
                if inbound.next == Next::Own || msg.sender.is_bot {
                    return Ok(None);
                }
                // A non-owner follow-up right after the owner spoke in a group may satisfy
                // `presence::about`'s `answered_back` branch for an earlier open draft/ask card.
                // Check cheaply on the read snapshot before entering `supersede_store`.
                let is_group = steve_store::channel_spaces::rows::get(r, &inbound.space_id)?
                    .is_some_and(|s| s.kind != "dm");
                if !is_group {
                    return Ok(None);
                }
                let from = msg.created.saturating_sub(crate::presence::OWNER_LIVE_MS);
                let to = msg.created.saturating_sub(1);
                if to < from || !crate::presence::you_spoke(r, ws, &inbound.space_id, from, to)? {
                    return Ok(None);
                }
                if !crate::presence::has_pending_supersession(
                    r,
                    ws,
                    &inbound.space_id,
                    msg.created,
                )? {
                    return Ok(None);
                }
                Ok(Some(crate::presence::SupersedeCaller::PeerFollowUp))
            },
        )?;
        if let Some(caller) = caller {
            let (sid, mid, before) = (
                inbound.space_id.clone(),
                inbound.message_id.clone(),
                msg.created,
            );
            let what = crate::presence::Answering::YouThere {
                before,
                now: now.max(before),
            };
            match crate::presence::supersede_store(
                store,
                ws,
                &sid,
                what,
                crate::presence::BY_YOU,
                &mid,
                caller,
            ) {
                Ok(0) => {}
                Ok(n) => tracing::info!(
                    space = sid,
                    caller = caller.code(),
                    closed = n,
                    "cards superseded"
                ),
                Err(e) => tracing::warn!(
                    space = sid,
                    caller = caller.code(),
                    "cards not superseded: {e}"
                ),
            }
        }
        Ok(())
    }

    fn note_quiet_message_row(&self, ws: &str, conn: &str, sid: &str, event: Option<&str>) {
        let store = self.store();
        // 不提醒: one line in the next report while there is news here (never 待处理)
        let now = self.now();
        let r = store.write(|w| -> ChannelResult<()> {
            let label = steve_store::channel_spaces::rows::get(w, sid)?
                .map(|s| spaces::display_title(w, &s))
                .transpose()?
                .unwrap_or_default();
            let text = format!("「{label}」有新消息（不提醒，只记录）");
            let mut notes = steve_store::DigestNotes(w);
            if !notes.contains_pending(ws, &text)? {
                notes.add(ws, &text, event, None, now)?;
            }
            Ok(())
        });
        if let Err(e) = r {
            tracing::warn!(conn, "channel inbound: digest not noted: {e}");
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn prepare_inbound_event(
        &self,
        ws: &str,
        conn: &str,
        facts: &ConnFacts,
        msg: &InboundMessage,
        sender_name: &str,
        space_ext: String,
        inbound: &mut Inbound,
    ) -> ChannelResult<RawEvent> {
        let store = self.store();
        // What the rules look at; the event carries it too, for flows converted from rules.
        let (rf, addressed, reply_as_you) = store.read(|r| -> ChannelResult<_> {
            let rf = rule_facts(r, ws, facts, inbound, msg)?;
            // the gate holds for flows too: a message addressed to none of Steve's identities here starts no flow
            // (a flow already waiting for an answer in this conversation is still woken: it asked)
            let addressed = addressed(r, ws, conn, &inbound.space_id, &inbound.message_id, &rf)?;
            // `reply_as_you` other than `draft` on your own account: no flow starts or wakes on someone
            // else's message here (decided in code, before anything reads it); under `off` nothing else
            // acts on it either, under `record` only an item's thread still takes it (crate::respond)
            let reply_as_you = if inbound.next == Next::Handle {
                spaces::reply_as_you_here(r, ws, &inbound.space_id, conn)?
            } else {
                spaces::ReplyAsYou::Draft
            };
            Ok((rf, addressed, reply_as_you))
        })?;

        // Step 2, second half: the signal.
        // a message without a provider id is its event by the Hub's message id
        let event_ext = if msg.external_id.is_empty() {
            inbound.message_id.clone()
        } else {
            msg.external_id.clone()
        };
        let mut ev = RawEvent::new(
            SOURCE,
            inbound.type_key.clone(),
            event_ext,
            msg.created,
            summary(sender_name, msg),
        );
        ev.also = also(&inbound.type_key, msg);
        ev.thread_key = msg.thread_key.clone();
        ev.group_key = Some(inbound.space_id.clone());
        ev.scope_ext_id = Some(space_ext);
        ev.space_id = Some(inbound.space_id.clone());
        ev.message_id = Some(inbound.message_id.clone());
        ev.actor = match (&inbound.sender_account_id, &inbound.sender_party_id) {
            (Some(a), Some(p)) => Some(ActorRef::Known {
                account_id: a.clone(),
                party_id: p.clone(),
            }),
            _ => None,
        };
        ev.payload = json!({
            "text": msg.text,
            "attachments": msg.attachments,
            "via": msg.via,
            "provider_event_id": msg.event_id,
            "raw": msg.raw,
            "facts": rf.to_value(),
        });
        inbound.facts = Some(rf);
        // a bot the loop guard stopped drives no flow on either, and history wakes nothing
        ev.wake = !matches!(
            inbound.next,
            Next::Record(LABEL_BOT | LABEL_BOT_ANSWERED | crate::arbiter::LABEL_AUTOMATED)
        ) && inbound.history.is_none()
            && reply_as_you == spaces::ReplyAsYou::Draft;
        ev.record_only = match &inbound.next {
            Next::Handle if reply_as_you == spaces::ReplyAsYou::Off => Some(LABEL_REPLY_OFF.into()),
            Next::Handle if reply_as_you == spaces::ReplyAsYou::Record => {
                Some(LABEL_REPLY_RECORD.into())
            }
            Next::Handle if !addressed => Some(rules::LABEL_UNADDRESSED.into()),
            Next::Handle => None,
            Next::Own => Some(LABEL_OWN.into()),
            Next::Record(l) => Some((*l).into()),
        };
        Ok(ev)
    }

    #[allow(clippy::too_many_arguments)]
    fn write(
        &self,
        w: &mut W<'_>,
        ws: &str,
        conn: &str,
        facts: &ConnFacts,
        msg: &InboundMessage,
        described: &DescribedInbound,
        now: i64,
        history: Option<History>,
    ) -> ChannelResult<Written> {
        let mode = match spaces::channel_settings(w, ws, conn)? {
            Some(s) => s.mode,
            None if facts.owner_user.is_some() => Mode::Own,
            None => Mode::Bot,
        };
        spaces::ensure_channel_settings(w, ws, conn, mode, now)?;

        let system = steve_store::accounts::system_handle(w, &facts.account_id)?
            .map(|(system, _)| system)
            .ok_or_else(|| ApiError::not_found("账号"))?;

        let input = InboundWrite {
            ws,
            conn,
            facts,
            msg,
            info: &described.info,
            members: &described.members,
            sender_name: described.sender_name.as_deref(),
            fresh_info: described.fresh_info,
            members_verified: described.members_verified,
            refresh_attempted: described.refresh_attempted,
            tracks_membership: described.tracks_membership,
            info_conn: &described.info_conn,
            now,
            history,
            mode,
        };
        let prepared = input.prepare_space(w, &system)?;
        let space = &prepared.space;
        let identity = input.identify_sender(w, space, &prepared.label)?;
        let trigger = input.trigger_author(w, &identity)?;
        input.name_direct_message(w, space, &identity)?;
        let mentions = input.identify_mentions(w, &prepared.label)?;
        let key = {
            let want = fallback::key_system(self, &facts.adapter, &msg.sender.handle.system);
            let (sys, handle) = fallback::key_sender(
                w,
                ws,
                identity.sender_party.as_deref(),
                &want,
                &msg.sender.handle,
            )?;
            fallback::key_of(&sys, &handle, &msg.text, &msg.attachments)
        };
        let first = input.find_existing_message(self, w, space, &identity, &key)?;
        if let Some(written) = input.duplicate_message(w, &prepared, &identity, &trigger, first)? {
            if !written.inbound.message_id.is_empty() {
                crate::incoming_reactions::attach(w, ws, conn, &written.inbound.message_id)?;
            }
            return Ok(written);
        }
        let message_id = input.insert_message(w, space, &identity, &key, mentions, &trigger)?;
        crate::incoming_reactions::attach(w, ws, conn, &message_id)?;
        let type_key = input.message_type(w, space)?;
        let set = crate::spaces::settings(w, &space.id)?;
        let (sender_is_ours, from_owner, own) = input.settle_authorship(w, &identity)?;
        let next = input.loop_guard(w, space, &set, &identity, own, sender_is_ours)?;
        let SenderIdentity {
            sender_account,
            sender_party,
            sender_display,
            ..
        } = identity;
        let PreparedSpace {
            space,
            created,
            decision_id,
            ..
        } = prepared;
        Ok(Written {
            inbound: Inbound {
                message_id,
                space_id: space.id,
                duplicate: false,
                blocked: false,
                space_created: created,
                decision_id,
                sender_account_id: sender_account,
                sender_party_id: sender_party,
                sender_is_ours,
                type_key: type_key.into(),
                event: None,
                next,
                facts: None,
                history,
                from_owner,
                response: None,
            },
            sender_name: sender_display,
            space_ext: space.external_id,
        })
    }
}

struct DescribedInbound {
    info: SpaceInfo,
    members: Vec<MemberInfo>,
    sender_name: Option<String>,
    fresh_info: bool,
    members_verified: bool,
    refresh_attempted: bool,
    tracks_membership: bool,
    info_conn: String,
}

struct InboundWrite<'a> {
    ws: &'a str,
    conn: &'a str,
    facts: &'a ConnFacts,
    msg: &'a InboundMessage,
    info: &'a SpaceInfo,
    members: &'a [MemberInfo],
    sender_name: Option<&'a str>,
    fresh_info: bool,
    members_verified: bool,
    refresh_attempted: bool,
    tracks_membership: bool,
    info_conn: &'a str,
    now: i64,
    history: Option<History>,
    mode: Mode,
}
struct PreparedSpace {
    space: spaces::SpaceRow,
    created: bool,
    decision_id: Option<String>,
    label: String,
}
struct SenderIdentity {
    sender: Option<Identified>,
    sender_account: Option<String>,
    sender_party: Option<String>,
    sender_display: String,
}
struct TriggerAuthor {
    bot_author: bool,
    trigger_self: bool,
    trigger_party: Option<String>,
}
impl TriggerAuthor {
    fn account<'a>(&self, facts: &'a ConnFacts, identity: &'a SenderIdentity) -> Option<&'a str> {
        if self.trigger_self {
            Some(facts.account_id.as_str())
        } else {
            identity.sender_account.as_deref()
        }
    }
}
type ExistingMessage = (String, String, &'static str);

impl InboundWrite<'_> {
    fn prepare_space(&self, w: &mut W<'_>, system: &str) -> ChannelResult<PreparedSpace> {
        let Self {
            ws,
            conn,
            facts,
            msg,
            info,
            members,
            fresh_info,
            members_verified,
            refresh_attempted,
            tracks_membership,
            info_conn,
            now,
            history,
            mode,
            ..
        } = *self;
        let actor = facts.owner_user.as_deref().unwrap_or(&facts.created_by);
        let verified_conn = (fresh_info
            && tracks_membership
            && members_verified
            && info.member_count > 0
            && info.bot_count.is_some())
        .then_some(info_conn);
        // 1. the space
        let new_space = NewSpace {
            ws,
            system_id: system,
            connection_id: conn,
            kind: info.kind,
            external_id: &msg.space_ext_id,
            name: &info.name,
            member_count: info.member_count,
            bot_count: info.bot_count,
            membership_verified_conn: verified_conn,
            has_external: info.has_external,
            muted: spaces::default_new_space_muted(mode, info.kind),
            now,
            platform: facts.platform.as_deref(),
        };
        let (mut space, created) = if msg.backfill {
            spaces::locate_or_create_deferred(w, &new_space)?
        } else {
            spaces::locate_or_create(w, &new_space)?
        };
        let label = if space.name.is_empty() {
            "渠道消息".to_string()
        } else {
            space.name.clone()
        };
        let decision_id = None;
        let mut refreshed = false;
        if !created {
            if fresh_info {
                // `registration::describe` preserves `has_external` monotonically (`greatest`)
                // and explicitly writes `bot_count` / `membership_verified_conn` / `verified_at`
                // (clearing stale values to NULL when not verified).
                steve_store::channel_spaces::registration::describe(
                    w,
                    &space.id,
                    info.name.trim(),
                    info.member_count,
                    info.bot_count,
                    info.has_external,
                    verified_conn,
                    now,
                )?;
                refreshed = true;
            } else if refresh_attempted && space.kind != "dm" {
                // Refreshing a non-DM group failed (whether via the receiving connection or a
                // dual-connection tracking adapter): unconditionally fail closed by clearing live
                // verification until a fresh snapshot succeeds.
                steve_store::channel_spaces::registration::clear_membership_verified(
                    w, &space.id, now,
                )?;
                refreshed = true;
            }
            if refreshed {
                space = steve_store::channel_spaces::rows::get(w, &space.id)?
                    .ok_or_else(|| ApiError::not_found("空间"))?;
            }
        }
        if created || (fresh_info && !members.is_empty()) {
            steve_store::channel_spaces::members::add(
                w,
                ws,
                &space.id,
                &facts.account_id,
                "bot",
                now,
            )?;
            for m in members {
                if let Some(id) = identify_handle_as(
                    w,
                    ws,
                    conn,
                    actor,
                    &m.handle,
                    Some(&m.name),
                    &label,
                    m.role == "bot",
                ) && id.account_id != facts.account_id
                {
                    steve_store::channel_spaces::members::add(
                        w,
                        ws,
                        &space.id,
                        &id.account_id,
                        &m.role,
                        now,
                    )?;
                }
            }
        }
        // New bot groups default to silent record (`muted = true`, `configured = false`) instead of
        // opening a 4-choice ask decision in Inbox (#213).
        let _ = (history, mode);

        Ok(PreparedSpace {
            space,
            created,
            decision_id,
            label,
        })
    }

    fn identify_sender(
        &self,
        w: &mut W<'_>,
        space: &spaces::SpaceRow,
        label: &str,
    ) -> ChannelResult<SenderIdentity> {
        let Self {
            ws,
            conn,
            facts,
            msg,
            sender_name,
            now,
            ..
        } = *self;
        let actor = facts.owner_user.as_deref().unwrap_or(&facts.created_by);
        // 1. the sender
        let sender = identify_with_aliases(
            w,
            ws,
            conn,
            actor,
            &msg.sender.handle,
            &msg.sender.aliases,
            sender_name,
            &label,
            msg.sender.is_bot,
        );
        if let Some(s) = &sender {
            let role = if msg.sender.is_bot { "bot" } else { "member" };
            if steve_store::channel_spaces::members::add(
                w,
                ws,
                &space.id,
                &s.account_id,
                role,
                now,
            )? && !msg.backfill
            {
                steve_store::channel_spaces::registration::emit(
                    w,
                    ws,
                    &space.id,
                    steve_types::SpaceEventKind::Data,
                );
            }
        }
        let (sender_account, sender_party) = match &sender {
            Some(s) => (Some(s.account_id.clone()), Some(s.party_id.clone())),
            None => (None, None),
        };
        let sender_display: String = match &sender_account {
            Some(a) => Accounts(w)
                .display(ws, a)?
                .map(|(_, name)| name)
                .unwrap_or_default(),
            None => sender_name.unwrap_or("").to_string(),
        };

        Ok(SenderIdentity {
            sender,
            sender_account,
            sender_party,
            sender_display,
        })
    }

    fn trigger_author(
        &self,
        w: &mut W<'_>,
        identity: &SenderIdentity,
    ) -> ChannelResult<TriggerAuthor> {
        let Self {
            ws,
            facts,
            msg,
            mode,
            ..
        } = *self;
        let SenderIdentity {
            sender,
            sender_account,
            sender_party,
            ..
        } = identity;

        let bot_author = msg.sender.is_bot
            || sender.as_ref().is_some_and(|s| s.is_ours)
            || match sender_account {
                Some(id) => Accounts(w)
                    .get(id)?
                    .is_some_and(|a| matches!(a.kind.as_str(), "bot" | "app_bot")),
                None => false,
            };
        // Trigger authorship belongs to the receiving personal account, not every workspace
        // owner. Canonicalize only this receipt/plan, without merging contacts or their handles.
        let trigger_self = mode == Mode::Own
            && !bot_author
            && (msg.mine
                || sender_account.as_deref() == Some(facts.account_id.as_str())
                || crate::arbiter::from_owner(
                    w,
                    ws,
                    &facts.owner_user.iter().cloned().collect::<Vec<_>>(),
                    sender_party.as_deref(),
                    &msg.sender,
                )?);

        let trigger_party = if trigger_self {
            let account = Accounts(w)
                .get(&facts.account_id)?
                .ok_or_else(|| ApiError::not_found("账号"))?;
            Some(account.party_id)
        } else {
            sender_party.clone()
        };
        Ok(TriggerAuthor {
            bot_author,
            trigger_self,
            trigger_party,
        })
    }

    fn name_direct_message(
        &self,
        w: &mut W<'_>,
        space: &spaces::SpaceRow,
        identity: &SenderIdentity,
    ) -> ChannelResult<()> {
        let Self { ws, facts, .. } = *self;
        let SenderIdentity {
            sender_account,
            sender_display,
            ..
        } = identity;
        // a DM stored before anyone could be named for it is named after the other party
        let from_other = sender_account.as_deref() != Some(facts.account_id.as_str());
        if space.kind == SpaceKind::Dm.code()
            && (space.name.trim().is_empty() || space.name == spaces::DM_FALLBACK)
            && from_other
            && !sender_display.trim().is_empty()
        {
            steve_store::channel_spaces::registration::name_direct_message(
                w,
                ws,
                &space.id,
                sender_display.trim(),
            )?;
        }

        Ok(())
    }

    fn identify_mentions(&self, w: &mut W<'_>, label: &str) -> ChannelResult<Vec<Value>> {
        let Self {
            ws,
            conn,
            facts,
            msg,
            ..
        } = *self;
        let actor = facts.owner_user.as_deref().unwrap_or(&facts.created_by);
        // mentions → account ids (the connection's own account for “@机器人” / “@你”)
        let mut mentions = Vec::new();
        for m in &msg.mentions {
            let account = if m.is_connection {
                Some(facts.account_id.clone())
            } else {
                m.handle.as_ref().and_then(|h| {
                    identify(w, ws, conn, actor, h, Some(&m.name), &label).map(|i| i.account_id)
                })
            };
            mentions.push(json!({ "account_id": account, "name": m.name }));
        }

        Ok(mentions)
    }

    fn find_existing_message(
        &self,
        ch: &Channels,
        w: &mut W<'_>,
        space: &spaces::SpaceRow,
        identity: &SenderIdentity,
        key: &str,
    ) -> ChannelResult<Option<ExistingMessage>> {
        let Self {
            ws,
            conn,
            msg,
            mode,
            ..
        } = *self;
        let SenderIdentity {
            sender_account,
            sender_party,
            ..
        } = identity;
        // 2. the message. A redelivery stops here, and so does a copy stored through another
        // connection to the same chat: it only fills in fields. Looked for in this order: the
        // delivery id this connection gave it before, the provider id, the content key (when one
        // of the two copies has no provider id), the exact time (every side to the ms), the same
        // provider id under another connection, Steve's own send read back.
        let has_id = !msg.external_id.is_empty();
        let source = msg.source_id.as_deref().filter(|s| !s.trim().is_empty());
        let mut first: Option<(String, String, &'static str)> = None;
        if let Some(src) = source
            && let Some(f) = ingress::by_source(w, conn, src)?
        {
            if has_id {
                ingress::upgrade_provider_id(w, &f.id, &msg.external_id)?;
            }
            let label = if f.out {
                LABEL_ECHO
            } else {
                ingress::complete(
                    w,
                    &f.id,
                    msg.thread_key.as_deref(),
                    msg.reply_to.as_deref(),
                    None,
                    None,
                )?;
                "重复的消息"
            };
            first = Some((f.id, f.space_id, label));
        }
        if first.is_none()
            && has_id
            && let Some(id) = ingress::by_external(w, &space.id, &msg.external_id)?
        {
            ingress::complete(
                w,
                &id,
                msg.thread_key.as_deref(),
                msg.reply_to.as_deref(),
                None,
                None,
            )?;
            first = Some((id, space.id.clone(), "重复的消息"));
        }
        if first.is_none() {
            first = self.find_content_copy(ch, w, space, identity, key)?;
        }
        if first.is_none()
            && has_id
            && let Some((id, sp)) = duplicates::elsewhere(
                w,
                ws,
                conn,
                mode == Mode::Own,
                &msg.space_ext_id,
                &msg.external_id,
            )?
        {
            ingress::complete(
                w,
                &id,
                msg.thread_key.as_deref(),
                msg.reply_to.as_deref(),
                sender_account.as_deref(),
                sender_party.as_deref(),
            )?;
            first = Some((id, sp, LABEL_ELSEWHERE));
        }
        self.find_own_echo(w, space, identity, has_id, first)
    }

    fn find_content_copy(
        &self,
        ch: &Channels,
        w: &mut W<'_>,
        space: &spaces::SpaceRow,
        identity: &SenderIdentity,
        key: &str,
    ) -> ChannelResult<Option<ExistingMessage>> {
        let Self {
            ws,
            conn,
            facts,
            msg,
            mode,
            ..
        } = *self;
        let SenderIdentity {
            sender_account,
            sender_party,
            ..
        } = identity;
        let has_id = !msg.external_id.is_empty();
        use steve_store::channel_message_repo::duplicates::{self, Probe};

        let found = (|| -> ChannelResult<_> {
            let probe = Probe {
                ws,
                conn,
                space_id: &space.id,
                space_ext: &msg.space_ext_id,
                own: mode == Mode::Own,
                key,
                created: msg.created,
                tol: fallback::tolerance(ch, w, ws, &facts.adapter, &msg.space_ext_id)?,
                has_id,
                party: sender_party.as_deref(),
            };
            if let Some(found) = duplicates::by_keys(w, &probe, &[probe.key])? {
                return Ok(Some(found));
            }
            let others = fallback::other_keys(w, &probe, &msg.text, &msg.attachments)?;
            let others = others.iter().map(String::as_str).collect::<Vec<_>>();
            if let Some(found) = duplicates::by_keys(w, &probe, &others)? {
                return Ok(Some(found));
            }
            Ok(duplicates::by_exact_time(w, &probe)?)
        })()?;
        if let Some(f) = found {
            if has_id {
                ingress::upgrade_provider_id(w, &f.id, &msg.external_id)?;
            }
            let label = if f.out {
                ingress::fill_created(w, &f.id, msg.created)?;
                LABEL_ECHO
            } else {
                ingress::complete(
                    w,
                    &f.id,
                    msg.thread_key.as_deref(),
                    msg.reply_to.as_deref(),
                    sender_account.as_deref(),
                    sender_party.as_deref(),
                )?;
                LABEL_ELSEWHERE
            };
            return Ok(Some((f.id, f.space_id, label)));
        }
        Ok(None)
    }

    fn find_own_echo(
        &self,
        w: &mut W<'_>,
        space: &spaces::SpaceRow,
        identity: &SenderIdentity,
        has_id: bool,
        first: Option<ExistingMessage>,
    ) -> ChannelResult<Option<ExistingMessage>> {
        let Self {
            ws,
            facts,
            msg,
            now,
            ..
        } = *self;
        let SenderIdentity {
            sender,
            sender_account,
            sender_party,
            ..
        } = identity;
        let from_other = sender_account.as_deref() != Some(facts.account_id.as_str());
        // Steve's own message read back (sent as you, or by our bot): not a new message. Only
        // what one of Steve's identities could have sent is compared.
        Ok(match first {
            Some(f) => Some(f),
            None if !from_other
                || sender.as_ref().is_some_and(|s| s.is_ours)
                || crate::arbiter::from_you(
                    w,
                    ws,
                    sender_account.as_deref(),
                    sender_party.as_deref(),
                )? =>
            {
                let found = messages::our_echo(
                    w,
                    ws,
                    &msg.space_ext_id,
                    &msg.external_id,
                    &msg.text,
                    now - ECHO_WINDOW_MS,
                )?;
                let Some((id, stored_space)) = found else {
                    return Ok(None);
                };
                if stored_space == space.id && has_id {
                    ingress::fill_echo_id(w, &id, &msg.external_id)?;
                }
                Some((id, stored_space, LABEL_ECHO))
            }
            None => None,
        })
    }

    fn duplicate_message(
        &self,
        w: &mut W<'_>,
        prepared: &PreparedSpace,
        identity: &SenderIdentity,
        trigger: &TriggerAuthor,
        first: Option<ExistingMessage>,
    ) -> ChannelResult<Option<Written>> {
        let Self {
            conn,
            facts,
            msg,
            history,
            mode,
            ..
        } = *self;
        let PreparedSpace {
            space,
            created,
            decision_id,
            ..
        } = prepared;
        let SenderIdentity {
            sender,
            sender_account,
            sender_party,
            sender_display,
        } = identity;
        let TriggerAuthor {
            bot_author,
            trigger_self,
            trigger_party,
        } = trigger;
        let trigger_account = trigger.account(facts, identity);
        let has_id = !msg.external_id.is_empty();
        let source = msg.source_id.as_deref().filter(|s| !s.trim().is_empty());
        if let Some((id, _, _)) = &first {
            ingress::supplied(w, id, conn, source, !has_id)?;
            ingress::mark_seen(w, id, conn)?;
            if mode == Mode::Own
                && !*bot_author
                && history.is_none()
                && first
                    .as_ref()
                    .is_some_and(|(_, _, label)| *label != LABEL_ECHO)
            {
                ingress::trigger_receipt(
                    w,
                    conn,
                    id,
                    trigger_account,
                    trigger_party.as_deref(),
                    *trigger_self,
                )?;
            }
        }
        if let Some((id, space_id, label)) = first {
            return Ok(Some(Written {
                inbound: Inbound {
                    message_id: id,
                    space_id,
                    duplicate: true,
                    blocked: false,
                    space_created: *created,
                    decision_id: decision_id.clone(),
                    sender_account_id: sender_account.clone(),
                    sender_party_id: sender_party.clone(),
                    sender_is_ours: sender.as_ref().is_some_and(|s| s.is_ours),
                    type_key: String::new(),
                    event: None,
                    next: Next::Record(label),
                    facts: None,
                    history: None,
                    from_owner: false,
                    response: None,
                },
                sender_name: sender_display.clone(),
                space_ext: space.external_id.clone(),
            }));
        }
        Ok(None)
    }

    fn insert_message(
        &self,
        w: &mut W<'_>,
        space: &spaces::SpaceRow,
        identity: &SenderIdentity,
        key: &str,
        mentions: Vec<Value>,
        trigger: &TriggerAuthor,
    ) -> ChannelResult<String> {
        let trigger_account = trigger.account(self.facts, identity);
        let TriggerAuthor {
            bot_author,
            trigger_self,
            trigger_party,
        } = trigger;
        let has_id = !self.msg.external_id.is_empty();
        let source = self
            .msg
            .source_id
            .as_deref()
            .filter(|s| !s.trim().is_empty());
        let Self {
            ws,
            conn,
            facts,
            msg,
            now,
            history,
            mode,
            ..
        } = *self;
        let SenderIdentity {
            sender_account,
            sender_party,
            ..
        } = identity;
        let mentions = Value::Array(mentions);
        // each resource names the adapter its key belongs to (a merged copy keeps the first's)
        let attachments = Value::Array(crate::media::stamped(&msg.attachments, &facts.adapter));
        let external_id = if has_id {
            msg.external_id.clone()
        } else {
            steve_store::channel_message_repo::duplicates::new_id(w, &space.id, &key, msg.created)?
        };
        let seen_by = steve_store::channel_spaces::identity_bit(w, &space.id, conn)?;
        let message_id = ingress::insert(
            w,
            &ingress::NewInbound {
                ws,
                space_id: &space.id,
                external_id: &external_id,
                thread_key: msg.thread_key.as_deref(),
                reply_to: msg.reply_to.as_deref(),
                sender_account_id: sender_account.as_deref(),
                sender_party_id: sender_party.as_deref(),
                text: &msg.text,
                attachments: &attachments,
                mentions: &mentions,
                created: msg.created,
                content_key: Some(&key),
                fallback_from: (!has_id).then_some(conn),
                history: history.map(History::code),
                seen_by,
            },
        )?
        .ok_or_else(|| ApiError::conflict("这条消息已经记下了"))?;
        ingress::supplied(w, &message_id, conn, source, false)?;
        if mode == Mode::Own && !*bot_author && history.is_none() {
            ingress::trigger_receipt(
                w,
                conn,
                &message_id,
                trigger_account,
                trigger_party.as_deref(),
                *trigger_self,
            )?;
        }
        if history.is_none() && !msg.sender.is_bot {
            crate::pipeline::observe_reply(
                w,
                ws,
                &space.id,
                msg.reply_to.as_deref(),
                sender_party.as_deref(),
                &message_id,
                now,
            )?;
        }
        // history keeps the space where its own time puts it
        let at = if history.is_some() {
            msg.created.min(now)
        } else {
            msg.created.max(now)
        };
        steve_store::channel_spaces::touch(w, &space.id, at, msg.sender.external)?;
        if let Some(h) = history {
            count_history(w, conn, h, now)?;
        }

        Ok(message_id)
    }

    fn message_type(&self, w: &mut W<'_>, space: &spaces::SpaceRow) -> ChannelResult<&'static str> {
        let Self { msg, info, .. } = *self;
        let kind = chat_kind(msg, &space.kind, info.kind);
        let reply_exts: Vec<&str> = [msg.reply_to.as_deref(), msg.root_id.as_deref()]
            .into_iter()
            .flatten()
            .collect();
        let type_key = if kind == SpaceKind::Dm {
            "im.dm"
        } else if msg.mentions_connection() {
            "im.mention"
        } else if !reply_exts.is_empty()
            && ingress::has_provider_reply(w, &space.id, &reply_exts, ReplyAuthor::Outbound)?
        {
            "im.reply"
        } else {
            "im.message"
        };

        Ok(type_key)
    }

    fn settle_authorship(
        &self,
        w: &mut W<'_>,
        identity: &SenderIdentity,
    ) -> ChannelResult<(bool, bool, bool)> {
        let Self {
            ws,
            facts,
            msg,
            mode,
            ..
        } = *self;
        let SenderIdentity {
            sender,
            sender_account,
            sender_party,
            ..
        } = identity;
        // 3. the loop guard
        let sender_is_ours = sender.as_ref().is_some_and(|s| s.is_ours);
        // you, however the adapter named you (a handle of yours it saw as someone new)
        // (or the remote says so: an external channel's `is_mine`, on your own account)
        let from_owner = (msg.mine && mode == Mode::Own)
            || (!msg.sender.is_bot && {
                let users = owner_users(w, ws, facts)?;
                crate::arbiter::from_owner(w, ws, &users, sender_party.as_deref(), &msg.sender)?
            });
        // on your own account your words are yours, never someone's to answer
        let own = sender_account.as_deref() == Some(facts.account_id.as_str())
            || (from_owner && mode == Mode::Own);
        // your own account shows your name, not the id a provider gives for “me” (the composer
        // tells your lines by ids; this is what the rest of Steve shows)
        if own && mode == Mode::Own {
            for a in [Some(facts.account_id.as_str()), sender_account.as_deref()]
                .into_iter()
                .flatten()
            {
                crate::context::settle_own_name(w, a)?;
            }
        }
        if let Some(s) = &sender
            && s.created
            && !msg.sender.is_bot
        {
            // a new contact that looks like you: a merge proposal into “我”, never a merge
            suggest_me(w, ws, facts, s, &msg.sender)?;
        }
        Ok((sender_is_ours, from_owner, own))
    }

    fn loop_guard(
        &self,
        w: &mut W<'_>,
        space: &spaces::SpaceRow,
        set: &spaces::SpaceSettings,
        identity: &SenderIdentity,
        own: bool,
        sender_is_ours: bool,
    ) -> ChannelResult<Next> {
        let Self { msg, .. } = *self;
        let sender_account = &identity.sender_account;
        let next = if own {
            // your own words still count in 不提醒 (trigger words are your explicit command)
            Next::Own
        } else if set.attention >= Attention::Quiet {
            Next::Record(LABEL_QUIET)
        } else if (msg.sender.is_bot || sender_is_ours) && !set.collab {
            Next::Record(LABEL_BOT)
        } else if (msg.sender.is_bot || sender_is_ours)
            && sender_account
                .as_deref()
                .map(|bot| ingress::answered_since_people(w, &space.id, bot))
                .transpose()?
                .unwrap_or(false)
        {
            Next::Record(LABEL_BOT_ANSWERED)
        } else {
            Next::Handle
        };
        self.filter_automated(w, identity, own, next)
    }

    fn filter_automated(
        &self,
        w: &mut W<'_>,
        identity: &SenderIdentity,
        own: bool,
        next: Next,
    ) -> ChannelResult<Next> {
        let Self {
            ws,
            conn,
            msg,
            mode,
            history,
            ..
        } = *self;
        let sender_account = &identity.sender_account;
        // Automation is never an instruction on a personal receiver, even when `who` allows
        // other people. Apply the same filter that command admission and send authorization use.
        let next = match next {
            Next::Handle | Next::Own
                if mode == Mode::Own
                    && spaces::channel_settings(w, ws, conn)?.is_some_and(|cs| {
                        crate::arbiter::automated(
                            &msg.text,
                            &msg.mentions
                                .iter()
                                .map(|m| m.name.clone())
                                .collect::<Vec<_>>(),
                            &crate::rules::Trigger::from_value(&cs.trigger),
                        )
                    }) =>
            {
                Next::Record(crate::arbiter::LABEL_AUTOMATED)
            }
            Next::Handle | Next::Own
                if mode == Mode::Bot
                    && crate::arbiter::looks_automated(&msg.text)
                    && (own
                        || sender_account
                            .as_deref()
                            .map(|id| crate::arbiter::is_yours(w, ws, id))
                            .transpose()?
                            .unwrap_or(false)) =>
            {
                // Preserve the built-in echo/automation fence on your messages seen by a bot.
                // A bot never borrows another connection's configurable personal trigger policy.
                Next::Record(crate::arbiter::LABEL_AUTOMATED)
            }
            n => n,
        };
        // history: recorded, nothing else (not even your trigger words: an old `/bot` is no command)
        let next = match history {
            Some(h) => Next::Record(h.label()),
            None => next,
        };
        Ok(next)
    }
}

/// Counts one message only recorded as history on the connection's settings (the account page
/// shows them).
fn count_history(w: &mut W<'_>, conn: &str, h: History, now: i64) -> ChannelResult<()> {
    use steve_store::channel_spaces::account_settings::{self, HistoryArrival};

    let arrival = match h {
        History::Before | History::Backfill => HistoryArrival::Before,
        History::Late => HistoryArrival::Late,
    };
    account_settings::count_history(w, conn, arrival, now)?;
    tracing::info!(
        conn,
        history = h.code(),
        "channel inbound: recorded as history"
    );
    Ok(())
}

/// The users whose messages are “yours” on this connection: the user whose “我” owns its account,
/// else whoever connected it, and the workspace's owner.
fn owner_users(w: &mut W<'_>, ws: &str, facts: &ConnFacts) -> ChannelResult<Vec<String>> {
    let mut out = vec![
        facts
            .owner_user
            .clone()
            .unwrap_or_else(|| facts.created_by.clone()),
    ];

    for u in w.members().owners(ws)? {
        if !out.contains(&u) {
            out.push(u);
        }
    }
    Ok(out)
}

/// A sender seen for the first time who looks like you: [`steve_modules::accounts::identify::propose_if_me`]
/// for the “我” of the connection's owner (a failure only logs).
fn suggest_me(
    w: &mut W<'_>,
    ws: &str,
    facts: &ConnFacts,
    s: &Identified,
    sender: &Sender,
) -> ChannelResult<()> {
    let user = facts.owner_user.as_deref().unwrap_or(&facts.created_by);
    let Some(me) = w.contacts().me(ws, user)? else {
        return Ok(());
    };
    let handles: Vec<&str> = std::iter::once(&sender.handle)
        .chain(sender.aliases.iter())
        .map(|h| h.handle.as_str())
        .collect();

    if let Err(e) = w.scope(|w| {
        steve_modules::accounts::identify::propose_if_me(
            w,
            ws,
            &me.id,
            &s.party_id,
            &s.account_id,
            &handles,
        )
    }) {
        tracing::warn!(ws, "channel inbound: no merge proposal into 我: {e}");
    }
    Ok(())
}

/// `systems.id` of the connection's account (the space's `system_id`).
pub(crate) fn facts_system(r: &mut impl Read, account: &str) -> ChannelResult<String> {
    let system = steve_store::accounts::system_handle(r, account)?;
    system
        .map(|(id, _)| id)
        .ok_or_else(|| ApiError::not_found("账号"))
}

/// The other types that hold besides the main one (a trigger on `im.mention` also takes a mention
/// that replies to Steve).
fn also(main: &str, msg: &InboundMessage) -> Vec<String> {
    let mut out = Vec::new();
    if main != "im.mention" && msg.mentions_connection() {
        out.push("im.mention".to_string());
    }
    if main != "im.message" && main != "im.dm" {
        out.push("im.message".to_string());
    }
    out
}

/// The facts the rules' conditions look at (after step 1–2's writes).
fn rule_facts(
    r: &mut impl steve_store::Read,
    ws: &str,
    conn: &ConnFacts,
    inbound: &Inbound,
    msg: &InboundMessage,
) -> ChannelResult<Facts> {
    let space = steve_store::channel_spaces::rows::get_in_workspace(r, ws, &inbound.space_id)?
        .ok_or_else(|| ApiError::not_found("空间"))?;
    let kind = chat_kind(msg, &space.kind, SpaceKind::Group);
    let exts: Vec<&str> = [msg.reply_to.as_deref(), msg.root_id.as_deref()]
        .into_iter()
        .flatten()
        .filter(|e| *e != msg.external_id)
        .collect();
    let reply_to_me = !exts.is_empty()
        && (ingress::has_provider_reply(r, &space.id, &exts, ReplyAuthor::Outbound)?
            || ingress::has_provider_reply(
                r,
                &space.id,
                &exts,
                ReplyAuthor::Account(&conn.account_id),
            )?);

    let (confirmed, teams) = match &inbound.sender_party_id {
        Some(party) => {
            let confirmed = steve_store::Contacts::new(r)
                .party(party)?
                .and_then(|p| p.contact_kind)
                .as_deref()
                != Some("unconfirmed");
            let teams = steve_store::Teams(r).active_ids_for_contact(ws, party)?;
            (confirmed, teams)
        }
        None => (false, Vec::new()),
    };
    let mut f = Facts {
        dm: kind == SpaceKind::Dm,
        group: kind.is_group(),
        mentioned: msg.mentions_connection(),
        reply_to_me,
        text: msg.text.clone(),
        sender_party: inbound.sender_party_id.clone(),
        sender_confirmed: confirmed,
        sender_teams: teams,
        sender_external: msg.sender.external,
        weekday: 0,
        minute: 0,
    };
    let tz = steve_modules::zone::Zone::for_owner(r, ws).map(|zone| zone.name().to_string())?;
    f.set_time(msg.created, &tz);
    Ok(f)
}

pub(crate) use ingress::Stored;

pub(crate) fn stored(r: &mut impl Read, id: &str) -> ChannelResult<Stored> {
    ingress::stored(r, id)?.ok_or_else(|| ApiError::not_found("消息"))
}

struct ResponseContext {
    plan: Plan,
    space: spaces::SpaceRow,
    set: spaces::SpaceSettings,
    message: Stored,
    account_rules: Value,
    mode: Mode,
    voice: Option<String>,
    voice_account: String,
}

struct RuleRouting {
    plan: Plan,
    space: spaces::SpaceRow,
    set: spaces::SpaceSettings,
    message: Stored,
    account_rules: Value,
    mode: Mode,
    facts: Facts,
    starred: bool,
}

/// Is the space's flow there to take its messages (not deleted, enabled)?
fn live_flow(c: &mut impl steve_store::Read, ws: &str, id: &str) -> steve_store::Result<bool> {
    Ok(steve_flow::flows::get(c, id)?
        .is_some_and(|f| f.workspace_id == ws && !f.deleted && f.enabled))
}

impl Channels {
    /// The whole inbound pipeline: steps 1–3 ([`Channels::on_inbound`]), then 4–7. A
    /// duplicate (also one seen through the other connection) stops after step 2.
    pub async fn on_message(
        &self,
        ws: &str,
        conn: &str,
        msg: InboundMessage,
    ) -> ChannelResult<Inbound> {
        let mut inbound = self.on_inbound(ws, conn, msg).await?;
        if inbound.duplicate {
            // another identity stored it first (a bot of the same chat): a trigger word on your own
            // account is still yours to answer, once
            if !inbound.blocked
                && !inbound.message_id.is_empty()
                && inbound.next != Next::Record(LABEL_ECHO)
            {
                inbound.response = self.on_command(ws, conn, &inbound).await?;
                if let Some(r) = inbound.response.clone() {
                    let mid = inbound.message_id.clone();
                    self.blocking(move |ch| {
                        ch.store()
                            .write(|tx| respond::mark_message_event(tx, &mid, &r))
                    })
                    .await?;
                }
            }
            return Ok(inbound);
        }
        let r = self.respond(ws, conn, &inbound).await?;
        inbound.response = Some(r);
        Ok(inbound)
    }

    /// Steps 4–7 for a message steps 1–3 stored. Sends nothing. The space's voice acts
    /// ([`crate::arbiter`]): whichever identity received the message, only the
    /// voice's mode and rules count and the voice answers; your `/bot` goes to the voice, or, with no
    /// voice, to your web conversation. Precedence 屏蔽 (stopped in step 1) > `/bot` > 不提醒 > role
    /// rules. Whatever it decides is written on the message's event, a message let go without an
    /// answer too ([`respond::mark_event`]).
    pub async fn respond(
        &self,
        ws: &str,
        conn: &str,
        inbound: &Inbound,
    ) -> ChannelResult<Response> {
        // a starred contact's message to you: told to you first, whatever the rules then do
        // (crate::starred)
        let alert = if inbound.next == Next::Handle
            && !inbound.from_owner
            && !inbound.duplicate
            && !inbound.blocked
            && inbound.history.is_none()
            && !inbound.message_id.is_empty()
        {
            let (ws_owned, conn_owned, inbound_owned) =
                (ws.to_string(), conn.to_string(), inbound.clone());
            self.blocking(move |ch| Ok(ch.starred_alert(&ws_owned, &conn_owned, &inbound_owned)))
                .await
                .ok()
                .flatten()
        } else {
            None
        };
        let mut r = Box::pin(self.respond_unmarked(ws, conn, inbound)).await?;
        if let Some(a) = &alert {
            r.label = format!("{} · {}", r.label, a.label());
        }
        let (mid, r_mark) = (inbound.message_id.clone(), r.clone());
        self.blocking(move |ch| {
            ch.store()
                .write(|tx| respond::mark_message_event(tx, &mid, &r_mark))
        })
        .await?;
        Ok(r)
    }

    async fn respond_unmarked(
        &self,
        ws: &str,
        conn: &str,
        inbound: &Inbound,
    ) -> ChannelResult<Response> {
        let label = match &inbound.next {
            Next::Handle | Next::Own => None,
            Next::Record(l) => Some(*l),
        };
        // a bot's notice on your own account: proposed as an item by its structure or your setting,
        // never by its words (crate::decide, G0); otherwise recorded
        if label == Some(LABEL_BOT)
            && let Some(r) = Box::pin(self.bot_notice(ws, conn, inbound)).await?
        {
            return Ok(r);
        }
        // only 不提醒 still listens, for your `/bot`
        if let Some(l) = label
            && l != LABEL_QUIET
        {
            return Ok(Response::skipped(l));
        }
        // 4. a trigger word on your own account: answered there, as you
        if let Some(r) = self.on_command(ws, conn, inbound).await? {
            return Ok(r);
        }
        let (ws_owned, conn_owned, inbound_owned) =
            (ws.to_string(), conn.to_string(), inbound.clone());
        let ResponseContext {
            mut plan,
            space,
            set,
            message: m,
            account_rules,
            mode,
            voice,
            voice_account,
        } = self
            .blocking(move |ch| ch.response_context(&ws_owned, &conn_owned, &inbound_owned))
            .await?;
        let mut facts = inbound.facts.clone().unwrap_or_default();
        // whether Steve replies for you here (your own account only): `off` leaves someone else's
        // message alone, before anything reads it; `record` below, after an item's thread
        let policy = if mode == Mode::Own {
            set.reply_as_you
        } else {
            spaces::ReplyAsYou::Draft
        };
        let yours = inbound.next == Next::Own || inbound.from_owner;
        if policy == spaces::ReplyAsYou::Off && !yours {
            return Ok(Response::skipped(label.unwrap_or(LABEL_REPLY_OFF)));
        }
        if let Some(r) = self.forward_item_thread(ws, inbound, &plan).await? {
            return Ok(r);
        }
        if let Some(l) = label {
            return Ok(Response::skipped(l));
        }
        if inbound.next == Next::Own {
            return Ok(Response::skipped(LABEL_OWN));
        }
        // your own words are never answered as you, whichever identity received them
        if inbound.from_owner && mode == Mode::Own {
            return Ok(Response::skipped(LABEL_OWN));
        }
        let (ws_owned, conn_owned, space_id, message_id, sender_party_id, original) = (
            ws.to_string(),
            conn.to_string(),
            space.id.clone(),
            inbound.message_id.clone(),
            inbound.sender_party_id.clone(),
            inbound.facts.clone().unwrap_or_default(),
        );
        let voice_differs = voice.as_deref().is_some_and(|v| v != conn);
        let voice_account_owned = voice_account.clone();
        let (starred, voice_mentioned, is_addressed) = self
            .blocking(move |ch| {
                ch.store().read(|r| -> ChannelResult<_> {
                    // a contact you starred: their message to you reaches you as a card even where nothing is
                    // drafted for you (`record`) or no rule would hand it to you (crate::decide)
                    let starred = mode == Mode::Own
                        && crate::decide::starred(r, &ws_owned, sender_party_id.as_deref())?;
                    if policy == spaces::ReplyAsYou::Record && !starred {
                        return Ok((starred, None, false));
                    }
                    let voice_mentioned = if voice_differs {
                        Some(mentions_account(r, &message_id, &voice_account_owned)?)
                    } else {
                        None
                    };
                    let is_addressed =
                        addressed(r, &ws_owned, &conn_owned, &space_id, &message_id, &original)?;
                    Ok((starred, voice_mentioned, is_addressed))
                })
            })
            .await?;
        if policy == spaces::ReplyAsYou::Record && !starred {
            return Ok(Response::skipped(LABEL_REPLY_RECORD));
        }
        // nobody speaks here: recorded only
        if voice.is_none() {
            return Ok(Response::skipped(crate::arbiter::LABEL_OBSERVE));
        }
        if let Some(mentioned) = voice_mentioned {
            // the conditions as the voice sees the message (another identity received it)
            facts.mentioned = mentioned;
        }

        // only messages addressed to the speaking identity are acted on; the rest are recorded, and neither the
        // space's flow nor any rule (nor an intent model) looks at them
        if !is_addressed {
            return Ok(Response::skipped(rules::LABEL_UNADDRESSED));
        }

        if policy == spaces::ReplyAsYou::Record {
            plan.act = rules::Act::Handoff;
            return self.execute(&plan).await;
        }

        self.route_inbound_rules(
            inbound,
            RuleRouting {
                plan,
                space,
                set,
                message: m,
                account_rules,
                mode,
                facts,
                starred,
            },
        )
        .await
    }
    fn response_context(
        &self,
        ws: &str,
        conn: &str,
        inbound: &Inbound,
    ) -> ChannelResult<ResponseContext> {
        let store = self.store();
        let (cs, space, set, m, voice, voice_account) = store.read(|r| -> ChannelResult<_> {
            let space =
                steve_store::channel_spaces::rows::get_in_workspace(r, ws, &inbound.space_id)?
                    .ok_or_else(|| ApiError::not_found("空间"))?;
            let voice = (!space.connection_id.is_empty()).then(|| space.connection_id.clone());
            let acting = voice.as_deref().unwrap_or(conn);
            let (account, mode) = crate::bindings::connection_account(r, ws, acting)?;
            let cs = spaces::channel_settings(r, ws, acting)?;
            let set = spaces::settings(r, &space.id)?;
            let m = stored(r, &inbound.message_id)?;
            Ok((
                cs.map(|s| (s.mode, s.rules)).unwrap_or((mode, json!([]))),
                space,
                set,
                m,
                voice,
                account,
            ))
        })?;
        let (mode, account_rules) = cs;
        let plan = Plan {
            ws: ws.into(),
            connection_id: voice.clone().unwrap_or_else(|| conn.to_string()),
            mode,
            space_id: space.id.clone(),
            space_name: store.read(|r| spaces::display_title(r, &space))?,
            message_id: inbound.message_id.clone(),
            external_id: m.external_id.clone(),
            thread_key: m.thread_key.clone(),
            // what Steve cannot read of it is said, never left out (`[图片：未读取内容]`)
            text: crate::media::with_unread_note(&m.text, &m.attachments),
            sender_account_id: inbound.sender_account_id.clone(),
            sender_party_id: inbound.sender_party_id.clone(),
            sender_name: m.sender_name.clone(),
            act: rules::Act::Record,
            rule: None,
            muted: set.muted,
            trigger: None,
            burst_message_ids: Vec::new(),
            proposal_prompt: None,
            proposal_draft: None,
        };

        Ok(ResponseContext {
            plan,
            space,
            set,
            message: m,
            account_rules,
            mode,
            voice,
            voice_account,
        })
    }

    async fn forward_item_thread(
        &self,
        ws: &str,
        inbound: &Inbound,
        plan: &Plan,
    ) -> ChannelResult<Option<Response>> {
        // a reply in the thread an item came from, by whoever raised it or you: straight to that item,
        // past the gate and the rules — the thread is that item's conversation (decided by the user on
        // 2026-11-09). Anyone else's reply, and a closed item's, take the usual way below.
        let Some(flow) = self.flow() else {
            return Ok(None);
        };
        let (ws_owned, mid, from_owner) = (
            ws.to_string(),
            inbound.message_id.clone(),
            inbound.from_owner,
        );
        let item = self
            .blocking(move |ch| {
                ch.store()
                    .read(|r| messages::thread_item(r, &ws_owned, &mid, from_owner))
            })
            .await?;
        if let Some(item) = item {
            /* someone else's words are quoted data for the agent, as when the item was made */
            let said = if inbound.from_owner {
                plan.text.clone()
            } else {
                steve_modules::outbound::quote_untrusted(&plan.text)
            };
            let text = format!(
                "（{} 在「{}」的话题里回复）{said}",
                plan.sender_name, plan.space_name
            );
            match flow.core.supplement(ws, &item, &text, "auto").await {
                Ok(()) => {
                    self.react_ack(&plan.message_id).await;
                    let mut r = Response::skipped(format!("话题回复，送到事项 {item}"));
                    r.by = respond::By::Thread { item: item.clone() };
                    r.item_id = Some(item);
                    return Ok(Some(r));
                }
                Err(e) => {
                    tracing::warn!(space = plan.space_id, item, "thread reply to its item: {e}")
                }
            }
        }
        Ok(None)
    }

    async fn route_inbound_rules(
        &self,
        inbound: &Inbound,
        routing: RuleRouting,
    ) -> ChannelResult<Response> {
        let RuleRouting {
            mut plan,
            space,
            set,
            message: m,
            account_rules,
            mode,
            facts,
            starred,
        } = routing;
        // 5. the space's flow
        if let Some(flow_id) = set.flow_id.clone() {
            let (ws_owned, flow_id_check) = (plan.ws.clone(), flow_id.clone());
            let is_live = self
                .blocking(move |ch| {
                    Ok(ch
                        .store()
                        .read(|c| live_flow(c, &ws_owned, &flow_id_check))?)
                })
                .await?;
            if is_live {
                let mut r = Response::skipped("由流程处理");
                r.by = respond::By::Flow { flow_id };
                return Ok(r);
            }
        }

        // 6. the rules: the space's, else the voice's account's
        let rules = rules::load(set.rules.as_ref().unwrap_or(&account_rules), mode);
        let context: Vec<ContextLine> = if rules::needs_intent_judge(&rules, &facts) {
            let (space_id, mid) = (space.id.clone(), inbound.message_id.clone());
            self.blocking(move |ch| {
                Ok(ch
                    .store()
                    .read(|r| messages::context_before(r, &space_id, &mid, rules::INTENT_CONTEXT))?
                    .into_iter()
                    .map(|(who, text)| ContextLine { who, text })
                    .collect())
            })
            .await?
        } else {
            Vec::new()
        };
        let judge = GatewayJudge {
            gateway: self.modules().gateway.as_ref(),
            message: &m.text,
            sender: if m.sender_name.is_empty() {
                "某人"
            } else {
                &m.sender_name
            },
            space: &plan.space_name,
            context: &context,
            cache: Some(self.intent_cache()),
        };
        let verdict = rules::evaluate(&rules, &facts, set.muted, &judge).await;
        plan.act = verdict.act;
        plan.rule = verdict.rule;
        if starred && plan.act == rules::Act::Record && !verdict.muted {
            plan.act = rules::Act::Handoff;
        }

        // 7. carry it out (never sends: C6 does, after approval)
        let mut r = self.execute(&plan).await?;
        r.muted = verdict.muted;
        tracing::debug!(space = space.id, act = r.act.code(), rule = ?r.rule, "channel rules");
        Ok(r)
    }
}

fn build_bot_notice_prompt(
    plan: &Plan,
    kind: &crate::decide::BotNoticeKind,
    setting: steve_types::BotNotices,
    url: Option<String>,
    summary: String,
    now: i64,
) -> steve_types::BotNoticeProposalPrompt {
    steve_types::BotNoticeProposalPrompt {
        space_id: plan.space_id.clone(),
        space_name: plan.space_name.clone(),
        sender_id: kind.sender_id.clone(),
        sender_name: plan.sender_name.clone(),
        kind_key: kind.key.clone(),
        link_host: kind.link_host.clone(),
        template: kind.template.clone(),
        bot_notices: setting,
        total_count: 1,
        first_at: now,
        last_at: now,
        recent: vec![steve_types::BotNoticeSample {
            message_id: plan.message_id.clone(),
            summary,
            url,
            at: now,
        }],
    }
}

const BOT_NOTICE_DECIDE_MAX_ATTEMPTS: usize = 3;

impl Channels {
    async fn propose_bot_notice_item(
        &self,
        mut plan: Plan,
        incoming: steve_types::BotNoticeProposalPrompt,
    ) -> ChannelResult<Option<Response>> {
        let mut prompt_enum = steve_types::DecisionPrompt::BotNoticeProposal(Box::new(incoming));
        steve_modules::outbound::strip_decision_prompt_fences(&mut prompt_enum);
        let draft = prompt_enum
            .bot_notice_proposal()
            .map(steve_types::BotNoticeProposalPrompt::render_draft)
            .unwrap_or_default();
        plan.act = rules::Act::CreateItem(rules::ItemMode::Propose);
        plan.proposal_prompt = Some(Box::new(prompt_enum));
        plan.proposal_draft = Some(draft);
        let mut r = self.execute(&plan).await?;
        if r.item_id.is_some() {
            r.label = crate::decide::LABEL_BOT_ITEM.into();
        }
        Ok(Some(r))
    }

    /// G0 for a bot's message received on your own account ([`crate::decide::bot_notice`]): a notice
    /// proposed as an item (no receipt is said as you), folded onto a matching open proposal card
    /// within the folding window, recorded with a summary notice if rate-limited, or seen already.
    /// `None`: just recorded, as any bot's message.
    async fn bot_notice(
        &self,
        ws: &str,
        conn: &str,
        inbound: &Inbound,
    ) -> ChannelResult<Option<Response>> {
        let now = self.now();
        let found = self
            .read_bot_notice_plan(ws, conn, &inbound.space_id, &inbound.message_id, now)
            .await?;
        self.execute_bot_notice_plan(ws, conn, &inbound.space_id, &inbound.message_id, now, found)
            .await
    }

    async fn read_bot_notice_plan(
        &self,
        ws: &str,
        conn: &str,
        space_id: &str,
        message_id: &str,
        now: i64,
    ) -> ChannelResult<Option<(crate::decide::BotNotice, Option<Plan>, String)>> {
        let (ws_owned, conn_owned, space_id, mid) = (
            ws.to_string(),
            conn.to_string(),
            space_id.to_string(),
            message_id.to_string(),
        );
        self.blocking(move |ch| {
            ch.store().read(|r| -> ChannelResult<_> {
                let (_, mode) = crate::bindings::connection_account(r, &ws_owned, &conn_owned)?;
                if mode != Mode::Own {
                    return Ok(None);
                }
                let space = steve_store::channel_spaces::rows::get(r, &space_id)?
                    .ok_or_else(|| ApiError::not_found("空间"))?;
                if spaces::reply_as_you(r, &space.id)? == spaces::ReplyAsYou::Off {
                    return Ok(None);
                }
                let notice = crate::decide::bot_notice(r, &space, &mid, now)?;
                let plan = if matches!(
                    notice,
                    crate::decide::BotNotice::Item { .. } | crate::decide::BotNotice::Fold { .. }
                ) {
                    Some(crate::flow_actions::plan_in(r, &ws_owned, &mid)?)
                } else {
                    None
                };
                let space_title = spaces::display_title(r, &space)?;
                Ok(Some((notice, plan, space_title)))
            })
        })
        .await
    }

    async fn execute_bot_notice_plan(
        &self,
        ws: &str,
        conn: &str,
        space_id: &str,
        message_id: &str,
        now: i64,
        mut initial: Option<(crate::decide::BotNotice, Option<Plan>, String)>,
    ) -> ChannelResult<Option<Response>> {
        for attempt in 0..BOT_NOTICE_DECIDE_MAX_ATTEMPTS {
            let found = if attempt == 0 {
                initial.take()
            } else {
                self.read_bot_notice_plan(ws, conn, space_id, message_id, now)
                    .await?
            };
            match found {
                None | Some((crate::decide::BotNotice::Record, _, _)) => return Ok(None),
                Some((crate::decide::BotNotice::Seen, _, _)) => {
                    metrics::counter!("steve_bot_notice_total", "outcome" => "seen").increment(1);
                    return Ok(Some(Response::skipped(crate::decide::LABEL_BOT_SEEN)));
                }
                Some((
                    crate::decide::BotNotice::RateLimited {
                        kind,
                        url,
                        summary,
                        limit,
                        ..
                    },
                    _,
                    space_title,
                )) => {
                    let (ws_owned, space_id_owned) = (ws.to_string(), space_id.to_string());
                    let clean_space = steve_modules::outbound::strip_untrusted_fences(&space_title);
                    let clean_summary = steve_modules::outbound::strip_untrusted_fences(&summary);
                    let safe_url = url.filter(|u| crate::decide::is_http_url(u));
                    let clean_kind_key = steve_modules::outbound::strip_untrusted_fences(&kind.key);
                    self.blocking(move |ch| {
                        ch.store().write(|w| -> ChannelResult<()> {
                            let bucket = now.div_euclid(crate::decide::BOT_NOTICE_RATE_WINDOW_MS);
                            let causal_key =
                                format!("bot_notice_rate_limit:{space_id_owned}:{bucket}");
                            let prior_suppressed =
                                steve_store::thread::open_notice_params_by_causal_key(
                                    w,
                                    &ws_owned,
                                    &causal_key,
                                )?
                                .and_then(|p| p.get("suppressed").and_then(Value::as_u64))
                                .unwrap_or(0);
                            let suppressed = prior_suppressed.saturating_add(1);
                            let params = json!({
                                "space_id": space_id_owned,
                                "space": clean_space,
                                "suppressed": suppressed,
                                "limit": limit,
                                "latest": clean_summary,
                                "latest_url": safe_url,
                                "kind_key": clean_kind_key,
                            });
                            let fallback = format!(
                                "「{clean_space}」最近 1 小时已达待决定上限（{limit} 条），另有 {suppressed} 条机器人通知只记录未提单。最新：{clean_summary}"
                            );
                            steve_store::thread::post_notice_with_causal_key(
                                w,
                                &ws_owned,
                                "channel",
                                "info",
                                &fallback,
                                Some("hub.notice.bot_notice_rate_limited"),
                                Some(&params),
                                None,
                                Some(&causal_key),
                                false,
                                now,
                            )?;
                            Ok(())
                        })
                    })
                    .await?;
                    metrics::counter!("steve_bot_notice_total", "outcome" => "rate_limited")
                        .increment(1);
                    return Ok(Some(Response::skipped(
                        crate::decide::LABEL_BOT_RATE_LIMITED,
                    )));
                }
                Some((
                    crate::decide::BotNotice::Fold {
                        kind,
                        setting,
                        url,
                        summary,
                        decision_id,
                        item_id,
                        ..
                    },
                    Some(plan),
                    _,
                )) => {
                    let incoming =
                        build_bot_notice_prompt(&plan, &kind, setting, url, summary, now);
                    let plan_for_tx = plan.clone();
                    let (decision_id_tx, item_id_tx, kind_key_tx, incoming_tx) = (
                        decision_id.clone(),
                        item_id.clone(),
                        kind.key.clone(),
                        incoming.clone(),
                    );
                    let folded = self
                        .blocking(move |ch| {
                            ch.store().write(|w| -> ChannelResult<bool> {
                                if spaces::reply_as_you(w, &plan_for_tx.space_id)?
                                    == spaces::ReplyAsYou::Off
                                {
                                    return Ok(false);
                                }
                                let cur_setting =
                                    steve_store::channel_spaces::preferences::bot_notices(
                                        w,
                                        &plan_for_tx.space_id,
                                    )?
                                    .as_deref()
                                    .and_then(steve_types::BotNotices::parse)
                                    .unwrap_or_default();
                                if cur_setting == steve_types::BotNotices::Record {
                                    return Ok(false);
                                }
                                let Some(decision) =
                                    steve_store::decision_repo::get(w, &decision_id_tx)?
                                else {
                                    return Ok(false);
                                };
                                let fold_since =
                                    now.saturating_sub(steve_types::BOT_NOTICE_FOLD_WINDOW_MS);
                                if decision.status != steve_types::DecisionStatus::Open
                                    || decision.item_id.as_deref() != Some(item_id_tx.as_str())
                                {
                                    return Ok(false);
                                }
                                let Some(prev) = decision
                                    .question_template
                                    .as_ref()
                                    .and_then(steve_types::DecisionPrompt::bot_notice_proposal)
                                    .filter(|p| {
                                        p.space_id == plan_for_tx.space_id
                                            && p.kind_key == kind_key_tx
                                            && p.first_at >= fold_since
                                    })
                                else {
                                    return Ok(false);
                                };
                                let merged = prev.merge_incoming(
                                    &incoming_tx,
                                    steve_types::BOT_NOTICE_RECENT_MAX,
                                );
                                let mut prompt_enum =
                                    steve_types::DecisionPrompt::BotNoticeProposal(Box::new(
                                        merged,
                                    ));
                                steve_modules::outbound::strip_decision_prompt_fences(
                                    &mut prompt_enum,
                                );
                                let Some(clean_merged) = prompt_enum.bot_notice_proposal() else {
                                    return Ok(false);
                                };
                                let merged_draft = clean_merged.render_draft();
                                let options = clean_merged.decision_options();
                                if !steve_store::DecisionRows(w).update_template_and_draft(
                                    &decision_id_tx,
                                    &prompt_enum,
                                    &merged_draft,
                                    &options,
                                )? {
                                    return Ok(false);
                                }
                                steve_store::item_repo::append_goal_in(
                                    w,
                                    &plan_for_tx.ws,
                                    &item_id_tx,
                                    &merged_draft,
                                    now,
                                )?;
                                crate::conversations::link_channel_item(
                                    w,
                                    &plan_for_tx.ws,
                                    &plan_for_tx,
                                    &item_id_tx,
                                )?;
                                Ok(true)
                            })
                        })
                        .await?;
                    if folded {
                        metrics::counter!("steve_bot_notice_total", "outcome" => "folded")
                            .increment(1);
                        return Ok(Some(Response {
                            by: respond::By::Rules,
                            act: rules::Act::CreateItem(rules::ItemMode::Propose),
                            rule: None,
                            muted: false,
                            label: crate::decide::LABEL_BOT_FOLDED.into(),
                            decision_id: Some(decision_id),
                            out_message_id: None,
                            item_id: Some(item_id),
                            composer_skip: None,
                        }));
                    }
                    // Concurrent state changed (`set_record`, Settings -> `record`, card settled,
                    // or reply_as_you -> Off); re-evaluate from `read_bot_notice_plan`.
                    continue;
                }
                Some((
                    crate::decide::BotNotice::Item {
                        kind,
                        setting,
                        url,
                        summary,
                        ..
                    },
                    Some(plan),
                    _,
                )) => {
                    let incoming =
                        build_bot_notice_prompt(&plan, &kind, setting, url, summary, now);
                    return Box::pin(self.propose_bot_notice_item(plan, incoming)).await;
                }
                Some((
                    crate::decide::BotNotice::Item { .. } | crate::decide::BotNotice::Fold { .. },
                    None,
                    _,
                )) => return Ok(None),
            }
        }
        tracing::warn!(
            space = space_id,
            message = message_id,
            attempts = BOT_NOTICE_DECIDE_MAX_ATTEMPTS,
            "bot_notice fold raced repeatedly across retries; failing closed without proposing"
        );
        Ok(None)
    }
}

/// The kind of chat a message came from: its own chat type (Feishu's chat_type on every event) wins over
/// what its space was stored as, then `fallback`.
fn chat_kind(msg: &InboundMessage, stored: &str, fallback: SpaceKind) -> SpaceKind {
    msg.space_kind
        .or_else(|| SpaceKind::parse(stored))
        .unwrap_or(fallback)
}

/// Is the message addressed to the identity that speaks in its space (the voice; the receiving connection
/// `conn` when there is none): a private chat, or an @ of that identity's account. One answer for the event
/// (which flows may run) and for the rules ([`rules::Gate`]).
fn addressed(
    r: &mut impl steve_store::Read,
    ws: &str,
    conn: &str,
    space: &str,
    message: &str,
    f: &Facts,
) -> ChannelResult<bool> {
    if f.dm {
        return Ok(true);
    }
    let voice = steve_store::channel_spaces::rows::get_in_workspace(r, ws, space)?
        .map(|s| s.connection_id)
        .filter(|id| !id.is_empty());
    match voice {
        Some(v) if v != conn => {
            let (account, _) = crate::bindings::connection_account(r, ws, &v)?;
            mentions_account(r, message, &account)
        }
        _ => Ok(rules::Gate::default().admits(f)),
    }
}

/// Does inbound message `id` @-mention `account`?
fn mentions_account(r: &mut impl Read, id: &str, account: &str) -> ChannelResult<bool> {
    let mentions =
        ingress::mentioned_accounts(r, id)?.ok_or_else(|| ApiError::not_found("消息"))?;
    Ok(mentions.iter().any(|id| id == account))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use serde_json::json;
    use steve_flow::testkit::FakeCore;
    use steve_flow::{FlowSetup, LinearExecutor};
    use steve_modules::accounts::connections::{self, Connections, ConnectionsConfig};
    use steve_modules::testkit::{ME, TestEnv, WS, caller};
    use steve_modules::vault::Vault;
    use steve_modules::vault::keystore::FileKeyStore;
    use steve_store::DecisionRows;
    use steve_store::channel_spaces::preferences::{self, Preference};
    use steve_store::decision_repo::{self, DecisionChange};
    use steve_store::testkit::channels::seed::people::{Bot, bots};

    use crate::channel::{InboundMessage, SpaceKind};
    use crate::decide::{
        BOT_NOTICE_MAX_PROPOSALS_PER_WINDOW, LABEL_BOT_ITEM, LABEL_BOT_RATE_LIMITED,
    };
    use crate::fake::channel::FakeChannel;
    use crate::outbound::{OutLink, Outbox};
    use crate::respond::SUBJECT_MESSAGE;
    use crate::{Channels, Replies};

    struct BotRaceHarness {
        env: TestEnv,
        _keys: tempfile::TempDir,
        ch: Channels,
        core: Arc<FakeCore>,
        conn: String,
    }

    impl BotRaceHarness {
        fn new() -> Self {
            let core = Arc::new(FakeCore::default());
            let flow_setup = FlowSetup::new(core.clone());
            let link = OutLink::new();
            let reg_link = link.clone();
            let env = TestEnv::new(|r| {
                flow_setup.register(r);
                connections::register(r);
                r.decision(SUBJECT_MESSAGE, reg_link.handler());
            });
            link.bind_clock(env.clock.clone());
            *core.store.lock().unwrap() = Some(env.store().clone());
            bots(env.store(), &[Bot::default()]).unwrap();
            let keys = tempfile::tempdir().unwrap();
            let vault = Vault::new(
                env.store().clone(),
                Arc::new(FileKeyStore::open(keys.path()).unwrap()),
            );
            let fake = Arc::new(FakeChannel::new());
            let conns = Connections::builder(
                env.modules.clone(),
                vault,
                ConnectionsConfig::new(Vec::new(), true, |_| None),
            )
            .provider(fake.clone())
            .build();
            let outbox = Arc::new(Outbox::new(link));
            let replies = Arc::new(Replies::new().outbound(outbox));
            let flow = flow_setup
                .connections(conns.clone())
                .build(env.modules.clone(), Arc::new(LinearExecutor));
            let ch = Channels::builder(env.modules.clone(), conns, Arc::new(flow.clone()))
                .adapter(fake.clone())
                .responder(replies)
                .flow(flow)
                .build();
            let (conn, _) =
                FakeChannel::seed_connection(env.store(), &caller(WS, ME), Some("upx")).unwrap();
            fake.space(
                "D_ALERT",
                "",
                SpaceKind::Dm,
                false,
                &[("ualert", "告警机器人")],
            );
            Self {
                env,
                _keys: keys,
                ch,
                core,
                conn,
            }
        }

        fn bot_card(&self, id: &str, text: &str, url: &str) -> InboundMessage {
            let mut m = FakeChannel::message("D_ALERT", id, "ualert", text);
            m.created = self.ch.now();
            m.sender.is_bot = true;
            m.attachments = vec![json!({
                "type": "card",
                "format": "schema",
                "template": "blue",
                "blocks": [
                    {"t": "md", "text": text},
                    {"t": "buttons", "items": [{"text": "去处理", "callback": false, "url": url}]}
                ]
            })];
            m
        }
    }

    fn open_item_decision_id(h: &BotRaceHarness) -> String {
        h.env
            .store()
            .read(|r| decision_repo::recent_templated_proposals(r, WS, "item", 0))
            .unwrap()
            .into_iter()
            .find(|d| d.status == steve_types::DecisionStatus::Open)
            .expect("open bot_notice decision")
            .id
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn bot_notice_fold_race_re_evaluates_record_without_extra_item() {
        // Case A: concurrent `set_record` settles card & switches pref to `record` after initial
        // `read` chose `Fold`. Stale `Fold` write tx returns `false`, and retry must re-evaluate to
        // `Record` (`Ok(None)`) without creating a duplicate item.
        let h_rec = BotRaceHarness::new();
        let first = h_rec
            .ch
            .on_message(
                WS,
                &h_rec.conn,
                h_rec.bot_card("m1", "Alert 1", "https://h1.example.com/a/1"),
            )
            .await
            .unwrap()
            .response
            .unwrap();
        assert_eq!(first.label, LABEL_BOT_ITEM);
        let d1_id = first
            .decision_id
            .clone()
            .unwrap_or_else(|| open_item_decision_id(&h_rec));
        assert_eq!(h_rec.core.created().len(), 1);

        h_rec.env.clock.advance(10_000);
        let second_in = h_rec
            .ch
            .on_inbound(
                WS,
                &h_rec.conn,
                h_rec.bot_card("m2", "Alert 2", "https://h1.example.com/a/2"),
            )
            .await
            .unwrap();
        let now_rec = h_rec.ch.now();
        let initial_rec = h_rec
            .ch
            .read_bot_notice_plan(
                WS,
                &h_rec.conn,
                &second_in.space_id,
                &second_in.message_id,
                now_rec,
            )
            .await
            .unwrap();
        assert!(matches!(
            initial_rec.as_ref().map(|(n, _, _)| n),
            Some(crate::decide::BotNotice::Fold { .. })
        ));

        // Simulate concurrent `set_record` finishing before the Fold write tx commits.
        h_rec
            .env
            .store()
            .write(|w| {
                preferences::set(
                    w,
                    WS,
                    &second_in.space_id,
                    Preference::BotNotices("record"),
                    now_rec,
                )?;
                DecisionRows(w).settle(
                    &d1_id,
                    &json!({"choice": "set_record"}),
                    DecisionChange::Resolve,
                    None,
                )?;
                Ok::<_, steve_store::StoreError>(())
            })
            .unwrap();

        let raced_rec = h_rec
            .ch
            .execute_bot_notice_plan(
                WS,
                &h_rec.conn,
                &second_in.space_id,
                &second_in.message_id,
                now_rec,
                initial_rec,
            )
            .await
            .unwrap();
        assert!(
            raced_rec.is_none(),
            "concurrent set_record race must fall back to Record (Ok(None)), got {raced_rec:?}"
        );
        assert_eq!(
            h_rec.core.created().len(),
            1,
            "concurrent set_record race must not create an extra item"
        );

        // Even if Settings concurrently flips `bot_notices = "record"` while the open card has NOT
        // been settled yet, the in-tx preference check rejects folding and retry resolves `Record`.
        let h_pref = BotRaceHarness::new();
        let p1 = h_pref
            .ch
            .on_message(
                WS,
                &h_pref.conn,
                h_pref.bot_card("p1", "Pref alert 1", "https://h2.example.com/a/1"),
            )
            .await
            .unwrap()
            .response
            .unwrap();
        let p1_dec = p1
            .decision_id
            .clone()
            .unwrap_or_else(|| open_item_decision_id(&h_pref));
        h_pref.env.clock.advance(10_000);
        let p2_in = h_pref
            .ch
            .on_inbound(
                WS,
                &h_pref.conn,
                h_pref.bot_card("p2", "Pref alert 2", "https://h2.example.com/a/2"),
            )
            .await
            .unwrap();
        let p_now = h_pref.ch.now();
        let p_initial = h_pref
            .ch
            .read_bot_notice_plan(WS, &h_pref.conn, &p2_in.space_id, &p2_in.message_id, p_now)
            .await
            .unwrap();
        h_pref
            .env
            .store()
            .write(|w| {
                preferences::set(
                    w,
                    WS,
                    &p2_in.space_id,
                    Preference::BotNotices("record"),
                    p_now,
                )
            })
            .unwrap();
        let pref_res = h_pref
            .ch
            .execute_bot_notice_plan(
                WS,
                &h_pref.conn,
                &p2_in.space_id,
                &p2_in.message_id,
                p_now,
                p_initial,
            )
            .await
            .unwrap();
        assert!(pref_res.is_none());
        let still_open = h_pref
            .env
            .store()
            .read(|r| decision_repo::get(r, &p1_dec))
            .unwrap()
            .unwrap();
        assert_eq!(
            still_open
                .question_template
                .as_ref()
                .and_then(steve_types::DecisionPrompt::bot_notice_proposal)
                .unwrap()
                .total_count,
            1,
            "Settings flip to `record` must block folding onto the open card too"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn bot_notice_fold_race_re_evaluates_rate_limit_without_extra_item() {
        // Case B: concurrent card closure + hourly limit saturation after initial `read` chose `Fold`.
        // Re-evaluation must hit `RateLimited` rather than calling `propose_bot_notice_item`.
        let h_lim = BotRaceHarness::new();
        let k1 = h_lim
            .ch
            .on_message(
                WS,
                &h_lim.conn,
                h_lim.bot_card("k1", "K1 #1", "https://k1.example.com/a/1"),
            )
            .await
            .unwrap()
            .response
            .unwrap();
        assert_eq!(k1.label, LABEL_BOT_ITEM);
        let d_k1 = k1
            .decision_id
            .clone()
            .unwrap_or_else(|| open_item_decision_id(&h_lim));

        h_lim.env.clock.advance(10_000);
        let k1_follow = h_lim
            .ch
            .on_inbound(
                WS,
                &h_lim.conn,
                h_lim.bot_card("k1_f", "K1 #2", "https://k1.example.com/a/2"),
            )
            .await
            .unwrap();
        let initial_lim = h_lim
            .ch
            .read_bot_notice_plan(
                WS,
                &h_lim.conn,
                &k1_follow.space_id,
                &k1_follow.message_id,
                h_lim.ch.now(),
            )
            .await
            .unwrap();
        assert!(matches!(
            initial_lim.as_ref().map(|(n, _, _)| n),
            Some(crate::decide::BotNotice::Fold { .. })
        ));

        // Close d_k1 and fill the remaining 4 slots of the 5/h window before k1_f's Fold write tx runs.
        h_lim
            .env
            .store()
            .write(|w| {
                DecisionRows(w).settle(
                    &d_k1,
                    &json!({"choice": "no"}),
                    DecisionChange::Resolve,
                    None,
                )
            })
            .unwrap();
        for idx in 2..=BOT_NOTICE_MAX_PROPOSALS_PER_WINDOW {
            h_lim.env.clock.advance(10_000);
            let r = h_lim
                .ch
                .on_message(
                    WS,
                    &h_lim.conn,
                    h_lim.bot_card(
                        &format!("k{idx}"),
                        &format!("K{idx}"),
                        &format!("https://k{idx}.example.com/a/1"),
                    ),
                )
                .await
                .unwrap()
                .response
                .unwrap();
            assert_eq!(r.label, LABEL_BOT_ITEM);
        }
        assert_eq!(
            h_lim.core.created().len(),
            BOT_NOTICE_MAX_PROPOSALS_PER_WINDOW
        );

        let raced_lim = h_lim
            .ch
            .execute_bot_notice_plan(
                WS,
                &h_lim.conn,
                &k1_follow.space_id,
                &k1_follow.message_id,
                h_lim.ch.now(),
                initial_lim,
            )
            .await
            .unwrap()
            .expect("rate-limited skipped response");
        assert_eq!(raced_lim.label, LABEL_BOT_RATE_LIMITED);
        assert!(raced_lim.item_id.is_none());
        assert_eq!(
            h_lim.core.created().len(),
            BOT_NOTICE_MAX_PROPOSALS_PER_WINDOW,
            "rate-limited Fold race must not bypass hourly cap by creating item #6"
        );
    }

    /// Regression guard keeping inbound and backward-paging futures compact enough for
    /// unoptimized debug builds executing on Tokio's 2 MiB multi-thread worker stacks (#1092).
    #[test]
    fn bot_notice_and_inbound_futures_stay_size_bounded() {
        // Boxing `Plan.proposal_prompt` reduced `Plan` from 688 B to 368 B.
        const MAX_PLAN_BYTES: usize = 512;
        // `Channels::respond` pins `respond_unmarked` (14,720 B pre-fix).
        const MAX_RESPOND_FUTURE_BYTES: usize = 2 * 1024;
        // Unmarked inner path still holds normal flow planning, capped below 14,584 B pre-fix.
        const MAX_RESPOND_UNMARKED_FUTURE_BYTES: usize = 12 * 1024;
        // `bot_notice` pins `propose_bot_notice_item` (12,712 B pre-fix).
        const MAX_BOT_NOTICE_FUTURE_BYTES: usize = 6 * 1024;
        // Boxing `Plan.proposal_prompt` shaved ~640 B off `propose_bot_notice_item` (8,672 B pre-fix).
        const MAX_PROPOSE_ITEM_FUTURE_BYTES: usize = 8 * 1024 + 256;
        // `older_history_fetch` pins `handle_envelope_with_timeout` (26,248 B pre-fix -> 2,592 B).
        const MAX_OLDER_HISTORY_FUTURE_BYTES: usize = 4 * 1024;

        let h = BotRaceHarness::new();
        let inbound = crate::inbound::Inbound {
            message_id: "cm_1".into(),
            space_id: "spc_1".into(),
            duplicate: false,
            blocked: false,
            space_created: false,
            decision_id: None,
            sender_account_id: None,
            sender_party_id: None,
            sender_is_ours: false,
            type_key: "im.dm".into(),
            event: None,
            next: crate::inbound::Next::Record(super::LABEL_BOT),
            facts: None,
            history: None,
            from_owner: false,
            response: None,
        };
        let plan = crate::respond::Plan {
            ws: WS.into(),
            connection_id: h.conn.clone(),
            mode: crate::spaces::Mode::Bot,
            space_id: "spc_1".into(),
            space_name: "Alert Bot".into(),
            message_id: "cm_1".into(),
            external_id: "ext_1".into(),
            thread_key: None,
            text: "alert".into(),
            sender_account_id: None,
            sender_party_id: None,
            sender_name: "Bot".into(),
            act: crate::rules::Act::Record,
            rule: None,
            muted: false,
            trigger: None,
            burst_message_ids: Vec::new(),
            proposal_prompt: None,
            proposal_draft: None,
        };
        let prompt = steve_types::BotNoticeProposalPrompt {
            space_id: "spc_1".into(),
            space_name: "Alert Bot".into(),
            sender_id: "u_bot".into(),
            sender_name: "Bot".into(),
            kind_key: "alert".into(),
            link_host: None,
            template: None,
            bot_notices: steve_types::BotNotices::Auto,
            total_count: 1,
            first_at: 0,
            last_at: 0,
            recent: Vec::new(),
        };
        let viewer = steve_store::base::Viewer::bare(WS, ME);
        let cursor = crate::history_paging::RemoteBeforeCursor {
            before_ms: 1,
            page_token: None,
        };

        let plan_bytes = std::mem::size_of::<crate::respond::Plan>();
        let prompt_bytes = std::mem::size_of::<steve_types::DecisionPrompt>();
        let respond_bytes = {
            let fut = h.ch.respond(WS, &h.conn, &inbound);
            std::mem::size_of_val(&fut)
        };
        let respond_unmarked_bytes = {
            let fut = h.ch.respond_unmarked(WS, &h.conn, &inbound);
            std::mem::size_of_val(&fut)
        };
        let bot_notice_bytes = {
            let fut = h.ch.bot_notice(WS, &h.conn, &inbound);
            std::mem::size_of_val(&fut)
        };
        let propose_item_bytes = {
            let fut = h.ch.propose_bot_notice_item(plan, prompt);
            std::mem::size_of_val(&fut)
        };
        let older_history_bytes = {
            let fut =
                crate::history_paging::older_history_fetch(&h.ch, &viewer, "spc_1", cursor, 50);
            std::mem::size_of_val(&fut)
        };

        eprintln!(
            "FUTURE_SIZES plan={} prompt={} respond={} respond_unmarked={} bot_notice={} propose_item={} older_history={}",
            plan_bytes,
            prompt_bytes,
            respond_bytes,
            respond_unmarked_bytes,
            bot_notice_bytes,
            propose_item_bytes,
            older_history_bytes,
        );

        assert!(
            plan_bytes <= MAX_PLAN_BYTES,
            "Plan={plan_bytes} > {MAX_PLAN_BYTES}"
        );
        assert!(
            respond_bytes <= MAX_RESPOND_FUTURE_BYTES,
            "respond={respond_bytes} > {MAX_RESPOND_FUTURE_BYTES}"
        );
        assert!(
            respond_unmarked_bytes <= MAX_RESPOND_UNMARKED_FUTURE_BYTES,
            "respond_unmarked={respond_unmarked_bytes} > {MAX_RESPOND_UNMARKED_FUTURE_BYTES}"
        );
        assert!(
            bot_notice_bytes <= MAX_BOT_NOTICE_FUTURE_BYTES,
            "bot_notice={bot_notice_bytes} > {MAX_BOT_NOTICE_FUTURE_BYTES}"
        );
        assert!(
            propose_item_bytes <= MAX_PROPOSE_ITEM_FUTURE_BYTES,
            "propose_item={propose_item_bytes} > {MAX_PROPOSE_ITEM_FUTURE_BYTES}"
        );
        assert!(
            older_history_bytes <= MAX_OLDER_HISTORY_FUTURE_BYTES,
            "older_history={older_history_bytes} > {MAX_OLDER_HISTORY_FUTURE_BYTES}"
        );
    }
}
