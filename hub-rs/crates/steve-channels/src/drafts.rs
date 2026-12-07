//! Conversational configuration of channels: the draft
//! targets `space`, `persona` and `channel` (the channel part of a connection; `connection` itself
//! is the accounts module's target), their `global` candidates, and one operation per target:
//! `chan.space.patch` (= `PATCH /spaces/:id`), `chan.persona.patch` (= `PATCH /personas/:id`) and
//! `chan.channel.patch` (the channel fields of `PATCH /channels/:connection_id`). Operations carry
//! the patch exactly as those routes take it, so apply validates the same way; undo puts back the
//! values the patched keys had.
//!
//! The prompt (field labels, allowed values, current values, candidates) stays Chinese, as the model reads
//! it and answers in those words; the card (title and change lines) is in the request's language.
//!
//! Planning resolves names only by exact name (personas, Bots, tags, spaces) or name/alias
//! (contacts and teams in `member` rules); anything else is a “（没认出：X）” line and no change.
//! A request the domain refuses (a persona on your own account, `reply` on your own account, rules
//! of a space that became a flow) is one “（不能改：<原因>）” line and no operation.
//!
//! Integration (integrator):
//! ```ignore
//! steve_channels::drafts::register(&mut registry, clock.clone());
//! // pickTarget: candidates come with `changes::candidates`; for a request naming a group,
//! // `drafts::space_hints(store, &viewer, request)` orders the spaces by the prototype's `bestSpace`.
//! ```

use std::sync::Arc;

use serde_json::{Map, Value, json};
use steve_i18n::t;
use steve_modules::changes::{
    Candidate, ChangeOp, DraftTarget, FieldSpec, OpCx, Plan, Prepared, show,
};
use steve_modules::{ApiError, ApiResult, Clock, Registry};
use steve_store::Read;
use steve_store::base::{Change, Viewer};

use crate::bindings;
use crate::personas::{self, PersonaPatch, PersonaRow, Reveal};
use crate::rules::{self, Rule, When};
use crate::spaces::{self, Mode, SpacePatch, SpaceRow};

pub const KIND_SPACE: &str = "space";
pub const KIND_PERSONA: &str = "persona";
pub const KIND_CHANNEL: &str = "channel";
pub const OP_SPACE: &str = "chan.space.patch";
pub const OP_PERSONA: &str = "chan.persona.patch";
pub const OP_CHANNEL: &str = "chan.channel.patch";

/// A line for something the model said that fits no field (zh-CN of `channels.draft.label.unrecognized`).
pub const UNRECOGNIZED: &str = "（没认出）";
/// What a space without its own persona / rules shows.
pub const FOLLOW: &str = "跟随账号";
/// Your own account speaks as you.
pub const YOU: &str = "你本人";
pub const DISCLOSURE_LABEL: &str = "本群内容在别处能说到什么程度";
/// Trigger words belong to your own account only (zh-CN of `channels.error.trigger_self_only`).
pub const TRIGGER_SELF_ONLY: &str = "触发语只用于以你本人接入的账号";
pub const TRIGGER_WORDS_MAX: usize = 10;
pub const DUTY_MAX: usize = 4000;

const WORKING: &str = "正常参与";
const RECORD_ONLY: &str = "只记录";
const OFF_MODE: &str = "不处理";
const ON: &str = "开";
const OFF: &str = "关";
const REVEAL: &str = "透露";
const HIDE: &str = "隐藏";
const ALL_DMS: &str = "所有私聊";
const EVERYWHERE: &str = "所有群和私聊";
const LEVELS: [(&str, &str); 4] = [
    ("public", "公开"),
    ("conclusion", "可转述结论"),
    ("reasoning", "仅用于推理"),
    ("never", "不可使用"),
];
const SCOPES: [(&str, &str); 2] = [("space", "仅本群"), ("persona", "与身份共享")];
const REVEALS: [(&str, &str); 5] = [
    ("name", "名字"),
    ("role", "职责"),
    ("ai", "是 AI 助手"),
    ("steve", "由 Steve 驱动"),
    ("owner", "归谁管理"),
];

/// How the prompt explains the rule JSON, so the model can write a whole new list.
const RULES_FORMAT: &str = "JSON 列表，整体替换。每条 {\"when\":{\"kind\":\"mention_or_dm|mention|dm|reply_to_me|keyword|intent|member|external|hours|all|other_group\", 参数: keyword 的 words、intent 的 text、member 的 parties/teams（名字）、hours 的 outside/start/end/days},\"act\":\"reply|draft|record|create_item|handoff\", create_item 可带 \"mode\":\"start|propose\"}；按顺序第一条命中的生效";

/// Registers the three targets and their operations.
pub fn register(r: &mut Registry, clock: Arc<dyn Clock>) {
    r.target(KIND_SPACE, Box::new(SpaceTarget))
        .target(KIND_PERSONA, Box::new(PersonaTarget))
        .target(KIND_CHANNEL, Box::new(ChannelTarget))
        .op(OP_SPACE, Box::new(SpaceOp(clock.clone())))
        .op(OP_PERSONA, Box::new(PersonaOp(clock.clone())))
        .op(OP_CHANNEL, Box::new(ChannelOp(clock)));
}

// ---------------------------------------------------------------- helpers

fn text_of(v: &Value) -> Option<String> {
    match v {
        Value::String(s) => Some(s.trim().to_string()),
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(b.to_string()),
        _ => None,
    }
}

/// A list value: an array of strings, or one string split at “、，, ”.
fn list_of(v: &Value) -> Option<Vec<String>> {
    match v {
        Value::Array(a) => a.iter().map(text_of).collect(),
        Value::String(s) => Some(
            s.split(['、', '，', ',', ' '])
                .map(str::trim)
                .filter(|x| !x.is_empty())
                .map(String::from)
                .collect(),
        ),
        Value::Null => Some(Vec::new()),
        _ => None,
    }
}

/// A yes/no value: JSON booleans, the codes, or the given Chinese words.
fn flag(v: &Value, yes: &[&str], no: &[&str]) -> Option<bool> {
    if let Value::Bool(b) = v {
        return Some(*b);
    }
    let s = text_of(v)?;
    if s == "true" || yes.contains(&s.as_str()) {
        Some(true)
    } else if s == "false" || no.contains(&s.as_str()) {
        Some(false)
    } else {
        None
    }
}

fn on_off(b: bool) -> &'static str {
    if b { ON } else { OFF }
}

// ---------------------------------------------------------------- card text (request language)

fn on_off_card(b: bool) -> String {
    if b {
        t!("channels.draft.value.on")
    } else {
        t!("channels.draft.value.off")
    }
}

fn participation_mode_card(mode: steve_types::ParticipationMode) -> String {
    match mode {
        steve_types::ParticipationMode::Active => t!("channels.draft.value.active"),
        steve_types::ParticipationMode::Record => t!("channels.draft.value.record"),
        steve_types::ParticipationMode::Off => t!("channels.draft.value.mode_off"),
    }
}

fn parse_participation_mode(v: &Value, said: &str) -> Option<steve_types::ParticipationMode> {
    if let Some(code) = steve_types::ParticipationMode::parse(v.as_str().unwrap_or("")) {
        return Some(code);
    }
    let trimmed = said.trim();
    match trimmed {
        s if s == WORKING || s.eq_ignore_ascii_case("active") => {
            Some(steve_types::ParticipationMode::Active)
        }
        s if s == RECORD_ONLY || s.eq_ignore_ascii_case("record") => {
            Some(steve_types::ParticipationMode::Record)
        }
        s if s == OFF_MODE || s.eq_ignore_ascii_case("off") => {
            Some(steve_types::ParticipationMode::Off)
        }
        _ => None,
    }
}

fn reveal_card(b: bool) -> String {
    if b {
        t!("channels.draft.value.reveal")
    } else {
        t!("channels.draft.value.hide")
    }
}

/// A `disclosure` code as the card shows it.
fn level_card(code: &str) -> String {
    match code {
        "public" => t!("channels.draft.value.level_public"),
        "conclusion" => t!("channels.draft.value.level_conclusion"),
        "reasoning" => t!("channels.draft.value.level_reasoning"),
        "never" => t!("channels.draft.value.level_never"),
        _ => code.to_string(),
    }
}

/// A `memory_scope` code as the card shows it.
fn scope_card(code: &str) -> String {
    match code {
        "space" => t!("channels.draft.value.scope_space"),
        "persona" => t!("channels.draft.value.scope_persona"),
        _ => code.to_string(),
    }
}

/// The card label of `reveal.<key>`.
fn reveal_label(key: &str) -> String {
    match key {
        "name" => t!("channels.draft.label.reveal_name"),
        "role" => t!("channels.draft.label.reveal_role"),
        "ai" => t!("channels.draft.label.reveal_ai"),
        "steve" => t!("channels.draft.label.reveal_steve"),
        _ => t!("channels.draft.label.reveal_owner"),
    }
}

fn appended_card(added: &str) -> String {
    t!("channels.draft.value.appended", text = show(added))
}

/// The card's “参数不对：<field>”, worded like the API error.
fn invalid_card(field: &str) -> String {
    ApiError::invalid(field).to_string()
}

fn on_off_flag(v: &Value) -> Option<bool> {
    flag(
        v,
        &[ON, "开启", "打开", "启用", "是"],
        &[OFF, "关闭", "停用", "否"],
    )
}

/// The code of an enum value given as code or Chinese label.
fn code_of(table: &[(&'static str, &'static str)], s: &str) -> Option<&'static str> {
    table
        .iter()
        .find(|(c, l)| *c == s || *l == s)
        .map(|(c, _)| *c)
}

fn label_of(table: &[(&'static str, &'static str)], code: &str) -> String {
    table
        .iter()
        .find(|(c, _)| *c == code)
        .map_or_else(|| code.to_string(), |(_, l)| (*l).to_string())
}

fn labels(table: &[(&'static str, &'static str)]) -> Vec<&'static str> {
    table.iter().map(|(_, l)| *l).collect()
}

/// changes.ts `appended`: the model sends the full new text; if it does not start with the old one,
/// it is what to add.
fn appended(old: &str, new: &str) -> String {
    let new = new.trim();
    if old.is_empty() || new.starts_with(old) {
        new.to_string()
    } else {
        format!("{old}\n{new}")
    }
}

fn utf16_len(s: &str) -> usize {
    s.encode_utf16().count()
}

fn not_recognized(label: &str, said: &str) -> Change {
    Change::new(
        label,
        "—",
        t!("channels.draft.value.unrecognized", said = show(said)),
    )
}

fn refused(label: &str, from: impl Into<String>, why: &str) -> Change {
    Change::new(label, from, t!("channels.draft.value.refused", why = why))
}

/// A domain error as a refusal reason; storage errors stay errors.
fn reason(e: ApiError) -> ApiResult<String> {
    match e {
        ApiError::Internal(_) | ApiError::Unauthenticated => Err(e),
        e => Ok(e.to_string()),
    }
}

/// Preview lines and the patch being built for one target. A key set twice keeps the last value
/// and the last line.
#[derive(Default)]
struct Lines {
    changes: Vec<Change>,
    patch: Map<String, Value>,
}

impl Lines {
    fn line(&mut self, c: Change) {
        self.changes.retain(|x| x.label != c.label);
        self.changes.push(c);
    }
    fn set(&mut self, key: &str, v: Value, c: Change) {
        self.patch.insert(key.into(), v);
        self.line(c);
    }
    fn other(&mut self, op: &Value) {
        self.changes.push(Change::new(
            t!("channels.draft.label.unrecognized"),
            "—",
            show(&op.to_string()),
        ));
    }
}

/// `(key, value)` of a `set` op; `None` for anything else.
fn set_of(op: &Value) -> Option<(&str, &Value)> {
    (op["op"] == "set").then(|| (op["key"].as_str().unwrap_or(""), &op["value"]))
}

fn viewer(cx: &OpCx) -> Viewer {
    Viewer::bare(cx.ws, cx.actor)
}

/// A Bot of the workspace by exact name or id (never a guess).
fn find_bot(r: &mut impl Read, ws: &str, said: &str) -> ApiResult<Option<String>> {
    Ok(steve_store::BotRows(r).resolve_name(ws, said.trim())?)
}

fn bot_name(r: &mut impl Read, id: &str) -> String {
    steve_store::BotRows(r)
        .name(id)
        .ok()
        .flatten()
        .unwrap_or_else(|| id.to_string())
}

/// A live persona of the workspace by exact name or id.
fn find_persona(
    r: &mut impl steve_store::Read,
    ws: &str,
    said: &str,
) -> ApiResult<Option<PersonaRow>> {
    let said = said.trim();
    Ok(personas::list(r, ws)?
        .into_iter()
        .find(|p| p.id == said || p.name == said))
}

/// Tag ids by exact name or id; `Err(name)` for the first one not found.
fn find_tags(
    c: &mut impl Read,
    ws: &str,
    said: &[String],
) -> ApiResult<Result<Vec<String>, String>> {
    let mut out = Vec::new();
    for s in said {
        let id = steve_store::TagRows(c).resolve_name(ws, s)?;
        match id {
            Some(id) if !out.contains(&id) => out.push(id),
            Some(_) => {}
            None => return Ok(Err(s.clone())),
        }
    }
    Ok(Ok(out))
}

/// Tag names for the prompt (`card = false`, Chinese) or the card.
fn tag_names(c: &mut impl Read, ids: &[String], card: bool) -> String {
    let names: Vec<String> = ids
        .iter()
        .map(|id| {
            steve_store::TagRows(c)
                .name(id)
                .ok()
                .flatten()
                .unwrap_or_else(|| id.clone())
        })
        .collect();
    match (names.is_empty(), card) {
        (true, false) => "无".into(),
        (true, true) => t!("channels.draft.value.none"),
        (false, false) => names.join("、"),
        (false, true) => names.join(&t!("channels.draft.list_sep")),
    }
}

// ---------------------------------------------------------------- rules in words

fn hhmm(m: u32) -> String {
    format!("{:02}:{:02}", m / 60, m % 60)
}

fn party_name(c: &mut impl Read, id: &str) -> String {
    steve_store::parties::Parties::new(c)
        .name(id)
        .ok()
        .flatten()
        .unwrap_or_else(|| id.to_string())
}

fn when_text(c: &mut impl Read, w: &When, mode: Mode) -> String {
    let own = mode == Mode::Own;
    match w {
        When::MentionOrDm if own => "@你 或私聊你".into(),
        When::MentionOrDm => "被 @ 或私聊".into(),
        When::Mention if own => "@你".into(),
        When::Mention => "被 @".into(),
        When::Dm if own => "私聊你".into(),
        When::Dm => "私聊".into(),
        When::ReplyToMe => "回复了它的消息".into(),
        When::Keyword { words } => format!(
            "消息包含{}",
            words.iter().map(|w| format!("「{w}」")).collect::<String>()
        ),
        When::Intent { text } => format!("AI 判断是「{text}」"),
        When::Member { parties, teams } => {
            let names: Vec<String> = parties
                .iter()
                .chain(teams)
                .map(|id| party_name(c, id))
                .collect();
            format!("{} 发言", names.join("、"))
        }
        When::External => "外部成员发言".into(),
        When::Hours {
            outside,
            start,
            end,
            ..
        } => format!(
            "{}（{}–{}）",
            if *outside {
                "工作时间外"
            } else {
                "工作时间内"
            },
            hhmm(*start),
            hhmm(*end)
        ),
        When::All => "全部消息".into(),
        When::OtherGroup => "其他群消息".into(),
    }
}

/// A rule list in words, for the prompt (always Chinese): “被 @ 或私聊时直接回复；其他只记录”.
/// The card shows [`rules_card`].
pub fn describe_rules(c: &mut impl Read, rules: &[Rule], mode: Mode) -> String {
    if rules.is_empty() {
        return "没有规则（全部只记录）".into();
    }
    rules
        .iter()
        .enumerate()
        .map(|(i, r)| {
            let act = rules::action_label(r.act);
            match &r.when {
                When::All if i > 0 => format!("其他{act}"),
                When::All | When::OtherGroup => format!("{}{act}", when_text(c, &r.when, mode)),
                w => format!("{}时{act}", when_text(c, w, mode)),
            }
        })
        .collect::<Vec<_>>()
        .join("；")
}

fn act_card(a: rules::Act) -> String {
    match a {
        rules::Act::Reply => t!("channels.rules.act.reply"),
        rules::Act::Draft => t!("channels.rules.act.draft"),
        rules::Act::Record => t!("channels.rules.act.record"),
        rules::Act::CreateItem => t!("channels.rules.act.create_item"),
        rules::Act::Handoff => t!("channels.rules.act.handoff"),
    }
}

/// [`when_text`] in the request's language.
fn when_card(c: &mut impl Read, w: &When, mode: Mode) -> String {
    let own = mode == Mode::Own;
    match w {
        When::MentionOrDm if own => t!("channels.rules.when.mention_or_dm_own"),
        When::MentionOrDm => t!("channels.rules.when.mention_or_dm"),
        When::Mention if own => t!("channels.rules.when.mention_own"),
        When::Mention => t!("channels.rules.when.mention"),
        When::Dm if own => t!("channels.rules.when.dm_own"),
        When::Dm => t!("channels.rules.when.dm"),
        When::ReplyToMe => t!("channels.rules.when.reply_to_me"),
        When::Keyword { words } => t!(
            "channels.rules.when.keyword",
            words = words
                .iter()
                .map(|w| t!("channels.rules.when.keyword_word", word = w))
                .collect::<String>()
        ),
        When::Intent { text } => t!("channels.rules.when.intent", text = text),
        When::Member { parties, teams } => {
            let names: Vec<String> = parties
                .iter()
                .chain(teams)
                .map(|id| party_name(c, id))
                .collect();
            t!(
                "channels.rules.when.member",
                names = names.join(&t!("channels.draft.list_sep"))
            )
        }
        When::External => t!("channels.rules.when.external"),
        When::Hours {
            outside,
            start,
            end,
            ..
        } => {
            let (start, end) = (hhmm(*start), hhmm(*end));
            if *outside {
                t!(
                    "channels.rules.when.outside_hours",
                    start = start,
                    end = end
                )
            } else {
                t!("channels.rules.when.inside_hours", start = start, end = end)
            }
        }
        When::All => t!("channels.rules.when.all"),
        When::OtherGroup => t!("channels.rules.when.other_group"),
    }
}

/// [`describe_rules`] in the request's language, for the card.
fn rules_card(c: &mut impl Read, rules: &[Rule], mode: Mode) -> String {
    if rules.is_empty() {
        return t!("channels.rules.none");
    }
    rules
        .iter()
        .enumerate()
        .map(|(i, r)| {
            let act = act_card(r.act);
            match &r.when {
                When::All if i > 0 => t!("channels.rules.line.other", act = act),
                When::All | When::OtherGroup => t!(
                    "channels.rules.line.plain",
                    when = when_card(c, &r.when, mode),
                    act = act
                ),
                w => t!(
                    "channels.rules.line.when",
                    when = when_card(c, w, mode),
                    act = act
                ),
            }
        })
        .collect::<Vec<_>>()
        .join(&t!("channels.rules.sep"))
}

/// A contact or team by id, or by exact name or alias (case-insensitive); `None` when there is
/// none or more than one.
fn find_party(c: &mut impl Read, ws: &str, ty: &str, said: &str) -> ApiResult<Option<String>> {
    let rows = steve_store::parties::current_names(c, ws, ty)?;
    if let Some(party) = rows.iter().find(|party| party.id == said) {
        return Ok(Some(party.id.clone()));
    }
    let want = said.trim().to_lowercase();
    let hits: Vec<&String> = rows
        .iter()
        .filter(|party| {
            party.name.to_lowercase() == want
                || party.aliases.iter().any(|a| a.to_lowercase() == want)
        })
        .map(|party| &party.id)
        .collect();
    Ok((hits.len() == 1).then(|| hits[0].clone()))
}

enum Checked {
    /// The normalized rules to store, and in words.
    Ok(Value, String),
    /// A name (or the whole value) that was not recognized.
    Unknown(String),
    /// The domain refused it (the same checks as `PATCH /spaces`).
    Refused(String),
}

/// The model's rules → names in `member` resolved → validated like `PATCH /spaces/:id`
/// (`rules::parse` for the account's mode, then `rules::check_refs`).
fn check_rules(r: &mut impl Read, ws: &str, mode: Mode, raw: &Value) -> ApiResult<Checked> {
    let mut v = match raw {
        Value::String(s) => match serde_json::from_str::<Value>(s) {
            Ok(v) => v,
            Err(_) => return Ok(Checked::Unknown(s.clone())),
        },
        v => v.clone(),
    };
    let Some(items) = v.as_array_mut() else {
        return Ok(Checked::Unknown(raw.to_string()));
    };
    for rule in items.iter_mut() {
        if rule["when"]["kind"] != "member" {
            continue;
        }
        for (key, ty) in [("parties", "contact"), ("teams", "team")] {
            let Some(xs) = rule["when"][key].as_array().cloned() else {
                continue;
            };
            let mut ids = Vec::new();
            for x in xs {
                let said = text_of(&x).unwrap_or_default();
                match find_party(r, ws, ty, &said)? {
                    Some(id) => ids.push(Value::String(id)),
                    None => return Ok(Checked::Unknown(said)),
                }
            }
            rule["when"][key] = Value::Array(ids);
        }
    }
    let parsed = match rules::parse(&v, mode) {
        Ok(p) => p,
        Err(e) => return Ok(Checked::Refused(reason(e)?)),
    };
    if let Err(e) = rules::check_refs(r, ws, &parsed) {
        return Ok(Checked::Refused(reason(e)?));
    }
    Ok(Checked::Ok(
        rules::to_value(&parsed),
        rules_card(r, &parsed, mode),
    ))
}

/// Stored rules in words (leniently loaded, like the pipeline reads them), for the prompt
/// (`card = false`, Chinese) or the card.
fn rules_text(c: &mut impl Read, v: &Value, mode: Mode, card: bool) -> String {
    let rules = rules::load(v, mode);
    if card {
        rules_card(c, &rules, mode)
    } else {
        describe_rules(c, &rules, mode)
    }
}

// ---------------------------------------------------------------- space

/// What an account is called (display name, else its handle).
fn account_name(r: &mut impl Read, ws: &str, conn: &str) -> ApiResult<String> {
    let Some(owner) = steve_store::connections::owner(r, ws, conn)? else {
        return Ok(conn.to_string());
    };
    Ok(steve_store::accounts::display_name(r, &owner.account)?.unwrap_or_else(|| conn.to_string()))
}

/// The shared title, with the unnamed-DM fallback translated for the settings card.
fn space_name_card(r: &mut impl steve_store::Read, s: &SpaceRow) -> ApiResult<String> {
    let name = spaces::display_title(r, s)?;
    Ok(
        if s.kind == "dm" && s.name.trim().is_empty() && name == spaces::DM_FALLBACK {
            t!("channels.draft.dm")
        } else {
            name
        },
    )
}

/// `item_defaults` with every key present.
fn item_defaults(v: &Value) -> Value {
    json!({
        "tags": v.get("tags").cloned().filter(Value::is_array).unwrap_or_else(|| json!([])),
        "project_id": v.get("project_id").cloned().unwrap_or(Value::Null),
        "bot_id": v.get("bot_id").cloned().unwrap_or(Value::Null),
    })
}

/// A space as the draft sees it.
struct SpaceNow {
    row: SpaceRow,
    set: spaces::SpaceSettings,
    mode: Mode,
    account: String,
    /// The persona bound to the space itself.
    binding: Option<String>,
    persona: Option<bindings::PersonaRef>,
    account_rules: Value,
}

impl SpaceNow {
    fn load(r: &mut impl Read, viewer: &Viewer, id: &str) -> ApiResult<Self> {
        let row = spaces::checked_space(r, viewer, id)?;
        spaces::writable(&row)?;
        let set = spaces::settings(r, id)?;
        let mode = bindings::connection_account(r, &viewer.ws, &row.connection_id)?.1;
        let account_rules = spaces::channel_settings(r, &viewer.ws, &row.connection_id)?
            .map(|x| x.rules)
            .unwrap_or_else(|| match mode {
                Mode::Bot => spaces::default_bot_rules(),
                Mode::Own => spaces::default_self_rules(),
            });
        Ok(Self {
            account: account_name(r, &viewer.ws, &row.connection_id)?,
            binding: bindings::space_binding(r, &row)?,
            persona: bindings::space_persona(r, &row)?,
            row,
            set,
            mode,
            account_rules,
        })
    }

    /// The persona for the prompt (`card = false`, Chinese) or the card.
    fn persona_text(&self, card: bool) -> String {
        match (&self.persona, self.mode, card) {
            (_, Mode::Own, false) => YOU.into(),
            (_, Mode::Own, true) => t!("channels.draft.value.you"),
            (Some(p), _, false) if p.inherited == Some(true) => format!("{FOLLOW}（{}）", p.name),
            (Some(p), _, true) if p.inherited == Some(true) => {
                t!("channels.draft.value.follow_with", what = p.name)
            }
            (Some(p), _, _) => p.name.clone(),
            (None, _, false) => FOLLOW.into(),
            (None, _, true) => t!("channels.draft.value.follow"),
        }
    }

    /// The rules for the prompt (`card = false`, Chinese) or the card.
    fn rules_text(&self, c: &mut impl Read, card: bool) -> String {
        match (&self.set.rules, card) {
            (Some(v), _) => rules_text(c, v, self.mode, card),
            (None, false) => format!(
                "{FOLLOW}（{}）",
                rules_text(c, &self.account_rules, self.mode, false)
            ),
            (None, true) => t!(
                "channels.draft.value.follow_with",
                what = rules_text(c, &self.account_rules, self.mode, true)
            ),
        }
    }
}

fn space_revision(r: &mut impl Read, ws: &str, id: &str) -> ApiResult<Option<i64>> {
    if steve_store::channel_spaces::rows::get_in_workspace(r, ws, id)?.is_none() {
        return Ok(None);
    }
    Ok(steve_store::channel_spaces::preferences::settings(r, id)?.map(|s| s.revision))
}

// Field labels of the prompt (Chinese); the card's labels are `channels.draft.label.*`.
const L_PARTICIPATION: &str = "参与方式";
const L_RULES: &str = "响应规则";
const L_MEMORY: &str = "记忆";
const L_COLLAB: &str = "和其他机器人协作";

/// `target.kind = "space"`.
struct SpaceTarget;

impl DraftTarget for SpaceTarget {
    fn prepare(
        &self,
        _store: &steve_store::Store,
        r: &mut steve_store::R<'_>,
        viewer: &Viewer,
        id: Option<&str>,
    ) -> ApiResult<Prepared> {
        let id = id.ok_or_else(|| ApiError::invalid("target.id"))?;
        let s = SpaceNow::load(r, viewer, id)?;
        let name = spaces::display_title(r, &s.row)?;
        let mut fields = Vec::new();
        if s.mode == Mode::Bot {
            fields.push(FieldSpec::new(
                "persona",
                "在这里说话的对外身份（身份的名字；跟随账号写“跟随账号”）",
                "ref",
                json!(s.persona_text(false)),
            ));
        }
        fields.extend([
            FieldSpec::new(
                "participation_mode",
                L_PARTICIPATION,
                "enum",
                json!(match s.set.participation_mode {
                    steve_types::ParticipationMode::Active => WORKING,
                    steve_types::ParticipationMode::Record => RECORD_ONLY,
                    steve_types::ParticipationMode::Off => OFF_MODE,
                }),
            )
            .values(&[WORKING, RECORD_ONLY, OFF_MODE]),
            FieldSpec::new(
                "rules",
                &format!("{L_RULES}（{RULES_FORMAT}；跟随账号写 null）"),
                "list",
                json!({ "本群": s.set.rules, "生效": s.set.rules.clone().unwrap_or_else(|| s.account_rules.clone()), "说明": s.rules_text(r, false) }),
            ),
            FieldSpec::new(
                "disclosure",
                DISCLOSURE_LABEL,
                "enum",
                json!(label_of(&LEVELS, &s.set.disclosure)),
            )
            .values(&labels(&LEVELS)),
            FieldSpec::new(
                "memory_scope",
                L_MEMORY,
                "enum",
                json!(label_of(&SCOPES, &s.set.memory_scope)),
            )
            .values(&labels(&SCOPES)),
            FieldSpec::new("collab", L_COLLAB, "enum", json!(on_off(s.set.collab)))
                .values(&[ON, OFF]),
            FieldSpec::new(
                "item_defaults.tags",
                "从这里建的事项默认带的标签（标签名）",
                "list",
                json!(tag_names(r, &tags_of(&s.set.item_defaults), false)),
            ),
            FieldSpec::new("duty", "这个群的职责（自由文本）", "text", json!(s.set.duty)),
        ]);
        Ok(Prepared {
            target_id: Some(id.to_string()),
            revision: Some(s.set.revision),
            title: t!(
                "channels.draft.title.space",
                name = space_name_card(r, &s.row)?
            ),
            href: format!("#/channels/space/{id}"),
            subject: format!("the chat space \"{name}\" of the account \"{}\"", s.account),
            fields,
            ops: vec![],
            free_text: Some("duty".into()),
            context: Value::Null,
        })
    }

    fn plan(
        &self,
        _store: &steve_store::Store,
        r: &mut steve_store::R<'_>,
        viewer: &Viewer,
        p: &Prepared,
        raw: Vec<Value>,
    ) -> ApiResult<Plan> {
        let id = p.target_id.as_deref().unwrap_or("");
        let s = SpaceNow::load(r, viewer, id)?;
        let ws = &viewer.ws;
        let mut d = Lines::default();
        let l_persona = t!("channels.draft.label.persona");
        let l_participation = t!("channels.draft.label.participation_mode");
        let l_rules = t!("channels.draft.label.rules");
        let l_disclosure = t!("channels.draft.label.disclosure");
        let l_memory = t!("channels.draft.label.memory");
        let l_collab = t!("channels.draft.label.collab");
        let l_tags = t!("channels.draft.label.tags");
        let l_duty = t!("channels.draft.label.duty");
        for op in raw {
            let Some((key, v)) = set_of(&op) else {
                d.other(&op);
                continue;
            };
            let said = text_of(v).unwrap_or_default();
            match key {
                "persona" if s.mode == Mode::Own => {
                    d.line(refused(
                        &l_persona,
                        t!("channels.draft.value.you"),
                        &t!("channels.error.self_no_persona"),
                    ));
                }
                "persona" if v.is_null() || said.is_empty() || said == FOLLOW => {
                    if s.binding.is_some() {
                        d.set(
                            "persona_id",
                            Value::Null,
                            Change::new(
                                &l_persona,
                                s.persona_text(true),
                                t!("channels.draft.value.follow"),
                            ),
                        );
                    }
                }
                "persona" => match find_persona(r, ws, &said)? {
                    Some(per) if s.binding.as_deref() != Some(per.id.as_str()) => d.set(
                        "persona_id",
                        json!(per.id),
                        Change::new(&l_persona, s.persona_text(true), per.name),
                    ),
                    Some(_) => {}
                    None => d.line(not_recognized(&l_persona, &said)),
                },
                "participation_mode" => match parse_participation_mode(v, &said) {
                    Some(mode) if mode != s.set.participation_mode => d.set(
                        "participation_mode",
                        json!(mode.code()),
                        Change::new(
                            &l_participation,
                            participation_mode_card(s.set.participation_mode),
                            participation_mode_card(mode),
                        ),
                    ),
                    Some(_) => {}
                    None => d.line(not_recognized(&l_participation, &said)),
                },
                "rules" => {
                    if let Some(f) = &s.set.flow_id {
                        let why = t!(
                            "channels.error.space_is_flow",
                            flow = steve_flow::flows::name_of(r, f)?
                        );
                        d.line(refused(&l_rules, s.rules_text(r, true), &why));
                        continue;
                    }
                    if v.is_null() || said == FOLLOW {
                        if s.set.rules.is_some() {
                            let to = t!(
                                "channels.draft.value.follow_with",
                                what = rules_text(r, &s.account_rules, s.mode, true)
                            );
                            d.set(
                                "rules",
                                Value::Null,
                                Change::new(&l_rules, s.rules_text(r, true), to),
                            );
                        }
                        continue;
                    }
                    match check_rules(r, ws, s.mode, v)? {
                        Checked::Ok(rules, to) => {
                            if s.set.rules.as_ref() != Some(&rules) {
                                d.set(
                                    "rules",
                                    rules,
                                    Change::new(&l_rules, s.rules_text(r, true), to),
                                );
                            }
                        }
                        Checked::Unknown(x) => d.line(not_recognized(&l_rules, &x)),
                        Checked::Refused(why) => {
                            d.line(refused(&l_rules, s.rules_text(r, true), &why))
                        }
                    }
                }
                "disclosure" => match code_of(&LEVELS, &said) {
                    Some(l) if l != s.set.disclosure => d.set(
                        "disclosure",
                        json!(l),
                        Change::new(&l_disclosure, level_card(&s.set.disclosure), level_card(l)),
                    ),
                    Some(_) => {}
                    None => d.line(not_recognized(&l_disclosure, &said)),
                },
                "memory_scope" => match code_of(&SCOPES, &said) {
                    Some(m) if m != s.set.memory_scope => d.set(
                        "memory_scope",
                        json!(m),
                        Change::new(&l_memory, scope_card(&s.set.memory_scope), scope_card(m)),
                    ),
                    Some(_) => {}
                    None => d.line(not_recognized(&l_memory, &said)),
                },
                "collab" => match on_off_flag(v) {
                    Some(b) if b != s.set.collab => d.set(
                        "collab",
                        json!(b),
                        Change::new(&l_collab, on_off_card(s.set.collab), on_off_card(b)),
                    ),
                    Some(_) => {}
                    None => d.line(not_recognized(&l_collab, &said)),
                },
                "item_defaults.tags" => {
                    let Some(names) = list_of(v) else {
                        d.line(not_recognized(&l_tags, &v.to_string()));
                        continue;
                    };
                    let old = tags_of(&s.set.item_defaults);
                    match find_tags(r, ws, &names)? {
                        Ok(ids) if ids.len() > 20 => d.line(refused(
                            &l_tags,
                            tag_names(r, &old, true),
                            &invalid_card("item_defaults.tags"),
                        )),
                        Ok(ids) if ids != old => {
                            let mut defaults = item_defaults(&s.set.item_defaults);
                            defaults["tags"] = json!(ids);
                            d.set(
                                "item_defaults",
                                defaults,
                                Change::new(
                                    &l_tags,
                                    tag_names(r, &old, true),
                                    tag_names(r, &ids, true),
                                ),
                            );
                        }
                        Ok(_) => {}
                        Err(name) => d.line(not_recognized(&l_tags, &name)),
                    }
                }
                "duty" => {
                    let new = appended(&s.set.duty, &said);
                    if said.is_empty() || new == s.set.duty {
                        continue;
                    }
                    if utf16_len(&new) > DUTY_MAX {
                        d.line(refused(&l_duty, show(&s.set.duty), &invalid_card("duty")));
                        continue;
                    }
                    let added = new.strip_prefix(s.set.duty.as_str()).unwrap_or(&new).trim();
                    let line = Change::new(&l_duty, show(&s.set.duty), appended_card(added));
                    d.set("duty", json!(new), line);
                }
                _ => d.other(&op),
            }
        }
        let mut plan = Plan {
            ops: vec![],
            changes: d.changes,
        };
        if !d.patch.is_empty() {
            plan.ops
                .push(json!({ "op": OP_SPACE, "space_id": id, "patch": d.patch }));
        }
        Ok(plan)
    }

    fn revision(
        &self,
        _store: &steve_store::Store,
        r: &mut steve_store::W<'_>,
        ws: &str,
        id: &str,
    ) -> ApiResult<Option<i64>> {
        space_revision(r, ws, id)
    }

    fn candidates(
        &self,
        _store: &steve_store::Store,
        r: &mut steve_store::R<'_>,
        viewer: &Viewer,
    ) -> ApiResult<Vec<Candidate>> {
        space_candidates(r, viewer)
    }
}

fn space_candidates(r: &mut impl Read, viewer: &Viewer) -> ApiResult<Vec<Candidate>> {
    let mut out = Vec::new();
    for s in spaces::list(r, viewer, None, None)? {
        if s.status != "active" {
            continue;
        }
        out.push(Candidate {
            code: format!("space:{}", s.id),
            label: format!(
                "{}（{}）",
                spaces::display_title(r, &s)?,
                account_name(r, &viewer.ws, &s.connection_id)?
            ),
        });
    }
    Ok(out)
}

fn tags_of(defaults: &Value) -> Vec<String> {
    defaults["tags"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|x| x.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default()
}

/// The prototype's `bestSpace` as an ordering hint for `pickTarget`: spaces whose name (without a
/// trailing “群”) shares a piece of at least 2 characters with the request, longest piece first.
/// The model still picks; `prepare` checks the pick.
pub fn space_hints(
    store: &steve_store::Store,
    viewer: &Viewer,
    request: &str,
) -> ApiResult<Vec<Candidate>> {
    store.read(|r| {
        let score = |name: &str| -> usize {
            let core: Vec<char> = name.strip_suffix('群').unwrap_or(name).chars().collect();
            let mut best = 0;
            for i in 0..core.len() {
                for j in (i + 2)..=core.len() {
                    let piece: String = core[i..j].iter().collect();
                    if request.contains(&piece) {
                        best = best.max(j - i);
                    }
                }
            }
            best
        };
        let mut scored: Vec<(usize, Candidate)> = space_candidates(r, viewer)?
            .into_iter()
            .filter_map(|cand| {
                let id = cand.code.strip_prefix("space:")?;
                let name = steve_store::channel_spaces::rows::get(r, id).ok()??.name;
                let n = score(&name);
                (n >= 2).then_some((n, cand))
            })
            .collect();
        scored.sort_by_key(|s| std::cmp::Reverse(s.0));
        Ok(scored.into_iter().map(|(_, c)| c).collect())
    })
}

fn parse_space_patch(v: &Value) -> ApiResult<SpacePatch> {
    serde_json::from_value(v.clone()).map_err(|_| ApiError::invalid("patch"))
}

/// `chan.space.patch {space_id, patch}`: `PATCH /spaces/:id` in the changeset's transaction.
struct SpaceOp(Arc<dyn Clock>);

impl ChangeOp for SpaceOp {
    fn validate(&self, w: &mut steve_store::W<'_>, cx: &OpCx, op: &Value) -> ApiResult<()> {
        parse_space_patch(&op["patch"])?.check()?;
        let s = spaces::checked_space(w, &viewer(cx), op["space_id"].as_str().unwrap_or(""))?;
        spaces::writable(&s)?;
        Ok(())
    }

    fn apply(&self, w: &mut steve_store::W<'_>, cx: &OpCx, op: &Value) -> ApiResult<Value> {
        let id = op["space_id"].as_str().unwrap_or("");
        let v = viewer(cx);
        let s = spaces::checked_space(w, &v, id)?;
        spaces::writable(&s)?;
        let set = spaces::settings(w, id)?;
        let mut before = Map::new();
        for key in op["patch"].as_object().into_iter().flat_map(|m| m.keys()) {
            let old = match key.as_str() {
                "persona_id" => json!(bindings::space_binding(w, &s)?),
                "duty" => json!(set.duty),
                "rules" => json!(set.rules),
                "participation_mode" => json!(set.participation_mode.code()),
                "item_intake" => json!(set.item_intake.code()),
                "collab" => json!(set.collab),
                "memory_scope" => json!(set.memory_scope),
                "disclosure" => json!(set.disclosure),
                "item_defaults" => item_defaults(&set.item_defaults),
                _ => continue,
            };
            before.insert(key.clone(), old);
        }
        spaces::patch(w, &v, id, &parse_space_patch(&op["patch"])?, self.0.now())?;
        Ok(json!({ "fields": before, "configured": set.configured }))
    }

    fn undo(
        &self,
        w: &mut steve_store::W<'_>,
        cx: &OpCx,
        op: &Value,
        before: &Value,
    ) -> ApiResult<()> {
        let id = op["space_id"].as_str().unwrap_or("");
        let v = viewer(cx);
        let now = self.0.now();
        spaces::patch(w, &v, id, &parse_space_patch(&before["fields"])?, now)?;
        if before["configured"] == false {
            steve_store::channel_spaces::preferences::clear_configured(w, id, now)?;
        }
        Ok(())
    }
}

// ---------------------------------------------------------------- persona

fn reveal_of(r: &Reveal, key: &str) -> bool {
    match key {
        "name" => r.name,
        "role" => r.role,
        "ai" => r.ai,
        "steve" => r.steve,
        _ => r.owner,
    }
}

fn reveal_text(b: bool) -> &'static str {
    if b { REVEAL } else { HIDE }
}

fn or_none(s: &str) -> String {
    if s.is_empty() {
        t!("channels.draft.value.none")
    } else {
        show(s)
    }
}

/// `target.kind = "persona"`.
struct PersonaTarget;

impl DraftTarget for PersonaTarget {
    fn prepare(
        &self,
        _store: &steve_store::Store,
        r: &mut steve_store::R<'_>,
        viewer: &Viewer,
        id: Option<&str>,
    ) -> ApiResult<Prepared> {
        let id = id.ok_or_else(|| ApiError::invalid("target.id"))?;
        let p = personas::own(r, &viewer.ws, id)?;
        let mut fields = vec![
            FieldSpec::new("name", "名字（1–20 字）", "text", json!(p.name)),
            FieldSpec::new(
                "bot",
                "背后的 Bot（Bot 的名字）",
                "ref",
                json!(bot_name(r, &p.bot_id)),
            ),
            FieldSpec::new("intro", "自我介绍（≤400 字）", "text", json!(p.intro)),
            FieldSpec::new(
                "soul",
                "口吻、性格、说话方式（自由文本）",
                "text",
                json!(p.soul),
            ),
        ];
        for (k, l) in REVEALS {
            fields.push(
                FieldSpec::new(
                    &format!("reveal.{k}"),
                    &format!("被问到时是否透露：{l}"),
                    "enum",
                    json!(reveal_text(reveal_of(&p.reveal, k))),
                )
                .values(&[REVEAL, HIDE]),
            );
        }
        fields.push(FieldSpec::new(
            "signature",
            "签名（追加在每条消息末尾，≤60 字）",
            "text",
            json!(p.signature),
        ));
        Ok(Prepared {
            target_id: Some(p.id.clone()),
            revision: Some(p.revision),
            title: t!("channels.draft.title.persona", name = p.name),
            href: format!("#/channels/personas/{}", p.id),
            subject: format!(
                "the outward persona \"{}\" (how Steve presents itself in chats)",
                p.name
            ),
            fields,
            ops: vec![],
            free_text: Some("soul".into()),
            context: Value::Null,
        })
    }

    fn plan(
        &self,
        _store: &steve_store::Store,
        r: &mut steve_store::R<'_>,
        viewer: &Viewer,
        prep: &Prepared,
        raw: Vec<Value>,
    ) -> ApiResult<Plan> {
        let p = personas::own(r, &viewer.ws, prep.target_id.as_deref().unwrap_or(""))?;
        let mut d = Lines::default();
        let mut reveal = Map::new();
        for op in raw {
            let Some((key, v)) = set_of(&op) else {
                d.other(&op);
                continue;
            };
            let said = text_of(v).unwrap_or_default();
            if let Some((k, _)) = key
                .strip_prefix("reveal.")
                .and_then(|k| REVEALS.iter().find(|(x, _)| *x == k))
            {
                let label = reveal_label(k);
                match flag(v, &[REVEAL, "是", "说"], &[HIDE, "否", "不说", "不透露"]) {
                    Some(b) if b != reveal_of(&p.reveal, k) => {
                        reveal.insert((*k).into(), json!(b));
                        d.line(Change::new(
                            label,
                            reveal_card(reveal_of(&p.reveal, k)),
                            reveal_card(b),
                        ));
                    }
                    Some(_) => {
                        reveal.remove(*k);
                        d.changes.retain(|x| x.label != label);
                    }
                    None => d.line(not_recognized(&label, &said)),
                }
                continue;
            }
            match key {
                "name" => {
                    let l_name = t!("channels.draft.label.name");
                    if !(1..=20).contains(&utf16_len(&said)) {
                        d.line(not_recognized(&l_name, &said));
                    } else if said != p.name {
                        d.set(
                            "name",
                            json!(said),
                            Change::new(l_name, &p.name, said.clone()),
                        );
                    }
                }
                "bot" => {
                    let l_bot = t!("channels.draft.label.bot");
                    match find_bot(r, &viewer.ws, &said)? {
                        Some(b) if b != p.bot_id => d.set(
                            "bot_id",
                            json!(b),
                            Change::new(l_bot, bot_name(r, &p.bot_id), bot_name(r, &b)),
                        ),
                        Some(_) => {}
                        None => d.line(not_recognized(&l_bot, &said)),
                    }
                }
                "intro" => {
                    let l_intro = t!("channels.draft.label.intro");
                    if utf16_len(&said) > 400 {
                        d.line(refused(&l_intro, show(&p.intro), &invalid_card("intro")));
                    } else if said != p.intro {
                        d.set(
                            "intro",
                            json!(said),
                            Change::new(l_intro, show(&p.intro), show(&said)),
                        );
                    }
                }
                "soul" => {
                    let l_soul = t!("channels.draft.label.soul");
                    let new = appended(&p.soul, &said);
                    if said.is_empty() || new == p.soul {
                        continue;
                    }
                    if utf16_len(&new) > 2000 {
                        d.line(refused(&l_soul, show(&p.soul), &invalid_card("soul")));
                        continue;
                    }
                    let added = new.strip_prefix(p.soul.as_str()).unwrap_or(&new).trim();
                    let line = Change::new(l_soul, show(&p.soul), appended_card(added));
                    d.set("soul", json!(new), line);
                }
                "signature" => {
                    let l_signature = t!("channels.draft.label.signature");
                    if utf16_len(&said) > 60 {
                        d.line(refused(
                            &l_signature,
                            or_none(&p.signature),
                            &invalid_card("signature"),
                        ));
                    } else if said != p.signature {
                        d.set(
                            "signature",
                            json!(said),
                            Change::new(l_signature, or_none(&p.signature), or_none(&said)),
                        );
                    }
                }
                _ => d.other(&op),
            }
        }
        if !reveal.is_empty() {
            d.patch.insert("reveal".into(), Value::Object(reveal));
        }
        let mut plan = Plan {
            ops: vec![],
            changes: d.changes,
        };
        if !d.patch.is_empty() {
            plan.ops
                .push(json!({ "op": OP_PERSONA, "persona_id": p.id, "patch": d.patch }));
        }
        Ok(plan)
    }

    fn revision(
        &self,
        _store: &steve_store::Store,
        r: &mut steve_store::W<'_>,
        ws: &str,
        id: &str,
    ) -> ApiResult<Option<i64>> {
        Ok(personas::get(r, id)?
            .filter(|p| p.workspace_id == ws && !p.deleted)
            .map(|p| p.revision))
    }

    fn candidates(
        &self,
        _store: &steve_store::Store,
        r: &mut steve_store::R<'_>,
        viewer: &Viewer,
    ) -> ApiResult<Vec<Candidate>> {
        Ok(personas::list(r, &viewer.ws)?
            .into_iter()
            .map(|p| Candidate {
                code: format!("persona:{}", p.id),
                label: format!("对外身份 {}", p.name),
            })
            .collect())
    }
}

fn parse_persona_patch(v: &Value) -> ApiResult<PersonaPatch> {
    serde_json::from_value(v.clone()).map_err(|_| ApiError::invalid("patch"))
}

/// `chan.persona.patch {persona_id, patch}`: `PATCH /personas/:id` in the changeset's transaction.
struct PersonaOp(Arc<dyn Clock>);

impl ChangeOp for PersonaOp {
    fn validate(&self, w: &mut steve_store::W<'_>, cx: &OpCx, op: &Value) -> ApiResult<()> {
        parse_persona_patch(&op["patch"])?;
        personas::own(w, cx.ws, op["persona_id"].as_str().unwrap_or(""))?;
        Ok(())
    }

    fn apply(&self, w: &mut steve_store::W<'_>, cx: &OpCx, op: &Value) -> ApiResult<Value> {
        let id = op["persona_id"].as_str().unwrap_or("");
        let p = personas::own(w, cx.ws, id)?;
        let mut before = Map::new();
        for key in op["patch"].as_object().into_iter().flat_map(|m| m.keys()) {
            let old = match key.as_str() {
                "name" => json!(p.name),
                "bot_id" => json!(p.bot_id),
                "intro" => json!(p.intro),
                "soul" => json!(p.soul),
                "signature" => json!(p.signature),
                "reveal" => serde_json::to_value(p.reveal)?,
                _ => continue,
            };
            before.insert(key.clone(), old);
        }
        personas::patch(
            w,
            &viewer(cx),
            id,
            &parse_persona_patch(&op["patch"])?,
            self.0.now(),
        )?;
        Ok(Value::Object(before))
    }

    fn undo(
        &self,
        w: &mut steve_store::W<'_>,
        cx: &OpCx,
        op: &Value,
        before: &Value,
    ) -> ApiResult<()> {
        personas::patch(
            w,
            &viewer(cx),
            op["persona_id"].as_str().unwrap_or(""),
            &parse_persona_patch(before)?,
            self.0.now(),
        )?;
        Ok(())
    }
}

// ---------------------------------------------------------------- channel (account)

const L_DEFAULT_RULES: &str = "默认响应规则";

/// A channel account as the draft sees it.
struct ChannelNow {
    conn: String,
    mode: Mode,
    name: String,
    duty: String,
    rules: Value,
    trigger: Value,
    revision: i64,
    /// The persona bound as the account default.
    binding: Option<String>,
    persona: Option<bindings::PersonaRef>,
}

fn default_trigger() -> Value {
    json!({"on": false, "words": ["/bot"], "where": [], "mark": true})
}

/// `trigger` with every key present.
fn full_trigger(v: &Value) -> Value {
    let t = rules::Trigger::from_value(v);
    json!({"on": t.on, "words": t.words, "where": t.r#where, "mark": t.mark})
}

fn account_binding(r: &mut impl Read, ws: &str, account: &str) -> ApiResult<Option<String>> {
    Ok(steve_store::channel_personas::bindings::bound_id(
        r, ws, account, "",
    )?)
}

impl ChannelNow {
    fn load(r: &mut impl Read, viewer: &Viewer, conn: &str) -> ApiResult<Self> {
        if !steve_store::channel_spaces::account_settings::can_configure(r, viewer, conn)? {
            return Err(ApiError::not_found("连接"));
        }
        let (account, mode) = bindings::connection_account(r, &viewer.ws, conn)?;
        let set = spaces::channel_settings(r, &viewer.ws, conn)?;
        let (duty, rules, trigger, revision) = match set {
            Some(s) => (s.duty, s.rules, full_trigger(&s.trigger), s.revision),
            None => (
                String::new(),
                match mode {
                    Mode::Bot => spaces::default_bot_rules(),
                    Mode::Own => spaces::default_self_rules(),
                },
                default_trigger(),
                1,
            ),
        };
        Ok(Self {
            conn: conn.to_string(),
            mode,
            name: account_name(r, &viewer.ws, conn)?,
            duty,
            rules,
            trigger,
            revision,
            binding: account_binding(r, &viewer.ws, &account)?,
            persona: bindings::account_persona(r, &viewer.ws, conn)?,
        })
    }

    /// The default persona for the prompt (`card = false`, Chinese) or the card.
    fn persona_text(&self, card: bool) -> String {
        match (&self.persona, self.mode, card) {
            (_, Mode::Own, false) => YOU.into(),
            (_, Mode::Own, true) => t!("channels.draft.value.you"),
            (Some(p), _, _) => p.name.clone(),
            (None, _, false) => "无".into(),
            (None, _, true) => t!("channels.draft.value.none"),
        }
    }

    /// The account's spaces `(id, name)`, for `trigger.where`.
    fn spaces(
        &self,
        r: &mut impl steve_store::Read,
        viewer: &Viewer,
    ) -> ApiResult<Vec<(String, String)>> {
        Ok(spaces::list(r, viewer, Some(&self.conn), None)?
            .into_iter()
            .map(|s| (s.id, s.name))
            .collect())
    }
}

/// `trigger.where` in words, for the prompt (`card = false`, Chinese) or the card.
fn where_names(places: &[(String, String)], ids: &[String], card: bool) -> String {
    let names: Vec<String> = ids
        .iter()
        .map(|id| {
            if id == rules::WHERE_ALL_DMS {
                if card {
                    t!("channels.draft.value.all_dms")
                } else {
                    ALL_DMS.to_string()
                }
            } else if id == rules::WHERE_EVERYWHERE {
                if card {
                    t!("channels.draft.value.everywhere")
                } else {
                    EVERYWHERE.to_string()
                }
            } else {
                places
                    .iter()
                    .find(|(x, _)| x == id)
                    .map_or_else(|| id.clone(), |(_, n)| n.clone())
            }
        })
        .collect();
    match (names.is_empty(), card) {
        (true, false) => "无".into(),
        (true, true) => t!("channels.draft.value.none"),
        (false, false) => names.join("、"),
        (false, true) => names.join(&t!("channels.draft.list_sep")),
    }
}

/// `trigger.words` entries: `/^\/[A-Za-z0-9_]{1,20}$/`.
fn word_ok(w: &str) -> bool {
    let Some(rest) = w.strip_prefix('/') else {
        return false;
    };
    (1..=20).contains(&rest.len())
        && rest
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
}

/// `PATCH /channels/:connection_id` `trigger`: `{on?, words?: str[≤10], where?: str[], mark?}`.
fn check_trigger(v: &Value) -> ApiResult<()> {
    let mut c = steve_modules::Check::new();
    c.that("trigger", v.is_object());
    for k in ["on", "mark"] {
        c.that(&format!("trigger.{k}"), v[k].is_null() || v[k].is_boolean());
    }
    match &v["words"] {
        Value::Null => {}
        Value::Array(a) => {
            c.that("trigger.words", a.len() <= TRIGGER_WORDS_MAX);
            for (i, w) in a.iter().enumerate() {
                c.that(
                    &format!("trigger.words.{i}"),
                    w.as_str().is_some_and(word_ok),
                );
            }
        }
        _ => {
            c.that("trigger.words", false);
        }
    }
    match &v["where"] {
        Value::Null => {}
        Value::Array(a) => {
            for (i, w) in a.iter().enumerate() {
                c.that(&format!("trigger.where.{i}"), w.is_string());
            }
        }
        _ => {
            c.that("trigger.where", false);
        }
    }
    c.done()
}

/// `target.kind = "channel"` (`channel:<connection_id>`).
struct ChannelTarget;

impl DraftTarget for ChannelTarget {
    fn prepare(
        &self,
        _store: &steve_store::Store,
        r: &mut steve_store::R<'_>,
        viewer: &Viewer,
        id: Option<&str>,
    ) -> ApiResult<Prepared> {
        let id = id.ok_or_else(|| ApiError::invalid("target.id"))?;
        let a = ChannelNow::load(r, viewer, id)?;
        let mut fields = Vec::new();
        if a.mode == Mode::Bot {
            fields.push(FieldSpec::new(
                "persona",
                "默认对外身份（身份的名字）",
                "ref",
                json!(a.persona_text(false)),
            ));
        }
        fields.push(FieldSpec::new(
            "rules",
            &format!("{L_DEFAULT_RULES}（{RULES_FORMAT}）"),
            "list",
            json!({ "规则": a.rules, "说明": rules_text(r, &a.rules, a.mode, false) }),
        ));
        fields.push(FieldSpec::new(
            "duty",
            "账号默认职责（自由文本）",
            "text",
            json!(a.duty),
        ));
        if a.mode == Mode::Own {
            let t = rules::Trigger::from_value(&a.trigger);
            let places = a.spaces(r, viewer)?;
            fields.extend([
                FieldSpec::new(
                    "trigger.on",
                    "触发语（你本人发以触发语开头的消息时，Steve 以你的名义代发）",
                    "enum",
                    json!(on_off(t.on)),
                )
                .values(&[ON, OFF]),
                FieldSpec::new(
                    "trigger.words",
                    "触发语词（以 / 开头的英文，最多 10 个）",
                    "list",
                    json!(t.words),
                ),
                FieldSpec::new(
                    "trigger.where",
                    &format!(
                        "触发语生效的群（群名；所有私聊写“{ALL_DMS}”，到处都生效写“{EVERYWHERE}”）"
                    ),
                    "list",
                    json!(where_names(&places, &t.r#where, false)),
                ),
                FieldSpec::new(
                    "trigger.mark",
                    "代发的消息末尾加“（由 Steve 代发）”",
                    "enum",
                    json!(on_off(t.mark)),
                )
                .values(&[ON, OFF]),
            ]);
        }
        Ok(Prepared {
            target_id: Some(id.to_string()),
            revision: Some(a.revision),
            title: t!("channels.draft.title.channel", name = a.name),
            href: format!("#/channels/acc/{id}"),
            subject: format!(
                "the chat account \"{}\" ({})",
                a.name,
                if a.mode == Mode::Own {
                    "the user's own account"
                } else {
                    "an app bot"
                }
            ),
            fields,
            ops: vec![],
            free_text: Some("duty".into()),
            context: Value::Null,
        })
    }

    fn plan(
        &self,
        _store: &steve_store::Store,
        r: &mut steve_store::R<'_>,
        viewer: &Viewer,
        p: &Prepared,
        raw: Vec<Value>,
    ) -> ApiResult<Plan> {
        let a = ChannelNow::load(r, viewer, p.target_id.as_deref().unwrap_or(""))?;
        let ws = &viewer.ws;
        let places = if a.mode == Mode::Own {
            a.spaces(r, viewer)?
        } else {
            Vec::new()
        };
        let mut d = Lines::default();
        let mut trigger = a.trigger.clone();
        for op in raw {
            let Some((key, v)) = set_of(&op) else {
                d.other(&op);
                continue;
            };
            let said = text_of(v).unwrap_or_default();
            if let Some(tk) = key.strip_prefix("trigger.") {
                let label = match tk {
                    "on" => t!("channels.draft.label.trigger_on"),
                    "words" => t!("channels.draft.label.trigger_words"),
                    "where" => t!("channels.draft.label.trigger_where"),
                    "mark" => t!("channels.draft.label.trigger_mark"),
                    _ => {
                        d.other(&op);
                        continue;
                    }
                };
                let label = label.as_str();
                if a.mode != Mode::Own {
                    d.line(refused(label, "—", &t!("channels.error.trigger_self_only")));
                    continue;
                }
                let t = rules::Trigger::from_value(&a.trigger);
                match tk {
                    "on" | "mark" => {
                        let old = if tk == "on" { t.on } else { t.mark };
                        match on_off_flag(v) {
                            Some(b) => {
                                trigger[tk] = json!(b);
                                d.line(Change::new(label, on_off_card(old), on_off_card(b)));
                            }
                            None => d.line(not_recognized(label, &said)),
                        }
                    }
                    "words" => match list_of(v) {
                        Some(ws) if ws.len() > TRIGGER_WORDS_MAX => d.line(refused(
                            label,
                            t.words.join(" "),
                            &invalid_card("trigger.words"),
                        )),
                        Some(ws) => match ws.iter().find(|w| !word_ok(w)) {
                            Some(bad) => d.line(refused(
                                label,
                                t.words.join(" "),
                                &t!("channels.error.trigger_word", word = bad),
                            )),
                            None => {
                                let mut uniq: Vec<String> = Vec::new();
                                for w in ws {
                                    if !uniq.contains(&w) {
                                        uniq.push(w);
                                    }
                                }
                                d.line(Change::new(label, t.words.join(" "), uniq.join(" ")));
                                trigger["words"] = json!(uniq);
                            }
                        },
                        None => d.line(not_recognized(label, &said)),
                    },
                    _ => {
                        let Some(names) = list_of(v) else {
                            d.line(not_recognized(label, &v.to_string()));
                            continue;
                        };
                        let mut ids: Vec<String> = Vec::new();
                        let mut unknown = None;
                        for n in names {
                            let id = if n == rules::WHERE_ALL_DMS || n == ALL_DMS || n == "私聊" {
                                Some(rules::WHERE_ALL_DMS.to_string())
                            } else if n == rules::WHERE_EVERYWHERE
                                || n == EVERYWHERE
                                || n == "所有地方"
                                || n == "到处"
                            {
                                Some(rules::WHERE_EVERYWHERE.to_string())
                            } else if places.iter().any(|(id, _)| *id == n) {
                                Some(n.clone())
                            } else {
                                let hits: Vec<&String> = places
                                    .iter()
                                    .filter(|(_, name)| *name == n)
                                    .map(|(id, _)| id)
                                    .collect();
                                (hits.len() == 1).then(|| hits[0].clone())
                            };
                            match id {
                                Some(id) if !ids.contains(&id) => ids.push(id),
                                Some(_) => {}
                                None => {
                                    unknown = Some(n);
                                    break;
                                }
                            }
                        }
                        match unknown {
                            Some(n) => d.line(not_recognized(label, &n)),
                            None => {
                                let ids = rules::normal_where(ids);
                                d.line(Change::new(
                                    label,
                                    where_names(&places, &t.r#where, true),
                                    where_names(&places, &ids, true),
                                ));
                                trigger["where"] = json!(ids);
                            }
                        }
                    }
                }
                continue;
            }
            match key {
                "persona" if a.mode == Mode::Own => {
                    d.line(refused(
                        &t!("channels.draft.label.default_persona"),
                        t!("channels.draft.value.you"),
                        &t!("channels.error.self_no_persona"),
                    ));
                }
                "persona" => {
                    let label = t!("channels.draft.label.default_persona");
                    match find_persona(r, ws, &said)? {
                        Some(per) if a.binding.as_deref() != Some(per.id.as_str()) => d.set(
                            "persona_id",
                            json!(per.id),
                            Change::new(label, a.persona_text(true), per.name),
                        ),
                        Some(_) => {}
                        None => d.line(not_recognized(&label, &said)),
                    }
                }
                "rules" => {
                    let label = t!("channels.draft.label.default_rules");
                    match check_rules(r, ws, a.mode, v)? {
                        Checked::Ok(rules, to) => {
                            if rules != a.rules {
                                let from = rules_text(r, &a.rules, a.mode, true);
                                d.set("rules", rules, Change::new(label, from, to));
                            }
                        }
                        Checked::Unknown(x) => d.line(not_recognized(&label, &x)),
                        Checked::Refused(why) => {
                            d.line(refused(&label, rules_text(r, &a.rules, a.mode, true), &why))
                        }
                    }
                }
                "duty" => {
                    let label = t!("channels.draft.label.account_duty");
                    let new = appended(&a.duty, &said);
                    if said.is_empty() || new == a.duty {
                        continue;
                    }
                    if utf16_len(&new) > DUTY_MAX {
                        d.line(refused(&label, show(&a.duty), &invalid_card("duty")));
                        continue;
                    }
                    let added = new.strip_prefix(a.duty.as_str()).unwrap_or(&new).trim();
                    let line = Change::new(label, show(&a.duty), appended_card(added));
                    d.set("duty", json!(new), line);
                }
                _ => d.other(&op),
            }
        }
        d.changes.retain(|x| x.from != x.to);
        if trigger != a.trigger {
            d.patch.insert("trigger".into(), trigger);
        }
        let mut plan = Plan {
            ops: vec![],
            changes: d.changes,
        };
        if !d.patch.is_empty() {
            plan.ops
                .push(json!({ "op": OP_CHANNEL, "connection_id": a.conn, "patch": d.patch }));
        }
        Ok(plan)
    }

    fn revision(
        &self,
        _store: &steve_store::Store,
        r: &mut steve_store::W<'_>,
        ws: &str,
        id: &str,
    ) -> ApiResult<Option<i64>> {
        if let Some(s) = spaces::channel_settings(r, ws, id)? {
            return Ok(Some(s.revision));
        }
        Ok(steve_store::Connections(r).contains(ws, id)?.then_some(1))
    }

    fn candidates(
        &self,
        _store: &steve_store::Store,
        r: &mut steve_store::R<'_>,
        viewer: &Viewer,
    ) -> ApiResult<Vec<Candidate>> {
        steve_store::channel_spaces::account_settings::configurable_ids(r, viewer)?
            .into_iter()
            .map(|id| {
                Ok(Candidate {
                    label: format!("接入账号 {}", account_name(r, &viewer.ws, &id)?),
                    code: format!("channel:{id}"),
                })
            })
            .collect()
    }
}

/// `chan.channel.patch {connection_id, patch: {persona_id?, rules?, duty?, trigger?}}`: the channel
/// fields of `PATCH /channels/:connection_id`. Rules go through [`spaces::set_account_rules`]; the
/// rest is written here with its own revision of `channel`.
struct ChannelOp(Arc<dyn Clock>);

impl ChannelOp {
    /// Writes `fields` as they are (already checked, or a `before` being put back): one revision
    /// of `channel`, audit `channel.patch`, SSE `channel`.
    fn write(
        &self,
        w: &mut steve_store::W<'_>,
        cx: &OpCx,
        conn: &str,
        fields: &Map<String, Value>,
        undo: bool,
    ) -> ApiResult<()> {
        if fields.is_empty() {
            return Ok(());
        }
        let ws = cx.ws;
        let now = self.0.now();
        let (account, mode) = bindings::connection_account(w, ws, conn)?;
        let set = spaces::ensure_channel_settings(w, ws, conn, mode, now)?;
        let mut before = Map::new();
        let mut after = Map::new();
        let (mut rules, mut duty, mut trigger) =
            (set.rules.clone(), set.duty.clone(), set.trigger.clone());
        for (k, v) in fields {
            match k.as_str() {
                "rules" => {
                    before.insert(k.clone(), set.rules.clone());
                    rules = v.clone();
                }
                "duty" => {
                    before.insert(k.clone(), json!(set.duty));
                    duty = v.as_str().unwrap_or("").trim().to_string();
                }
                "trigger" => {
                    before.insert(k.clone(), set.trigger.clone());
                    trigger = v.clone();
                }
                "persona_id" => {
                    before.insert(k.clone(), json!(account_binding(w, ws, &account)?));
                    match v.as_str() {
                        Some(p) => bindings::set_account_default(w, &viewer(cx), conn, p, now)?,
                        None => {
                            steve_store::channel_personas::bindings::clear(w, ws, &account, "")?;
                        }
                    }
                }
                _ => continue,
            }
            after.insert(k.clone(), v.clone());
        }
        let version = set.revision + 1;
        let patch = steve_store::channel_spaces::account_settings::SettingsPatch {
            rules: Some(&rules),
            duty: Some(&duty),
            trigger: Some(&trigger),
            revision: version,
            ..Default::default()
        };
        steve_store::channel_spaces::account_settings::patch(w, conn, &patch, now)?;
        steve_store::audit_repo::revise(
            w,
            ws,
            "channel",
            conn,
            version,
            &Value::Object(before),
            &Value::Object(after),
            cx.actor,
        )?;
        let keys: Vec<&String> = fields.keys().collect();
        steve_store::audit_repo::record(
            w,
            ws,
            cx.actor,
            "channel.patch",
            conn,
            &json!({ "fields": keys, "changeset": cx.changeset_id, "undo": undo }),
        )?;
        w.emit(steve_types::DomainEvent::from(
            steve_types::ChannelsEvent::Channel {
                id: conn.into(),
                ws: ws.into(),
            },
        ));
        Ok(())
    }
}

impl ChangeOp for ChannelOp {
    fn validate(&self, w: &mut steve_store::W<'_>, cx: &OpCx, op: &Value) -> ApiResult<()> {
        let conn = op["connection_id"].as_str().unwrap_or("");
        let a = ChannelNow::load(w, &viewer(cx), conn)?;
        let p = &op["patch"];
        if !p.is_object() {
            return Err(ApiError::invalid("patch"));
        }
        if let Some(d) = p.get("duty") {
            let ok = d.as_str().is_some_and(|d| utf16_len(d) <= DUTY_MAX);
            if !ok {
                return Err(ApiError::invalid("duty"));
            }
        }
        if let Some(t) = p.get("trigger") {
            if a.mode != Mode::Own {
                return Err(ApiError::rule(t!("channels.error.trigger_self_only")));
            }
            check_trigger(t)?;
        }
        if let Some(per) = p.get("persona_id") {
            if a.mode == Mode::Own {
                return Err(ApiError::rule(t!("channels.error.self_no_persona")));
            }
            personas::own(w, cx.ws, per.as_str().unwrap_or(""))?;
        }
        Ok(())
    }

    fn apply(&self, w: &mut steve_store::W<'_>, cx: &OpCx, op: &Value) -> ApiResult<Value> {
        let conn = op["connection_id"].as_str().unwrap_or("");
        let v = viewer(cx);
        let a = ChannelNow::load(w, &v, conn)?;
        let mut fields = op["patch"].as_object().cloned().unwrap_or_default();
        let mut before = Map::new();
        for k in fields.keys() {
            let old = match k.as_str() {
                "rules" => a.rules.clone(),
                "duty" => json!(a.duty),
                "trigger" => a.trigger.clone(),
                "persona_id" => json!(a.binding),
                _ => continue,
            };
            before.insert(k.clone(), old);
        }
        if let Some(r) = fields.remove("rules") {
            spaces::set_account_rules(w, &v, conn, &r, self.0.now())?;
        }
        self.write(w, cx, conn, &fields, false)?;
        Ok(Value::Object(before))
    }

    fn undo(
        &self,
        w: &mut steve_store::W<'_>,
        cx: &OpCx,
        op: &Value,
        before: &Value,
    ) -> ApiResult<()> {
        let fields = before.as_object().cloned().unwrap_or_default();
        self.write(
            w,
            cx,
            op["connection_id"].as_str().unwrap_or(""),
            &fields,
            true,
        )
    }
}
