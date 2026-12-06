//! Spaces (groups, DMs, topic groups) and their settings, and the
//! per-connection channel settings the inbound pipeline needs (`mode`, default rules).
//!
//! Visibility: a space of a personal connection (an account of someone's “我”, a `mode=self`
//! connection) is seen only by that user; every other space by the whole workspace.

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use steve_modules::ApiError;
use steve_store::W;
use steve_store::base::Viewer;
use steve_store::channel_spaces::{
    account_settings::{self, SettingsPatch},
    preferences::{self as prefs, Preference},
    registration::{self, MAX_IDENTITIES},
};

use crate::ChannelResult;
use crate::channel::SpaceKind;

/// `subject_type` of space rule-suggestion decisions (`space_decisions`).
pub const SUBJECT_SPACE: &str = "space";
/// Newly discovered bot groups default to silent record (`muted = true`) instead of pushing a
/// 4-choice ask card into Inbox (#213). Users can change the rule with one click on the space page.
pub const NEW_GROUP_DEFAULT_MUTED: bool = true;

/// Whether a newly discovered space defaults to silent record (`muted = true`).
pub fn default_new_space_muted(mode: Mode, kind: SpaceKind) -> bool {
    NEW_GROUP_DEFAULT_MUTED && mode == Mode::Bot && kind.is_group()
}

/// Your attention to a space (migration 019 `space_prefs.attention`): whether
/// its messages may disturb you. Independent of Steve's role there (静默 = `muted` = role 只记录).
/// Ordered from closest to farthest.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Attention {
    /// 实时: as the role and rules say.
    Realtime,
    /// 不提醒: recorded and searchable, but no 待处理, drafts, items, notifications or prompts.
    /// Your `/bot` still works here.
    Quiet,
    /// 屏蔽: not processed; new messages are not stored (the space keeps its row and settings),
    /// the list hides it unless you ask for blocked spaces. Wins over `/bot`.
    Blocked,
}

impl Attention {
    pub const ALL: [Attention; 3] = [Self::Realtime, Self::Quiet, Self::Blocked];

    pub fn code(self) -> &'static str {
        match self {
            Self::Realtime => "realtime",
            Self::Quiet => "quiet",
            Self::Blocked => "blocked",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|a| a.code() == s)
    }

    /// The level as the page names it.
    pub fn label(self) -> &'static str {
        match self {
            Self::Realtime => "实时",
            Self::Quiet => "不提醒",
            Self::Blocked => "屏蔽",
        }
    }
}

/// Whether Steve replies for you in a space where your own account speaks (migration 096
/// `space_prefs.reply_as_you`). Checked in code before any model reads the message
/// ([`crate::inbound`]); it changes nothing where a bot speaks. Precedence: 屏蔽 > your `/bot` >
/// 不提醒 > this > 只记录 (`muted`) > the rules. A starred contact's message to you is still told to
/// you under `record` (not under `off`, 不提醒 or 屏蔽; [`crate::starred`]).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ReplyAsYou {
    /// 起草: the rules decide; what is said as you waits for your approval (as before 096).
    #[default]
    Draft,
    /// 只记录: nothing is drafted, asked or answered for you here, and no rule or flow runs on someone
    /// else's message; a reply in an item's thread still reaches that item (and its agent reads it).
    /// Drafts and cards still open here close when it is set; what is left only goes out if you
    /// approved it yourself.
    Record,
    /// 不处理: Steve leaves the space alone on your account. Messages are stored (history, and
    /// whether you are there, still see them); no rule, flow, item or card acts on them. Your `/bot`
    /// still works. Open drafts and cards close as for `Record`.
    Off,
}

impl ReplyAsYou {
    pub const ALL: [ReplyAsYou; 3] = [Self::Draft, Self::Record, Self::Off];

    pub fn code(self) -> &'static str {
        match self {
            Self::Draft => "draft",
            Self::Record => "record",
            Self::Off => "off",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|a| a.code() == s)
    }

    /// The level as the page names it.
    pub fn label(self) -> &'static str {
        match self {
            Self::Draft => "替你起草",
            Self::Record => "只记录",
            Self::Off => "不处理",
        }
    }
}

/// Writes whether Steve replies for you in a space (no revision: the callers write theirs).
pub fn write_reply_as_you(
    w: &mut W<'_>,
    ws: &str,
    space: &str,
    v: ReplyAsYou,
    now: i64,
) -> ChannelResult<()> {
    Ok(prefs::set(
        w,
        ws,
        space,
        Preference::ReplyAsYou(v.code()),
        now,
    )?)
}

/// Whether Steve replies for you in a space (`draft` when nothing was set). Other modules read it
/// only here.
pub fn reply_as_you(r: &mut impl steve_store::Read, space: &str) -> ChannelResult<ReplyAsYou> {
    let choice = prefs::reply_as_you(r, space)?;
    Ok(choice
        .as_deref()
        .and_then(ReplyAsYou::parse)
        .unwrap_or_default())
}

/// What a bot's message in a space becomes on your own account (migration 097
/// `space_prefs.bot_notices`). A bot is never answered there (`collab` aside); this only says
/// whether its notice reaches you as a proposed item ([`crate::decide::bot_notice`]). Decided by the
/// message's structure and this setting, never by its words.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BotNotices {
    /// In a private chat with the bot, a notice that carries an action link (a card button or a
    /// clickable block that opens a page) becomes a proposed item; anything else is recorded.
    #[default]
    Auto,
    /// Every message the bot sends here becomes a proposed item (your allowlist of bots whose
    /// notices are work).
    Item,
    /// Recorded only.
    Record,
}

impl BotNotices {
    pub const ALL: [BotNotices; 3] = [Self::Auto, Self::Item, Self::Record];

    pub fn code(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Item => "item",
            Self::Record => "record",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|a| a.code() == s)
    }
}

/// Writes what a bot's message in a space becomes (no revision: the callers write theirs).
pub fn write_bot_notices(
    w: &mut W<'_>,
    ws: &str,
    space: &str,
    v: BotNotices,
    now: i64,
) -> ChannelResult<()> {
    Ok(prefs::set(
        w,
        ws,
        space,
        Preference::BotNotices(v.code()),
        now,
    )?)
}

/// Does your own account speak in the space: its voice (else `conn`, the identity that received the
/// message) is a personal connection (`Mode::Own`)?
pub fn speaks_as_you(
    r: &mut impl steve_store::Read,
    ws: &str,
    space: &str,
    conn: Option<&str>,
) -> ChannelResult<bool> {
    let Some(acting) = steve_store::channel_spaces::rows::get(r, space)?
        .map(|s| s.connection_id)
        .filter(|id| !id.is_empty())
        .or_else(|| conn.map(String::from))
    else {
        return Ok(false);
    };
    let (_, mode) = crate::bindings::connection_account(r, ws, &acting)?;
    Ok(mode == Mode::Own)
}

/// [`reply_as_you`] where it applies: your own account speaks in the space ([`speaks_as_you`]);
/// `draft` anywhere else.
pub fn reply_as_you_here(
    r: &mut impl steve_store::Read,
    ws: &str,
    space: &str,
    conn: &str,
) -> ChannelResult<ReplyAsYou> {
    let v = reply_as_you(r, space)?;
    if v == ReplyAsYou::Draft || speaks_as_you(r, ws, space, Some(conn))? {
        return Ok(v);
    }
    Ok(ReplyAsYou::Draft)
}

/// Steve's role in a space, derived: what the voice identity's effective
/// rules do, `record` when muted (静默), `observe` for an identity that is not the voice.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    /// 回答
    Answer,
    /// 起草（等你批）
    Draft,
    /// 只记录
    Record,
    /// 不参与: another identity speaks here, this one only observes.
    Observe,
}

/// Writes a space's attention (no revision: the callers write theirs).
pub fn write_attention(
    w: &mut W<'_>,
    ws: &str,
    space: &str,
    level: Attention,
    now: i64,
) -> ChannelResult<()> {
    Ok(prefs::set(
        w,
        ws,
        space,
        Preference::Attention(level.code()),
        now,
    )?)
}

/// The attention of a space (`realtime` when nothing was set). Other modules read it only here.
pub fn attention(r: &mut impl steve_store::Read, space: &str) -> ChannelResult<Attention> {
    let choice = prefs::attention(r, space)?;
    Ok(choice
        .as_deref()
        .and_then(Attention::parse)
        .unwrap_or(Attention::Realtime))
}

/// The connected identity speaking for Steve in the space.
pub fn voice(r: &mut impl steve_store::Read, space: &str) -> ChannelResult<Option<String>> {
    Ok(steve_store::channel_spaces::rows::get(r, space)?
        .map(|row| row.connection_id)
        .filter(|id| !id.is_empty()))
}

/// Sets (or, `None`, clears to automatic) the voice of a space. `400` unless that identity sees it.
pub fn set_voice(
    w: &mut W<'_>,
    ws: &str,
    space: &str,
    voice: Option<&str>,
    now: i64,
) -> ChannelResult<()> {
    if let Some(v) = voice
        && !steve_store::channel_spaces::is_active_connection(w, space, v)?
    {
        return Err(ApiError::rule(steve_i18n::t!(
            "channels.error.voice_not_here"
        )));
    }
    Ok(prefs::set(w, ws, space, Preference::Voice(voice), now)?)
}

/// Names that look like an alert or notification group.
const ALERT_WORDS: [&str; 10] = [
    "告警", "报警", "通知", "预警", "监控", "提醒", "alert", "alarm", "notif", "monitor",
];

/// Why a new space looks like a bot notification group (`不提醒` is suggested in the new-space
/// prompt, never applied by itself): a name with 告警 / 通知 / alert …, or most of its recent
/// messages (at least 3 of the last 50) from bots.
fn quiet_reason(r: &mut impl steve_store::Read, s: &SpaceRow) -> ChannelResult<Option<String>> {
    if SpaceKind::parse(&s.kind).is_some_and(|k| k == SpaceKind::Dm) {
        return Ok(None);
    }
    let name = s.name.to_lowercase();
    if let Some(w) = ALERT_WORDS.iter().find(|w| name.contains(*w)) {
        return Ok(Some(format!("群名里有“{w}”，像是通知群")));
    }
    let (all, bots) = steve_store::channel_message_repo::transcript::bot_share(r, &s.id, 50)?;
    if all >= 3 && bots * 10 >= all * 7 {
        return Ok(Some(format!("最近 {all} 条消息里 {bots} 条来自机器人")));
    }
    Ok(None)
}

/// The default rules of a bot account: mentioned or DM'd → reply.
pub fn default_bot_rules() -> Value {
    json!([{"when": {"kind": "mention_or_dm"}, "act": "reply"}])
}

/// The default rules of your own account: 私聊你 → draft, 群里 @你 →
/// draft, the rest only recorded.
pub fn default_self_rules() -> Value {
    json!([
        {"when": {"kind": "dm"}, "act": "draft"},
        {"when": {"kind": "mention"}, "act": "draft"},
        {"when": {"kind": "all"}, "act": "record"}
    ])
}

/// `channel_settings.mode`.
pub use steve_store::channel_spaces::account_settings::{ChannelSettings, Mode};

pub fn channel_settings(
    r: &mut impl steve_store::Read,
    ws: &str,
    conn: &str,
) -> ChannelResult<Option<ChannelSettings>> {
    Ok(steve_store::channel_spaces::account_settings::get(
        r, ws, conn,
    )?)
}

/// The settings of a connection, created with the mode's default rules on first use (the connect
/// flow, `POST /channels`, creates them up front; connections made elsewhere get them here).
pub fn ensure_channel_settings(
    w: &mut steve_store::W<'_>,
    ws: &str,
    conn: &str,
    mode: Mode,
    now: i64,
) -> ChannelResult<ChannelSettings> {
    if let Some(s) = channel_settings(w, ws, conn)? {
        return Ok(s);
    }
    let rules = match mode {
        Mode::Bot => default_bot_rules(),
        Mode::Own => default_self_rules(),
    };
    account_settings::initialize(w, ws, conn, mode.code(), &rules, now)?;
    // first use of channels in this workspace: the default persona “Steve” (C2)
    crate::personas::ensure_default(w, ws, now)?;
    channel_settings(w, ws, conn)?.ok_or_else(|| ApiError::not_found("连接"))
}

pub use steve_store::channel_spaces::rows::Space as SpaceRow;

/// The installation of a connection ([`installation_key`] over its `config`; the connection itself
/// when it is unknown or gone).
///
/// [`installation_key`]: steve_modules::accounts::connections::installation_key
pub fn installation_of(r: &mut impl steve_store::Read, conn: &str) -> ChannelResult<String> {
    let config = steve_store::connections::lifecycle::channel_config(r, conn)?;
    Ok(steve_modules::accounts::connections::installation_key(
        conn, &config,
    ))
}

/// The platform `conn`'s chats belong to as far as the store knows it: what its service named
/// (`config.platform`), else the one it had in a space it sees. The pipeline knows better
/// (`Channels::chat_platform`, from the adapter's provider) and passes it to [`find_as`].
fn platform_known(r: &mut impl steve_store::Read, conn: &str) -> ChannelResult<Option<String>> {
    let config = steve_store::connections::lifecycle::channel_config(r, conn)?;
    match config["platform"].as_str() {
        Some(platform) => Ok(Some(platform.into())),
        None => Ok(registration::learned_platform(r, conn)?),
    }
}

/// The system (`feishu`, `slack`, …) whose name should represent a connection's chats:
/// what its service named (`config.platform`, ext_ws §16, or the platform it was seen on) when
/// the Hub knows that system, else the space's own system.
pub fn provider_system(
    r: &mut impl steve_store::Read,
    ws: &str,
    system: &str,
    conn: &str,
) -> ChannelResult<String> {
    if !conn.is_empty()
        && let Some(platform) = platform_known(r, conn)?
        && platform != system
        && steve_store::Systems(r).get(ws, &platform)?.is_some()
    {
        return Ok(platform);
    }
    Ok(system.to_owned())
}

/// Localized platform display name for system id `system`: resolves `*_app` to its base platform
/// when known and formats built-ins / `ext_ws` in the request's language via
/// [`steve_modules::shown::system_name`].
pub fn system_provider_label(
    r: &mut impl steve_store::Read,
    ws: &str,
    system: &str,
) -> ChannelResult<String> {
    if let Some(platform) = system.strip_suffix("_app")
        && let Some(row) = steve_store::Systems(r)
            .get(ws, platform)?
            .filter(|row| !row.name.is_empty())
    {
        return Ok(steve_modules::shown::system_name(
            &row.id,
            row.builtin,
            &row.name,
        ));
    }
    Ok(steve_store::Systems(r)
        .get(ws, system)?
        .filter(|row| !row.name.is_empty())
        .map(|row| steve_modules::shown::system_name(&row.id, row.builtin, &row.name))
        .unwrap_or_else(|| system.to_owned()))
}

/// What to call the platform a connection's chats are on: the platform its service named (`config.platform`,
/// ext_ws §16, or the one it was seen on) when the Hub knows that system, else the space's own system,
/// rendered in the request's language. A Feishu account reached through a plugin is then 飞书 / Feishu in
/// the conversations and the channel switcher, as on the 接入 page, rather than the plugin transport's
/// 其他聊天工具 / Other chat app.
pub fn provider_label(
    r: &mut impl steve_store::Read,
    ws: &str,
    system: &str,
    conn: &str,
) -> ChannelResult<String> {
    let resolved = provider_system(r, ws, system, conn)?;
    system_provider_label(r, ws, &resolved)
}

/// A chat's space as seen by a connection, using its recorded platform.
pub fn find(
    r: &mut impl steve_store::Read,
    ws: &str,
    conn: &str,
    ext_id: &str,
) -> ChannelResult<Option<SpaceRow>> {
    let platform = platform_known(r, conn)?;
    find_as(r, ws, conn, ext_id, platform.as_deref())
}

/// A chat first joins the workspace space for its installation. A personal account can also
/// join a space on the same platform. A bot can join one with only independent personal
/// identities so two bots never speak in one space.
pub fn find_as(
    r: &mut impl steve_store::Read,
    ws: &str,
    conn: &str,
    ext_id: &str,
    platform: Option<&str>,
) -> ChannelResult<Option<SpaceRow>> {
    use steve_store::channel_spaces::rows;
    use steve_store::connections::lifecycle::{channel_config, personal_user};

    let rows = rows::by_chat(r, ws, ext_id)?;
    if rows.is_empty() {
        return Ok(None);
    }
    let installation = installation_of(r, conn)?;
    let mut candidates = Vec::new();
    for space in rows {
        let receivers = registration::receivers(r, &space.id)?;
        let ids = receivers.iter().map(|row| row.connection.as_str());
        for id in ids {
            if id == conn || installation_of(r, id)? == installation {
                return Ok(Some(space));
            }
        }
        if receivers.len() < MAX_IDENTITIES as usize
            && platform.is_some_and(|platform| {
                receivers
                    .iter()
                    .any(|row| row.platform.as_deref() == Some(platform))
            })
        {
            candidates.push((space, receivers));
        }
    }
    if candidates.is_empty() {
        return Ok(None);
    }
    let personal = personal_user(r, ws, conn)?.is_some();
    'space: for (space, receivers) in candidates {
        if !personal {
            for receiver in receivers {
                if receiver.user.is_none() {
                    continue 'space;
                }
                let config = channel_config(r, &receiver.connection)?;
                let app = &config["app_connection"];
                if !app.is_null() && app.as_str() != Some("") {
                    continue 'space;
                }
            }
        }
        return Ok(Some(space));
    }
    Ok(None)
}

/// The identities that see a space (active ones), bots first.
pub fn identities(r: &mut impl steve_store::Read, space: &str) -> ChannelResult<Vec<Identity>> {
    Ok(steve_store::channel_spaces::rows::identities(r, space)?
        .into_iter()
        .map(|row| Identity {
            connection_id: row.connection_id,
            mode: if row.personal { Mode::Own } else { Mode::Bot },
            name: row.name,
            account_id: row.account_id,
        })
        .collect())
}

/// One identity that sees a space.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Identity {
    pub connection_id: String,
    pub mode: Mode,
    pub name: String,
    pub account_id: String,
}

/// Refused writes (`PATCH`, drafts) to a space whose account was disconnected.
pub const DISCONNECTED: &str = "这个空间的接入账号已经断开，只能查看";

/// `409` unless the space still has its connection: a disconnected space is kept for its history only.
pub fn writable(s: &SpaceRow) -> ChannelResult<()> {
    if s.connection_id.is_empty() {
        return Err(ApiError::conflict(steve_i18n::t!(
            "channels.error.disconnected"
        )));
    }
    Ok(())
}

/// `GET /spaces?connection=&q=`: newest activity first.
pub fn list(
    r: &mut impl steve_store::Read,
    viewer: &Viewer,
    conn: Option<&str>,
    q: Option<&str>,
) -> ChannelResult<Vec<SpaceRow>> {
    Ok(steve_store::channel_spaces::rows::list(
        r, &viewer.ws, conn, q,
    )?)
}

/// Default disclosure of a new space's content: customer groups (external members), DMs and
/// mail `reasoning`; internal groups `conclusion`.
pub fn default_disclosure(kind: SpaceKind, has_external: bool) -> &'static str {
    if has_external || matches!(kind, SpaceKind::Dm | SpaceKind::MailThread) {
        "reasoning"
    } else {
        "conclusion"
    }
}

/// A space to create.
#[derive(Debug, Clone)]
pub struct NewSpace<'a> {
    pub ws: &'a str,
    pub system_id: &'a str,
    pub connection_id: &'a str,
    pub kind: SpaceKind,
    pub external_id: &'a str,
    pub name: &'a str,
    pub member_count: i64,
    pub bot_count: Option<i64>,
    pub membership_verified_conn: Option<&'a str>,
    pub has_external: bool,
    pub muted: bool,
    pub now: i64,
    /// The platform of the connection's chats (`Channels::chat_platform`).
    pub platform: Option<&'a str>,
}

/// Finds or creates the space and ensures its `space_settings` row exists (`configured=0`,
/// `muted=n.muted`). Rejoining an abandoned historical space (whose settings were deleted and
/// `spaces.connection_id` cleared when its prior connection disconnected) backfills
/// `spaces.connection_id` when NULL, restores default settings, resets stale non-DM membership
/// counts to unknown (fail-closed), and reactivates `left` spaces so inbound messages, outbound
/// routing, and space views continue without losing history. Returns the current row and whether
/// a new space row was created now.
pub fn locate_or_create(
    w: &mut steve_store::W<'_>,
    n: &NewSpace,
) -> ChannelResult<(SpaceRow, bool)> {
    locate_or_create_inner(w, n, true)
}

/// Variant of [`locate_or_create`] used during historical backfill ingestion so attaching or
/// refreshing an existing space row never emits a premature `ChannelsEvent::Space` before the
/// backfill tracker commits cooldown/reconciliation state.
pub fn locate_or_create_deferred(
    w: &mut steve_store::W<'_>,
    n: &NewSpace,
) -> ChannelResult<(SpaceRow, bool)> {
    locate_or_create_inner(w, n, false)
}

fn locate_or_create_inner(
    w: &mut steve_store::W<'_>,
    n: &NewSpace,
    emit_existing_event: bool,
) -> ChannelResult<(SpaceRow, bool)> {
    if let Some(s) = find_as(w, n.ws, n.connection_id, n.external_id, n.platform)? {
        let saw = registration::see(w, n.ws, &s.id, n.connection_id, n.platform, n.now)?;
        let attached = s.via.is_empty()
            && registration::restore_connection(
                w,
                n.ws,
                &s.id,
                n.connection_id,
                &s.external_id,
                n.now,
            )?;
        let kind = SpaceKind::parse(&s.kind).unwrap_or(n.kind);
        let muted = n.muted && kind.is_group();
        let restored = registration::ensure_settings(
            w,
            n.ws,
            &s.id,
            default_disclosure(kind, s.has_external || n.has_external),
            muted,
            n.now,
        )?;
        let reactivated = s.status == "left"
            && registration::set_state(w, &s.id, registration::State::Active, n.now)?;
        // Rejoining an abandoned or left non-DM space invalidates pre-disconnect membership counts
        // until the active adapter refreshes them (fail-closed).
        let reset_counts = (attached || reactivated) && kind != SpaceKind::Dm;
        if reset_counts {
            registration::reset_membership(w, &s.id, n.now)?;
        }
        if restored && muted {
            metrics::counter!("steve_channel_new_group_silent_total").increment(1);
        }
        if emit_existing_event && (saw || attached || restored || reactivated || reset_counts) {
            w.emit(steve_types::ChannelsEvent::Space {
                ws: n.ws.into(),
                id: s.id.clone().into(),
                kind: steve_types::SpaceEventKind::Config,
            });
        }
        let space = if saw || attached || reactivated || reset_counts {
            steve_store::channel_spaces::rows::get(w, &s.id)?
                .ok_or_else(|| ApiError::not_found("空间"))?
        } else {
            s
        };
        return Ok((space, false));
    }
    let created = registration::create(
        w,
        &registration::Space {
            ws: n.ws,
            system: n.system_id,
            connection: n.connection_id,
            kind: n.kind.code(),
            external: n.external_id,
            name: n.name,
            member_count: n.member_count,
            bot_count: n.bot_count,
            membership_verified_conn: n.membership_verified_conn,
            has_external: n.has_external,
            disclosure: default_disclosure(n.kind, n.has_external),
            muted: n.muted,
            platform: n.platform,
            now: n.now,
        },
    )?;
    if created && n.muted {
        metrics::counter!("steve_channel_new_group_silent_total").increment(1);
    }
    let space = find_as(w, n.ws, n.connection_id, n.external_id, n.platform)?
        .ok_or_else(|| ApiError::not_found("空间"))?;
    Ok((space, created))
}

/// SSE `{type:"space", id, ws}`.

// ---------------------------------------------------------------- settings

/// One `space_settings` row.
#[derive(Debug, Clone, PartialEq)]
pub struct SpaceSettings {
    pub duty: String,
    /// `None` = follow the account.
    pub rules: Option<Value>,
    pub flow_id: Option<String>,
    pub muted: bool,
    pub collab: bool,
    pub memory_scope: String,
    pub disclosure: String,
    pub item_defaults: Value,
    pub configured: bool,
    pub revision: i64,
    /// Your attention (019), independent of `muted` (Steve's role 只记录).
    pub attention: Attention,
    /// Whether Steve replies for you here on your own account (096).
    pub reply_as_you: ReplyAsYou,
    /// What a bot's message here becomes on your own account (097).
    pub bot_notices: BotNotices,
    /// Per-space override of the `[AI]` prefix preference (`None` = follow account setting; 140).
    pub ai_mark: Option<bool>,
}

/// Resolves whether outgoing replies sent on `Mode::Own` in `space` carry the `[AI]` prefix:
/// space override (`space_prefs.ai_mark`), else account setting (`channel_settings.ai_mark`,
/// default `true`). Always `false` for `Mode::Bot`.
pub fn effective_ai_mark(
    r: &mut impl steve_store::Read,
    ws: &str,
    space: &str,
    conn: &str,
) -> ChannelResult<bool> {
    let (_, mode) = crate::bindings::connection_account(r, ws, conn)?;
    if mode != Mode::Own {
        return Ok(false);
    }
    if let Some(override_v) = prefs::settings(r, space)?.and_then(|s| s.ai_mark) {
        return Ok(override_v);
    }
    Ok(channel_settings(r, ws, conn)?.map_or(true, |s| s.ai_mark))
}

pub fn settings(r: &mut impl steve_store::Read, space: &str) -> ChannelResult<SpaceSettings> {
    let row = prefs::settings(r, space)?.ok_or_else(|| ApiError::not_found("空间"))?;
    Ok(SpaceSettings {
        duty: row.duty,
        rules: row.rules,
        flow_id: row.flow_id,
        muted: row.muted,
        collab: row.collab,
        memory_scope: row.memory_scope,
        disclosure: row.disclosure,
        item_defaults: row.item_defaults,
        configured: row.configured,
        revision: row.revision,
        attention: row
            .attention
            .as_deref()
            .and_then(Attention::parse)
            .unwrap_or(Attention::Realtime),
        reply_as_you: row
            .reply_as_you
            .as_deref()
            .and_then(ReplyAsYou::parse)
            .unwrap_or_default(),
        bot_notices: row
            .bot_notices
            .as_deref()
            .and_then(BotNotices::parse)
            .unwrap_or_default(),
        ai_mark: row.ai_mark,
    })
}

/// [`settings`], or for a space whose account was disconnected (its settings are deleted)
/// what a new space of its kind starts with, so it can still be shown.
pub fn settings_or_defaults(
    r: &mut impl steve_store::Read,
    s: &SpaceRow,
) -> ChannelResult<SpaceSettings> {
    match settings(r, &s.id) {
        Err(ApiError::NotFound(_)) if s.connection_id.is_empty() => Ok(SpaceSettings {
            duty: String::new(),
            rules: None,
            flow_id: None,
            muted: false,
            collab: false,
            memory_scope: "space".into(),
            disclosure: default_disclosure(
                SpaceKind::parse(&s.kind).unwrap_or(SpaceKind::Group),
                s.has_external,
            )
            .into(),
            item_defaults: json!({}),
            configured: true,
            revision: 0,
            attention: Attention::Realtime,
            reply_as_you: ReplyAsYou::Draft,
            bot_notices: BotNotices::Auto,
            ai_mark: None,
        }),
        r => r,
    }
}

/// `item_defaults` with every key present.
fn item_defaults(v: &Value) -> Value {
    json!({
        "tags": v.get("tags").cloned().filter(Value::is_array).unwrap_or_else(|| json!([])),
        "project_id": v.get("project_id").cloned().unwrap_or(Value::Null),
        "bot_id": v.get("bot_id").cloned().unwrap_or(Value::Null),
    })
}

/// The `Space` shape. `persona` is `{id, name, inherited}`, `null` for your own accounts.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SpaceOut {
    pub id: String,
    pub connection_id: String,
    pub kind: String,
    pub name: String,
    pub member_count: i64,
    pub has_external: bool,
    pub status: String,
    pub persona: Option<crate::bindings::PersonaRef>,
    pub duty: String,
    pub rules: Option<Value>,
    pub effective_rules: Value,
    pub flow_id: Option<String>,
    pub muted: bool,
    pub collab: bool,
    pub memory_scope: String,
    pub disclosure: String,
    pub item_defaults: Value,
    pub configured: bool,
    pub teams: Vec<String>,
    pub revision: i64,
    pub last_message: Option<i64>,
    /// Your attention: `realtime|quiet|blocked` (实时 / 不提醒 / 屏蔽).
    pub attention: Attention,
    /// Whether Steve replies for you here on your own account: `draft|record|off`.
    pub reply_as_you: ReplyAsYou,
    /// What a bot's message here becomes on your own account: `auto|item|record`.
    pub bot_notices: BotNotices,
    /// Per-space `[AI]` mark override (`null` = follow account setting).
    pub ai_mark: Option<bool>,
    /// Effective `[AI]` mark for replies sent from this space.
    pub effective_ai_mark: bool,
    /// Steve's role here (derived from the voice's rules and `muted`).
    pub role: Role,
    /// The identity that speaks for Steve here, `null` when none sees it any more.
    pub voice: Option<VoiceOut>,
    /// The identities that see the space (bots first); all but the voice only observe.
    pub identities: Vec<Identity>,
    /// What lists and headers call it: a DM is named after the other party, your chat with yourself
    /// “你自己”, a group by its name.
    pub title: String,
    /// The other party of a DM (`null` for groups and your chat with yourself).
    pub counterpart: Option<Counterpart>,
    /// Your chat with yourself (`kind` is then `self_dm`).
    pub self_chat: bool,
    /// Only for a space not set up yet: why it looks like a notification group (suggest 不提醒).
    pub suggest_quiet: Option<String>,
    /// Settings that are on but do not apply here, and why (屏蔽 > `/bot` >
    /// 不提醒 > role rules), so the page shows it next to the setting.
    pub conflicts: Vec<Conflict>,
    /// The link that opens the chat in its platform's own client; `null` when its platform has
    /// none ([`crate::open_link`]).
    pub open_url: Option<String>,
    /// Platform id owning [`Self::open_url`] (e.g. `feishu`).
    pub open_provider: Option<String>,
    /// Same-origin Hub-proxied space avatar URL (`/api/spaces/{id}/avatar`), when available.
    pub avatar_url: Option<String>,
}

/// [`SpaceOut::voice`].
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct VoiceOut {
    pub connection_id: String,
    pub name: String,
    pub mode: Mode,
    /// Chosen on the space page (else automatic).
    pub chosen: bool,
}

/// One setting that does not apply here, and why (`key`: `rules` | `flow` | `trigger` | `voice`;
/// `level`: `conflict` = it does not apply, `info` = it still does, or what applies instead).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Conflict {
    pub key: &'static str,
    pub level: &'static str,
    pub text: String,
}

/// The acts of rules, as codes.
fn acts(rules: &Value) -> Vec<String> {
    rules
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|r| r["act"].as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default()
}

/// Steve's role from the voice's effective rules (`muted`, 不提醒 and 屏蔽 = 只记录; on your own
/// account also `reply_as_you` other than `draft`).
pub fn role_of(set: &SpaceSettings, rules: &Value, voice: Option<Mode>) -> Role {
    let acts = acts(rules);
    let has = |a: &str| acts.iter().any(|x| x == a);
    match voice {
        None => Role::Observe,
        // 只记录, and under 不提醒 / 屏蔽 the rules do not apply either
        Some(_) if set.muted || set.attention >= Attention::Quiet => Role::Record,
        Some(Mode::Own) if set.reply_as_you != ReplyAsYou::Draft => Role::Record,
        Some(Mode::Bot) if has("reply") => Role::Answer,
        Some(_) if has("reply") || has("draft") || has("create_item") || has("handoff") => {
            Role::Draft
        }
        Some(_) => Role::Record,
    }
}

/// What [`SpaceOut::conflicts`] says about `reply_as_you` (`key` `reply_as_you`, and `rules` for
/// the rules it stops): it applies only where your own account speaks, and 不提醒 / 屏蔽 already
/// stop everything it would.
pub fn reply_as_you_conflicts(set: &SpaceSettings, voice: Option<Mode>) -> Vec<Conflict> {
    let c = |key, level, text: &str| Conflict {
        key,
        level,
        text: text.into(),
    };
    match (set.reply_as_you, voice) {
        (ReplyAsYou::Draft, _) => vec![],
        (_, Some(Mode::Bot) | None) => vec![c(
            "reply_as_you",
            "conflict",
            "这里不是你本人的账号在发言：“替你回复”的设置不生效",
        )],
        (_, Some(Mode::Own)) if set.attention >= Attention::Quiet => vec![c(
            "reply_as_you",
            "info",
            "已设为不提醒或屏蔽：这里本来就不替你起草",
        )],
        (ReplyAsYou::Record, Some(Mode::Own)) => vec![
            c(
                "rules",
                "conflict",
                "只记录：这里不替你起草、回复或转给你，响应规则不生效；事项话题里的回复仍送到事项",
            ),
            c("flow", "conflict", "只记录：别人在这里的消息不会触发流程"),
        ],
        (ReplyAsYou::Off, Some(Mode::Own)) => vec![
            c(
                "rules",
                "conflict",
                "不处理：这里的消息只保存，响应规则不生效",
            ),
            c("flow", "conflict", "不处理：这里的消息不会触发流程"),
        ],
    }
}

/// What [`SpaceOut::conflicts`] says for a space with these settings.
pub fn conflicts(
    s: &SpaceRow,
    set: &SpaceSettings,
    rules: &Value,
    trigger: Option<&crate::rules::Trigger>,
    ids: &[Identity],
    chosen: Option<&str>,
) -> Vec<Conflict> {
    let mut out = Vec::new();
    let c = |key, level, text: String| Conflict { key, level, text };
    let speaking = acts(rules)
        .iter()
        .any(|a| matches!(a.as_str(), "reply" | "draft" | "create_item"));
    match set.attention {
        Attention::Realtime => {
            if set.muted && set.flow_id.is_none() && speaking {
                out.push(c(
                    "rules",
                    "conflict",
                    "只记录：回复、起草和建事项的规则暂不生效；转给你的仍进待处理".into(),
                ));
            }
        }
        Attention::Quiet => {
            out.push(c(
                "rules",
                "conflict",
                "不提醒：响应规则都不生效，只记录；不进待处理，也不起草".into(),
            ));
            if set.flow_id.is_some() {
                out.push(c(
                    "flow",
                    "conflict",
                    "不提醒：这里的消息不会触发流程".into(),
                ));
            }
        }
        Attention::Blocked => {
            out.push(c(
                "rules",
                "conflict",
                "已屏蔽：新消息不处理也不保存，响应规则不生效".into(),
            ));
            if set.flow_id.is_some() {
                out.push(c(
                    "flow",
                    "conflict",
                    "已屏蔽：这里的消息不会触发流程".into(),
                ));
            }
        }
    }
    if let Some(t) = trigger {
        let dm = SpaceKind::parse(&s.kind) == Some(SpaceKind::Dm);
        if t.on && t.applies(&s.id, dm) {
            let word = t.words.first().map_or("/bot", String::as_str);
            match set.attention {
                Attention::Blocked => out.push(c(
                    "trigger",
                    "conflict",
                    format!("这里已屏蔽，{word} 在这里不生效"),
                )),
                Attention::Quiet => out.push(c(
                    "trigger",
                    "info",
                    format!("{word} 在这里仍然生效：它是你的明确指令"),
                )),
                Attention::Realtime if set.muted => out.push(c(
                    "trigger",
                    "info",
                    format!("{word} 在这里仍然生效：它是你的明确指令"),
                )),
                Attention::Realtime => {}
            }
        }
    }
    if let Some(v) = chosen
        && !ids.iter().any(|i| i.connection_id == v)
    {
        out.push(c(
            "voice",
            "conflict",
            match ids.first() {
                Some(i) => format!("指定的发言身份已经不在这里，改由「{}」发言", i.name),
                None => "指定的发言身份已经不在这里".into(),
            },
        ));
    }
    if ids.len() > 1
        && let Some(v) = ids.iter().find(|i| i.connection_id == s.connection_id)
    {
        let others: Vec<&str> = ids
            .iter()
            .filter(|i| i.connection_id != v.connection_id)
            .map(|i| i.name.as_str())
            .collect();
        out.push(c(
            "voice",
            "info",
            format!(
                "由「{}」替 Steve 发言；「{}」在这里只观察，不起草也不回复",
                v.name,
                others.join("」「")
            ),
        ));
    }
    out
}

/// The other party of a DM.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Counterpart {
    pub account_id: String,
    pub party_id: Option<String>,
    pub name: String,
    pub is_bot: bool,
    pub avatar: Value,
}

/// What the page calls a chat with yourself.
pub const SELF_CHAT_TITLE: &str = "你自己";
/// A DM nobody could be named for yet (the old stored default).
pub const DM_FALLBACK: &str = "私聊";

/// `(counterpart, self_chat)` of a DM: another member, else another sender; none at all on a
/// personal account whose chat carries your own name (or none) = your chat with yourself.

pub fn dm_party(
    r: &mut impl steve_store::Read,
    s: &SpaceRow,
) -> ChannelResult<(Option<Counterpart>, bool)> {
    use steve_store::{Accounts, Contacts, channel_message_repo::ingress, channel_spaces::direct};

    let mut mine = direct::identity_accounts(r, &s.id)?;
    let original = direct::original_account(r, &s.id)?;
    mine.push(original.clone().unwrap_or_default());
    let other = match direct::other_member(r, &s.id, &mine)? {
        Some(member) => Some(member),
        None => ingress::other_sender(r, &s.id, &mine)?,
    };
    if let Some(other) = other
        && let Some(account) = Accounts(r).get(&other)?
    {
        let party = Contacts::new(r).party(&account.party_id)?;
        let name = party
            .as_ref()
            .map(|row| row.name.as_str())
            .filter(|name| !name.is_empty())
            .or_else(|| (!account.display_name.is_empty()).then_some(account.display_name.as_str()))
            .unwrap_or(&account.handle_display)
            .to_owned();
        let bot = matches!(account.kind.as_str(), "bot" | "app_bot")
            || party
                .as_ref()
                .is_some_and(|p| p.kind == "bot" || p.contact_kind.as_deref() == Some("bot"));
        let is_v2 = s.system_id == crate::adapters::ext_ws::SYSTEM
            || steve_store::channel_spaces::v2::is_v2_space(
                r,
                &s.workspace_id,
                &s.id,
                &s.connection_id,
            )?;
        let avatar = party
            .as_ref()
            .map(|p| sanitize_counterpart_avatar(&p.avatar, is_v2))
            .unwrap_or_else(|| Value::Object(Default::default()));
        return Ok((
            Some(Counterpart {
                account_id: account.id,
                party_id: Some(account.party_id),
                name,
                is_bot: bot,
                avatar,
            }),
            false,
        ));
    }
    let Some(original) = original else {
        return Ok((None, false));
    };
    let Some(account) = Accounts(r).get(&original)? else {
        return Ok((None, false));
    };
    let Some(party) = Contacts::new(r).party(&account.party_id)? else {
        return Ok((None, false));
    };
    let account_name = if account.display_name.is_empty() {
        &account.handle_display
    } else {
        &account.display_name
    };
    let n = s.name.trim();
    Ok((
        None,
        party.is_me()
            && (n.is_empty()
                || n == DM_FALLBACK
                || n == account_name.trim()
                || n == party.name.trim()),
    ))
}

/// For `channel.v2` spaces, strips any legacy external `https://` `avatar.url` so browsers only
/// ever receive Hub-uploaded `file` refs or same-origin `/api/parties/{id}/avatar` proxy paths.
pub(crate) fn sanitize_counterpart_avatar(raw: &Value, is_v2: bool) -> Value {
    if !is_v2 {
        return raw.clone();
    }
    let Some(map) = raw.as_object() else {
        return Value::Object(Default::default());
    };
    let mut out = serde_json::Map::new();
    if let Some(file) = map.get("file") {
        out.insert("file".to_owned(), file.clone());
    }
    if let Some(seed) = map.get("seed") {
        out.insert("seed".to_owned(), seed.clone());
    }
    if let Some(url) = map.get("url").and_then(Value::as_str) {
        let trimmed = url.trim();
        if let Some(rest) = trimmed.strip_prefix("/api/parties/")
            && let Some(party_id) = rest.strip_suffix("/avatar")
            && crate::avatars::is_valid_avatar_asset_id(party_id)
        {
            out.insert("url".to_owned(), Value::String(trimmed.to_owned()));
        }
    }
    Value::Object(out)
}

/// The name used in cards, notices and conversation metadata, as in the space list. A provider
/// may name a DM after our own account: its other party, not that provider name, names the chat.
/// This is display only; routing and authorization still use the stored space and connection ids.
pub(crate) fn display_title(r: &mut impl steve_store::Read, s: &SpaceRow) -> ChannelResult<String> {
    let (counterpart, self_chat) = if SpaceKind::parse(&s.kind) == Some(SpaceKind::Dm) {
        dm_party(r, s)?
    } else {
        (None, false)
    };
    Ok(title_of(s, counterpart.as_ref(), self_chat))
}

pub(crate) fn title_of(s: &SpaceRow, counterpart: Option<&Counterpart>, self_chat: bool) -> String {
    if self_chat {
        SELF_CHAT_TITLE.to_string()
    } else if let Some(p) = counterpart {
        p.name.clone()
    } else if s.name.trim().is_empty() {
        if SpaceKind::parse(&s.kind) == Some(SpaceKind::Dm) {
            DM_FALLBACK.into()
        } else {
            "群".into()
        }
    } else {
        s.name.clone()
    }
}

pub fn out(r: &mut impl steve_store::Read, s: &SpaceRow) -> ChannelResult<SpaceOut> {
    let set = settings_or_defaults(r, s)?;
    let account = channel_settings(r, &s.workspace_id, &s.connection_id)?;
    let account_rules = account
        .as_ref()
        .map(|x| x.rules.clone())
        .unwrap_or_else(default_bot_rules);
    let ids = identities(r, &s.id)?;
    // Trigger notices describe a personal identity actually present here, never the workspace's
    // last-edited personal account. Each receiver still applies its own author/scope/filter checks.
    let mut trigger = None;
    for id in ids.iter().filter(|id| id.mode == Mode::Own) {
        if let Some(cs) = channel_settings(r, &s.workspace_id, &id.connection_id)? {
            let t = crate::rules::Trigger::from_value(&cs.trigger);
            if t.on && t.applies(&s.id, s.kind == SpaceKind::Dm.code()) {
                trigger = Some(t);
                break;
            }
        }
    }
    let chosen = prefs::chosen_voice(r, &s.id)?;
    let voice = ids
        .iter()
        .find(|i| i.connection_id == s.connection_id)
        .map(|i| VoiceOut {
            connection_id: i.connection_id.clone(),
            name: i.name.clone(),
            mode: i.mode,
            chosen: chosen.as_deref() == Some(i.connection_id.as_str()),
        });
    let effective = set.rules.clone().unwrap_or_else(|| account_rules.clone());
    let role = role_of(&set, &effective, voice.as_ref().map(|v| v.mode));
    let mut conflicts = conflicts(
        s,
        &set,
        &effective,
        trigger.as_ref(),
        &ids,
        chosen.as_deref(),
    );
    if let Some(v) = voice.as_ref().filter(|v| v.mode == Mode::Own)
        && acts(&effective)
            .iter()
            .any(|a| matches!(a.as_str(), "reply" | "draft"))
        && !can_send_as_you(r, &v.connection_id)?
    {
        conflicts.push(Conflict {
            key: "rules",
            level: "conflict",
            text: "没有“以你本人身份发送”的授权：这里不替你起草或回复，只记录".into(),
        });
    }
    conflicts.extend(reply_as_you_conflicts(&set, voice.as_ref().map(|v| v.mode)));
    let teams = steve_store::Teams(r).parties_in_space(&s.workspace_id, &s.id)?;
    let kind = SpaceKind::parse(&s.kind);
    let (counterpart, self_chat) = if kind == Some(SpaceKind::Dm) {
        dm_party(r, s)?
    } else {
        (None, false)
    };
    let title = title_of(s, counterpart.as_ref(), self_chat);
    let member_count = if s.member_count > 0 {
        s.member_count
    } else {
        steve_store::channel_spaces::members::count(r, &s.id)?
    };
    let suggest_quiet = if !set.configured && set.attention == Attention::Realtime {
        quiet_reason(r, s)?
    } else {
        None
    };
    let kind_out = match kind {
        Some(SpaceKind::Dm) if self_chat => "self_dm".to_string(),
        Some(SpaceKind::Channel) => "topic_group".to_string(),
        _ => s.kind.clone(),
    };
    let account_ai_mark = account.as_ref().map_or(true, |x| x.ai_mark);
    let effective_ai_mark = voice.as_ref().is_some_and(|v| v.mode == Mode::Own)
        && set.ai_mark.unwrap_or(account_ai_mark);
    let open = crate::open_link::space_link(r, s)?;
    let v2_meta = steve_store::channel_spaces::v2::get_meta(r, &s.id)?;
    let avatar_url = crate::avatars::resolve_space_avatar_url(&s.id, v2_meta.as_ref());
    Ok(SpaceOut {
        id: s.id.clone(),
        connection_id: s.connection_id.clone(),
        kind: kind_out,
        name: s.name.clone(),
        member_count,
        has_external: s.has_external,
        status: s.status.clone(),
        persona: crate::bindings::space_persona(r, s)?,
        duty: set.duty,
        effective_rules: set.rules.clone().unwrap_or(account_rules),
        rules: set.rules,
        flow_id: set.flow_id,
        muted: set.muted,
        collab: set.collab,
        memory_scope: set.memory_scope,
        disclosure: set.disclosure,
        item_defaults: item_defaults(&set.item_defaults),
        configured: set.configured,
        teams,
        revision: set.revision,
        last_message: s.last_message,
        attention: set.attention,
        reply_as_you: set.reply_as_you,
        bot_notices: set.bot_notices,
        ai_mark: set.ai_mark,
        effective_ai_mark,
        role,
        voice,
        identities: ids,
        title,
        counterpart,
        self_chat,
        suggest_quiet,
        conflicts,
        open_url: open.as_ref().map(|l| l.url.clone()),
        open_provider: open.map(|l| l.provider),
        avatar_url,
    })
}

/// `PATCH /spaces/:id` fields.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpacePatch {
    /// Absent = unchanged; `null` = follow the account; a persona id = this space's own persona.
    #[serde(default, deserialize_with = "some_nullable")]
    pub persona_id: Option<Option<String>>,
    pub duty: Option<String>,
    /// Absent = unchanged; `null` = follow the account; a list = this space's own rules.
    #[serde(default, deserialize_with = "some_nullable_value")]
    pub rules: Option<Option<Value>>,
    pub muted: Option<bool>,
    /// `realtime|quiet|blocked` (your attention; independent of `muted`, Steve's role 只记录).
    pub attention: Option<String>,
    /// `draft|record|off`: whether Steve replies for you here on your own account.
    pub reply_as_you: Option<String>,
    /// `auto|item|record`: what a bot's message here becomes on your own account.
    pub bot_notices: Option<String>,
    /// Absent = unchanged; `null` = automatic; a connection id = that identity speaks here (it must
    /// see the space, else `400`).
    #[serde(default, deserialize_with = "some_nullable")]
    pub voice: Option<Option<String>>,
    pub collab: Option<bool>,
    pub memory_scope: Option<String>,
    pub disclosure: Option<String>,
    pub item_defaults: Option<ItemDefaults>,
    /// Absent = unchanged; `null` = follow account setting; `true|false` = override `[AI]` mark here.
    #[serde(default, deserialize_with = "some_nullable_bool")]
    pub ai_mark: Option<Option<bool>>,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ItemDefaults {
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub project_id: Option<String>,
    #[serde(default)]
    pub bot_id: Option<String>,
}

/// Keeps `null` apart from an absent field (`Some(None)` vs `None`).
fn some_nullable<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<Option<Option<String>>, D::Error> {
    Option::<String>::deserialize(d).map(Some)
}

fn some_nullable_value<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<Option<Option<Value>>, D::Error> {
    Option::<Value>::deserialize(d).map(|v| Some(v.filter(|v| !v.is_null())))
}

fn some_nullable_bool<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<Option<Option<bool>>, D::Error> {
    Option::<bool>::deserialize(d).map(Some)
}

pub const MEMORY_SCOPES: [&str; 2] = ["space", "persona"];
pub const LEVELS: [&str; 4] = ["public", "conclusion", "reasoning", "never"];

impl SpacePatch {
    pub fn check(&self) -> ChannelResult<()> {
        let mut c = steve_modules::Check::new();
        c.opt_len("duty", self.duty.as_deref(), 0, 4000);
        if let Some(m) = &self.memory_scope {
            c.one_of("memory_scope", m, &MEMORY_SCOPES);
        }
        if let Some(d) = &self.disclosure {
            c.one_of("disclosure", d, &LEVELS);
        }
        if let Some(a) = &self.attention {
            c.that("attention", Attention::parse(a).is_some());
        }
        if let Some(a) = &self.reply_as_you {
            c.that("reply_as_you", ReplyAsYou::parse(a).is_some());
        }
        if let Some(a) = &self.bot_notices {
            c.that("bot_notices", BotNotices::parse(a).is_some());
        }
        if let Some(d) = &self.item_defaults {
            c.that("item_defaults.tags", d.tags.len() <= 20);
        }
        c.done()
    }
}

/// Applies a patch: `configured=1`, a revision, audit `space.patch`, SSE `space`.
pub fn checked_space(
    r: &mut impl steve_store::Read,
    viewer: &Viewer,
    id: &str,
) -> ChannelResult<SpaceRow> {
    steve_store::channel_spaces::rows::get_in_workspace(r, &viewer.ws, id)?
        .ok_or_else(|| ApiError::not_found("空间"))
}

pub fn patch(
    w: &mut W<'_>,
    viewer: &Viewer,
    id: &str,
    p: &SpacePatch,
    now: i64,
) -> ChannelResult<SpaceRow> {
    p.check()?;
    let s = checked_space(w, viewer, id)?;
    writable(&s)?;
    let ws = &viewer.ws;
    if let Some(d) = &p.item_defaults {
        if let Some(b) = &d.bot_id
            && steve_store::BotRows(w).local(ws, b)?.is_none()
        {
            return Err(ApiError::not_found("Bot"));
        }
        if let Some(pr) = &d.project_id
            && !steve_store::ProjectRows(w).contains(ws, pr)?
        {
            return Err(ApiError::not_found("项目"));
        }
        for t in &d.tags {
            if !steve_store::TagRows(w).contains(ws, t)? {
                return Err(ApiError::not_found("标签"));
            }
        }
    }
    let before = settings(w, id)?;
    let rules = match &p.rules {
        Some(Some(v)) => {
            if let Some(f) = &before.flow_id {
                return Err(ApiError::conflict(steve_i18n::t!(
                    "channels.error.space_is_flow",
                    flow = steve_flow::flows::name_of(w, f)?
                )));
            }
            let mode = crate::bindings::connection_account(w, ws, &s.connection_id)?.1;
            let parsed = crate::rules::parse(v, mode)?;
            crate::rules::check_refs(w, ws, &parsed)?;
            Some(Some(crate::rules::to_value(&parsed)))
        }
        Some(None) => Some(None),
        None => None,
    };
    let persona_before = crate::bindings::space_binding(w, &s)?;
    if let Some(pid) = &p.persona_id {
        crate::bindings::set_space(w, &s, pid.as_deref(), now)?;
    }
    let persona_after = crate::bindings::space_binding(w, &s)?;
    let mut after = before.clone();
    if let Some(r) = rules {
        after.rules = r;
    }
    if let Some(v) = &p.duty {
        after.duty = v.trim().to_string();
    }
    if let Some(v) = p.muted {
        after.muted = v;
    }
    if let Some(a) = p.attention.as_deref().and_then(Attention::parse) {
        after.attention = a;
    }
    if let Some(a) = p.reply_as_you.as_deref().and_then(ReplyAsYou::parse) {
        after.reply_as_you = a;
    }
    if let Some(a) = p.bot_notices.as_deref().and_then(BotNotices::parse) {
        after.bot_notices = a;
    }
    if let Some(v) = p.ai_mark {
        after.ai_mark = v;
    }
    if let Some(v) = p.collab {
        after.collab = v;
    }
    if let Some(v) = &p.memory_scope {
        after.memory_scope = v.clone();
    }
    if let Some(v) = &p.disclosure {
        after.disclosure = v.clone();
    }
    if let Some(v) = &p.item_defaults {
        after.item_defaults = serde_json::to_value(v)?;
    }
    after.configured = true;
    after.revision = before.revision + 1;
    let settings = prefs::Settings {
        duty: &after.duty,
        rules: after.rules.as_ref(),
        muted: after.muted,
        collab: after.collab,
        memory_scope: &after.memory_scope,
        disclosure: &after.disclosure,
        item_defaults: &after.item_defaults,
        revision: after.revision,
    };
    prefs::configure(w, id, &settings, now)?;
    let voice_before = prefs::chosen_voice(w, id)?;
    if let Some(v) = &p.voice
        && *v != voice_before
    {
        set_voice(w, ws, id, v.as_deref(), now)?;
    }
    if after.muted && !before.muted {
        crate::space_decisions::expire_for_space(w, ws, id, "已设为只记录")?;
    }
    if after.attention != before.attention {
        write_attention(w, ws, id, after.attention, now)?;
        if after.attention >= Attention::Quiet {
            crate::space_decisions::expire_for_space(
                w,
                ws,
                id,
                &format!("已设为{}", after.attention.label()),
            )?;
        }
    }
    if after.reply_as_you != before.reply_as_you {
        write_reply_as_you(w, ws, id, after.reply_as_you, now)?;
        if after.reply_as_you != ReplyAsYou::Draft {
            crate::space_decisions::expire_for_space(w, ws, id, "已调整替你回复设置")?;
        }
        // no longer replying for you here: what is still waiting to be said as you closes
        if before.reply_as_you == ReplyAsYou::Draft && speaks_as_you(w, ws, id, None)? {
            crate::presence::supersede(
                w,
                ws,
                id,
                crate::presence::Answering::All,
                crate::presence::BY_SETTING,
                after.reply_as_you.code(),
                crate::presence::SupersedeCaller::Setting,
            )?;
        }
    }
    if after.bot_notices != before.bot_notices {
        write_bot_notices(w, ws, id, after.bot_notices, now)?;
    }
    if after.ai_mark != before.ai_mark {
        prefs::set(w, ws, id, Preference::AiMark(after.ai_mark), now)?;
    }
    let voice_after = prefs::chosen_voice(w, id)?;
    let snap = |x: &SpaceSettings, persona: &Option<String>, voice: &Option<String>| {
        json!({
            "persona_id": persona, "duty": x.duty, "rules": x.rules, "muted": x.muted, "attention": x.attention.code(), "reply_as_you": x.reply_as_you.code(), "bot_notices": x.bot_notices.code(), "voice": voice, "collab": x.collab, "memory_scope": x.memory_scope,
            "disclosure": x.disclosure, "item_defaults": item_defaults(&x.item_defaults),
        })
    };
    steve_store::audit_repo::revise(
        w,
        ws,
        "space",
        id,
        after.revision,
        &snap(&before, &persona_before, &voice_before),
        &snap(&after, &persona_after, &voice_after),
        &viewer.user,
    )?;
    steve_store::audit_repo::record(
        w,
        ws,
        &viewer.user,
        "space.patch",
        id,
        &json!({ "fields": patched_fields(p) }),
    )?;
    w.emit(steve_types::ChannelsEvent::Space {
        id: id.into(),
        ws: ws.as_str().into(),
        kind: steve_types::SpaceEventKind::Config,
    });
    Ok(s)
}

fn patched_fields(p: &SpacePatch) -> Vec<&'static str> {
    [
        ("persona_id", p.persona_id.is_some()),
        ("duty", p.duty.is_some()),
        ("rules", p.rules.is_some()),
        ("muted", p.muted.is_some()),
        ("attention", p.attention.is_some()),
        ("reply_as_you", p.reply_as_you.is_some()),
        ("bot_notices", p.bot_notices.is_some()),
        ("voice", p.voice.is_some()),
        ("collab", p.collab.is_some()),
        ("memory_scope", p.memory_scope.is_some()),
        ("disclosure", p.disclosure.is_some()),
        ("item_defaults", p.item_defaults.is_some()),
    ]
    .into_iter()
    .filter_map(|(k, on)| on.then_some(k))
    .collect()
}

/// Sets the default rules of an account (`PATCH /channels/:connection_id` `rules`): validated
/// (your own account cannot `reply`), a revision of `channel`, audit `channel.patch`. A
/// personal connection of someone else is `404 没有这个连接`.
pub fn set_account_rules(
    w: &mut steve_store::W<'_>,
    viewer: &Viewer,
    conn: &str,
    rules: &Value,
    now: i64,
) -> ChannelResult<ChannelSettings> {
    let ws = &viewer.ws;
    crate::channel_accounts::can_manage(w, viewer, conn)?;
    let (_, mode) = crate::bindings::connection_account(w, ws, conn)?;
    let before = ensure_channel_settings(w, ws, conn, mode, now)?;
    let parsed = crate::rules::parse(rules, before.mode)?;
    crate::rules::check_refs(w, ws, &parsed)?;
    let after = crate::rules::to_value(&parsed);
    let version = before.revision + 1;
    let patch = SettingsPatch {
        rules: Some(&after),
        revision: version,
        ..Default::default()
    };
    account_settings::patch(w, conn, &patch, now)?;
    steve_store::audit_repo::revise(
        w,
        ws,
        "channel",
        conn,
        version,
        &json!({ "rules": before.rules }),
        &json!({ "rules": after }),
        &viewer.user,
    )?;
    steve_store::audit_repo::record(
        w,
        ws,
        &viewer.user,
        "channel.patch",
        conn,
        &json!({ "fields": ["rules"] }),
    )?;
    w.emit(steve_types::DomainEvent::from(
        steve_types::ChannelsEvent::Channel {
            id: conn.into(),
            ws: ws.clone().into(),
        },
    ));
    channel_settings(w, ws, conn)?.ok_or_else(|| ApiError::not_found("连接"))
}

/// [`steve_modules::contacts::SpacePort`]: a team's bound group must be a space the viewer sees.
pub struct Spaces;

impl steve_modules::contacts::SpacePort for Spaces {
    fn visible(
        &self,
        store: &steve_store::Store,
        viewer: &Viewer,
        space_id: &str,
    ) -> ChannelResult<bool> {
        Ok(store
            .read(|r| steve_store::channel_spaces::rows::get_in_workspace(r, &viewer.ws, space_id))?
            .is_some())
    }

    fn seen(
        &self,
        store: &steve_store::Store,
        viewer: &Viewer,
        parties: &[String],
    ) -> ChannelResult<Vec<(String, steve_modules::contacts::Seen)>> {
        Ok(store.read(|r| crate::seen::seen(r, &viewer.ws, parties))?)
    }
}

/// The capability for sending as you.
/// Capability code required for a Bot connection to send messages.
pub const SEND_CAP: &str = "msg.send";
pub const SEND_AS_USER_CAP: &str = "msg.send_as_user";

/// Whether `connection` may send as you: its enabled caps include `msg.send_as_user` (the grant
/// allows it; feishu `available_caps`). Not a provider call.
pub fn can_send_as_you(r: &mut impl steve_store::Read, connection: &str) -> ChannelResult<bool> {
    Ok(steve_store::connections::lifecycle::has_enabled_cap(
        r,
        connection,
        SEND_AS_USER_CAP,
    )?)
}
