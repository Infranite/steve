//! The outbound path: [`Outbox`] is the
//! [`crate::deliver::Outbound`] every reply, acknowledgement, flow action, trigger reply and
//! return-to-source message goes through, and [`Outbox::send`] is the only place an adapter's
//! `send(` is called. In order:
//!
//! 1. **disclosure** (C5): B1's outbound check for the space's audience with the knowledge the text
//!    was written with (a fixed receipt gets the local checks only); a generated text that may leak and
//!    could go out without a draft is rewritten once by the drafting model; still leaking → a draft with
//!    the suspicious parts named, even when a grant or a rule would have let it out. A text that becomes
//!    a draft anyway is not rewritten: its card offers “改写后再看” ([`REWRITE`]);
//! 2. **authorization**: a bot account's `reply` rule, a flow's `msg.send` grant or the engine's
//!    approval of the step, your own trigger words, or your approval of this very message. Your own
//!    account never sends without your approval, except the trigger words you typed yourself.
//!    Everything else is a draft with an `approve` decision (“以你本人 / 以<身份>发到「<空间>」”);
//! 3. **send** ([`Outbox::send`]): the authorization is checked against the store again, the final
//!    text gets the persona signature or “（由 Steve 代发）”, the message is claimed once (`sent` set while `pending`), the adapter is called with
//!    `uuid = cm_…` (a retry cannot double-send), then `sent` / `failed` + a `fail` decision
//!    (retry / rewrite for review / discard), the basis record and the audit.
//!
//! Approvals wait out a short delay in the queue ([`Outbox::send_due`], every [`QUEUE_EVERY`]): the
//! account's `send_delay_s`, else [`SEND_DELAY_MS`] in your name and [`BOT_SEND_DELAY_MS`] for a bot;
//! Undoing the approval within that delay puts the draft back.
//!
//! Wiring (integrator):
//! ```ignore
//! let link = steve_channels::outbound::OutLink::new();
//! registry.decision(steve_channels::respond::SUBJECT_MESSAGE, link.handler());   // before Modules
//! let late = steve_channels::flow_actions::LateChannels::new();
//! let outbox = Arc::new(steve_channels::outbound::Outbox::new(link.clone())
//!     .act_as_user(feishu_user.clone()));
//! registry.item_hooks(Box::new(steve_channels::outbound::ReturnToSource::new(outbox.clone(), late.clone())));
//! let replies = Arc::new(steve_channels::Replies::new().outbound(outbox.clone()));
//! // … Channels::builder(…).responder(replies.clone()).build(); late.set(&channels);
//! link.bind_clock(modules.clock.clone());
//! let send_job = outbox.clone().spawn_queue(&channels);
//! ```

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;
use steve_store::channel_message_repo::{
    self, delivery as delivery_repo, delivery::SentAt, outbound as message_repo,
};

use async_trait::async_trait;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use steve_flow::AdapterError;
use steve_modules::accounts::connections::{BlockScope, ProviderError, WriteRefusal, may_write_in};
use steve_modules::decisions::{DecisionCx, DecisionHandler, DecisionOutcome, choice_result};
use steve_modules::hooks::ItemHooks;
use steve_modules::outbound::{self as b1, Audience, CheckCx, CheckResult, KnowledgeUse, Verdict};
use steve_modules::{ApiError, ApiResult, Caller, Clock, SystemClock, Tier};
use steve_store::base::DecisionKind;
use steve_store::channel_message_repo::queue as queue_repo;
use steve_store::{Decision, Item, NewDecision, W, uid};

use crate::basis::{self, NewBasis, Rewrite};
use crate::channel::{ActAsUser, ActTarget, MessageRef, OutContent, SendKey, Sent, SpaceKind};
use crate::deliver::{Auth, Delivered, Generation, OutRequest, OutTarget, Outbound, Purpose};
use crate::disclosure::{self, MAX_REWRITES};
use crate::flow_actions::{LateChannels, plan_in, plan_of};
use crate::personas::{self, PersonaRow};
use crate::respond::{self, DRAFT_OPTIONS, SUBJECT_MESSAGE};
use crate::rules::{self, Act, Trigger};
use crate::skip::{SkipAction, SkipDetail, SkipReason, SkipRecoveryResult};
use crate::spaces::{self, Mode, SpaceRow};
use crate::{ChannelResult, Channels, bindings, compose, fallback, send_state, write_blocks};

/// How long a message you approved waits before it goes out in your name, or as a bot speaking for you
/// (undo window).
pub const SEND_DELAY_MS: i64 = 10_000;
/// The same for a bot account speaking as itself (it can still be recalled once out).
pub const BOT_SEND_DELAY_MS: i64 = 3_000;
/// How often the queue looks for approved messages whose delay is over.
pub const QUEUE_EVERY: Duration = Duration::from_secs(2);
/// A claim older than this is considered abandoned (the Hub stopped mid-send) and retried; the
/// `uuid` keeps the provider from posting it twice.
pub const CLAIM_STALE_MS: i64 = 10 * 60 * 1000;
/// A direct message (no decision) not claimed this long after it was stored was cut off before its
/// send began (a restart, or it waits for its connection): the queue sends it. Longer than an
/// inline send takes to claim it.
pub const UNCLAIMED_MS: i64 = 30 * 1000;
/// A reply that could not go out within this long is not sent late by itself: you are asked.
pub const LATE_MS: i64 = 60 * 60 * 1000;
/// Base delay for exponential backoff on pre-dispatch local deferrals (for example `Degraded`).
pub const DEFER_BACKOFF_BASE: Duration = QUEUE_EVERY;
/// Ceiling for exponential backoff on pre-dispatch local deferrals.
pub const DEFER_BACKOFF_MAX: Duration = Duration::from_secs(5 * 60);
/// Exponential multiplier shared by pre-dispatch deferral and unknown resend backoff.
pub const RETRY_BACKOFF_FACTOR: u32 = 2;
/// Base delay for retrying `"unknown"` sends inside a provider dedupe window.
pub const UNKNOWN_RETRY_BASE: Duration = Duration::from_secs(5);
/// Ceiling for retrying `"unknown"` sends inside a provider dedupe window.
pub const UNKNOWN_RETRY_MAX: Duration = Duration::from_secs(5 * 60);
/// The choices on a message that may be out (sent, no answer, past the provider's dedupe window).
pub const UNKNOWN_OPTIONS: [&str; 3] = ["sent", "retry", "discard"];
/// Options of the decision after a failed send.
pub const FAIL_OPTIONS: [&str; 3] = ["retry", "rewrite", "discard"];
/// Options of the decision after a blocked one.
pub const BLOCKED_OPTIONS: [&str; 3] = ["retry", "rewrite", "discard"];
/// The choice “改写后再看”: the drafting model rewrites the flagged parts, the result is checked again
/// and comes back as a new draft card.
pub const REWRITE: &str = "rewrite";
/// Options of the approval of a model's draft the check flagged.
pub const REWRITE_OPTIONS: [&str; 3] = ["yes", "no", REWRITE];
/// On the card of a draft on your own account while its disclosure check runs, after the draft was
/// written ([`Outbox::send_due`]); replaced by what the check found when it is done.
pub const CHECKING_NOTE: &str = "（披露检查还在跑）";
/// The basis span of a draft dealt with (approved, discarded, closed) before its check finished.
pub const R_DEALT_FIRST: &str = "检查没跑完（草稿在检查结束前就处理了）";
/// Why a flagged reply was dropped: the rewrite that deleted the flagged parts left no text at all
/// ([`disclosure::Rewrite::Empty`]).
pub const BY_NOTHING_LEFT: &str = "删掉可能泄露的部分以后什么都不剩，不回了";
/// On the card of a flagged draft whose rewrite wrote something the draft did not say.
pub const NOTE_ADDED: &str = "（改写加了原文没有的话，已作废，原文未变）";
/// On the card of a flagged draft whose rewrite left only hedges ([`disclosure::Rewrite::Hollow`]): not
/// used, the original waits for you.
pub const NOTE_HOLLOW: &str = "（改写后只剩空话，没用上，原文未变）";

/// A provider refusal for a missing permission (Feishu 99991672 tenant / 99991679 user scope, or
/// the grant check before the call): retrying can't help.
pub fn missing_permission(error: &str) -> bool {
    [
        "99991672",
        "99991679",
        "没有开通这个权限",
        "授权里没有",
        "没有开启「",
        "[hub_write_gate missing_cap]",
    ]
    .iter()
    .any(|m| error.contains(m))
}

/// The question of the one card about writes a channel refuses for good ([`write_blocks`]): what
/// happened, what Steve does meanwhile, and how to allow sending.
fn blocked_notice(scope: BlockScope, space: &str, error: &str) -> String {
    let hours = write_blocks::MEMORY_MS / (60 * 60 * 1000);
    match scope {
        BlockScope::Connection => format!(
            "发到「{space}」的消息没有发出去：{error}。作用域：整个连接。{hours} 小时内仅抑制重复自动回复和告警，明确请求仍处理。请在渠道服务里允许这个连接发送（检查凭据的发送权限或联系服务管理员）；Steve 没有该服务的授权管理 API，内部具体拒绝规则尚未核实。处理后点重试，仍会重新校验；也可修改后重新审阅或不发送。恢复权限不会重发已放弃的消息"
        ),
        BlockScope::Target => format!(
            "发到「{space}」的消息没有发出去：{error}。作用域：这个会话，其他会话不受此目标级拒绝影响。{hours} 小时内仅抑制重复自动回复和告警，明确请求仍处理。请在渠道服务里允许这个会话（检查目标发送范围或联系服务管理员）；Steve 没有该服务的授权管理 API，内部具体拒绝规则尚未核实。处理后点重试，仍会重新校验；也可修改后重新审阅或不发送。恢复权限不会重发已放弃的消息"
        ),
    }
}

fn scope_code(scope: BlockScope) -> &'static str {
    match scope {
        BlockScope::Connection => "connection",
        BlockScope::Target => "target",
    }
}

/// Said on the approval of a draft that promises something for you.
pub const COMMITS: &str = "（替你答应了事情，要你自己定）";
/// Appended to messages Steve sends as you after your trigger words, verbatim.
pub use steve_store::views::PROXY_MARK;
/// The longest text, in characters (like `POST /spaces/:id/messages`).
pub const TEXT_MAX: usize = 4000;

pub const MSG_ALREADY_SENT: &str = "消息已经发出，不能撤销";
pub const ERR_NO_RECALL: &str = "这个渠道不支持撤回";

/// `chan_messages.status` of a draft you said no to.
pub const DISCARDED: &str = "discarded";

/// The `steve_reply_source` answers, verbatim.
pub const SRC_POSTED: &str = "Posted.";
pub const SRC_DRAFTED: &str = "Drafted for the user's approval.";
pub const SRC_NO_SOURCE: &str = "This item did not come from a chat.";
/// … when the disclosure check could not finish (not a leak).
pub const SRC_UNCHECKED: &str =
    "Not posted: the disclosure check did not finish. A draft is waiting for the user.";

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// The text's fingerprint an approval is for.
pub fn text_hash(text: &str) -> String {
    hex::encode(Sha256::digest(text.as_bytes()))
}

// ---------------------------------------------------------------- the link

/// Work a decision answer leaves for later (the handler runs inside a transaction, without the
/// runtime).
#[derive(Debug, Clone, PartialEq)]
enum After {
    /// A draft answer you discarded: the message it answers loses its “收到” reaction.
    Discarded { message_id: String },
    /// Owner edited an AI-composed draft before approving it -> unified memory draft-diff ingest.
    DraftEdited {
        ws: String,
        user: String,
        message_id: String,
        space_id: String,
        before: String,
        after: String,
    },
}

struct LinkInner {
    clock: OnceLock<Arc<dyn Clock>>,
    after: Mutex<Vec<After>>,
}

/// Shared between the `chan_message` decision handler (registered before `Modules` exists) and the
/// [`Outbox`]. Cheap to clone.
#[derive(Clone)]
pub struct OutLink(Arc<LinkInner>);

impl Default for OutLink {
    fn default() -> Self {
        Self::new()
    }
}

impl OutLink {
    pub fn new() -> Self {
        Self(Arc::new(LinkInner {
            clock: OnceLock::new(),
            after: Mutex::new(Vec::new()),
        }))
    }

    /// The handler to register: `registry.decision(respond::SUBJECT_MESSAGE, link.handler())`.
    pub fn handler(&self) -> Box<dyn DecisionHandler> {
        Box::new(MessageDecisions(self.clone()))
    }

    /// The modules' clock (once; the handler uses the system clock until then).
    pub fn bind_clock(&self, c: Arc<dyn Clock>) {
        let _ = self.0.clock.set(c);
    }

    fn now(&self) -> i64 {
        match self.0.clock.get() {
            Some(c) => c.now(),
            None => SystemClock.now(),
        }
    }

    fn push(&self, a: After) {
        lock(&self.0.after).push(a);
    }

    fn take(&self) -> Vec<After> {
        std::mem::take(&mut *lock(&self.0.after))
    }
}

// ---------------------------------------------------------------- rows

pub use channel_message_repo::outbound::OutRow;

fn own_out(r: &mut impl steve_store::Read, ws: &str, id: &str) -> ApiResult<OutRow> {
    message_repo::send_row(r, id)?
        .filter(|r| r.ws == ws)
        .ok_or_else(|| ApiError::not_found("消息"))
}

fn set_status(
    w: &mut steve_store::W<'_>,
    id: &str,
    from: &[&str],
    to: &str,
) -> ChannelResult<bool> {
    set_status_for_decision(w, id, from, to, None)
}

fn set_status_for_decision(
    w: &mut steve_store::W<'_>,
    id: &str,
    from: &[&str],
    to: &str,
    except_decision: Option<&str>,
) -> ChannelResult<bool> {
    let changed =
        delivery_repo::transition_for_decision(w, id, from, to, SentAt::Clear, except_decision)?;
    if changed && from.contains(&"draft") && to != "draft" {
        basis::checking_stopped(w, id, R_DEALT_FIRST)?;
    }
    Ok(changed)
}

/// Everything about where a message goes.
struct Place {
    space: SpaceRow,
    account: String,
    mode: Mode,
    persona: Option<PersonaRow>,
    owner_user: String,
    /// “以你本人” / “以<身份>” / “以<账号>”
    speaker: String,
}

fn place(
    r: &mut impl steve_store::Read,
    ws: &str,
    conn: &str,
    space_id: &str,
    persona_id: Option<&str>,
) -> ChannelResult<Place> {
    let space = steve_store::channel_spaces::rows::get_in_workspace(r, ws, space_id)?
        .ok_or_else(|| ApiError::not_found("空间"))?;
    let (account, mode) = bindings::connection_account(r, ws, conn)?;
    let persona = match (mode, persona_id) {
        (Mode::Own, _) => None,
        (Mode::Bot, Some(id)) => Some(
            personas::get(r, id)?
                .filter(|p| p.workspace_id == ws && !p.deleted)
                .ok_or_else(|| ApiError::not_found("对外身份"))?,
        ),
        (Mode::Bot, None) => bindings::effective(r, &space)?.map(|e| e.persona),
    };
    let owner_user = compose::owner_user(r, ws, conn)?;
    let speaker = match (&persona, mode) {
        (Some(p), _) => format!("以{}", p.name),
        (None, Mode::Own) => "以你本人".to_string(),
        (None, Mode::Bot) => {
            let name = steve_store::Accounts(r)
                .display(ws, &account)?
                .map(|(_, name)| name)
                .unwrap_or_default();
            format!("以{name}")
        }
    };
    Ok(Place {
        space,
        account,
        mode,
        persona,
        owner_user,
        speaker,
    })
}

/// The knowledge a generated text was written with: layer 7's hits and the memories of layer 6.
/// What the audience itself said in the message this one answers (`CheckCx::audience_said`): only an
/// inbound message of the same workspace and space as the target, still holding its text. Anything
/// else — no source, another space, a purged or outbound message — gives nothing.
fn audience_said(
    r: &mut impl steve_store::Read,
    target: &OutTarget,
) -> ChannelResult<Option<String>> {
    let Some(source) = &target.source_message_id else {
        return Ok(None);
    };
    Ok(channel_message_repo::media::get(r, source)?
        .filter(|row| {
            row.ws == target.ws
                && row.space_id == target.space_id
                && row.direction == "in"
                && row.purged.is_none()
        })
        .and_then(|row| row.text)
        .filter(|text| !text.trim().is_empty()))
}

struct LoadedKnowledge {
    entries: Vec<KnowledgeUse>,
    /// `false` if any non-`party:` anchor referenced by `Generation::anchors` could not be loaded
    /// in the target workspace (deleted, stale, empty prose, cross-workspace, or unknown prefix).
    /// Callers MUST fail closed and refuse `internal_skip` when `false`.
    anchors_complete: bool,
}

fn knowledge_of(
    r: &mut impl steve_store::Read,
    ws: &str,
    g: Option<&Generation>,
) -> ChannelResult<LoadedKnowledge> {
    let Some(g) = g else {
        return Ok(LoadedKnowledge {
            entries: Vec::new(),
            anchors_complete: true,
        });
    };
    let mut anchors_complete = true;
    let mut out: Vec<KnowledgeUse> = g
        .hits
        .iter()
        .map(|h| {
            let (level, visibility) = if h.obj_type == "memory_entry" {
                steve_store::knowledge::MemoryEntries(r)
                    .get(&h.obj_id)
                    .ok()
                    .flatten()
                    .map(|e| (e.level, e.visibility.code()))
                    .unwrap_or_else(|| (h.level, h.visibility.code()))
            } else {
                (h.level, h.visibility.code())
            };
            KnowledgeUse {
                source_type: h.obj_type.clone(),
                source_id: h.obj_id.clone(),
                source_label: h.label.clone(),
                level,
                visibility,
                text: h.text.clone(),
                seq: (h.obj_type != crate::conversations::TOOL_RESULT_SOURCE_TYPE).then_some(h.seq),
            }
        })
        .collect();
    for a in &g.anchors {
        if a.starts_with("party:") {
            continue;
        }
        if let Some(eid) = a
            .strip_prefix("memory_entry:")
            .or_else(|| a.strip_prefix("me:"))
        {
            if out
                .iter()
                .any(|k| k.source_type == "memory_entry" && k.source_id == eid)
            {
                continue;
            }
            let loaded = steve_store::knowledge::MemoryEntries(r)
                .get(eid)?
                .filter(|entry| {
                    entry.workspace_id == ws
                        && entry.status == steve_store::knowledge::EntryStatus::Active
                })
                .and_then(|entry| {
                    let text = steve_store::knowledge::Chunks(r)
                        .disclosure(&entry.workspace_id, "memory_entry", &entry.id, 0)
                        .ok()
                        .flatten()
                        .map(|(t, _, _)| t)
                        .or_else(|| {
                            steve_knowledge::memory_file::read_entry_text_from_disk(r, &entry)
                                .ok()
                                .flatten()
                        })
                        .unwrap_or_default();
                    (!text.trim().is_empty()).then(|| KnowledgeUse {
                        source_type: "memory_entry".into(),
                        source_id: entry.id.clone(),
                        source_label: entry.rel_path.clone(),
                        level: entry.level,
                        visibility: entry.visibility.code(),
                        text,
                        seq: Some(0),
                    })
                });
            match loaded {
                Some(k) => out.push(k),
                None => {
                    anchors_complete = false;
                    tracing::warn!(
                        ws,
                        anchor = %a,
                        "disclosure: memory_entry anchor unavailable; failing closed for internal_skip"
                    );
                }
            }
            continue;
        }
        if let Some(id) = a.strip_prefix("mem:").or_else(|| a.strip_prefix("mm:")) {
            if out
                .iter()
                .any(|k| k.source_type == "mem" && k.source_id == id)
            {
                continue;
            }
            match steve_store::knowledge::Memories(r)
                .get(id)?
                .filter(|m| m.workspace_id == ws)
            {
                Some(m) => out.push(KnowledgeUse {
                    source_type: "mem".into(),
                    source_id: m.id.clone(),
                    source_label: if m.source_label.is_empty() {
                        "记忆".into()
                    } else {
                        m.source_label.clone()
                    },
                    level: m.level,
                    visibility: m.visibility.code(),
                    text: m.text.clone(),
                    seq: None,
                }),
                None => {
                    anchors_complete = false;
                    tracing::warn!(
                        ws,
                        anchor = %a,
                        "disclosure: mem anchor unavailable; failing closed for internal_skip"
                    );
                }
            }
            continue;
        }
        if out
            .iter()
            .any(|k| format!("{}:{}", k.source_type, k.source_id) == *a)
        {
            continue;
        }
        anchors_complete = false;
        tracing::warn!(
            ws,
            anchor = %a,
            "disclosure: unknown anchor reference; failing closed for internal_skip"
        );
    }
    Ok(LoadedKnowledge {
        entries: out,
        anchors_complete,
    })
}

/// The insert of an outbound row.
struct NewOut<'a> {
    /// Its id: an operation's ([`crate::deliver::operation_message_id`]), else a new one.
    id: Option<String>,
    t: &'a OutTarget,
    p: &'a Place,
    text: &'a str,
    status: &'a str,
    proxy: bool,
}

fn insert_out(w: &mut steve_store::W<'_>, n: &NewOut, now: i64) -> ChannelResult<String> {
    let id = n.id.clone().unwrap_or_else(|| uid("cm"));
    let on_behalf = if n.proxy {
        "proxy"
    } else if n.p.persona.is_some() {
        "persona"
    } else {
        "none"
    };
    message_repo::insert(
        w,
        &message_repo::NewMessage {
            id: &id,
            ws: &n.t.ws,
            space: &n.t.space_id,
            thread: n.t.thread_key.as_deref(),
            reply_to: n.t.reply_to.as_deref(),
            account: Some(&n.p.account),
            persona: n.p.persona.as_ref().map(|persona| persona.id.as_str()),
            on_behalf,
            text: Some(n.text),
            status: n.status,
            created: now,
        },
    )?;
    if let Some(src) = n.t.source_message_id.as_deref() {
        steve_store::channel_message_repo::incoming_reactions::record_reply_source(w, &id, src)?;
    }
    Ok(id)
}

/// The suspicious parts, for a card: each span's text, or its reason when it has none. The check's
/// own failure is not a suspicious part ([`check_note`] says it).
fn spans_note(r: &CheckResult) -> String {
    let parts: Vec<String> = r
        .spans
        .iter()
        .filter(|s| !s.reason.starts_with(disclosure::R_MODEL_FAILED))
        .map(|s| {
            if s.text.trim().is_empty() {
                s.reason.clone()
            } else {
                format!("「{}」", s.text)
            }
        })
        .collect();
    parts.join("、")
}

/// What a card says about its draft's check, in brackets: nothing when it passed; `（可能泄露：…）`
/// when it flagged something; `（检查没跑完：…；试过 …）` when its model gave no answer — never
/// “可能泄露” for that. Both when the local checks flagged something and the model did not answer.
pub fn check_note(r: &CheckResult) -> String {
    let failed: Vec<&str> = r
        .spans
        .iter()
        .filter_map(|s| s.reason.strip_prefix(disclosure::R_MODEL_FAILED))
        .map(|w| w.trim_start_matches('（').trim_end_matches('）'))
        .collect();
    let unbound = r.spans.iter().any(|s| s.reason == disclosure::R_UNBOUND);
    let mut parts: Vec<String> = Vec::new();
    if r.verdict == Verdict::Leak {
        let flagged = spans_note(r);
        if !flagged.is_empty() {
            parts.push(format!("可能泄露：{flagged}"));
        }
    }
    if r.verdict != Verdict::Pass && (!failed.is_empty() || unbound || parts.is_empty()) {
        let mut w = if unbound {
            disclosure::R_UNBOUND.to_string()
        } else {
            failed.first().copied().unwrap_or("没有检查").to_string()
        };
        if let Some(m) = r.check_model.as_deref().filter(|m| !m.is_empty()) {
            w.push_str(&format!("；试过 {m}"));
        }
        parts.push(format!("{}：{w}", disclosure::R_MODEL_FAILED));
    }
    if parts.is_empty() {
        String::new()
    } else {
        format!("（{}）", parts.join("；"))
    }
}

/// The `reply_basis.verdict` of a check result: a leak is [`basis::DRAFTED`], a check that did not
/// finish [`basis::UNCHECKED`], a pass [`basis::PASS`] or, after a rewrite, [`basis::REWRITTEN`].
fn verdict_code(r: &CheckResult, rewritten: bool) -> &'static str {
    match r.verdict {
        Verdict::Leak => basis::DRAFTED,
        Verdict::Unchecked => basis::UNCHECKED,
        Verdict::Pass if rewritten => basis::REWRITTEN,
        Verdict::Pass => basis::PASS,
    }
}

/// What the audience can read in the conversation around the inbound message `source` of `space`:
/// the stretches of talk before it (as the composer reads them, [`crate::context::arrange`]), it,
/// and what was said after it, one `- 名字：text` line each. `None` when it is not there.
fn seen_of(
    r: &mut impl steve_store::Read,
    ws: &str,
    space: &str,
    source: &str,
    mode: Mode,
    now: i64,
) -> ChannelResult<Option<String>> {
    use crate::context::{self as cx, Shown};
    let mine = cx::mine(r, ws, space)?;
    let Some((t, before, after)) = cx::load(r, space, source, &mine, mode)? else {
        return Ok(None);
    };
    let label = |m: &cx::Msg| cx::label(&m.name, m.side, mode, "");
    let clock = cx::Clock {
        now,
        tz: steve_modules::zone::Zone::for_owner(r, ws)?.tz,
    };
    let conv = cx::arrange(
        &t,
        &before,
        &after,
        compose::HISTORY,
        cx::SEGMENTS,
        &label,
        &clock,
    );
    let mut lines: Vec<String> = conv
        .chain
        .iter()
        .chain(&conv.before)
        .map(Shown::render)
        .collect();
    lines.push(format!("- （这条）{}：{}", label(&t), t.text.trim()));
    lines.extend(conv.after.iter().map(Shown::render));
    Ok(Some(lines.join("\n")))
}

/// The inbound message an outbound row answers (by its `reply_to`, in its space).
fn source_of_row(
    r: &mut impl steve_store::Read,
    row: &OutRow,
) -> ChannelResult<Option<(String, String)>> {
    match &row.reply_to {
        Some(source) => Ok(channel_message_repo::ingress::latest_source(
            r,
            &row.space_id,
            source,
        )?),
        None => Ok(None),
    }
}

struct ComposedMeta {
    style_samples: Vec<String>,
    composed: bool,
    has_untracked_inputs: bool,
}

fn has_untracked_inputs_in_json(v: &serde_json::Value) -> bool {
    if v.is_null() {
        return false;
    }
    let Some(obj) = v.as_object() else {
        // Any non-null, non-object JSON payload (including raw malformed JSON strings preserved by
        // `composer_result`) fails closed so neither `Mode::Own` nor `Mode::Bot` can skip step 3.
        return true;
    };
    match obj.get("untracked_inputs") {
        None => false,
        Some(serde_json::Value::Array(items)) => {
            if items.is_empty() {
                return false;
            }
            // Deserialize strictly via `UntrackedInput` (with `#[serde(other)] Unknown`) and fail
            // closed if any element is present or malformed.
            !serde_json::from_value::<Vec<crate::deliver::UntrackedInput>>(
                serde_json::Value::Array(items.clone()),
            )
            .is_ok_and(|parsed| parsed.is_empty())
        }
        Some(_) => true,
    }
}

/// What the composer was shown of how you talk, kept with the draft ([`crate::decide::keep_composed`]),
/// whether the composer wrote it as its reply, and whether any untracked prompt inputs forbid
/// skipping step 3 on deferred rechecks.
fn composed_of(r: &mut impl steve_store::Read, message: &str) -> ChannelResult<ComposedMeta> {
    let v = message_repo::composer_result(r, message)?;
    let style_samples = v["style_samples"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|x| x.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default();
    Ok(ComposedMeta {
        style_samples,
        composed: v["outcome"] == "reply",
        has_untracked_inputs: has_untracked_inputs_in_json(&v),
    })
}

fn merge_untracked_input_into_json(
    mut v: Value,
    input: crate::deliver::UntrackedInput,
) -> ChannelResult<Option<Value>> {
    if v.is_null() {
        v = json!({});
    }
    let Some(obj) = v.as_object_mut() else {
        // Non-null non-object `composed` already fails closed in `has_untracked_inputs_in_json`.
        return Ok(None);
    };
    let marker = serde_json::to_value(input)?;
    let entry = obj.entry("untracked_inputs").or_insert_with(|| json!([]));
    if entry.is_null() {
        *entry = json!([]);
    }
    let Some(arr) = entry.as_array_mut() else {
        // Malformed non-array `untracked_inputs` already fails closed in `has_untracked_inputs_in_json`.
        return Ok(None);
    };
    if !arr.contains(&marker) {
        arr.push(marker);
    }
    Ok(Some(v))
}

fn record_composed_untracked_input(
    w: &mut W<'_>,
    message: &str,
    input: crate::deliver::UntrackedInput,
) -> ChannelResult<()> {
    let cur = message_repo::composer_result(w, message)?;
    if let Some(updated) = merge_untracked_input_into_json(cur, input)? {
        message_repo::store_composer_result(w, message, &updated)?;
    }
    Ok(())
}

/// The same choices on initial review, reopening and an asynchronous disclosure result.
fn approval_options(
    r: &mut impl steve_store::Read,
    row: &OutRow,
    rewrite: bool,
) -> ChannelResult<Vec<String>> {
    let has_source = message_repo::draft_source(r, row)?.is_some();
    let base = if rewrite {
        &REWRITE_OPTIONS[..]
    } else {
        &DRAFT_OPTIONS[..]
    };
    let mut options: Vec<String> = base
        .iter()
        .filter(|o| **o != "to_item" || has_source)
        .map(|o| o.to_string())
        .collect();
    if rewrite && has_source {
        options.push("to_item".into());
    }
    Ok(options)
}

/// The `approve` decision of a draft. Returns its id.
fn open_approval(
    w: &mut steve_store::W<'_>,
    ws: &str,
    id: &str,
    question: String,
    text: &str,
    rewrite: bool,
) -> ChannelResult<String> {
    let row = message_repo::send_row(w, id)?
        .filter(|row| row.ws == ws)
        .ok_or_else(|| ApiError::not_found("消息"))?;
    let review = match &row.decision_id {
        Some(id) => steve_store::DecisionRows(w)
            .get(id)?
            .is_some_and(|decision| {
                decision.kind == "fail"
                    || matches!(decision.result["recovery_review"], Value::Bool(true))
                    || decision.result["recovery_review"].as_i64() == Some(1)
            }),
        None => false,
    };
    let options = approval_options(w, &row, rewrite)?;
    let mut card = steve_store::card_fallback::synthesize_card(
        DecisionKind::Approve.code(),
        SUBJECT_MESSAGE,
        id,
        None,
        None,
        &question,
        None,
        text,
        &options,
        false,
    );
    card.sources.push(steve_types::CardSource {
        kind: steve_types::CardSourceKind::Chat,
        label: "群聊会话".into(),
        href: Some(format!("#/channels/space/{}", row.space_id)),
    });
    let d = steve_store::DecisionRows(w).open(&NewDecision {
        workspace_id: ws.into(),
        kind: DecisionKind::Approve.code().into(),
        subject_type: SUBJECT_MESSAGE.into(),
        subject_id: id.into(),
        item_id: None,
        session_id: None,
        question,
        draft: Some(text.to_string()),
        options: Some(options),
        requested_by: "steve".into(),
        question_template: None,
        source: Some(steve_store::DecisionSource::Revision {
            revision: format!(
                "draft:{}:{}",
                row.decision_id.as_deref().unwrap_or("initial"),
                text_hash(text)
            ),
        }),
        wait: None,
        card: Some(card),
    })?;
    message_repo::link_decision(w, id, &d.id)?;
    if review {
        mark_recovery_review(w, &d.id)?;
    }
    Ok(d.id)
}

/// Reopening an approval must preserve a requirement for explicit human review.
fn mark_recovery_review(w: &mut steve_store::W<'_>, decision: &str) -> ChannelResult<()> {
    let mut decisions = steve_store::DecisionRows(w);
    let Some(row) = decisions.get(decision)? else {
        return Ok(());
    };
    let mut metadata = match row.result {
        Value::Object(map) => map,
        _ => serde_json::Map::new(),
    };
    metadata.insert("recovery_review".into(), Value::Bool(true));
    Ok(decisions.set_result(decision, &Value::Object(metadata))?)
}

fn set_decision_result_field(
    w: &mut steve_store::W<'_>,
    decision: &str,
    key: &str,
    value: impl Into<Value>,
) -> ChannelResult<()> {
    let mut decisions = steve_store::DecisionRows(w);
    let Some(row) = decisions.get(decision)? else {
        return Ok(());
    };
    let mut metadata = match row.result {
        Value::Object(map) => map,
        Value::Null => serde_json::Map::new(),
        _ => return Ok(()),
    };
    metadata.insert(key.into(), value.into());
    Ok(decisions.set_result(decision, &Value::Object(metadata))?)
}

fn open_fail(
    w: &mut steve_store::W<'_>,
    row: &OutRow,
    question: String,
    options: &[&str],
) -> ChannelResult<String> {
    let source = steve_store::DecisionSource::Revision {
        revision: format!(
            "fail:{}:{}",
            row.decision_id.as_deref().unwrap_or("initial"),
            text_hash(&question)
        ),
    };
    let opts_vec: Vec<String> = options.iter().map(|s| s.to_string()).collect();
    let mut card = steve_store::card_fallback::synthesize_card(
        DecisionKind::Fail.code(),
        SUBJECT_MESSAGE,
        &row.id,
        None,
        None,
        &question,
        None,
        &row.text,
        &opts_vec,
        false,
    );
    card.sources.push(steve_types::CardSource {
        kind: steve_types::CardSourceKind::Chat,
        label: "群聊会话".into(),
        href: Some(format!("#/channels/space/{}", row.space_id)),
    });
    let d = steve_store::DecisionRows(w).open(&NewDecision {
        workspace_id: row.ws.clone(),
        kind: DecisionKind::Fail.code().into(),
        subject_type: SUBJECT_MESSAGE.into(),
        subject_id: row.id.clone(),
        item_id: None,
        session_id: None,
        question,
        draft: Some(row.text.clone()),
        options: Some(opts_vec),
        requested_by: "steve".into(),
        question_template: None,
        source: Some(source),
        wait: None,
        card: Some(card),
    })?;
    channel_message_repo::outbound::link_decision(w, &row.id, &d.id)?;
    Ok(d.id)
}

/// Recovery facts are additive card data. They describe the refusal, never an authorization.
fn recovery_metadata(
    w: &mut steve_store::W<'_>,
    decision: &str,
    kind: &str,
    scope: &str,
    conn: &str,
    space: &str,
    error: &str,
) -> ChannelResult<()> {
    let (_, adapter) = steve_store::connections::connection_kind(w, conn)?
        .ok_or_else(|| ApiError::not_found("连接"))?;
    let code = [
        "session.write_policy=forbidden",
        "target_forbidden",
        "write_forbidden",
        "forbidden",
        "99991672",
        "99991679",
    ]
    .into_iter()
    .find(|code| error.contains(code));
    let rpc_code = if adapter.starts_with("ext_ws") {
        match code {
            Some("target_forbidden") => Some(-32016),
            Some("write_forbidden") => Some(-32006),
            Some("forbidden") => Some(-32009),
            _ => None,
        }
    } else {
        None
    };
    let row = steve_store::DecisionRows(w)
        .get(decision)?
        .ok_or_else(|| ApiError::not_found("决定"))?;
    let message = row.subject_id;
    let question = row.question;
    let managed = kind == "missing_permission"
        && (error.contains("没有开启「msg.send_as_user」")
            || (error.contains("[hub_write_gate missing_cap]")
                && error.contains("msg.send_as_user")));
    let data = json!({"recovery": {
        "kind": kind, "scope": scope, "source": if managed { "steve.connection_capability" } else { &adapter },
        "provider": adapter, "code": if managed { Some("capability_disabled") } else { code }, "rpc_code": rpc_code, "error": error,
        "connection_id": conn, "space_id": space, "requires_user_action": true,
        "authorization_kind": if managed { "managed" } else { "external" },
        "authorization_url": managed.then(|| format!("/api/chan-messages/{message}/authorization")),
        "settings_href": format!("#/channels/acc/{conn}"), "instructions": question,
        "external_policy_known": false
    }});
    steve_store::DecisionRows(w).set_result(decision, &data)?;
    Ok(())
}

// ---------------------------------------------------------------- authorization

/// The undo window of an account with no `send_delay_s` of its own: a bot speaking as itself waits
/// [`BOT_SEND_DELAY_MS`], your own account [`SEND_DELAY_MS`].
pub fn default_send_delay_ms(mode: Mode) -> i64 {
    match mode {
        Mode::Bot => BOT_SEND_DELAY_MS,
        Mode::Own => SEND_DELAY_MS,
    }
}

/// How long `row` waits after you approve it: its account's `send_delay_s`, else the default of its
/// identity; a bot speaking for you (`on_behalf = proxy`) always waits like your own account.
fn send_delay_ms(r: &mut impl steve_store::Read, row: &OutRow) -> ChannelResult<i64> {
    if row.on_behalf == "proxy" {
        return Ok(SEND_DELAY_MS);
    }
    let space = steve_store::channel_spaces::rows::get(r, &row.space_id)?
        .ok_or_else(|| ApiError::not_found("空间"))?;
    let (_, mode) = bindings::connection_account(r, &row.ws, &space.connection_id)?;
    let set =
        spaces::channel_settings(r, &row.ws, &space.connection_id)?.and_then(|s| s.send_delay_s);
    Ok(set.map_or(default_send_delay_ms(mode), |s| s.clamp(0, 60) * 1000))
}

/// One rewrite of `text` on the gateway's smart tier; `None` when it gave no text.
async fn rewrite_text(
    ch: &Channels,
    audience: &Audience,
    text: &str,
    r: &CheckResult,
) -> Option<String> {
    let prompt = disclosure::rewrite_prompt(audience, text, &r.spans);
    let out = steve_modules::gateway::purpose(
        "compose",
        ch.modules()
            .gateway
            .run(Tier::Smart, &prompt, compose::TIMEOUT),
    )
    .await;
    match out {
        Ok(o) => disclosure::parse_rewrite(&o.text),
        Err(e) => {
            tracing::warn!("channel rewrite failed: {e}");
            None
        }
    }
}

/// What a later check of a draft is given: its row, where it goes, its audience, the knowledge it was
/// written with (read again; `complete`: all of it), its basis, and the check's context.
struct Later {
    row: OutRow,
    p: Place,
    audience: Audience,
    knowledge: Vec<KnowledgeUse>,
    complete: bool,
    b: basis::BasisOut,
    cx: CheckCx,
    /// The composer wrote it as its reply (only such a text is rewritten).
    composed: bool,
}

fn tool_knowledge_of(
    r: &mut impl steve_store::Read,
    message: &str,
) -> ChannelResult<Vec<KnowledgeUse>> {
    let v = message_repo::composer_result(r, message)?;
    let Some(raw) = v.get("tool_knowledge") else {
        return Ok(Vec::new());
    };
    Ok(serde_json::from_value(raw.clone()).unwrap_or_default())
}

/// Loads what checking the draft `message_id` again needs ([`Later`]); `None` when it has no basis.
fn later_of(
    store: &steve_store::Store,
    message_id: &str,
    now: i64,
) -> ChannelResult<Option<Later>> {
    store.read(|r| {
        let Some(row) = channel_message_repo::outbound::send_row(r, message_id)? else {
            return Ok(None);
        };
        let Some(b) = basis::of_message(r, &row.ws, &row.id)? else {
            return Ok(None);
        };
        // checked as it goes out: through its sender's identity in the chat (one space per chat: the space's
        // own connection may be a bot's while the draft is yours), else the space's voice
        let space = match sending_space(r, &row)? {
            Some(s) => s,
            None => steve_store::channel_spaces::rows::get(r, &row.space_id)?
                .ok_or_else(|| ApiError::not_found("空间"))?,
        };
        let p = place(
            r,
            &row.ws,
            &space.connection_id,
            &row.space_id,
            row.persona_id.as_deref(),
        )?;
        let audience = disclosure::space_audience(r, &p.space, &p.account, &p.owner_user, now)?;
        // the same knowledge the first check had (retrieved pieces, memories, and tool outputs), read again
        let entries = b.entries.as_array().cloned().unwrap_or_default();
        let (kb_entries, tool_entries): (Vec<Value>, Vec<Value>) =
            entries.into_iter().partition(|e| {
                e["source_type"].as_str() != Some(crate::conversations::TOOL_RESULT_SOURCE_TYPE)
            });
        let (mut knowledge, mut complete) =
            steve_knowledge::retrieve::knowledge_again(r, &row.ws, &kb_entries)?;
        if !tool_entries.is_empty() {
            let stored_tools = tool_knowledge_of(r, &row.id)?;
            for te in tool_entries {
                let id = te["source_id"].as_str().unwrap_or("");
                if let Some(found) = stored_tools.iter().find(|k| k.source_id == id) {
                    knowledge.push(found.clone());
                } else {
                    complete = false;
                }
            }
        }
        let source = source_of_row(r, &row)?;
        let said = source
            .as_ref()
            .map(|(_, t)| t.clone())
            .filter(|t| !t.trim().is_empty());
        let seen = match &source {
            Some((id, _)) => seen_of(r, &row.ws, &row.space_id, id, p.mode, now)?,
            None => None,
        };
        let composed_meta = composed_of(r, &row.id)?;
        let composed = composed_meta.composed;
        let cx = CheckCx {
            ws: row.ws.clone(),
            actor: match (&p.persona, p.mode) {
                (Some(per), _) => per.bot_id.clone(),
                (None, Mode::Own) => "me".into(),
                (None, Mode::Bot) => "steve".into(),
            },
            draft_model: b.answer_model.clone(),
            audience_said: said,
            audience_seen: seen,
            style_samples: composed_meta.style_samples,
            skip_model: false,
            // the model may be left out only when all original knowledge reloaded, no untracked
            // prompt inputs were present, never for proxy-on-behalf rows, and on `Mode::Own` only
            // for composer-generated drafts
            internal_skip: allow_internal_skip_later(
                complete,
                p.mode,
                &row.on_behalf,
                composed,
                composed_meta.has_untracked_inputs,
            ),
            // a draft waits for you anyway
            patient: true,
        };
        Ok(Some(Later {
            row,
            p,
            audience,
            knowledge,
            complete,
            b,
            cx,
            composed,
        }))
    })
}

/// B1's check of `text` for a later check ([`Later`]): checked against less than it was written with,
/// it does not pass on that.
async fn check_again(ch: &Channels, l: &Later, text: &str) -> CheckResult {
    let mut r = b1::check(ch.modules(), &l.cx, &l.audience, text, &l.knowledge).await;
    if !l.complete && r.verdict == Verdict::Pass {
        r.verdict = Verdict::Leak;
        r.spans.push(steve_modules::outbound::Span {
            text: String::new(),
            reason: steve_modules::outbound::R_BASIS_GONE.into(),
        });
    }
    r
}

/// One rewrite of the flagged `text` ([`rewrite_text`]), held to deleting ([`disclosure::judge_rewrite`]):
/// `None` when the model gave no answer.
async fn rewrite_once(
    ch: &Channels,
    audience: &Audience,
    text: &str,
    r: &CheckResult,
) -> Option<disclosure::Rewrite> {
    let new = rewrite_text(ch, audience, text, r).await?;
    let judged = disclosure::judge_rewrite(text, &new);
    if judged == disclosure::Rewrite::Added {
        tracing::info!("a rewrite wrote what the reply did not say: discarded");
    }
    Some(judged)
}

fn reasons(r: &CheckResult) -> String {
    r.spans
        .iter()
        .map(|s| s.reason.clone())
        .collect::<Vec<_>>()
        .join("；")
}

/// A flagged draft whose rewrite left no text at all: there is nothing to say. The draft is discarded
/// (its card `decision`, when still open, closes saying why).
fn nothing_left(
    w: &mut steve_store::W<'_>,
    link: &OutLink,
    row: &OutRow,
    decision: Option<&str>,
) -> ChannelResult<()> {
    if !set_status(w, &row.id, &["draft"], DISCARDED)? {
        return Ok(());
    }
    link.push(After::Discarded {
        message_id: row.id.clone(),
    });
    if let Some(d) = decision {
        crate::presence::settle(w, d, BY_NOTHING_LEFT)?;
    }
    steve_store::audit_repo::record(
        w,
        &row.ws,
        "steve",
        "chan_message.nothing_left",
        &row.id,
        &json!({"decision": decision, "why": BY_NOTHING_LEFT}),
    )?;
    channel_message_repo::emit(w, &row.ws, &row.space_id, &row.id);
    Ok(())
}

/// The disclosure check of a draft on your own account, after it was written (its basis is
/// [`basis::CHECKING`]): the draft waits for your approval, so the check uses the longer time limit
/// ([`CheckCx::patient`]). It uses the knowledge the draft was written with, the conversation the
/// audience can read and the style samples shown to the composer. The basis and the card say what
/// it found: nothing, `（可能泄露：…）` with
/// “改写后再看”, or `（检查没跑完：…）` — never “可能泄露” for a check that did not finish. A draft
/// dealt with meanwhile keeps its card; its basis already says the check did not finish
/// ([`basis::checking_stopped`]). On a task of its own ([`Outbox::send_due`] finds such drafts in
/// the store, so a restart does not lose one).
async fn check_later(ch: &Channels, message_id: &str) -> ChannelResult<()> {
    let now = ch.now();
    let Some(l) = later_of(ch.store(), message_id, now)? else {
        return Ok(());
    };
    if l.b.verdict != basis::CHECKING {
        return Ok(());
    }
    if l.row.status != "draft" {
        ch.store().write(|w| {
            basis::checking_stopped(w, &l.row.id, R_DEALT_FIRST)?;
            Ok::<_, crate::ChannelError>(())
        })?;
        return Ok(());
    }
    let check_t0 = std::time::Instant::now();
    let res = check_again(ch, &l, &l.row.text).await;
    let check_ms = check_t0.elapsed().as_millis() as i64;
    let leak = res.verdict == Verdict::Leak;
    let disclosure_upsert = ch.store().write(
        |w| -> ChannelResult<steve_store::channel_message_repo::records::StepUpsert> {
            use steve_store::channel_message_repo::records::StepUpsert;
            let Some(cur) = channel_message_repo::outbound::send_row(w, &l.row.id)? else {
                return Ok(StepUpsert::Missing);
            };
            // edited meanwhile: what was checked is not what waits
            if cur.text != l.row.text {
                let (_, upsert) =
                    basis::checking_stopped_with_ms(w, &cur.id, R_DEALT_FIRST, check_ms)?;
                return Ok(upsert);
            }
            let settled_verdict = verdict_code(&res, false);
            let settled = basis::settle(
                w,
                &l.b.id,
                &NewBasis {
                    ws: l.row.ws.clone(),
                    message_id: l.row.id.clone(),
                    entries: res.entries.clone(),
                    rewrites: vec![],
                    verdict: settled_verdict.into(),
                    answer_model: l.b.answer_model.clone(),
                    check_model: res.check_model.clone(),
                    skipped: res.skipped,
                    spans: if res.verdict == Verdict::Pass {
                        Vec::new()
                    } else {
                        res.spans.clone()
                    },
                },
            )?;
            if !settled {
                return crate::conversations::sync_disclosure_step(w, &cur.id, None, check_ms);
            }
            let upsert = crate::conversations::sync_disclosure_step(w, &cur.id, None, check_ms)?;
            if cur.status != "draft" {
                return Ok(upsert);
            }
            let Some(d) = cur.decision_id.as_deref() else {
                return Ok(upsert);
            };
            if !steve_store::DecisionRows(w)
                .get(d)?
                .is_some_and(|card| card.status == steve_types::DecisionStatus::Open)
            {
                return Ok(upsert);
            }
            let note = check_note(&res);
            let options = if leak && l.composed && !disclosure::not_run(&res) {
                Some(approval_options(w, &cur, true)?)
            } else {
                None
            };
            steve_store::DecisionRows(w).replace_card_note(
                d,
                CHECKING_NOTE,
                &note,
                None,
                options.as_deref(),
            )?;
            steve_store::audit_repo::record(
                w,
                &cur.ws,
                "steve",
                "chan_message.checked",
                &cur.id,
                &json!({"decision": d, "verdict": settled_verdict,
                    "check_model": res.check_model}),
            )?;
            w.emit(steve_types::DomainEvent::from(
                steve_types::WorkEvent::Decision {
                    ws: cur.ws.clone().into(),
                    id: d.into(),
                    item_id: Some(None),
                },
            ));
            channel_message_repo::emit(w, &cur.ws, &cur.space_id, &cur.id);
            Ok(upsert)
        },
    )?;
    if disclosure_upsert == steve_store::channel_message_repo::records::StepUpsert::Inserted {
        metrics::counter!(
            "steve_thread_persisted_steps_total",
            "space_kind" => "guest",
            "kind" => "disclosure",
        )
        .increment(1);
    }
    Ok(())
}

/// “改写后再看”: the flagged draft `message_id` is rewritten once by the model that wrote it — by
/// deleting the flagged parts only ([`disclosure::judge_rewrite`]) — checked again and put back as a
/// draft with a new card (still flagged: it says so, and offers another rewrite). A rewrite that
/// wrote something the draft did not say is discarded: the text stays and the card says so; so is one
/// that leaves only hedges. One that leaves no text at all means there is nothing to say: the draft
/// is dropped. Nothing is sent.
/// A failed rewrite keeps the text and says so on the card. Only while the draft still waits on the
/// card `decision_id` the choice closed (an undo reopened it: nothing). Runs on a task of its own
/// ([`Outbox::send_due`] finds the choice in the store, so a restart does not lose it).
async fn rewrite_draft(
    ch: &Channels,
    link: &OutLink,
    message_id: &str,
    decision_id: &str,
) -> ChannelResult<()> {
    let now = ch.now();
    let store = ch.store();
    let loaded = store.read(
        |r| -> ChannelResult<Option<(Later, bool, bool, Option<String>)>> {
            let Some(row) = channel_message_repo::outbound::send_row(r, message_id)? else {
                return Ok(None);
            };
            let d = steve_store::decision_repo::get(r, decision_id)?;
            let chosen = d.as_ref().is_some_and(|d| {
                d.status == steve_types::DecisionStatus::Resolved
                    && d.result["choice"].as_str() == Some(REWRITE)
            });
            if row.status != "draft" || row.decision_id.as_deref() != Some(decision_id) || !chosen {
                return Ok(None);
            }
            let l = later_of(store, message_id, now)?
                .ok_or_else(|| ApiError::rule("原始披露依据已不可用，无法改写"))?;
            // A previous send attempt used this UUID, even if a failed rewrite reopened an approve card.
            let recovering = steve_store::DecisionRows(r).subject_had_failure(
                &row.ws,
                SUBJECT_MESSAGE,
                &row.id,
            )?;
            let review = recovering
                || d.as_ref()
                    .is_some_and(|d| d.result["recovery_review"] == true);
            let edited = d
                .as_ref()
                .filter(|d| d.kind == "fail")
                .and_then(|d| d.result["text"].as_str())
                .filter(|t| !t.trim().is_empty())
                .map(|t| t.trim().to_string());
            Ok(Some((l, recovering, review, edited)))
        },
    )?;
    let Some((mut l, recovering, review, edited)) = loaded else {
        return Ok(());
    };
    let is_edited = edited.is_some();
    if is_edited {
        // Hand-edited replacement text is not backed by composer-tracked knowledge; force step 3.
        l.cx.internal_skip = false;
    }
    let row = &l.row;
    let spans: Vec<steve_modules::outbound::Span> =
        serde_json::from_value(l.b.spans.clone()).unwrap_or_default();
    let flagged = CheckResult {
        verdict: Verdict::Leak,
        entries: Vec::new(),
        spans,
        check_model: l.b.check_model.clone(),
        skipped: l.b.skipped,
    };
    // A user's replacement is intentional new content; a model rewrite must only delete.
    let rewrite_t0 = std::time::Instant::now();
    let new = match edited {
        Some(t) => Some(disclosure::Rewrite::Kept(t)),
        None => rewrite_once(ch, &l.audience, &row.text, &flagged).await,
    }
    .filter(|r| !matches!(r, disclosure::Rewrite::Kept(t) if t.chars().count() > TEXT_MAX));
    let checked = match &new {
        Some(disclosure::Rewrite::Kept(t)) => Some(check_again(ch, &l, t).await),
        _ => None,
    };
    let rewrite_ms = rewrite_t0.elapsed().as_millis() as i64;
    let disclosure_upsert = ch.store().write(
        |w| -> ChannelResult<steve_store::channel_message_repo::records::StepUpsert> {
            use steve_store::channel_message_repo::records::StepUpsert;
            // answered or edited meanwhile: the rewrite is not wanted any more
            let Some(cur) = channel_message_repo::outbound::send_row(w, &row.id)? else {
                return Ok(StepUpsert::Missing);
            };
            if cur.status != "draft"
                || cur.decision_id.as_deref() != Some(decision_id)
                || cur.text != row.text
            {
                return Ok(StepUpsert::Missing);
            }
            if !steve_store::decision_repo::get(w, decision_id)?.is_some_and(|d| {
                d.status == steve_types::DecisionStatus::Resolved && d.result["choice"] == REWRITE
            }) {
                return Ok(StepUpsert::Missing);
            }
            let original_id = cur.id.clone();
            let mut row = row.clone();
            if recovering && !matches!(new, Some(disclosure::Rewrite::Empty)) {
                replace_recovery_draft(w, &mut row, decision_id, now)?;
            }
            let mut q = format!(
                "{}发到「{}」",
                l.p.speaker,
                spaces::display_title(w, &l.p.space)?
            );
            let mut upsert = StepUpsert::Missing;
            let text = match (&new, &checked) {
                (Some(disclosure::Rewrite::Kept(t)), Some(r)) => {
                    let leak = r.verdict != Verdict::Pass;
                    let mut rewrites: Vec<Rewrite> =
                        serde_json::from_value(l.b.rewrites.clone()).unwrap_or_default();
                    rewrites.push(Rewrite {
                        from: row.text.clone(),
                        to: t.clone(),
                        reason: reasons(&flagged),
                    });
                    basis::insert(
                        w,
                        &NewBasis {
                            ws: row.ws.clone(),
                            message_id: row.id.clone(),
                            entries: r.entries.clone(),
                            rewrites,
                            verdict: verdict_code(r, true).into(),
                            answer_model: l.b.answer_model.clone(),
                            check_model: r.check_model.clone(),
                            skipped: r.skipped,
                            spans: if leak { r.spans.clone() } else { Vec::new() },
                        },
                        now,
                    )?;
                    upsert = crate::conversations::sync_disclosure_step(
                        w,
                        &row.id,
                        Some(&original_id),
                        rewrite_ms,
                    )?;
                    q.push_str("（已改写）");
                    q.push_str(&check_note(r));
                    message_repo::update_draft_text(w, &row.id, t)?;
                    if is_edited {
                        record_composed_untracked_input(
                            w,
                            &row.id,
                            crate::deliver::UntrackedInput::EditedDraft,
                        )?;
                    }
                    let again = r.verdict == Verdict::Leak && !disclosure::not_run(r);
                    open_approval(w, &row.ws, &row.id, q, t, again)?;
                    t.clone()
                }
                (Some(disclosure::Rewrite::Empty), _) => {
                    nothing_left(w, link, &cur, None)?;
                    set_decision_result_field(w, decision_id, "superseded", BY_NOTHING_LEFT)?;
                    let upsert =
                        crate::conversations::sync_disclosure_step(w, &cur.id, None, rewrite_ms)?;
                    return Ok(upsert);
                }
                (Some(disclosure::Rewrite::Added), _) => {
                    q.push_str(NOTE_ADDED);
                    open_approval(w, &row.ws, &row.id, q, &row.text, true)?;
                    row.text.clone()
                }
                (Some(disclosure::Rewrite::Hollow(_)), _) => {
                    q.push_str(NOTE_HOLLOW);
                    open_approval(w, &row.ws, &row.id, q, &row.text, true)?;
                    row.text.clone()
                }
                _ => {
                    q.push_str("（没能改写，原文未变）");
                    open_approval(w, &row.ws, &row.id, q, &row.text, true)?;
                    row.text.clone()
                }
            };
            if review {
                let decision = channel_message_repo::outbound::send_row(w, &row.id)?
                    .and_then(|r| r.decision_id)
                    .ok_or_else(|| ApiError::not_found("审批卡"))?;
                mark_recovery_review(w, &decision)?;
            }
            steve_store::audit_repo::record(
                w,
                &row.ws,
                "steve",
                "chan_message.rewritten",
                &row.id,
                &json!({"decision": decision_id, "changed": text != row.text}),
            )?;
            channel_message_repo::emit(w, &row.ws, &row.space_id, &row.id);
            Ok(upsert)
        },
    )?;
    if disclosure_upsert == steve_store::channel_message_repo::records::StepUpsert::Inserted {
        metrics::counter!(
            "steve_thread_persisted_steps_total",
            "space_kind" => "guest",
            "kind" => "disclosure",
        )
        .increment(1);
    }
    Ok(())
}

fn replace_recovery_draft(
    w: &mut steve_store::W<'_>,
    row: &mut OutRow,
    decision_id: &str,
    now: i64,
) -> ChannelResult<()> {
    // A changed payload must never reuse a UUID that reached the provider. Retain both
    // its disclosure basis and composer provenance when an invalid rewrite reopens it.
    let next = uid("cm");
    message_repo::copy_for_recovery(w, &row.id, &next, now)?;
    set_status(w, &row.id, &["draft"], DISCARDED)?;
    channel_message_repo::outputs::rebind_message(w, &row.id, &next)?;
    set_decision_result_field(w, decision_id, "draft_message", next.as_str())?;
    channel_message_repo::emit(w, &row.ws, &row.space_id, &row.id);
    row.id = next;
    Ok(())
}

/// The flagged draft could not be rewritten at all (its space or account is gone, the store failed): its
/// text comes back on a card as it was, so it is not left without one.
fn rewrite_failed(ch: &Channels, message_id: &str, decision_id: &str) -> ChannelResult<()> {
    ch.store().write(|w| -> ChannelResult<()> {
        let Some(row) = channel_message_repo::outbound::send_row(w, message_id)? else {
            return Ok(());
        };
        if row.status != "draft" || row.decision_id.as_deref() != Some(decision_id) {
            return Ok(());
        }
        if !steve_store::decision_repo::get(w, decision_id)?.is_some_and(|d| {
            d.status == steve_types::DecisionStatus::Resolved && d.result["choice"] == REWRITE
        }) {
            return Ok(());
        }
        let name = steve_store::channel_spaces::rows::get(w, &row.space_id)?
            .map(|s| spaces::display_title(w, &s))
            .transpose()?
            .unwrap_or_default();
        open_approval(
            w,
            &row.ws,
            &row.id,
            format!("发到「{name}」（没能改写，原文未变）"),
            &row.text,
            true,
        )?;
        channel_message_repo::emit(w, &row.ws, &row.space_id, &row.id);
        Ok(())
    })
}

/// How many stale cards one sweep looks at ([`Outbox::expire_stale`]).
pub const EXPIRY_PAGE: usize = 100;

/// “告诉它怎么回” on card `decision` about message `message`: the composer writes the reply with your
/// words as its instruction (so neither the checks of writing as you nor the decision rules
/// override it), and it goes the usual way: checked, then a draft for your approval. When it does
/// not come out as a reply, a new card says so. Drafted once (`result.composed`). Through the
/// responder's outbound (the [`Outbox`] in the Hub), on a task of its own.
async fn compose_instructed(
    ch: &Channels,
    ws: &str,
    decision: &str,
    message: &str,
    words: &str,
) -> ChannelResult<()> {
    let plan = plan_of(ch.store(), ws, message)?;
    let r = match ch.responder().composer() {
        Some(composer) => {
            let opts = compose::ComposeOpts {
                instruction: Some(instruction_of(words)),
                ..Default::default()
            };
            composer
                .generate(ch, &plan, &opts)
                .await
                .map_err(|e| e.to_string())
        }
        None => Err("没有起草器".to_string()),
    };
    match r {
        Ok(r) if r.generation.outcome == crate::deliver::Outcome::Reply => {
            let Some(out) = ch.responder().outbound() else {
                return Err(ApiError::Internal("没有出站".into()));
            };
            let d = out
                .deliver(
                    ch,
                    &OutRequest {
                        target: OutTarget::reply(&plan),
                        text: r.text,
                        purpose: Purpose::Reply,
                        approve: true,
                        generation: Some(r.generation),
                        auth: Auth::None,
                        operation_id: None,
                    },
                )
                .await?;
            let id = d.message_id().unwrap_or("skipped").to_string();
            ch.store().write(|w| mark_composed(w, decision, &id))?;
        }
        other => {
            if let Err(e) = &other {
                tracing::warn!(decision, "drafting with your words: {e}");
            }
            ch.store().write(|w| -> ChannelResult<()> {
                if mark_composed(w, decision, "failed")? {
                    crate::decide::open_card(
                        w,
                        &plan,
                        &crate::decide::Card {
                            summary: String::new(),
                            reason: crate::decide::Reason::Instruction,
                            note: None,
                            draft: String::new(),
                            starred: false,
                        },
                    )?;
                }
                Ok(())
            })?;
        }
    }
    Ok(())
}

/// What the composer is told when you answered a card with how to reply ([`respond::INSTRUCT`]).
pub fn instruction_of(words: &str) -> String {
    format!(
        "我看过这条消息，这样回：{}\n按我的意思写一条回复，用我的口吻，outcome 写 reply。",
        words.trim()
    )
}

/// Marks a card answered with your words as drafted (`result.composed`: the draft's id, or
/// `failed`), so it is drafted once.
fn mark_composed(w: &mut steve_store::W<'_>, id: &str, what: &str) -> ChannelResult<bool> {
    let mut decisions = steve_store::DecisionRows(w);
    let Some(row) = decisions
        .get(id)?
        .filter(|row| row.result["composed"].is_null())
    else {
        return Ok(false);
    };
    let mut result = match row.result {
        Value::Object(fields) => fields,
        Value::Null => serde_json::Map::new(),
        _ => return Ok(false),
    };
    result.insert("composed".into(), what.into());
    decisions.set_result(id, &Value::Object(result))?;
    Ok(true)
}

/// Approves draft `m` (its approval `dd`) as answered from card `card`: pending, sent after the
/// account's delay, undoable within it. Returns when it goes out.
fn approve_draft(
    w: &mut steve_store::W<'_>,
    cx: &DecisionCx<'_>,
    m: &str,
    dd: &str,
    text: &str,
    card: &str,
    now: i64,
) -> ApiResult<i64> {
    let row = own_out(w, cx.ws, m)?;
    let send_at = now + send_delay_ms(w, &row)?;
    delivery_repo::transition(w, m, &["draft"], "pending", SentAt::Clear)?;
    let mut decisions = steve_store::DecisionRows(w);
    let approval = decisions
        .get(dd)?
        .ok_or_else(|| ApiError::not_found("decision"))?;
    if !decisions.resolve_choice(
        &approval,
        cx.actor,
        "yes",
        text,
        &json!({"choice": "yes", "hash": text_hash(text), "send_at": send_at, "from_card": card}),
        Some(&steve_store::DecisionUndo::Domain),
    )? {
        return Err(ApiError::conflict(steve_i18n::t!("channels.error.handled")));
    }
    Ok(send_at)
}

/// The note on an approval of a card's draft the check flagged, or could not finish checking:
/// `{}` is what the check found ([`check_note`], without its brackets).
pub const CARD_DRAFT_FLAGGED: &str = "（卡片上的草稿{}）";

/// “发这条草稿” on card `decision` about `message`: the draft is a model's text (the composer's
/// candidate, a reply it meant for you, the voice check's last try, a starred contact's reply), so it
/// is checked for disclosure like any reply before it goes out (B1's outbound check for the space's
/// audience). It passes: approved by your click, sent after the usual delay, undoable within it. It
/// does not (or the check could not run): the usual approval, with the suspicious parts marked; you
/// decide again. The card keeps the verdict (`result.check`) and the message (`result.composed`).
/// Once per card.
async fn send_chosen(
    ch: &Channels,
    ws: &str,
    decision: &str,
    message: &str,
    text: &str,
    by: &str,
) -> ChannelResult<()> {
    let plan = plan_of(ch.store(), ws, message)?;
    let t = OutTarget::reply(&plan);
    let now = ch.now();
    let Some((p, audience, said, seen)) = ch.store().read(|r| -> ChannelResult<_> {
        if steve_store::DecisionRows(r)
            .get(decision)?
            .is_none_or(|card| !card.result["composed"].is_null())
        {
            return Ok(None);
        }
        let p = place(r, &t.ws, &t.connection_id, &t.space_id, None)?;
        let a = disclosure::space_audience(r, &p.space, &p.account, &p.owner_user, now)?;
        let seen = seen_of(r, ws, &t.space_id, message, p.mode, now)?;
        Ok(Some((p, a, audience_said(r, &t)?, seen)))
    })?
    else {
        return Ok(());
    };
    let cx = CheckCx {
        ws: ws.into(),
        actor: match (&p.persona, p.mode) {
            (Some(per), _) => per.bot_id.clone(),
            (None, Mode::Own) => "me".into(),
            (None, Mode::Bot) => "steve".into(),
        },
        draft_model: None,
        audience_said: said,
        audience_seen: seen,
        style_samples: Vec::new(),
        skip_model: false,
        internal_skip: false,
        // on a task of its own: nobody waits on it
        patient: true,
    };
    let res = b1::check(ch.modules(), &cx, &audience, text, &[]).await;
    let leak = res.verdict != Verdict::Pass;
    let verdict = verdict_code(&res, false);
    let now = ch.now();
    ch.store().write(|w| -> ChannelResult<()> {
        let Some(card) = steve_store::DecisionRows(w)
            .get(decision)?
            .filter(|card| card.result["composed"].is_null())
        else {
            return Ok(());
        };
        let (m, dd) = respond::open_draft(w, &plan, text, now)?;
        steve_store::channel_message_repo::reactions::expect_answer(w, &plan.message_id, &m)?;
        basis::insert(
            w,
            &NewBasis {
                ws: ws.into(),
                message_id: m.clone(),
                entries: res.entries.clone(),
                rewrites: Vec::new(),
                verdict: verdict.into(),
                answer_model: None,
                check_model: res.check_model.clone(),
                skipped: res.skipped,
                spans: if leak { res.spans.clone() } else { Vec::new() },
            },
            now,
        )?;
        if leak {
            let note = check_note(&res);
            let note = note.trim_start_matches('（').trim_end_matches('）');
            let mut rows = steve_store::DecisionRows(w);
            if let Some(approval) = rows.get(&dd)? {
                let question = approval.question + &CARD_DRAFT_FLAGGED.replace("{}", note);
                rows.edit_card(&dd, Some(&question), None, None)?;
            }
        } else {
            let cx = DecisionCx {
                ws,
                actor: by,
                choice: "yes",
                text,
            };
            approve_draft(w, &cx, &m, &dd, text, decision, now)?;
        }
        let mut result = card.result;
        if result.is_null() {
            result = json!({});
        }
        if let Some(fields) = result.as_object_mut() {
            fields.insert("composed".into(), json!(m));
            fields.insert(
                "check".into(),
                json!(match res.verdict {
                    Verdict::Pass => "pass",
                    Verdict::Leak => "leak",
                    Verdict::Unchecked => "unchecked",
                }),
            );
            steve_store::DecisionRows(w).set_result(decision, &result)?;
        }
        steve_store::audit_repo::record(
            w,
            ws,
            by,
            if leak {
                "chan_message.draft"
            } else {
                "chan_message.approve"
            },
            &m,
            &json!({"decision": dd, "card": decision, "choice": respond::SEND_DRAFT,
                    "verdict": verdict}),
        )?;
        w.emit(steve_types::DomainEvent::from(
            steve_types::WorkEvent::Decision {
                ws: ws.into(),
                id: decision.into(),
                item_id: Some(None),
            },
        ));
        channel_message_repo::emit(w, ws, &plan.space_id, &m);
        Ok(())
    })
}

/// A receipt from a fixed template (an item's “收到，已记为 …”, a handoff's “我请 … 来看。” or its failure
/// note): nothing a model wrote, so only the local checks run on it.
fn template(req: &OutRequest) -> bool {
    matches!(req.purpose, Purpose::Item | Purpose::HandoffAck) && req.generation.is_none()
}

/// Whether `auth` may let a message out without a draft on an account in `mode` (step 2). The
/// store check comes again in [`verify`].
pub fn direct_ok(mode: Mode, auth: &Auth) -> bool {
    match (mode, auth) {
        (_, Auth::None) => false,
        (Mode::Bot, Auth::Requester { .. }) => true,
        (Mode::Own, Auth::Requester { .. }) => false,
        (_, Auth::Decision { .. }) => true,
        (Mode::Bot, Auth::Rule { .. } | Auth::Grant { .. } | Auth::Step { .. }) => true,
        (Mode::Bot, Auth::Trigger { .. }) => false,
        (Mode::Own, Auth::Trigger { .. }) => true,
        // your approval of exactly this step (its text was on the card)
        (Mode::Own, Auth::Step { gate, .. }) => *gate,
        (Mode::Own, Auth::Rule { .. } | Auth::Grant { .. }) => false,
    }
}

/// The space as outbound `row` goes out: through the identity of its sender's account there (your
/// own account answering a trigger word, also where a bot is the voice), else through the space's
/// voice. `None` for an answer to a trigger word whose account is no longer in the chat: it goes
/// out as you or not at all.
pub(crate) fn sending_space(
    r: &mut impl steve_store::Read,
    row: &OutRow,
) -> ChannelResult<Option<SpaceRow>> {
    let mut space = steve_store::channel_spaces::rows::get(r, &row.space_id)?
        .ok_or_else(|| ApiError::not_found("空间"))?;
    let conn = match &row.sender_account_id {
        Some(account) => {
            steve_store::channel_spaces::active_connection_for_account(r, &row.space_id, account)?
        }
        None => None,
    };
    match conn {
        Some(conn) => space.connection_id = conn,
        None if row.on_behalf == "proxy" => return Ok(None),
        None => {}
    }
    Ok(Some(space))
}

/// Checks the authorization of `row` against the store. `Err` carries the reason for the audit.
pub fn verify(
    r: &mut impl steve_store::Read,
    row: &OutRow,
    auth: &Auth,
    now: i64,
) -> ChannelResult<Result<(), String>> {
    let Some(space) = sending_space(r, row)? else {
        return Ok(Err("not in the chat".into()));
    };
    let (account, mode) = bindings::connection_account(r, &row.ws, &space.connection_id)?;
    if spaces::settings(r, &space.id)?.attention == spaces::Attention::Blocked {
        return Ok(Err("space blocked".into()));
    }
    if row.sender_account_id.as_deref() != Some(account.as_str()) {
        return Ok(Err("sender".into()));
    }
    if let Err(why) = crate::pipeline::verify_route(r, &row.id, now)? {
        return Ok(Err(why));
    }
    if let Some(id) = &row.decision_id
        && let Some(d) = steve_store::decision_repo::get(r, id)?
        && d.result["recovery_review"] == true
        && !matches!(auth, Auth::Decision { id: approved } if approved == id)
    {
        return Ok(Err("recovery draft requires its human approval".into()));
    }
    if !direct_ok(mode, auth) {
        return Ok(Err(format!("{} on {}", auth.code(), mode.code())));
    }
    let ok = match auth {
        Auth::None => false,
        Auth::Requester { user } => {
            steve_store::Members::new(r).role(&row.ws, user)?.is_some()
                && channel_message_repo::outputs::by_message(r, &row.id)?
                    .is_some_and(|delivery| delivery.ws == row.ws && delivery.requester == *user)
        }
        Auth::Decision { id } => {
            let d = steve_store::decision_repo::get(r, id)?;
            d.is_some_and(|d| {
                let choice = d.result["choice"].as_str().unwrap_or("");
                d.workspace_id == row.ws
                    && d.subject_type == SUBJECT_MESSAGE
                    && d.subject_id == row.id
                    && d.status == steve_types::DecisionStatus::Resolved
                    && row.decision_id.as_deref() == Some(d.id.as_str())
                    && ((d.kind == "approve" && choice == "yes")
                        || (d.kind == "fail" && choice == "retry"))
                    && d.result["hash"].as_str() == Some(text_hash(&row.text).as_str())
                    && d.result["send_at"].as_i64().is_some_and(|t| t <= now)
            })
        }
        Auth::Rule { source, act } => {
            let set = spaces::settings(r, &space.id)?;
            let rules_v = match &set.rules {
                Some(r) => r.clone(),
                None => spaces::channel_settings(r, &row.ws, &space.connection_id)?
                    .map(|s| s.rules)
                    .unwrap_or(Value::Null),
            };
            let speaks = matches!(act, Act::Reply | Act::CreateItem | Act::Handoff);
            let replies = speaks
                && rules::load(&rules_v, mode)
                    .iter()
                    .any(|r| r.act.code() == act.code());
            let src =
                channel_message_repo::ingress::external_id_in_space(r, &row.ws, &space.id, source)?;
            set.participation_mode == steve_types::ParticipationMode::Active
                && set.flow_id.is_none()
                && replies
                && src.is_some()
                && src == row.reply_to
        }
        Auth::Trigger { source } => {
            crate::arbiter::command(r, &row.ws, &space, &space.connection_id, source)?.is_some()
        }
        // only a grant for the flow version the run is running
        Auth::Grant {
            flow_id,
            flow_version,
            ..
        } => steve_store::GrantRows(r).flow_granted(&steve_store::FlowGrant {
            ws: &row.ws,
            flow: flow_id,
            version: *flow_version,
            capability: crate::flow_actions::CAPABILITY,
            resource_type: "space",
            resource_id: &space.id,
            at: now,
        })?,
        Auth::Step {
            run_id,
            node_id,
            gate,
        } => match steve_flow::runs::get(r, run_id) {
            Ok(Some(run)) if run.workspace_id == row.ws => {
                let ctx = &run.context;
                let by_gate = ctx["approved"][node_id] == json!(true)
                    || (ctx["resume"]["node"] == json!(node_id)
                        && ctx["resume"]["gate"] == json!(steve_flow::engine::GATE_YES));
                if *gate {
                    by_gate
                } else {
                    by_gate || ctx.get("approved_by").is_some_and(|v| !v.is_null())
                }
            }
            _ => false,
        },
    };
    Ok(if ok {
        Ok(())
    } else {
        Err(format!("{} not valid", auth.code()))
    })
}

/// Purposes said by themselves, not asked for by anyone: a rule's acknowledgements. Not drafted
/// where writes are refused for now ([`write_blocks`]); a rule's generated reply is not even
/// generated there ([`crate::Replies`]). Your trigger words, `/bot`, a flow and an agent's update go
/// on and are kept as not sent.
fn automatic(p: Purpose) -> bool {
    matches!(p, Purpose::Item | Purpose::HandoffAck)
}

/// Purposes whose sending answers the inbound message (its reaction turns “done”): a reply, your
/// `/bot`. An item's “收到，已记为…” does not — the item ending does.
fn completes(p: Purpose) -> bool {
    matches!(p, Purpose::Reply | Purpose::Trigger)
}

// ---------------------------------------------------------------- the outbox

/// What [`Outbox::send`] did.
#[derive(Debug, Clone, PartialEq)]
pub enum SendOutcome {
    /// Out; `external_id` is the provider's message id when it gave one.
    Sent { external_id: Option<String> },
    /// The authorization did not hold: back to a draft with its approval.
    Drafted { decision_id: String },
    /// The provider failed: `failed`, a `fail` decision (retry / rewrite for review / discard).
    Failed { error: String, decision_id: String },
    /// The provider refuses writes there for now ([`ProviderError::Blocked`]) and the one notice
    /// about it is already out: `failed`, no card ([`write_blocks`]).
    Blocked { error: String },
    /// Sent without an answer: `unknown`, it may be out (sent again under the same dedupe key
    /// while the provider drops repeats, else you are asked).
    Unknown { error: String },
    /// Not pending, already claimed, gone, or waiting for its connection.
    Skipped,
}

/// An `unknown` message: its id, the dedupe window of the side it went out on, its first try.
type Unknown = (String, Option<Duration>, Option<i64>);

/// C6's outbound. Share one `Arc<Outbox>` between [`crate::Replies::outbound`], the queue and the
/// item hook.
pub struct Outbox {
    background: Mutex<tokio::task::JoinSet<()>>,
    stopped: std::sync::atomic::AtomicBool,
    link: OutLink,
    as_user: BTreeMap<String, Arc<dyn ActAsUser>>,
    /// Drafts being rewritten now (“改写后再看”), each on a task of its own.
    rewriting: Arc<Mutex<std::collections::HashSet<String>>>,
    /// Item conversions being resumed from their durable decision results.
    converting: Arc<Mutex<std::collections::HashSet<String>>>,
    /// Where the sweep of stale cards goes on (`created`, `id` of the last card it looked at), so
    /// cards it leaves open never hold up the ones after them ([`Outbox::expire_stale`]).
    expiry_cursor: Mutex<Option<(i64, String)>>,
    // Transient per-row deferrals do not change claims or authorization. A restart retries immediately.
    deferred: Arc<steve_runtime::due::RowDeadlines>,
    // Exponential backoff deadlines for `"unknown"` sends waiting inside their dedupe window.
    unknown_deferred: Arc<steve_runtime::due::RowDeadlines>,
    // Per-row attempt counters driving exponential deferral backoff.
    defer_attempts: Arc<Mutex<std::collections::HashMap<String, u32>>>,
    // Active queue wake handle set by `spawn_queue` so restored readiness wakes `due_loop`.
    queue_wake: Arc<Mutex<Option<Arc<tokio::sync::Notify>>>>,
    // Hook registered onto `Channels` so readiness recovery clears deferrals immediately.
    wake_hook: Arc<dyn Fn() + Send + Sync>,
    #[cfg(feature = "fake")]
    before_attempt: Mutex<Option<(Arc<tokio::sync::Barrier>, Arc<tokio::sync::Barrier>)>>,
}

// Send stages retain the original claim mark and the pre-claim row, including its uncertainty.
struct PreparedSend {
    space: SpaceRow,
    mode: Mode,
    adapter: String,
    text: String,
    at: Vec<String>,
    in_thread: bool,
}

struct SendBody {
    text: String,
    at: Vec<String>,
    fresh_first_attempt: bool,
}

pub(crate) fn is_owner_trigger_source(
    r: &mut impl steve_store::Read,
    ws: &str,
    space: &SpaceRow,
    src_id: &str,
) -> ChannelResult<bool> {
    Ok(
        crate::arbiter::command(r, ws, space, &space.connection_id, src_id)?
            .is_some_and(|cmd| cmd.from_self),
    )
}

struct SendAttempt<'a> {
    outbox: &'a Outbox,
    ch: &'a Channels,
    row: &'a OutRow,
    auth: &'a Auth,
    prepared: &'a PreparedSend,
    claim: i64,
    again: bool,
}

fn prepare_send(ch: &Channels, row: &OutRow) -> ChannelResult<PreparedSend> {
    let store = ch.store();
    store.read(|r| -> ChannelResult<_> {
        // as the account it was written for, or not at all (your answer, you no longer there)
        let space = sending_space(r, &row)?
            .ok_or_else(|| ApiError::rule("你的账号已经不在这个聊天里，不再回复"))?;
        let (account, mode) = bindings::connection_account(r, &row.ws, &space.connection_id)?;
        // the answer to a trigger word: `[AI] `-marked and placed as its settings say
        let trigger = (row.on_behalf == "proxy")
            .then(|| spaces::channel_settings(r, &row.ws, &space.connection_id))
            .transpose()?
            .flatten()
            .map(|s| Trigger::from_value(&s.trigger));
        let (_, adapter) = steve_store::connections::connection_kind(r, &space.connection_id)?
            .ok_or_else(|| {
                steve_store::StoreError::Storage("sending connection disappeared".into())
            })?;
        let text = Outbox::final_text(r, &row)?;
        let marked = match mode {
            Mode::Own if row.on_behalf == "proxy" => trigger.as_ref().is_some_and(|t| t.mark),
            Mode::Own => {
                let per_send = match row.decision_id.as_deref() {
                    Some(did) => steve_store::decision_repo::get(r, did)?
                        .and_then(|d| d.result["ai_mark"].as_bool()),
                    None => None,
                };
                match per_send {
                    Some(v) => v,
                    None => spaces::effective_ai_mark(r, &row.ws, &space.id, &space.connection_id)?,
                }
            }
            Mode::Bot => false,
        };
        let text = if marked {
            b1::with_ai_prefix(&text)
        } else {
            b1::strip_ai_prefix(&text).to_string()
        };
        let kind = SpaceKind::parse(&space.kind).unwrap_or(SpaceKind::Group);
        // a private chat has no threads to speak of: a quoting reply there
        let in_thread = match &trigger {
            Some(t) => t.reply == crate::rules::ReplyStyle::Thread && kind != SpaceKind::Dm,
            None => crate::syntax::reply_in_thread(&adapter, kind, row.thread_key.as_deref()),
        };
        // @ the peer replied to in a group (both Bot and Mode::Own accounts; never @-mention self).
        let at = resolve_reply_mention_handle(ch, r, row, &space, &account, &adapter, kind)?
            .into_iter()
            .collect();
        Ok(PreparedSend {
            space,
            mode,
            adapter,
            text,
            at,
            in_thread,
        })
    })
}

/// Resolves the connection-scoped handle for `@`-mentioning a peer sender in group spaces.
/// Neither `Mode::Bot` nor `Mode::Own` mentions itself: returns `Ok(None)` immediately when
/// `sender == account` before resolving ext_ws realms or looking up connection handles.
fn resolve_reply_mention_handle(
    ch: &Channels,
    r: &mut impl steve_store::Read,
    row: &OutRow,
    space: &SpaceRow,
    account: &str,
    adapter: &str,
    kind: SpaceKind,
) -> ChannelResult<Option<String>> {
    if !kind.is_group() || space.kind == "self_note" {
        return Ok(None);
    }
    let mut sender = if let Some(reply_to) = &row.reply_to {
        steve_store::channel_message_repo::ingress::sender_for_external(r, &row.space_id, reply_to)?
    } else {
        None
    };
    if sender.is_none()
        && let Some(src_id) =
            steve_store::channel_message_repo::incoming_reactions::reply_source_of(r, &row.id)?
        && let Some(msg) = steve_store::channel_message_repo::provider::message(r, &src_id)?
        && msg.space == row.space_id
    {
        sender = msg.sender_account;
    }
    let Some(sender) = sender else {
        return Ok(None);
    };
    if sender == account {
        return Ok(None);
    }
    let prefix: Option<String> = if adapter == crate::adapters::ext_ws::ADAPTER
        || adapter == crate::adapters::ext_ws::BOT_ADAPTER
    {
        let live_realm = ch
            .drivers()
            .get(&space.connection_id)
            .map(|b| b.effective_hello().realm.as_str().to_owned())
            .filter(|s| !s.is_empty());
        let realm = match live_realm {
            Some(realm) => Some(realm),
            None => steve_store::connections::config(r, &space.connection_id)?
                .and_then(|c| {
                    c.get(crate::adapters::ext_ws::REALM)
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                })
                .filter(|s| !s.is_empty()),
        };
        let Some(realm) = realm else {
            tracing::debug!(
                connection = %space.connection_id,
                space = %row.space_id,
                message = %row.id,
                "skipping group reply mention: ext_ws realm unavailable"
            );
            return Ok(None);
        };
        Some(format!("{realm}:id:"))
    } else {
        crate::syntax::mention_handle_prefix(adapter).map(str::to_owned)
    };
    let handle = match steve_store::accounts::connection_mention_handle(
        r,
        &row.ws,
        &space.connection_id,
        &sender,
        prefix.as_deref(),
    )? {
        Some(h) => Some(h),
        None => steve_store::accounts::sender_info(r, &row.ws, &sender)?
            .map(|info| info.handle)
            .filter(|h| !h.is_empty() && prefix.as_deref().is_none_or(|p| h.starts_with(p))),
    };
    if handle.is_none() {
        tracing::debug!(
            connection = %space.connection_id,
            space = %row.space_id,
            message = %row.id,
            sender = %sender,
            "skipping group reply mention: no matching handle"
        );
    }
    Ok(handle)
}

fn claim_permission(
    w: &mut steve_store::W<'_>,
    row: &OutRow,
    auth: &Auth,
    tried: Option<i64>,
    now: i64,
) -> ChannelResult<Option<SendOutcome>> {
    // its space has no live connection any more (disconnected, cleaned up): it can never be
    // sent, so it fails once instead of being picked up by the queue forever
    let live = steve_store::channel_spaces::rows::active_route(
        w,
        &row.space_id,
        row.sender_account_id.as_deref(),
    )?
    .is_some_and(|route| route.space_status == "active" && route.connection_status != "revoked");
    if !live {
        fail_orphaned_message(w, &row)?;
        return Ok(Some(SendOutcome::Skipped));
    }
    // you answered yourself since, the sender's later message took it into its turn, or the
    // space no longer lets Steve reply for you: an automatic send is dropped; an explicit
    // approval still applies (crate::presence).
    if !approved_by_you(w, auth)?
        && let Some(e) = crate::presence::stop_out(w, &row.ws, &row.id, now)?
    {
        drop_for_you(w, &row, &["pending", "unknown"], None, &e)?;
        return Ok(Some(SendOutcome::Skipped));
    }
    if let Err(why) = verify(w, &row, auth, now)? {
        // tried before and may be out: not a draft to approve again (a new text under the
        // same dedupe key would be dropped), it stays unknown and you are asked
        if tried.is_some() {
            delivery_repo::transition(
                w,
                &row.id,
                &["pending", "unknown"],
                "unknown",
                SentAt::Clear,
            )?;
            channel_message_repo::emit(w, &row.ws, &row.space_id, &row.id);
            return Ok(Some(SendOutcome::Skipped));
        }
        // not authorized after all: back to a draft, nothing leaves
        set_status(w, &row.id, &["pending", "unknown"], "draft")?;
        send_state::forget(w, &row.id)?;
        let space = steve_store::channel_spaces::rows::get(w, &row.space_id)?
            .ok_or_else(|| ApiError::not_found("空间"))?;
        let speaker = place(
            w,
            &row.ws,
            &space.connection_id,
            &row.space_id,
            row.persona_id.as_deref(),
        )?
        .speaker;
        let d = match steve_store::DecisionRows(w).open_for(&row.ws, SUBJECT_MESSAGE, &row.id)? {
            Some(d) if d.kind == "approve" => d.id,
            _ => {
                let title = spaces::display_title(w, &space)?;
                open_approval(
                    w,
                    &row.ws,
                    &row.id,
                    format!("{speaker}发到「{title}」"),
                    &row.text,
                    false,
                )?
            }
        };
        steve_store::audit_repo::record(
            w,
            &row.ws,
            "steve",
            "chan_message.send.refused",
            &row.id,
            &json!({"auth": auth.code(), "why": why}),
        )?;
        channel_message_repo::emit(w, &row.ws, &row.space_id, &row.id);
        return Ok(Some(SendOutcome::Drafted { decision_id: d }));
    }
    Ok(None)
}

impl Outbox {
    fn claim_outbound(
        &self,
        ch: &Channels,
        id: &str,
        auth: &Auth,
        again: bool,
        now: i64,
    ) -> ChannelResult<Result<OutRow, SendOutcome>> {
        ch.store().write(|w| -> ChannelResult<_> {
            let Some(row) = channel_message_repo::outbound::send_row(w, id)? else {
                return Ok(Err(SendOutcome::Skipped));
            };
            let stale = row.sent.is_some_and(|t| t < now - CLAIM_STALE_MS);
            let pending = row.status == "pending" && (row.sent.is_none() || stale);
            if !(pending || (again && row.status == "unknown")) {
                return Ok(Err(SendOutcome::Skipped));
            }
            // a starred contact's notification you answered yourself meanwhile: let go, not sent
            if crate::notifications::answered(w, &row.id, now)? {
                set_status(w, &row.id, &["pending", "unknown"], DISCARDED)?;
                channel_message_repo::emit(w, &row.ws, &row.space_id, &row.id);
                return Ok(Err(SendOutcome::Skipped));
            }
            if crate::notifications::deferred(w, &row.id, now)? {
                steve_store::notification_repo::postpone_delivery(w, &row.id, now + 10_000)?;
                return Ok(Err(SendOutcome::Skipped));
            }
            let tried = match self.claim_window(ch, w, &row, now)? {
                Ok(tried) => tried,
                Err(outcome) => return Ok(Err(outcome)),
            };
            if let Some(outcome) = claim_permission(w, &row, auth, tried, now)? {
                return Ok(Err(outcome));
            }
            let n = delivery_repo::claim(w, &row.id, now, now - CLAIM_STALE_MS, again)?;
            Ok(if n {
                Ok(row)
            } else {
                Err(SendOutcome::Skipped)
            })
        })
    }

    fn claim_window(
        &self,
        ch: &Channels,
        w: &mut steve_store::W<'_>,
        row: &OutRow,
        now: i64,
    ) -> ChannelResult<Result<Option<i64>, SendOutcome>> {
        // tried before: again only while the provider drops repeats
        let tried = send_state::get(w, &row.id)?.and_then(|s| s.first_at);
        if let Some(first) = tried {
            let window = steve_store::channel_spaces::rows::active_route(
                w,
                &row.space_id,
                row.sender_account_id.as_deref(),
            )?
            .and_then(|route| self.send_dedup(ch, w, &row.ws, &route.connection, &route.adapter))
            .map(|d| d.as_millis() as i64);
            if !window.is_some_and(|w| now < first + w) {
                delivery_repo::transition(
                    w,
                    &row.id,
                    &["pending", "unknown"],
                    "unknown",
                    SentAt::Clear,
                )?;
                channel_message_repo::emit(w, &row.ws, &row.space_id, &row.id);
                return Ok(Err(SendOutcome::Skipped));
            }
        }
        Ok(Ok(tried))
    }
}

impl SendAttempt<'_> {
    fn cap(&self) -> Option<&'static str> {
        match self.prepared.mode {
            Mode::Own => Some(spaces::SEND_AS_USER_CAP),
            Mode::Bot => Some(spaces::SEND_CAP),
        }
    }

    async fn review_retry(&self) -> ChannelResult<Option<SendOutcome>> {
        let ch = self.ch;
        let row = self.row;
        let auth = self.auth;
        let claim = self.claim;
        let text = &self.prepared.text;
        let space = &self.prepared.space;
        let retry = ch.store().read(|r| -> ChannelResult<bool> {
            Ok(
                matches!(auth, Auth::Decision { id } if steve_store::decision_repo::get(r, id)?
                .is_some_and(|d| (d.kind == "fail" && d.result["choice"] == "retry") || d.result["recovery_review"] == true))
                    && send_state::get(r, &row.id)?.is_none_or(|s| s.first_at.is_none()),
            )
        })?;
        if retry {
            // Permission recovery is not approval of stale disclosure facts. Reload the audience
            // and original knowledge; no automatic rewrite or send when this check no longer passes.
            let l = later_of(ch.store(), &row.id, ch.now())?;
            let check = match &l {
                Some(l) => check_again(ch, l, &text).await,
                None => CheckResult {
                    verdict: Verdict::Leak,
                    entries: Vec::new(),
                    spans: vec![b1::Span {
                        text: String::new(),
                        reason: b1::R_BASIS_GONE.into(),
                    }],
                    check_model: None,
                    skipped: None,
                },
            };
            let old = l.as_ref().map(|l| &l.b);
            let decision = ch.store().write(|w| -> ChannelResult<Option<String>> {
                let current = channel_message_repo::outbound::send_row(w, &row.id)?;
                if !current.is_some_and(|r| {
                    r.status == "pending" && r.sent == Some(claim) && r.text == row.text
                }) {
                    return Ok(None);
                }
                let pass = check.verdict == Verdict::Pass;
                basis::insert(
                    w,
                    &NewBasis {
                        ws: row.ws.clone(),
                        message_id: row.id.clone(),
                        entries: check.entries.clone(),
                        rewrites: old
                            .as_ref()
                            .and_then(|b| serde_json::from_value(b.rewrites.clone()).ok())
                            .unwrap_or_default(),
                        verdict: verdict_code(&check, false).into(),
                        answer_model: old.as_ref().and_then(|b| b.answer_model.clone()),
                        check_model: check.check_model.clone(),
                        skipped: check.skipped,
                        spans: check.spans.clone(),
                    },
                    ch.now(),
                )?;
                if pass {
                    return Ok(None);
                }
                set_status(w, &row.id, &["pending"], "draft")?;
                send_state::forget(w, &row.id)?;
                let title = spaces::display_title(w, space)?;
                let decision = open_approval(
                    w,
                    &row.ws,
                    &row.id,
                    format!("发到「{title}」{}", check_note(&check)),
                    &row.text,
                    check.verdict == Verdict::Leak && !disclosure::not_run(&check),
                )?;
                channel_message_repo::emit(w, &row.ws, &row.space_id, &row.id);
                Ok(Some(decision))
            })?;
            if let Some(decision_id) = decision {
                return Ok(Some(SendOutcome::Drafted { decision_id }));
            }
        }
        Ok(None)
    }

    async fn defer_before_send(
        &self,
        error: &str,
        undo_attempt: bool,
    ) -> ChannelResult<SendOutcome> {
        enum DeferDecision {
            Skipped,
            Deferred { expiry_at: Option<i64> },
            Expired,
        }

        let ch = self.ch;
        let row = self.row;
        let claim = self.claim;
        let now = ch.now();
        let decision = ch.store().write(|w| -> ChannelResult<DeferDecision> {
            if !delivery_repo::has_claim(w, &row.id, claim)? {
                return Ok(DeferDecision::Skipped);
            }
            let anchor = message_repo::defer_anchor(w, &row.id, row.decision_id.as_deref())?;
            let is_notification = steve_store::notification_repo::by_output(w, &row.id)?.is_some();
            let expiry_at = (!is_notification)
                .then(|| anchor.map(|a| a.saturating_add(LATE_MS)))
                .flatten();
            if expiry_at.is_some_and(|exp| now >= exp) {
                return Ok(DeferDecision::Expired);
            }
            if undo_attempt {
                send_state::reset_unstarted_attempt(w, &row.id)?;
            }
            send_state::keep(w, &row.id, self.auth)?;
            send_state::error(w, &row.id, error)?;
            delivery_repo::release_claim(w, &row.id, claim)?;
            Ok(DeferDecision::Deferred { expiry_at })
        })?;

        match decision {
            DeferDecision::Skipped => Ok(SendOutcome::Skipped),
            DeferDecision::Deferred { expiry_at } => {
                self.outbox.defer_row_backoff(&row.id, now, expiry_at);
                Ok(SendOutcome::Skipped)
            }
            DeferDecision::Expired => {
                let r = self.outbox.failed(ch, row, self.auth, error, None, claim);
                self.react_failed_if_terminal(&r).await;
                r
            }
        }
    }

    async fn waits_for_connection(&self) -> ChannelResult<Option<SendOutcome>> {
        let ch = self.ch;
        let row = self.row;
        let space = &self.prepared.space;
        let claim = self.claim;
        let cap = self.cap();
        // paused or to be authorized again: it waits (unclaimed) and goes out once resumed
        let waits = ch
            .store()
            .read(|c| may_write_in(c, &row.ws, &space.connection_id, cap))
            .ok()
            .is_some_and(|r| matches!(r, Err(WriteRefusal::Later(_))));
        if waits {
            ch.store()
                .write(|w| delivery_repo::release_claim(w, &row.id, claim))?;
            return Ok(Some(SendOutcome::Skipped));
        }
        if !self.again
            && row.sent.is_none()
            && ch.drivers().get(&space.connection_id).is_some_and(|b| {
                b.effective_hello().auth_state == steve_channel_api::AuthState::Degraded
            })
        {
            let outcome = self
                .defer_before_send(&steve_i18n::t!("channels.ext_ws.session_degraded"), false)
                .await?;
            return Ok(Some(outcome));
        }
        Ok(None)
    }

    async fn connection(
        &self,
    ) -> ChannelResult<Result<steve_modules::accounts::connections::ConnCx, SendOutcome>> {
        let ch = self.ch;
        let row = self.row;
        match ch
            .connections()
            .cx_for(&row.ws, &self.prepared.space.connection_id, self.cap())
        {
            Ok(cx) => Ok(Ok(cx)),
            Err(error) => {
                let outcome = if self.again || row.sent.is_some() {
                    self.outbox
                        .unknown(ch, row, &error.to_string(), self.claim)?
                } else {
                    let r = self.outbox.failed(
                        ch,
                        row,
                        self.auth,
                        &error.to_string(),
                        None,
                        self.claim,
                    );
                    if self.is_owner_trigger_attempt() {
                        self.react_failed_if_terminal(&r).await;
                    }
                    r?
                };
                Ok(Err(outcome))
            }
        }
    }

    fn record_attempt(&self) -> ChannelResult<Option<SendBody>> {
        let ch = self.ch;
        let row = self.row;
        let auth = self.auth;
        let space = &self.prepared.space;
        let text = &self.prepared.text;
        let at = &self.prepared.at;
        let cap = self.cap();
        let claim = self.claim;
        // Re-read live consent and the pinned recipient at the actual attempt boundary. No await
        // separates this transaction from the adapter invocation. A completed PUT before this point
        // wins; it cannot cancel an already-started external request.
        let attempted = ch.store().write(|w| -> ChannelResult<_> {
            let now = ch.now();
            if !delivery_repo::has_claim(w, &row.id, claim)? {
                return Ok(None);
            }
            if crate::notifications::answered(w, &row.id, now)? {
                set_status(w, &row.id, &["pending"], DISCARDED)?;
                channel_message_repo::emit(w, &row.ws, &row.space_id, &row.id);
                return Ok(None);
            }
            if crate::notifications::deferred(w, &row.id, now)?
                || verify(w, row, auth, now)?.is_err()
                || may_write_in(w, &row.ws, &space.connection_id, cap)?.is_err()
            {
                delivery_repo::release_claim(w, &row.id, claim)?;
                steve_store::notification_repo::postpone_delivery(w, &row.id, now + 10_000)?;
                return Ok(None);
            }
            let fresh_first_attempt =
                send_state::get(w, &row.id)?.is_none_or(|s| s.first_at.is_none());
            let (text, at) = send_state::attempt(w, &row.id, auth, text, at, now)?;
            Ok(Some(SendBody {
                text,
                at,
                fresh_first_attempt,
            }))
        })?;
        Ok(attempted)
    }

    async fn invoke(
        &self,
        cx: &steve_modules::accounts::connections::ConnCx,
        body: &SendBody,
    ) -> Result<Sent, ProviderError> {
        let ch = self.ch;
        let row = self.row;
        let mode = self.prepared.mode;
        let adapter = &self.prepared.adapter;
        let space = &self.prepared.space;
        let in_thread = self.prepared.in_thread;
        let text = &body.text;
        let at = body.at.clone();
        let owner_command = self.is_owner_trigger_attempt();
        match (mode, self.outbox.as_user.get(adapter)) {
            (Mode::Own, Some(u)) => {
                let to = match &row.reply_to {
                    Some(r) => {
                        let to = ch
                            .store()
                            .read(|db| replied_ref(db, &row.space_id, &space.connection_id, r))
                            .unwrap_or_else(|_| MessageRef::platform(&space.external_id, r));
                        ActTarget::Reply { to, in_thread }
                    }
                    None => ActTarget::Space {
                        ext_id: space.external_id.clone(),
                    },
                };
                let mut content = OutContent::text(text.clone());
                content.uuid = Some(row.id.clone());
                content.at = at;
                content.space_ext_id = Some(space.external_id.clone());
                content.owner_command = owner_command;
                u.send(&cx, &to, &content, &SendKey(row.id.clone()))
                    .await
                    .map_err(provider_error)
            }
            _ => match ch.adapter(&adapter) {
                Some(a) => {
                    // Preserve source-only reply targets for adapters that support them. The
                    // default send_message bridge falls back to the space without a platform id.
                    let to = match &row.reply_to {
                        Some(r) => ActTarget::Reply {
                            to: ch
                                .store()
                                .read(|db| replied_ref(db, &row.space_id, &space.connection_id, r))
                                .unwrap_or_else(|_| MessageRef::platform(&space.external_id, r)),
                            in_thread,
                        },
                        None => ActTarget::Space {
                            ext_id: space.external_id.clone(),
                        },
                    };
                    let mut content = OutContent::text(text.clone());
                    content.uuid = Some(row.id.clone());
                    content.at = at;
                    content.space_ext_id = Some(space.external_id.clone());
                    content.owner_command = owner_command;
                    a.send_message(&cx, &to, &content, &SendKey(row.id.clone()))
                        .await
                        .map_err(provider_error)
                }
                None => Err(ProviderError::Rejected("这个渠道还不能发送消息".into())),
            },
        }
    }

    fn is_owner_trigger_attempt(&self) -> bool {
        let row = self.row;
        let space = &self.prepared.space;
        let needs_check = self.prepared.mode == Mode::Own
            && match self.auth {
                Auth::Trigger { .. } => true,
                Auth::Decision { .. } => row.on_behalf == "proxy",
                _ => false,
            };
        if !needs_check {
            return false;
        }
        self.ch
            .store()
            .read(|r| -> ChannelResult<bool> {
                match self.auth {
                    Auth::Trigger { source } => is_owner_trigger_source(r, &row.ws, space, source),
                    Auth::Decision { .. } => {
                        let bound = message_repo::bound_sources(r, row)?;
                        if !bound.is_empty() {
                            for src_id in &bound {
                                if !is_owner_trigger_source(r, &row.ws, space, src_id)? {
                                    return Ok(false);
                                }
                            }
                            Ok(true)
                        } else if let Some((src_id, _)) = source_of_row(r, row)? {
                            is_owner_trigger_source(r, &row.ws, space, &src_id)
                        } else {
                            Ok(false)
                        }
                    }
                    _ => Ok(false),
                }
            })
            .unwrap_or(false)
    }

    async fn react_failed_if_terminal(&self, outcome: &ChannelResult<SendOutcome>) {
        if !matches!(
            outcome,
            Ok(SendOutcome::Failed { .. } | SendOutcome::Blocked { .. })
        ) {
            return;
        }
        if self.is_owner_trigger_attempt() {
            self.ch.react_inline_failed(&self.row.id).await;
        } else {
            self.ch.react_answered(&self.row.id, false).await;
        }
    }

    async fn sent(&self, out: Sent, text: &str) -> ChannelResult<SendOutcome> {
        let ch = self.ch;
        let row = self.row;
        let auth = self.auth;
        let space = &self.prepared.space;
        let claim = self.claim;
        let now = ch.now();
        let ext = fallback::platform(out.ext_id.clone());
        let ours = ch.store().write(|w| -> ChannelResult<bool> {
            // Match provider copies without an id to the content of this send.
            let key = fallback::out_key(ch, w, &row.ws, &space.connection_id, text)?;
            let sent = delivery_repo::Sent {
                external_id: ext.as_deref(),
                text,
                now,
                connection: &space.connection_id,
                provider_created: out.created,
                thread_key: out.thread_key.as_deref(),
                content_key: key.as_deref(),
                source_id: out.source_id.as_deref().filter(|s| !s.is_empty()),
            };
            if !delivery_repo::finish(w, &row.id, claim, &sent)? {
                return Ok(false);
            }
            send_state::forget(w, &row.id)?;
            write_blocks::lift_after_send(w, &space.connection_id, &row.space_id)?;
            steve_store::audit_repo::record(
                w,
                &row.ws,
                "steve",
                "chan_message.send",
                &row.id,
                &json!({"auth": auth.code(), "space": row.space_id, "on_behalf": row.on_behalf}),
            )?;
            channel_message_repo::emit(w, &row.ws, &row.space_id, &row.id);
            Ok(true)
        })?;
        if !ours {
            tracing::info!(message = %row.id, "channel send answered after its claim was taken over");
            return Ok(SendOutcome::Skipped);
        }
        self.outbox.clear_row_backoff(&row.id);
        if self.is_owner_trigger_attempt() {
            ch.react_inline_answered(&row.id).await;
        } else {
            ch.react_answered(&row.id, true).await;
        }
        Ok(SendOutcome::Sent { external_id: ext })
    }

    async fn settle(
        &self,
        sent: Result<Sent, ProviderError>,
        body: &SendBody,
    ) -> ChannelResult<SendOutcome> {
        let ch = self.ch;
        let row = self.row;
        let auth = self.auth;
        let space = &self.prepared.space;
        let claim = self.claim;
        let again = self.again;
        match sent {
            Ok(out) => self.sent(out, &body.text).await,

            // Pre-dispatch deferral (e.g., AuthState::Degraded or temporary local store error
            // before any upstream write RPC ran): undo the unstarted attempt, stay pending with
            // first_at = NULL, and back off until readiness recovers or LATE_MS expires.
            Err(ProviderError::Deferred(e))
                if !again && row.sent.is_none() && body.fresh_first_attempt =>
            {
                self.defer_before_send(&e, true).await
            }
            Err(ProviderError::Deferred(e)) => self.outbox.unknown(ch, row, &e, claim),

            // sent, no (readable) answer: it may be out. Not failed, not offered for a retry; the
            // queue sends it again under the same dedupe key while the provider drops repeats, or
            // asks you after
            Err(ProviderError::Transient(e)) => self.outbox.unknown(ch, &row, &e, claim),
            // A refusal of a later attempt says nothing about an earlier unanswered send. Keep
            // the original UUID/body and uncertainty evidence until it can be reconciled.
            Err(e) if again || row.sent.is_some() => {
                self.outbox.unknown(ch, &row, &e.to_string(), claim)
            }
            Err(e) => {
                // refused for good: remembered for the connection or the chat, one notice
                let block = match &e {
                    ProviderError::Blocked(scope, _) => {
                        Some((*scope, space.connection_id.as_str()))
                    }
                    _ => None,
                };
                let r = self
                    .outbox
                    .failed(ch, &row, auth, &e.to_string(), block, claim);
                self.react_failed_if_terminal(&r).await;
                r
            }
        }
    }
}

// Private stages share the original read snapshot and write transaction.
struct PreparedDelivery {
    p: Place,
    audience: Audience,
    knowledge: Vec<KnowledgeUse>,
    anchors_complete: bool,
    cx: CheckCx,
    approve: bool,
    will_draft: bool,
    draft_model: Option<String>,
    later: bool,
}

enum CheckedDelivery {
    Ready {
        text: String,
        res: CheckResult,
        rewrites: Vec<Rewrite>,
    },
    Skipped(CheckResult, SkipDetail),
}

struct DeliveryWrite<'a> {
    req: &'a OutRequest,
    prepared: &'a PreparedDelivery,
    text: &'a str,
    res: &'a CheckResult,
    rewrites: &'a Vec<Rewrite>,
    direct: bool,
    proxy: bool,
    verdict: &'a str,
}

fn allow_internal_skip_route(mode: Mode, req: &OutRequest) -> bool {
    match mode {
        Mode::Bot => req.purpose == Purpose::Reply && !matches!(req.auth, Auth::Trigger { .. }),
        Mode::Own => matches!(req.purpose, Purpose::Reply | Purpose::Trigger),
    }
}

/// Whether a delivery may skip step 3 (the disclosure check model) when
/// [`disclosure::internal_public`] holds. Step 2 local rule checks always run.
///
/// Eligible when knowledge was tracked (`req.generation.is_some()`) for:
/// - a bot's own reply (`Mode::Bot`, `Purpose::Reply`, excluding proxy-on-behalf `Auth::Trigger`),
/// - an owner-identity reply (`Mode::Own`, `Purpose::Reply`), or
/// - an owner-account trigger reply (`Mode::Own`, `Purpose::Trigger`).
pub(crate) fn allow_internal_skip_delivery(mode: Mode, req: &OutRequest) -> bool {
    let Some(g) = req.generation.as_ref() else {
        return false;
    };
    if g.has_untracked_inputs() {
        return false;
    }
    allow_internal_skip_route(mode, req)
}

/// Whether a deferred/rechecked draft (`later_of`) may skip step 3 when
/// [`disclosure::internal_public`] holds.
///
/// Keeps `on_behalf == "proxy"` rows and any draft composed with untracked prompt inputs
/// (`has_untracked_inputs`) ineligible across both `Mode::Bot` and `Mode::Own`, requires every
/// original knowledge entry to reload (`complete`), and for `Mode::Own` requires a recorded
/// composer generation (`composed`).
pub(crate) fn allow_internal_skip_later(
    complete: bool,
    mode: Mode,
    on_behalf: &str,
    composed: bool,
    has_untracked_inputs: bool,
) -> bool {
    if !complete || on_behalf == "proxy" || has_untracked_inputs {
        return false;
    }
    match mode {
        Mode::Bot => true,
        Mode::Own => composed,
    }
}

fn prepare_delivery(
    ch: &Channels,
    req: &OutRequest,
    now: i64,
) -> ChannelResult<Result<PreparedDelivery, SkipDetail>> {
    let t = &req.target;
    let (p, audience, loaded, said, seen) = ch.store().read(|r| -> ChannelResult<_> {
        let p = place(
            r,
            &t.ws,
            &t.connection_id,
            &t.space_id,
            t.persona_id.as_deref(),
        )?;
        let a = disclosure::space_audience(r, &p.space, &p.account, &p.owner_user, now)?;
        let k = knowledge_of(r, &t.ws, req.generation.as_ref())?;
        let said = audience_said(r, t)?;
        let seen = match &t.source_message_id {
            Some(src) => seen_of(r, &t.ws, &t.space_id, src, p.mode, now)?,
            None => None,
        };
        Ok((p, a, k, said, seen))
    })?;
    let knowledge = loaded.entries;
    // only the composer's reply speaks as you, and it waits for you (decided before any check runs)
    if let Some(why) = crate::deliver::not_as_you(p.mode, req) {
        tracing::info!(space = t.space_id, purpose = ?req.purpose, "not said: {why}");
        crate::skip::record_skip_metric(SkipReason::NotAsYou);
        return Ok(Err(SkipDetail::simple(SkipReason::NotAsYou, why)));
    }
    let approve = crate::deliver::must_approve(p.mode, req);
    let draft_model = req
        .generation
        .as_ref()
        .map(|g| g.model.clone())
        .filter(|m| !m.is_empty());
    let cx = CheckCx {
        ws: t.ws.clone(),
        actor: match (&p.persona, p.mode) {
            (Some(per), _) => per.bot_id.clone(),
            (None, Mode::Own) => "me".into(),
            (None, Mode::Bot) => "steve".into(),
        },
        draft_model: draft_model.clone(),
        audience_said: said,
        audience_seen: seen,
        style_samples: req
            .generation
            .as_ref()
            .map(|g| g.style_samples.clone())
            .unwrap_or_default(),
        // a fixed receipt (“收到，已记为 …”, “我请 … 来看。”) no model wrote: the rules only
        skip_model: template(req),
        // Tracked replies (with a `Generation`) may skip the check model when `internal_public`
        // holds for the audience (workspace-only, non-external, >=1 entry, all effectively
        // `Public`). Step 2 local rule checks always run. Untracked text (`generation.is_none()`)
        // and bot proxy-on-behalf sends (`Mode::Bot` speaking via `Purpose::Trigger` or
        // `Auth::Trigger`) always run the model.
        internal_skip: loaded.anchors_complete && allow_internal_skip_delivery(p.mode, req),
        patient: false,
    };

    let will_draft = approve || !direct_ok(p.mode, &req.auth);
    // On your own account a draft waits for your approval anyway: when the check model must run,
    // only local checks run now (for the basis) and the model runs asynchronously in
    // `check_later`. When step 3 is already skipped (`skip_model` or `internal_skip` with
    // `internal_public`), settle synchronously with zero model calls so the card never sticks on
    // `checking`.
    let skip_model_now =
        cx.skip_model || (cx.internal_skip && disclosure::internal_public(&audience, &knowledge));
    let later = p.mode == Mode::Own && will_draft && !skip_model_now;
    Ok(Ok(PreparedDelivery {
        p,
        audience,
        knowledge,
        anchors_complete: loaded.anchors_complete,
        cx,
        approve,
        will_draft,
        draft_model,
        later,
    }))
}

async fn note_empty_delivery(
    ch: &Channels,
    req: &OutRequest,
    res: &CheckResult,
    detail: &SkipDetail,
) -> ChannelResult<()> {
    let t = &req.target;
    // not said, and not silently: audit + ext_events + metric record what was dropped and why
    let reasons = reasons(res);
    ch.store().write(|w| -> ChannelResult<()> {
        steve_store::audit_repo::record(
            w,
            &t.ws,
            "steve",
            "chan_message.nothing_left",
            t.source_message_id.as_deref().unwrap_or(&t.space_id),
            &json!({
                "space": t.space_id,
                "purpose": format!("{:?}", req.purpose),
                "reason_code": detail.code.code(),
                "audience": detail.audience_summary,
                "member_count": detail.audience_member_count,
                "flagged": reasons,
                "why": BY_NOTHING_LEFT,
            }),
        )?;
        if let Some(src) = &t.source_message_id {
            respond::note_message_event(w, src, "ignored", "", detail.code.code(), None)?;
        }
        Ok(())
    })?;
    crate::skip::record_skip_metric(detail.code);
    if completes(req.purpose)
        && let Some(src) = &t.source_message_id
    {
        ch.react_finish(src, crate::reactions::Finish::Clear).await;
    }
    Ok(())
}

fn delivered_outcome(id: String, outcome: SendOutcome) -> Delivered {
    match outcome {
        SendOutcome::Sent { .. } => Delivered::Sent { message_id: id },
        SendOutcome::Drafted { decision_id } => Delivered::Drafted {
            message_id: id,
            decision_id,
        },
        SendOutcome::Failed { decision_id, .. } => Delivered::Failed {
            message_id: id,
            decision_id,
        },
        SendOutcome::Blocked { .. } => Delivered::Blocked { message_id: id },
        SendOutcome::Unknown { .. } | SendOutcome::Skipped => Delivered::Queued { message_id: id },
    }
}

enum Preflight {
    Proceed,
    Reused(Delivered),
    Skipped(SkipDetail),
}

struct DeliveredEnveloped {
    delivered: Delivered,
    check: Option<CheckResult>,
    reused: bool,
}

impl Outbox {
    fn preflight_delivery(
        &self,
        ch: &Channels,
        req: &OutRequest,
        envelope: Option<&crate::pipeline::Envelope>,
    ) -> ChannelResult<Preflight> {
        self.bind(ch);
        if let Some(g) = req
            .generation
            .as_ref()
            .filter(|g| g.outcome != crate::deliver::Outcome::Reply)
        {
            let detail = SkipDetail::eligibility(
                SkipReason::from_outcome(&g.outcome),
                &g.why,
                req.target.source_message_id.clone(),
            );
            crate::skip::record_skip_metric(detail.code);
            return Ok(Preflight::Skipped(detail));
        }
        if let Some(e) = envelope
            && let Some(d) = ch.store().read(|r| crate::pipeline::existing(r, e))?
        {
            return Ok(Preflight::Reused(crate::pipeline::outcome(&d)));
        }
        let t = &req.target;
        // asked again for an operation that has its message: what became of it, nothing new
        if let Some(op) = &req.operation_id
            && let Some(d) = ch
                .store()
                .read(|r| crate::deliver::operation_delivered(r, &t.ws, op))?
        {
            tracing::info!(
                message = d.message_id(),
                "operation already has its message: not sent again"
            );
            return Ok(Preflight::Reused(d));
        }
        // an automatic answer where writes are refused for now is not drafted at all ([`write_blocks`])
        if automatic(req.purpose)
            && let Some(why) = ch.store().read(|r| -> steve_store::Result<_> {
                let explicitly_requested = match &req.auth {
                    Auth::Decision { .. } | Auth::Trigger { .. } | Auth::Requester { .. } => true,
                    Auth::Rule { source, .. } => write_blocks::explicit_request(
                        r,
                        &t.ws,
                        &t.connection_id,
                        &t.space_id,
                        source,
                    )?,
                    _ => match &t.source_message_id {
                        Some(source) => write_blocks::explicit_request(
                            r,
                            &t.ws,
                            &t.connection_id,
                            &t.space_id,
                            source,
                        )?,
                        None => false,
                    },
                };
                if explicitly_requested {
                    Ok(None)
                } else {
                    write_blocks::active(r, &t.connection_id, &t.space_id, ch.now())
                }
            })?
        {
            tracing::info!(space = %t.space_id, purpose = ?req.purpose, "not drafted: {why}");
            let detail = SkipDetail::write_blocked(&why, t.source_message_id.clone());
            crate::skip::record_skip_metric(detail.code);
            return Ok(Preflight::Skipped(detail));
        }
        Ok(Preflight::Proceed)
    }

    async fn check_delivery_text(
        &self,
        ch: &Channels,
        req: &OutRequest,
        prepared: &PreparedDelivery,
        text: String,
    ) -> ChannelResult<CheckedDelivery> {
        check_delivery_text_inner(ch, req, prepared, text).await
    }
}

async fn check_delivery_text_inner(
    ch: &Channels,
    req: &OutRequest,
    prepared: &PreparedDelivery,
    mut text: String,
) -> ChannelResult<CheckedDelivery> {
    let t = &req.target;
    let cx = &prepared.cx;
    let audience = &prepared.audience;
    let knowledge = &prepared.knowledge;
    let original_text = text.clone();
    // 1. disclosure (and the rewrites)
    let later = prepared.later;
    let now_cx = if later {
        CheckCx {
            skip_model: true,
            ..cx.clone()
        }
    } else {
        cx.clone()
    };
    let mut res = b1::check(ch.modules(), &now_cx, &audience, &text, &knowledge).await;
    let mut rewrites: Vec<Rewrite> = Vec::new();
    // a text that waits for the owner whatever the check says is not rewritten: they see the original
    // with the parts marked, and the card offers the rewrite. A rewrite may only delete; one left empty means
    // there is nothing to say (recorded); one that leaves only hedges is not used: the original
    // stays flagged and waits for the owner
    if res.verdict == Verdict::Leak
        && !later
        && req.generation.is_some()
        && !disclosure::not_run(&res)
        && !prepared.will_draft
    {
        for _ in 0..MAX_REWRITES {
            let Some(judged) = rewrite_once(ch, &audience, &text, &res).await else {
                break;
            };
            let new = match judged {
                disclosure::Rewrite::Kept(t) => t,
                disclosure::Rewrite::Added => break,
                disclosure::Rewrite::Hollow(_) => {
                    tracing::info!(space = t.space_id, "a rewrite left only hedges: not used");
                    break;
                }
                disclosure::Rewrite::Empty => {
                    tracing::info!(space = t.space_id, "not said: {BY_NOTHING_LEFT}");
                    let detail = SkipDetail::disclosure_nothing_left(
                        audience,
                        prepared.p.space.people(),
                        &res,
                        &original_text,
                        t.source_message_id.clone(),
                    );
                    note_empty_delivery(ch, req, &res, &detail).await?;
                    return Ok(CheckedDelivery::Skipped(res, detail));
                }
            };
            rewrites.push(Rewrite {
                from: text.clone(),
                to: new.clone(),
                reason: reasons(&res),
            });
            text = new;
            res = b1::check(ch.modules(), &cx, &audience, &text, &knowledge).await;
            if res.verdict != Verdict::Leak || disclosure::not_run(&res) {
                break;
            }
        }
    }
    Ok(CheckedDelivery::Ready {
        text,
        res,
        rewrites,
    })
}

/// Outcome of running the full B1 Disclosure + authorization preflight before closing an open
/// Bot live turn with final reply text.
pub(crate) enum LiveTurnDisclosure {
    Pass {
        text: String,
        basis: NewBasis,
        show_ai_mark: bool,
        signature: Option<String>,
    },
    HoldAsDraft,
    Skipped(SkipDetail),
}

/// Runs the exact same preparation, authorization, and B1 Disclosure check (+ rewrite loop) as
/// [`Outbox::deliver`] before a Bot live turn may close with user-facing final markdown.
/// Any non-`Pass` verdict or approval requirement returns [`LiveTurnDisclosure::HoldAsDraft`] so
/// the caller freezes the live card as `Blocked` and hands off to [`Outbox`] for draft review.
pub(crate) async fn check_bot_live_turn_disclosure(
    ch: &Channels,
    req: &OutRequest,
) -> ChannelResult<LiveTurnDisclosure> {
    let mut text = req.text.trim().to_string();
    if text.is_empty() {
        return Ok(LiveTurnDisclosure::HoldAsDraft);
    }
    if text.chars().count() > TEXT_MAX {
        text = text.chars().take(TEXT_MAX).collect();
    }
    let prepared = match prepare_delivery(ch, req, ch.now())? {
        Ok(p) => p,
        Err(detail) => return Ok(LiveTurnDisclosure::Skipped(detail)),
    };
    if prepared.p.mode != Mode::Bot || prepared.will_draft || prepared.approve {
        return Ok(LiveTurnDisclosure::HoldAsDraft);
    }
    // Check space mute / flow / rules consistency with `verify` for `Auth::Rule`.
    if let Auth::Rule { .. } = &req.auth {
        let inactive_or_flow = ch.store().read(|r| -> ChannelResult<bool> {
            let set = spaces::settings(r, &req.target.space_id)?;
            Ok(
                set.participation_mode != steve_types::ParticipationMode::Active
                    || set.flow_id.is_some(),
            )
        })?;
        if inactive_or_flow {
            return Ok(LiveTurnDisclosure::HoldAsDraft);
        }
    }
    let (checked_text, res, rewrites) =
        match check_delivery_text_inner(ch, req, &prepared, text).await? {
            CheckedDelivery::Skipped(_, detail) => return Ok(LiveTurnDisclosure::Skipped(detail)),
            CheckedDelivery::Ready {
                text,
                res,
                rewrites,
            } => (text, res, rewrites),
        };
    if res.verdict != Verdict::Pass {
        return Ok(LiveTurnDisclosure::HoldAsDraft);
    }
    let verdict = verdict_code(&res, !rewrites.is_empty());
    let (show_ai_mark, signature) = ch
        .store()
        .read(|r| -> ChannelResult<(bool, Option<String>)> {
            let set = spaces::settings(r, &req.target.space_id)?;
            let mark = match set.ai_mark {
                Some(b) => b,
                None => spaces::channel_settings(r, &req.target.ws, &req.target.connection_id)?
                    .is_some_and(|c| c.ai_mark),
            };
            let sig = prepared
                .p
                .persona
                .as_ref()
                .map(|p| p.name.clone())
                .filter(|s| !s.trim().is_empty());
            Ok((mark, sig))
        })
        .unwrap_or((false, None));
    Ok(LiveTurnDisclosure::Pass {
        text: checked_text,
        basis: NewBasis {
            ws: req.target.ws.clone(),
            message_id: String::new(),
            entries: res.entries,
            rewrites,
            verdict: verdict.into(),
            answer_model: prepared.draft_model,
            check_model: res.check_model,
            skipped: res.skipped,
            spans: Vec::new(),
        },
        show_ai_mark,
        signature,
    })
}

impl DeliveryWrite<'_> {
    fn save(
        &self,
        w: &mut steve_store::W<'_>,
        envelope: Option<&crate::pipeline::Envelope>,
        now: i64,
    ) -> ChannelResult<(String, Option<String>, Option<Delivered>)> {
        let req = self.req;
        let t = &req.target;
        let p = &self.prepared.p;
        let text = self.text;
        let direct = self.direct;
        let proxy = self.proxy;
        // Concurrent submissions serialize here, before either can create a second message.
        if let Some(e) = envelope
            && let Some(d) = crate::pipeline::existing(w, e)?
        {
            return Ok((String::new(), None, Some(crate::pipeline::outcome(&d))));
        }
        // … and so do two deliveries of one operation: the first to get here claims it
        if let Some(op) = &req.operation_id
            && let Some(d) = crate::deliver::operation_delivered(w, &t.ws, op)?
        {
            return Ok((String::new(), None, Some(d)));
        }
        let id = insert_out(
            w,
            &NewOut {
                id: req
                    .operation_id
                    .as_ref()
                    .map(|op| crate::deliver::operation_message_id(&t.ws, op)),
                t,
                p: &p,
                text: &text,
                status: if direct { "pending" } else { "draft" },
                proxy,
            },
            now,
        )?;
        if let Some(burst) = t.burst_id.as_deref() {
            channel_message_repo::outbound::set_burst_id(w, &id, burst)?;
        }
        if let Some(e) = envelope {
            crate::pipeline::record(w, e, req, &id, now)?;
        }
        self.save_basis(w, &id, now)?;
        let decision = self.approval(w, &id)?;
        channel_message_repo::emit(w, &t.ws, &t.space_id, &id);
        Ok((id, decision, None))
    }
    fn save_basis(&self, w: &mut steve_store::W<'_>, id: &str, now: i64) -> ChannelResult<()> {
        let req = self.req;
        let t = &req.target;
        let direct = self.direct;
        let res = self.res;
        let rewrites = self.rewrites;
        let draft_model = &self.prepared.draft_model;
        let verdict = self.verdict;
        let leak = res.verdict != Verdict::Pass;
        if let Some(g) = &req.generation {
            let mut persisted = None;
            if !self.prepared.anchors_complete {
                persisted
                    .get_or_insert_with(|| g.clone())
                    .record_untracked_input(crate::deliver::UntrackedInput::UnresolvedAnchor);
            }
            if !allow_internal_skip_route(self.prepared.p.mode, req) {
                persisted
                    .get_or_insert_with(|| g.clone())
                    .record_untracked_input(crate::deliver::UntrackedInput::IneligibleDelivery);
            }
            crate::decide::keep_composed(w, &id, persisted.as_ref().unwrap_or(g))?;
        }
        // a direct one is found again under this authorization if the Hub stops before it is out
        if direct {
            send_state::keep(w, &id, &req.auth)?;
        }
        if completes(req.purpose)
            && let Some(src) = &t.source_message_id
        {
            steve_store::channel_message_repo::reactions::expect_answer(w, src, &id)?;
        }
        basis::insert(
            w,
            &NewBasis {
                ws: t.ws.clone(),
                message_id: id.to_string(),
                entries: res.entries.clone(),
                rewrites: rewrites.clone(),
                verdict: verdict.into(),
                answer_model: draft_model.clone(),
                check_model: res.check_model.clone(),
                skipped: if self.prepared.later {
                    None
                } else {
                    res.skipped
                },
                spans: if leak { res.spans.clone() } else { Vec::new() },
            },
            now,
        )?;
        Ok(())
    }
    fn approval(&self, w: &mut steve_store::W<'_>, id: &str) -> ChannelResult<Option<String>> {
        let req = self.req;
        let t = &req.target;
        let p = &self.prepared.p;
        let later = self.prepared.later;
        let res = self.res;
        let text = self.text;
        let direct = self.direct;
        let decision = if direct {
            None
        } else {
            let mut q = format!(
                "{}发到「{}」",
                p.speaker,
                spaces::display_title(w, &p.space)?
            );
            if later {
                q.push_str(CHECKING_NOTE);
            } else {
                q.push_str(&check_note(&res));
            }
            // on your own account: the reply promises something in your name
            if p.mode == Mode::Own && req.generation.as_ref().is_some_and(|g| g.needs_commitment) {
                q.push_str(COMMITS);
            }
            // a model's text the check flagged: the card can ask for the rewrite it did not get
            let rewrite = !later
                && res.verdict == Verdict::Leak
                && req.generation.is_some()
                && !disclosure::not_run(&res);
            Some(open_approval(w, &t.ws, &id, q, &text, rewrite)?)
        };
        Ok(decision)
    }
}

/// Removes an in-flight key from `busy` when the owning worker or loop iteration finishes, errors,
/// panics, or is aborted.
struct BusyGuard {
    busy: Arc<Mutex<std::collections::HashSet<String>>>,
    key: String,
}

impl BusyGuard {
    fn new(busy: Arc<Mutex<std::collections::HashSet<String>>>, key: String) -> Self {
        Self { busy, key }
    }
}

impl Drop for BusyGuard {
    fn drop(&mut self) {
        lock(&self.busy).remove(&self.key);
    }
}

/// Reads pending items while holding `busy_set` so another sweep cannot observe pre-commit database
/// state in the window where an in-flight worker finishes committing and releases its key.
fn claim_pending<T, E>(
    busy_set: &Arc<Mutex<std::collections::HashSet<String>>>,
    read_pending: impl FnOnce() -> std::result::Result<Vec<T>, E>,
    key_of: impl Fn(&T) -> String,
) -> std::result::Result<Vec<(BusyGuard, T)>, E> {
    let mut busy = lock(busy_set);
    let rows = read_pending()?;
    let mut claimed = Vec::with_capacity(rows.len());
    for row in rows {
        let key = key_of(&row);
        if busy.insert(key.clone()) {
            claimed.push((BusyGuard::new(busy_set.clone(), key), row));
        }
    }
    Ok(claimed)
}

impl Outbox {
    pub fn new(link: OutLink) -> Self {
        let deferred = Arc::new(steve_runtime::due::RowDeadlines::default());
        let unknown_deferred = Arc::new(steve_runtime::due::RowDeadlines::default());
        let defer_attempts = Arc::new(Mutex::new(std::collections::HashMap::new()));
        let queue_wake: Arc<Mutex<Option<Arc<tokio::sync::Notify>>>> = Arc::new(Mutex::new(None));
        let wake_hook: Arc<dyn Fn() + Send + Sync> = {
            let deferred = Arc::clone(&deferred);
            let unknown_deferred = Arc::clone(&unknown_deferred);
            let defer_attempts = Arc::clone(&defer_attempts);
            let queue_wake = Arc::clone(&queue_wake);
            Arc::new(move || {
                deferred.clear();
                unknown_deferred.clear();
                lock(&defer_attempts).clear();
                if let Some(notify) = lock(&queue_wake).clone() {
                    notify.notify_one();
                }
            })
        };
        Self {
            background: Mutex::new(tokio::task::JoinSet::new()),
            stopped: std::sync::atomic::AtomicBool::new(false),
            link,
            as_user: BTreeMap::new(),
            rewriting: Arc::default(),
            converting: Arc::default(),
            expiry_cursor: Mutex::new(None),
            deferred,
            unknown_deferred,
            defer_attempts,
            queue_wake,
            wake_hook,
            #[cfg(feature = "fake")]
            before_attempt: Mutex::new(None),
        }
    }

    fn spawn_background(&self, future: impl std::future::Future<Output = ()> + Send + 'static) {
        let mut tasks = lock(&self.background);
        if self.stopped.load(std::sync::atomic::Ordering::SeqCst) {
            return;
        }
        while tasks.try_join_next().is_some() {}
        tasks.spawn(future);
    }
    fn stop_background(&self) {
        self.stopped
            .store(true, std::sync::atomic::Ordering::SeqCst);
        lock(&self.background).abort_all();
        lock(&self.rewriting).clear();
    }

    /// Test-only barrier after claim, before the final authorization/attempt transaction.
    #[cfg(feature = "fake")]
    pub fn pause_before_attempt(
        &self,
        entered: Arc<tokio::sync::Barrier>,
        release: Arc<tokio::sync::Barrier>,
    ) {
        *lock(&self.before_attempt) = Some((entered, release));
    }

    /// Acts as you (sends, reacts, recalls) on your own connections (`Mode::Own`) of the adapter
    /// `a` serves ([`ActAsUser::adapter_id`]).
    pub fn act_as_user(mut self, a: Arc<dyn ActAsUser>) -> Self {
        self.as_user.insert(a.adapter_id().to_string(), a);
        self
    }

    /// How long the provider drops a repeat of a send through connection `conn` (of `adapter`):
    /// as you on your own account, as the connection's account otherwise.
    fn send_dedup(
        &self,
        ch: &Channels,
        r: &mut impl steve_store::Read,
        ws: &str,
        conn: &str,
        adapter: &str,
    ) -> Option<Duration> {
        let own = bindings::connection_account(r, ws, conn).is_ok_and(|(_, m)| m == Mode::Own);
        match (own, self.as_user.get(adapter)) {
            (true, Some(u)) => u.send_dedup(),
            _ => ch.adapter(adapter).and_then(|a| a.send_dedup()),
        }
    }

    /// The adapters it sends as you on.
    pub fn as_user_ids(&self) -> Vec<String> {
        self.as_user.keys().cloned().collect()
    }

    pub fn link(&self) -> &OutLink {
        &self.link
    }

    /// Binds the shared live `channel.v2` [`crate::drivers::DriverRegistry`] onto all registered
    /// [`ActAsUser`] senders so delegated-user (`Mode::Own`) outbound writes reuse the live session's
    /// runtime-gated [`crate::drivers::BoundDriver`].
    pub fn bind_drivers(&self, drivers: &crate::drivers::DriverRegistry) {
        for a in self.as_user.values() {
            a.bind_drivers(drivers);
        }
    }

    fn bind(&self, ch: &Channels) {
        self.link.bind_clock(ch.modules().clock.clone());
        self.bind_drivers(ch.drivers());
        ch.register_outbox_wake(Arc::downgrade(&self.wake_hook));
    }

    /// [`Outbound::deliver`] with the check result (for `steve_reply_source`'s answer).
    pub async fn deliver_checked(
        &self,
        ch: &Channels,
        req: &OutRequest,
    ) -> ChannelResult<(Delivered, Option<CheckResult>)> {
        self.deliver_enveloped(ch, req, None).await
    }

    pub(crate) async fn deliver_enveloped(
        &self,
        ch: &Channels,
        req: &OutRequest,
        envelope: Option<&crate::pipeline::Envelope>,
    ) -> ChannelResult<(Delivered, Option<CheckResult>)> {
        let out = self.deliver_enveloped_ex(ch, req, envelope).await?;
        Ok((out.delivered, out.check))
    }

    async fn deliver_enveloped_ex(
        &self,
        ch: &Channels,
        req: &OutRequest,
        envelope: Option<&crate::pipeline::Envelope>,
    ) -> ChannelResult<DeliveredEnveloped> {
        match self.preflight_delivery(ch, req, envelope)? {
            Preflight::Proceed => {}
            Preflight::Reused(delivered) => {
                return Ok(DeliveredEnveloped {
                    delivered,
                    check: None,
                    reused: true,
                });
            }
            Preflight::Skipped(detail) => {
                return Ok(DeliveredEnveloped {
                    delivered: Delivered::skipped(detail),
                    check: None,
                    reused: false,
                });
            }
        }
        let mut text = req.text.trim().to_string();
        if text.is_empty() {
            return Err(ApiError::invalid("text"));
        }
        if text.chars().count() > TEXT_MAX {
            text = text.chars().take(TEXT_MAX).collect();
        }
        let prepared = match prepare_delivery(ch, req, ch.now())? {
            Ok(p) => p,
            Err(detail) => {
                return Ok(DeliveredEnveloped {
                    delivered: Delivered::skipped(detail),
                    check: None,
                    reused: false,
                });
            }
        };
        let (text, res, rewrites) = match self.check_delivery_text(ch, req, &prepared, text).await?
        {
            CheckedDelivery::Skipped(res, detail) => {
                return Ok(DeliveredEnveloped {
                    delivered: Delivered::skipped(detail),
                    check: Some(res),
                    reused: false,
                });
            }
            CheckedDelivery::Ready {
                text,
                res,
                rewrites,
            } => (text, res, rewrites),
        };
        let now = ch.now();
        let direct = res.verdict == Verdict::Pass
            && !prepared.approve
            && direct_ok(prepared.p.mode, &req.auth);
        if !direct && req.purpose == Purpose::HandoffAck {
            // the handoff's own decision already reaches you
            crate::skip::record_skip_metric(SkipReason::HandoffAckSuppressed);
            return Ok(DeliveredEnveloped {
                delivered: Delivered::skipped(SkipDetail::simple(
                    SkipReason::HandoffAckSuppressed,
                    "",
                )),
                check: Some(res),
                reused: false,
            });
        }
        let write = DeliveryWrite {
            req,
            prepared: &prepared,
            text: &text,
            res: &res,
            rewrites: &rewrites,
            direct,
            // said as you on your trigger word (its answer, its item's ack, progress and end)
            proxy: req.purpose == Purpose::Trigger || matches!(req.auth, Auth::Trigger { .. }),
            verdict: if prepared.later {
                basis::CHECKING
            } else {
                verdict_code(&res, !rewrites.is_empty())
            },
        };
        let (id, decision, reused) = ch.store().write(|w| write.save(w, envelope, now))?;
        if let Some(delivered) = reused {
            return Ok(DeliveredEnveloped {
                delivered,
                check: Some(res),
                reused: true,
            });
        }
        if let Some(decision_id) = decision {
            // waiting for your approval is not “working on it”: the acknowledgement comes off, and
            // the answer's own end (sent ✅ / failed ❌, `cleared → done | failed`) shows later
            if completes(req.purpose)
                && let Some(source) = &req.target.source_message_id
            {
                ch.react_finish(source, crate::reactions::Finish::Clear)
                    .await;
            }
            return Ok(DeliveredEnveloped {
                delivered: Delivered::Drafted {
                    message_id: id,
                    decision_id,
                },
                check: Some(res),
                reused: false,
            });
        }
        let delivered = delivered_outcome(id.clone(), self.send(ch, &id, &req.auth).await?);
        Ok(DeliveredEnveloped {
            delivered,
            check: Some(res),
            reused: false,
        })
    }

    /// The final text: the persona's signature, or “（由 Steve 代发）” after your trigger words.
    fn final_text(r: &mut impl steve_store::Read, row: &OutRow) -> ChannelResult<String> {
        let mut text = row.text.trim_end().to_string();
        // a trigger word's answer is marked `[AI] ` where it goes out (`send_as`), not here
        if row.on_behalf != "proxy"
            && let Some(pid) = &row.persona_id
            && let Some(p) = personas::get(r, pid)?
        {
            let sig = p.signature.trim();
            if !sig.is_empty() && !text.ends_with(sig) {
                text.push('\n');
                text.push_str(sig);
            }
        }
        Ok(text)
    }

    /// Sends one `pending` outbound message. The only caller of an adapter's `send(`: checks
    /// `auth` against the store, claims the message once, sends with `uuid = cm_…`, records the
    /// result.
    pub async fn send(&self, ch: &Channels, id: &str, auth: &Auth) -> ChannelResult<SendOutcome> {
        self.send_as(ch, id, auth, false).await
    }

    /// [`Outbox::send`]; `again`: an `unknown` message sent again under its dedupe key (only
    /// [`Outbox::settle_unknown`]). A message tried before goes out again only within the
    /// provider's dedupe window, counted from its first try; after it, it is `unknown` and you are
    /// asked. The claim (`sent` = now) fences the result: a late answer of a claim another took
    /// over changes nothing.
    async fn send_as(
        &self,
        ch: &Channels,
        id: &str,
        auth: &Auth,
        again: bool,
    ) -> ChannelResult<SendOutcome> {
        let Some(_activity) = ch.store().try_activity("channel_send") else {
            return Ok(SendOutcome::Skipped);
        };
        self.bind(ch);
        let now = ch.now();
        let row = match self.claim_outbound(ch, id, auth, again, now)? {
            Ok(row) => row,
            Err(outcome) => return Ok(outcome),
        };
        let prepared = match prepare_send(ch, &row) {
            Ok(prepared) => prepared,
            Err(error) if again || row.sent.is_some() => {
                return self.unknown(ch, &row, &error.to_string(), now);
            }
            Err(error) => return self.failed(ch, &row, auth, &error.to_string(), None, now),
        };
        let attempt = SendAttempt {
            outbox: self,
            ch,
            row: &row,
            auth,
            prepared: &prepared,
            // the claim's mark (`sent`): what a result must still find to be ours
            claim: now,
            again,
        };
        if let Some(outcome) = attempt.review_retry().await? {
            return Ok(outcome);
        }
        if let Some(outcome) = attempt.waits_for_connection().await? {
            return Ok(outcome);
        }
        let cx = match attempt.connection().await? {
            Ok(cx) => cx,
            Err(outcome) => return Ok(outcome),
        };
        #[cfg(feature = "fake")]
        {
            let pause = lock(&self.before_attempt).take();
            if let Some((entered, release)) = pause {
                entered.wait().await;
                release.wait().await;
            }
        }
        // This synchronous transaction remains immediately before polling the adapter call;
        // the extracted future adds no task or wait before the same provider invocation.
        let Some(body) = attempt.record_attempt()? else {
            return Ok(SendOutcome::Skipped);
        };
        let sent = attempt.invoke(&cx, &body).await;
        attempt.settle(sent, &body).await
    }

    /// A send without an answer: `unknown`, the try kept ([`send_state`]).
    fn unknown(
        &self,
        ch: &Channels,
        row: &OutRow,
        error: &str,
        claim: i64,
    ) -> ChannelResult<SendOutcome> {
        tracing::info!(message = %row.id, error, "channel message: no answer, may be out");
        let recorded_attempts = ch.store().write(|w| -> ChannelResult<Option<i64>> {
            if !delivery_repo::transition(
                w,
                &row.id,
                &["pending"],
                "unknown",
                SentAt::ClearClaim(claim),
            )? {
                return Ok(None);
            }
            send_state::error(w, &row.id, error)?;
            let attempts = send_state::get(w, &row.id)?
                .map(|s| s.attempts)
                .unwrap_or(1);
            steve_store::audit_repo::record(
                w,
                &row.ws,
                "steve",
                "chan_message.send.unknown",
                &row.id,
                &json!({"space": row.space_id}),
            )?;
            channel_message_repo::emit(w, &row.ws, &row.space_id, &row.id);
            Ok(Some(attempts))
        })?;
        if let Some(attempts) = recorded_attempts {
            self.deferred.remove(&row.id);
            let attempt_idx = u32::try_from(attempts.saturating_sub(1).max(0)).unwrap_or(u32::MAX);
            self.defer_unknown_backoff(&row.id, ch.now(), attempt_idx);
        }
        Ok(SendOutcome::Unknown {
            error: error.into(),
        })
    }

    /// The provider failed: `failed`, a `fail` decision (retry / rewrite for review / discard). A missing permission
    /// requires permission recovery before a human retries.
    /// `block`: the provider refuses writes on that connection (or in this chat). Remember it for
    /// automatic noise suppression, while every explicit request or manual retry keeps a card.
    fn failed(
        &self,
        ch: &Channels,
        row: &OutRow,
        auth: &Auth,
        error: &str,
        block: Option<(BlockScope, &str)>,
        claim: i64,
    ) -> ChannelResult<SendOutcome> {
        let permanent = missing_permission(error);
        tracing::info!(message = %row.id, error, blocked = block.is_some(), "channel message not sent");
        let now = ch.now();
        let d = ch.store().write(|w| -> ChannelResult<Option<Option<String>>> {
            // only on our claim: a late answer of one another took over changes nothing
            if !delivery_repo::transition(w, &row.id, &["pending"], "failed", SentAt::ClearClaim(claim))?
            {
                return Ok(None);
            }
            // A definitive refusal may clear the attempt only while this result still owns the
            // claim. A late refusal must not erase a newer unknown attempt's dedupe evidence.
            send_state::forget(w, &row.id)?;
            send_state::delivery_error(w, &row.id, error)?;
            let space =
                steve_store::channel_spaces::rows::get(w, &row.space_id)?.ok_or_else(|| ApiError::not_found("空间"))?;
            if let Some((scope, conn)) = block {
                let notice = write_blocks::record(w, &row.ws, conn, &row.space_id, scope, error, now)?;
                let explicit = match auth {
                    Auth::Rule { source, .. } => write_blocks::explicit_request(w, &row.ws, conn, &row.space_id, source)?,
                    _ => true,
                };
                let d = if notice || explicit {
                    let title = spaces::display_title(w, &space)?;
                    Some(open_fail(
                        w,
                        row,
                        blocked_notice(scope, &title, error),
                        &BLOCKED_OPTIONS,
                    )?)
                } else {
                    None
                };
                if let Some(id) = &d {
                    recovery_metadata(w, id, "channel_refusal", scope_code(scope), conn, &row.space_id, error)?;
                }
                steve_store::audit_repo::record(
                    w,
                    &row.ws,
                    "steve",
                    "chan_message.send.blocked",
                    &row.id,
                    &json!({"space": row.space_id, "connection": conn, "scope": scope_code(scope),
                            "notice": d}),
                )?;
                channel_message_repo::emit(w, &row.ws, &row.space_id, &row.id);
                return Ok(Some(d));
            }
            let title = spaces::display_title(w, &space)?;
            let d = if permanent {
                open_fail(
                    w,
                    row,
                    format!(
                        "发到「{}」的消息没有发出去：{error}。请先到“接入”核对这项权限：平台缺少 scope 时需管理员开通后重新授权；Steve 本地关闭的代发能力可创建可审阅、可撤销的授权改动。权限处理后点重试；修改会重新审阅；不发送会关闭本条消息。清除拒绝缓存不会授予权限",
                        title
                    ),
                    &BLOCKED_OPTIONS,
                )?
            } else {
                open_fail(
                    w,
                    row,
                    format!("发到「{}」的消息没有发出去：{error}", title),
                    &FAIL_OPTIONS,
                )?
            };
            if permanent {
                recovery_metadata(w, &d, "missing_permission", "connection", &space.connection_id, &row.space_id, error)?;
            }
            steve_store::audit_repo::record(
                w,
                &row.ws,
                "steve",
                "chan_message.send.failed",
                &row.id,
                &json!({"space": row.space_id, "error": error}),
            )?;
            channel_message_repo::emit(w, &row.ws, &row.space_id, &row.id);
            Ok(Some(Some(d)))
        })?;
        if d.is_some() {
            self.clear_row_backoff(&row.id);
        }
        Ok(match d {
            Some(Some(decision_id)) => SendOutcome::Failed {
                error: error.into(),
                decision_id,
            },
            Some(None) => SendOutcome::Blocked {
                error: error.into(),
            },
            None => SendOutcome::Skipped,
        })
    }

    /// Closes the cards about your own account still open after the account's `card_ttl_h`
    /// (`result.superseded` = [`crate::decide::BY_EXPIRY`]): a hand-off about someone's message where
    /// your own account speaks, and a draft in your name answering one (discarded). Unset (the
    /// default), nothing expires on time. Never a starred contact's card, nor one that asks you to
    /// commit to something (a commitment hand-off, a draft that promises): those wait for you. Cards
    /// where a bot speaks are left alone.
    ///
    /// The candidates are found in SQL (an account on your own account with a lifetime set, past it,
    /// neither starred nor a commitment), [`EXPIRY_PAGE`] at a time after
    /// [`Outbox::expiry_cursor`]: a card left open (its space's voice is a bot after all) is passed
    /// over until the next scan. Eligibility and settlement share the write. Returns whether
    /// the current scan has another page.
    pub fn expire_stale(&self, ch: &Channels, now: i64) -> ChannelResult<bool> {
        let after = lock(&self.expiry_cursor).clone();
        let commitment = format!(
            "{}{}",
            crate::decide::WHY_HEAD,
            crate::decide::Reason::Commitment.label()
        );
        let (cursor, discarded) = ch.store().write(|w| -> ChannelResult<_> {
            let page = queue_repo::stale_cards(
                w,
                &queue_repo::Expiry {
                    now,
                    starred: crate::decide::STARRED,
                    commitment: &commitment,
                    commits: COMMITS,
                    after: after.as_ref().map(|(at, id)| (*at, id.as_str())),
                    limit: EXPIRY_PAGE as i64,
                },
            )?;
            let mut discarded = Vec::new();
            for card in &page {
                let yours = match card.kind.as_str() {
                    "ask" => spaces::speaks_as_you(w, &card.ws, &card.space, None)?,
                    _ => crate::presence::answered_message(w, &card.ws, &card.subject)?.is_some(),
                };
                if !yours {
                    continue;
                }
                if card.kind == "approve" {
                    if !set_status(w, &card.subject, &["draft"], DISCARDED)? {
                        continue;
                    }
                    discarded.push(card.subject.clone());
                }
                if !crate::presence::settle(w, &card.id, crate::decide::BY_EXPIRY)? {
                    return Err(ApiError::conflict("the decision changed"));
                }
                steve_store::audit_repo::record(
                    w,
                    &card.ws,
                    "steve",
                    "chan_message.expired",
                    &card.subject,
                    &json!({"decision": card.id, "why": crate::decide::BY_EXPIRY}),
                )?;
                channel_message_repo::emit(w, &card.ws, &card.space, &card.subject);
            }
            let cursor = if page.len() < EXPIRY_PAGE {
                None
            } else {
                page.last().map(|c| (c.created, c.id.clone()))
            };
            Ok((cursor, discarded))
        })?;
        let more = cursor.is_some();
        *lock(&self.expiry_cursor) = cursor;
        for m in discarded {
            self.link.push(After::Discarded { message_id: m });
        }
        Ok(more)
    }

    /// The queue (`channels.retry` and the approvals' delay): approved or retried messages whose
    /// delay is over are sent; handoffs answered “to_item” become items. Returns how many were
    /// sent.
    pub async fn send_due(&self, ch: &Channels) -> usize {
        // An explicit recovery pass must recheck freshly resumed connections immediately.
        // Background DueSource passes alone observe the transient per-row retry deadlines.
        self.deferred.clear();
        self.unknown_deferred.clear();
        self.maintain(ch).await;
        let sent = match self.send_ready(ch, ch.now()).await {
            Ok(n) => n,
            Err(e) => {
                tracing::warn!("channel send queue: {e}");
                0
            }
        };
        sent + self.settle_unknown(ch, ch.now()).await
    }

    // Conversions and draft checks are maintenance, not send deadlines.
    async fn maintain(&self, ch: &Channels) {
        self.bind(ch);
        for a in self.link.take() {
            match a {
                After::Discarded { message_id } => ch.react_discarded(&message_id).await,
                After::DraftEdited {
                    ws,
                    user,
                    message_id,
                    space_id,
                    before,
                    after,
                } => {
                    let policy =
                        steve_knowledge::ingest::fallback_policy_for_store(&ch.modules().store);
                    let label = format!("Channel draft {space_id}");
                    if let Err(e) = steve_knowledge::ingest::submit_draft_diff_with_policy(
                        ch.modules(),
                        &policy,
                        &ws,
                        &user,
                        "channel_draft",
                        &message_id,
                        &label,
                        None,
                        &before,
                        &after,
                    )
                    .await
                    {
                        tracing::debug!(
                            message = %message_id,
                            "channel draft diff ingest skipped: {e}"
                        );
                    }
                }
            }
        }
        self.convert_due(ch).await;
        self.queue_instructed_drafts(ch);
        self.queue_chosen_drafts(ch);
        self.queue_disclosure_checks(ch);
        self.queue_rewrites(ch);
        if let Err(e) = crate::draft_escalation::escalate_due(ch) {
            tracing::warn!("draft escalation sweep: {e}");
        }
    }

    fn queue_instructed_drafts(&self, ch: &Channels) {
        // “告诉它怎么回”: the composer drafts with your words, each on a task of its own
        match claim_pending(
            &self.rewriting,
            || {
                ch.store()
                    .read(|r| queue_repo::instructions(r, ch.now() - LATE_MS, respond::INSTRUCT))
            },
            |(_, d, _, _)| d.clone(),
        ) {
            Ok(asked) => {
                for (guard, (ws, d, m, words)) in asked {
                    let ch = ch.clone();
                    self.spawn_background(async move {
                        let _guard = guard;
                        if let Err(e) = compose_instructed(&ch, &ws, &d, &m, &words).await {
                            tracing::warn!(decision = d, "drafting with your words failed: {e}");
                        }
                    });
                }
            }
            Err(e) => tracing::warn!("cards answered with your words: {e}"),
        }
    }

    fn queue_chosen_drafts(&self, ch: &Channels) {
        // “发这条草稿”: the card's draft is checked first, each on a task of its own
        match claim_pending(
            &self.rewriting,
            || {
                ch.store()
                    .read(|r| queue_repo::chosen_drafts(r, ch.now() - LATE_MS, respond::SEND_DRAFT))
            },
            |row| row.decision.clone(),
        ) {
            Ok(chosen) => {
                for (
                    guard,
                    queue_repo::Chosen {
                        ws,
                        decision: d,
                        message: m,
                        draft,
                        by,
                    },
                ) in chosen
                {
                    let ch = ch.clone();
                    self.spawn_background(async move {
                        let _guard = guard;
                        if let Err(e) = send_chosen(&ch, &ws, &d, &m, &draft, &by).await {
                            tracing::warn!(decision = d, "sending a card's draft failed: {e}");
                        }
                    });
                }
            }
            Err(e) => tracing::warn!("cards answered with their draft: {e}"),
        }
    }

    fn queue_disclosure_checks(&self, ch: &Channels) {
        // drafts on your own account whose disclosure check runs after they were written, each on a
        // task of its own
        match claim_pending(
            &self.rewriting,
            || {
                ch.store()
                    .read(|r| message_repo::pending_disclosure(r, basis::CHECKING, 20))
            },
            |m| format!("check:{m}"),
        ) {
            Ok(waiting) => {
                for (guard, m) in waiting {
                    let ch = ch.clone();
                    self.spawn_background(async move {
                        let _guard = guard;
                        if let Err(e) = check_later(&ch, &m).await {
                            tracing::warn!(message = m, "checking a draft failed: {e}");
                        }
                    });
                }
            }
            Err(e) => tracing::warn!("drafts to check: {e}"),
        }
    }

    fn queue_rewrites(&self, ch: &Channels) {
        // “改写后再看”: each on a task of its own, so a slow model does not hold up the sends
        match claim_pending(
            &self.rewriting,
            || {
                ch.store()
                    .read(|r| queue_repo::rewrites(r, SUBJECT_MESSAGE, REWRITE))
            },
            |(m, _)| m.clone(),
        ) {
            Ok(asked) => {
                for (guard, (m, d)) in asked {
                    let (ch, link) = (ch.clone(), self.link.clone());
                    self.spawn_background(async move {
                        let _guard = guard;
                        if let Err(e) = rewrite_draft(&ch, &link, &m, &d).await {
                            tracing::warn!(message = m, "rewriting a draft failed: {e}");
                            if let Err(e) = rewrite_failed(&ch, &m, &d) {
                                tracing::warn!(message = m, "putting the draft back: {e}");
                            }
                        }
                    });
                }
            }
            Err(e) => tracing::warn!("drafts to rewrite: {e}"),
        }
    }

    fn retry_deadlines(&self, now: i64) -> String {
        serde_json::to_string(&self.deferred.pending(now)).expect("string deadlines serialize")
    }

    fn scan<'a>(&self, deferred: &'a str) -> queue_repo::Scan<'a> {
        queue_repo::Scan {
            claim_stale_ms: CLAIM_STALE_MS,
            subject: SUBJECT_MESSAGE,
            unclaimed_ms: UNCLAIMED_MS,
            deferred,
        }
    }

    fn defer_row(&self, id: &str, now: i64) {
        self.deferred
            .defer(id, now.saturating_add(QUEUE_EVERY.as_millis() as i64));
    }

    fn next_defer_delay_ms(
        &self,
        id: &str,
        base: Duration,
        max: Duration,
        attempt_override: Option<u32>,
    ) -> i64 {
        let attempt = match attempt_override {
            Some(a) => a,
            None => {
                let mut attempts = lock(&self.defer_attempts);
                let current = attempts.get(id).copied().unwrap_or(0);
                attempts.insert(id.to_owned(), current.saturating_add(1));
                current
            }
        };
        let backoff = steve_runtime::policy::Backoff {
            base,
            max,
            factor: RETRY_BACKOFF_FACTOR,
            jitter: steve_runtime::policy::Jitter::None,
            attempts: None,
            reset_after: None,
        };
        backoff
            .sample_delay(attempt)
            .as_millis()
            .min(i64::MAX as u128) as i64
    }

    fn defer_row_backoff(&self, id: &str, now: i64, expiry_at: Option<i64>) {
        let delay_ms = self.next_defer_delay_ms(id, DEFER_BACKOFF_BASE, DEFER_BACKOFF_MAX, None);
        let mut deadline = now.saturating_add(delay_ms);
        if let Some(exp) = expiry_at {
            // Wake right when LATE_MS elapses rather than overshooting up to DEFER_BACKOFF_MAX.
            deadline = deadline.min(exp);
        }
        self.deferred.defer(id, deadline);
    }

    fn defer_unknown_backoff(&self, id: &str, now: i64, attempt: u32) {
        let delay_ms =
            self.next_defer_delay_ms(id, UNKNOWN_RETRY_BASE, UNKNOWN_RETRY_MAX, Some(attempt));
        self.unknown_deferred
            .defer(id, now.saturating_add(delay_ms));
    }

    fn clear_row_backoff(&self, id: &str) {
        self.deferred.remove(id);
        self.unknown_deferred.remove(id);
        lock(&self.defer_attempts).remove(id);
    }

    async fn send_ready(&self, ch: &Channels, now: i64) -> ChannelResult<usize> {
        // B3: only due messages are selected before the LIMIT, so approved ones still inside their
        // delay can't fill the batch and starve those that are due
        let deferred = self.retry_deadlines(now);
        let due = ch.store().read(|r| self.scan(&deferred).approved(r, now))?;
        let mut n = 0;
        for (m, d) in due {
            self.defer_row(&m, now);
            match self.send(ch, &m, &Auth::Decision { id: d }).await {
                Ok(SendOutcome::Sent { .. }) => n += 1,
                Ok(_) => {}
                Err(e) => tracing::warn!(message = m, "channel send failed: {e}"),
            }
        }
        Ok(n + self.resume_direct(ch, now).await?)
    }

    async fn convert_due(&self, ch: &Channels) {
        let pending = claim_pending(
            &self.converting,
            || ch.store().read(|r| queue_repo::item_conversions(r)),
            |(decision, _, _)| decision.clone(),
        );
        let pending = match pending {
            Ok(p) => p,
            Err(e) => {
                tracing::warn!("item conversions not read: {e}");
                return;
            }
        };
        for (_guard, (decision, ws, source)) in pending {
            let result = async {
                let (prior, actor) = ch.store().read(|r| -> ChannelResult<_> {
                    let prior = channel_message_repo::projection::get(r, &source)?
                        .filter(|row| row.direction == "in")
                        .map(|row| row.work_item_id)
                        .ok_or_else(|| ApiError::not_found("消息"))?;
                    let actor = steve_store::DecisionRows(r)
                        .get(&decision)?
                        .and_then(|d| d.resolved_by);
                    Ok((prior, actor))
                })?;
                let item = match prior {
                    Some(item) => item,
                    None => {
                        let actor = actor.ok_or_else(|| ApiError::rule("缺少确认人"))?;
                        let mut plan = plan_of(ch.store(), &ws, &source)?;
                        plan.act = Act::CreateItem;
                        ch.responder()
                            .to_item(ch, &plan, &actor)
                            .await?
                            .and_then(|a| a.item_id)
                            .ok_or_else(|| ApiError::rule("转事项尚未完成"))?
                    }
                };
                ch.store().write(|w| -> ChannelResult<()> {
                    if steve_store::DecisionRows(w)
                        .get(&decision)?
                        .is_some_and(|d| d.status == steve_types::DecisionStatus::Resolved)
                    {
                        set_decision_result_field(w, &decision, "item", item)?;
                    }
                    w.emit(steve_types::DomainEvent::from(
                        steve_types::WorkEvent::Decision {
                            ws: ws.clone().into(),
                            id: decision.clone().into(),
                            item_id: None,
                        },
                    ));
                    Ok(())
                })
            }
            .await;
            if let Err(e) = result {
                tracing::warn!(decision, "handoff to item: {e}");
            }
        }
    }

    /// Direct messages (a rule's or a trigger's reply, no decision) whose send was cut off before
    /// it began, or that waited for their connection: sent under the authorization they were stored
    /// with (checked again by [`Outbox::send`]). One older than [`LATE_MS`] is asked about instead.
    async fn resume_direct(&self, ch: &Channels, now: i64) -> ChannelResult<usize> {
        let deferred = self.retry_deadlines(now);
        let rows = ch.store().read(|r| self.scan(&deferred).direct(r, now))?;
        let mut n = 0;
        for queue_repo::Direct {
            id: m,
            created,
            first_at: tried,
        } in rows
        {
            self.defer_row(&m, now);
            let now = ch.now();
            // tried before (the Hub stopped during its send): it may be out, so it is unknown,
            // not late; [`Outbox::settle_unknown`] takes it from there
            if tried.is_some() {
                let r = ch.store().write(|w| {
                    delivery_repo::transition(w, &m, &["pending"], "unknown", SentAt::Clear)
                });
                if let Err(e) = r {
                    tracing::warn!(message = m, "interrupted send not marked unknown: {e}");
                }
                continue;
            }
            let notification = ch
                .store()
                .read(|r| steve_store::notification_repo::by_output(r, &m))
                .is_ok_and(|route| route.is_some());
            if created < now - LATE_MS && !notification {
                if let Err(e) = self.ask_late(ch, &m) {
                    tracing::warn!(message = m, "late reply not asked about: {e}");
                }
                continue;
            }
            let Ok(Some(st)) = ch.store().read(|r| send_state::get(r, &m)) else {
                continue;
            };
            match self.send(ch, &m, &st.auth).await {
                Ok(SendOutcome::Sent { .. }) => n += 1,
                Ok(_) => {}
                Err(e) => tracing::warn!(message = m, "channel send failed: {e}"),
            }
        }
        Ok(n)
    }

    /// A direct reply that did not go out in time: `failed`, with a retry / rewrite / discard card.
    fn ask_late(&self, ch: &Channels, id: &str) -> ChannelResult<()> {
        let transitioned = ch.store().write(|w| -> ChannelResult<bool> {
            let Some(row) = channel_message_repo::outbound::send_row(w, id)? else {
                return Ok(false);
            };
            if !delivery_repo::transition(w, id, &["pending"], "failed", SentAt::Clear)? {
                return Ok(false);
            }
            send_state::forget(w, id)?;
            let space = steve_store::channel_spaces::rows::get(w, &row.space_id)?
                .ok_or_else(|| ApiError::not_found("空间"))?;
            let title = spaces::display_title(w, &space)?;
            open_fail(
                w,
                &row,
                format!(
                    "发到「{}」的回复中途被打断，没有及时发出；现在还要发吗",
                    title
                ),
                &FAIL_OPTIONS,
            )?;
            channel_message_repo::emit(w, &row.ws, &row.space_id, id);
            Ok(true)
        })?;
        if transitioned {
            self.clear_row_backoff(id);
        }
        Ok(())
    }

    /// `unknown` messages: within the provider's dedupe window ([`ChannelAdapter::send_dedup`],
    /// counted from the first try) sent again as they were, so a repeat is dropped; after it, or
    /// without one, you are asked whether it went out ([`UNKNOWN_OPTIONS`]), once.
    async fn settle_unknown(&self, ch: &Channels, now: i64) -> usize {
        let rows = ch.store().read(|r| -> steve_store::Result<Vec<Unknown>> {
            Ok(queue_repo::unknown(r, SUBJECT_MESSAGE)?
                .into_iter()
                .map(|row| {
                    (
                        row.id,
                        self.send_dedup(ch, r, &row.workspace, &row.connection, &row.adapter),
                        row.first_at,
                    )
                })
                .collect())
        });
        let rows = match rows {
            Ok(r) => r,
            Err(e) => {
                tracing::warn!("channel send queue (unknown): {e}");
                return 0;
            }
        };
        self.unknown_deferred
            .retain_live(rows.iter().map(|(id, _, _)| id.as_str()));
        let mut n = 0;
        for (m, window, first_at) in rows {
            let window = window.map(|d| d.as_millis() as i64);
            let st = ch.store().read(|r| send_state::get(r, &m)).ok().flatten();
            let resend = match (window, first_at, &st) {
                (Some(w), Some(t), Some(_)) => now < t + w,
                _ => false,
            };
            if !resend {
                self.clear_row_backoff(&m);
                if let Err(e) = self.ask_unknown(ch, &m) {
                    tracing::warn!(message = m, "unknown send not asked about: {e}");
                }
                continue;
            }
            if self
                .unknown_deferred
                .not_before(&m)
                .is_some_and(|at| now < at)
            {
                continue;
            }
            let Some(st) = st else { continue };
            let attempt = u32::try_from(st.attempts.max(0)).unwrap_or(u32::MAX);
            self.defer_unknown_backoff(&m, now, attempt);
            // the window is checked again where it is claimed
            match self.send_as(ch, &m, &st.auth, true).await {
                Ok(SendOutcome::Sent { .. }) => n += 1,
                Ok(_) => {}
                Err(e) => tracing::warn!(message = m, "channel send failed: {e}"),
            }
        }
        n
    }

    /// A message that may be out: a `fail` card with [`UNKNOWN_OPTIONS`].
    fn ask_unknown(&self, ch: &Channels, id: &str) -> ChannelResult<()> {
        let asked = ch.store().write(|w| -> ChannelResult<bool> {
            let Some(row) = channel_message_repo::outbound::send_row(w, id)? else {
                return Ok(false);
            };
            let space = steve_store::channel_spaces::rows::get(w, &row.space_id)?
                .ok_or_else(|| ApiError::not_found("空间"))?;
            let title = spaces::display_title(w, &space)?;
            open_fail(
                w,
                &row,
                format!(
                    "发到「{}」的消息可能已经发出（没有收到对方的确认），请到那边看一下",
                    title
                ),
                &UNKNOWN_OPTIONS,
            )?;
            channel_message_repo::emit(w, &row.ws, &row.space_id, id);
            Ok(true)
        })?;
        if asked {
            self.clear_row_backoff(id);
        }
        Ok(())
    }

    /// Owns the durable send loop and the independent 2s maintenance pass.
    /// Keep this task until shutdown; dropping it cancels both loops.
    pub fn spawn_queue(self: Arc<Self>, ch: &Channels) -> steve_runtime::Task {
        let source = Arc::new(QueueDue {
            channels: ch.downgrade(),
            outbox: self.clone(),
        });
        let clock = ch.modules().clock.clone();
        let weak = ch.downgrade();
        let wake = ch.store().commit_wake(QUEUE_WAKE_TABLES);
        *lock(&self.queue_wake) = Some(wake.clone());
        self.bind(ch);
        let ended = weak.clone().closed();
        struct Scope(Arc<Outbox>);
        impl Drop for Scope {
            fn drop(&mut self) {
                self.0.stop_background();
            }
        }
        let scope = Arc::new(Scope(self.clone()));
        let maint_clock = clock.clone();
        steve_runtime::supervise("channels.send", clock.clone(), move || {
            let _scope = scope.clone();
            let source = source.clone();
            let clock = clock.clone();
            let maint_clock = maint_clock.clone();
            let weak = weak.clone();
            let outbox = self.clone();
            let wake = wake.clone();
            async move {
                let _maintenance = steve_runtime::every(
                    "channels.send.maintenance",
                    maint_clock,
                    QUEUE_EVERY,
                    steve_runtime::FirstRun::Immediate,
                    move || {
                        let (weak, outbox) = (weak.clone(), outbox.clone());
                        async move {
                            if let Some(ch) = weak.upgrade() {
                                outbox.maintain(&ch).await;
                                outbox.settle_unknown(&ch, ch.now()).await;
                            }
                        }
                    },
                );
                steve_runtime::due::due_loop(
                    source,
                    clock,
                    wake,
                    steve_runtime::policy::Backoff {
                        base: QUEUE_EVERY,
                        max: QUEUE_EVERY,
                        factor: 1,
                        jitter: steve_runtime::policy::Jitter::None,
                        attempts: None,
                        reset_after: None,
                    },
                )
                .await;
            }
        })
        .until(ended)
    }

    /// Back to the source: an item made from a chat message finished → “<编号> 已完成：<结果>”
    /// in the original thread, through the disclosure check, as a draft for your approval. Dropped
    /// items say nothing. Returns what became of it (`None`: not from a chat).
    pub async fn on_item_finished(
        &self,
        ch: &Channels,
        item: &Item,
    ) -> ChannelResult<Option<Delivered>> {
        if item.is_closed() && !item.is_completed() {
            return Ok(None);
        }
        let found = ch.store().read(|r| -> ChannelResult<_> {
            // Items bound to a `channel.v2` task-channel binding (`LiveTurn` or `ThreadAppend`)
            // have their single terminal delivery owned by `channels.proactive_outbox` /
            // `thread_append`; never emit a duplicate completion notification or stray draft here.
            if steve_store::conversation_scopes::get_task_by_item(r, &item.workspace_id, &item.id)?
                .is_some()
                || steve_store::channel_task_bindings::get(r, &item.workspace_id, &item.id)?
                    .is_some()
            {
                return Ok(None);
            }
            let Some(msg) = source_message(r, &item.workspace_id, &item.id)? else {
                return Ok(None);
            };
            let plan = plan_in(r, &item.workspace_id, &msg)?;
            // Items originated by a bot (including G0 `decide::bot_notice` proposals later approved
            // by the owner) stay silent in the originating chat for their whole life: no Done
            // message or draft.
            if crate::membership::is_bot_sender(
                r,
                plan.sender_account_id.as_deref(),
                plan.sender_party_id.as_deref(),
            )? {
                return Ok(None);
            }
            // the chat's own message was handed to Steve by a reply rule (its conversation turn says so): the
            // report goes where that answer went
            let replied = channel_message_repo::records::has_turn(
                r,
                &item.workspace_id,
                &crate::conversations::conv_space(&plan.space_id),
                &msg,
            )?;
            let now = ch.now();
            let mine = plan.mode == Mode::Bot
                && replied
                && match steve_store::channel_spaces::rows::get(r, &plan.space_id)? {
                    Some(s) => {
                        crate::conversations::owner_only(r, &plan.ws, &s, &plan.connection_id, now)?
                    }
                    None => false,
                };
            Ok(Some((plan, delivery_summary(r, item)?, mine)))
        })?;
        let Some((plan, summary, mine)) = found else {
            return Ok(None);
        };
        // handed off from your trigger word: its end says nothing, the message's reaction turns to
        // done (`react_item_ended`) — progress and failures were said on the way (trigger_report)
        if ch
            .store()
            .read(|r| crate::command_skill::trigger_plan(r, &item.workspace_id, &plan.message_id))?
            .is_some()
        {
            return Ok(None);
        }
        // in the owner's private chat with the bot it is Steve reporting to them: sent like a reply there (the
        // reply rule still has to allow it), not held as a draft; anywhere else it waits for the owner
        let req = OutRequest {
            target: OutTarget::reply(&plan),
            text: done_text(&item.id, &summary),
            purpose: Purpose::Done,
            approve: !mine,
            generation: None,
            auth: if mine {
                Auth::Rule {
                    source: plan.message_id.clone(),
                    act: Act::Reply,
                }
            } else {
                Auth::None
            },
            operation_id: None,
        };
        Ok(Some(self.deliver_checked(ch, &req).await?.0))
    }

    /// `steve_reply_source`: an agent's update to the chat its item came from. On a bot account
    /// whose rules reply there it is checked and sent; otherwise (your own account, rules that don't
    /// reply, a possible leak) it waits for you as a draft. The answer is for the agent, verbatim.
    pub async fn reply_source(
        &self,
        ch: &Channels,
        ws: &str,
        item_id: &str,
        text: &str,
    ) -> ChannelResult<String> {
        let plan = ch.store().read(|r| -> ChannelResult<_> {
            match source_message(r, ws, item_id)? {
                Some(m) => Ok(Some(plan_in(r, ws, &m)?)),
                None => Ok(None),
            }
        })?;
        let Some(plan) = plan else {
            return Ok(SRC_NO_SOURCE.into());
        };
        // progress on an answer to your trigger word: said as you, where the answer went
        let as_trigger = ch
            .store()
            .read(|r| crate::command_skill::trigger_plan(r, ws, &plan.message_id))?;
        let (plan, req) = match as_trigger {
            Some(tp) => {
                let req = OutRequest {
                    target: crate::command_skill::target(ch, &tp)?,
                    text: text.into(),
                    // progress: the reaction stays until the item ends
                    purpose: Purpose::Source,
                    approve: false,
                    generation: None,
                    auth: Auth::Trigger {
                        source: tp.message_id.clone(),
                    },
                    operation_id: None,
                };
                (tp, Some(req))
            }
            None => (plan, None),
        };
        let req = if let Some(r) = req {
            r
        } else {
            OutRequest {
                target: OutTarget::reply(&plan),
                text: text.into(),
                purpose: Purpose::Source,
                approve: plan.mode == Mode::Own,
                generation: None,
                auth: Auth::Rule {
                    source: plan.message_id.clone(),
                    act: Act::Reply,
                },
                operation_id: None,
            }
        };
        let (d, r) = self.deliver_checked(ch, &req).await?;
        Ok(match d {
            Delivered::Sent { .. } => SRC_POSTED.into(),
            Delivered::Failed { .. } => {
                "Not posted: the chat did not accept it. The user can retry.".into()
            }
            Delivered::Blocked { .. } => {
                "Not posted: this chat does not accept messages from Steve for now (read-only). The user was told how to allow sending.".into()
            }
            Delivered::Drafted { .. } => match r.filter(|r| r.verdict != Verdict::Pass) {
                Some(r) if r.verdict == Verdict::Leak => format!(
                    "Not posted: it may reveal {}. A draft is waiting for the user.",
                    spans_note(&r)
                ),
                Some(_) => SRC_UNCHECKED.into(),
                None => SRC_DRAFTED.into(),
            },
            Delivered::Queued { .. } => {
                "Not confirmed yet: it is on its way and will be checked.".into()
            }
            Delivered::Skipped(_) => SRC_DRAFTED.into(),
        })
    }

    /// Promotes a disclosure-skipped reply back into a standard owner-approved draft card
    /// (`POST /chan-messages/:id/draft-skipped`). Never auto-sends: `approve: true` forces human
    /// review on the resulting decision card, and idempotent `operation_id` prevents duplicates.
    pub async fn draft_from_skip(
        &self,
        ch: &Channels,
        who: &Caller,
        source_message_id: &str,
    ) -> ChannelResult<Delivered> {
        match self.draft_from_skip_inner(ch, who, source_message_id).await {
            Ok((delivered, result)) => {
                crate::skip::record_recovery_metric(SkipAction::DraftForApproval, result);
                Ok(delivered)
            }
            Err(err) => {
                let result = if matches!(err, ApiError::Forbidden(_)) {
                    SkipRecoveryResult::Forbidden
                } else {
                    SkipRecoveryResult::Error
                };
                crate::skip::record_recovery_metric(SkipAction::DraftForApproval, result);
                Err(err)
            }
        }
    }

    async fn draft_from_skip_inner(
        &self,
        ch: &Channels,
        who: &Caller,
        source_message_id: &str,
    ) -> ChannelResult<(Delivered, SkipRecoveryResult)> {
        let viewer = ch.modules().viewer(who)?;
        if viewer.is_service() {
            return Err(ApiError::forbidden("forbidden").into());
        }
        let space = ch.store().read(|r| -> ChannelResult<SpaceRow> {
            if steve_store::Members::new(r)
                .role(&who.ws, &who.me)?
                .is_none()
            {
                return Err(
                    ApiError::Forbidden(steve_i18n::t!("channels.error.not_member")).into(),
                );
            }
            let space_id = steve_store::ChannelSources(r)
                .message_space(&who.ws, source_message_id)?
                .ok_or_else(|| ApiError::not_found("message"))?;
            spaces::checked_space(r, &viewer, &space_id)
                .map_err(|_| ApiError::not_found("message").into())
        })?;
        let op = format!("skip_draft:{source_message_id}");
        if let Some(existing) = ch
            .store()
            .read(|r| crate::deliver::operation_delivered(r, &who.ws, &op))?
        {
            // Enforce Mode::Own ownership even on idempotent repeat calls (including shared
            // spaces whose default connection is a bot, discarded drafts where
            // `existing.message_id()` is `None`, and disconnected personal accounts where
            // `sent_via` is `NULL`).
            let op_msg_id = crate::deliver::operation_message_id(&who.ws, &op);
            let forbidden = ch
                .store()
                .read(|r| existing_skip_draft_forbidden(r, &who.ws, &who.me, &op_msg_id))?;
            if forbidden {
                return Err(
                    ApiError::Forbidden(steve_i18n::t!("channels.error.yours_to_answer")).into(),
                );
            }
            return Ok((existing, SkipRecoveryResult::Reused));
        }
        let conv = crate::conversations::conv_space(&space.id);
        let skipped = ch
            .store()
            .read(|r| {
                steve_store::channel_message_repo::records::latest_skipped_for_source(
                    r,
                    &who.ws,
                    &conv,
                    source_message_id,
                )
            })?
            .ok_or_else(|| ApiError::not_found("skipped reply"))?;
        let (chan, plan, composed) = ch
            .turn_source(&who.ws, &skipped.origin_id)?
            .ok_or_else(|| ApiError::not_found("turn"))?;
        // Personal-account (`Mode::Own`) drafts belong strictly to that connection's owner,
        // matching `MessageDecisions::handoff`.
        if plan.mode == Mode::Own {
            let owner = ch
                .store()
                .read(|r| compose::owner_user(r, &who.ws, &plan.connection_id))?;
            if owner != who.me {
                return Err(
                    ApiError::Forbidden(steve_i18n::t!("channels.error.yours_to_answer")).into(),
                );
            }
        }
        // Refuse to resurrect an old skip once the inbound message already has a non-skipped
        // outbound answer (e.g. sent on a later turn, drafted, or discarded).
        let already_handled = ch.store().read(|r| -> ChannelResult<bool> {
            let Some(ans_id) = steve_store::channel_message_repo::outbound::latest_answer(
                r,
                &who.ws,
                source_message_id,
            )?
            else {
                return Ok(false);
            };
            Ok(crate::conversations::out_state(r, &who.ws, &ans_id)?
                .is_some_and(|(st, _)| st != "skipped"))
        })?;
        if already_handled {
            return Err(ApiError::rule(steve_i18n::t!("channels.error.handled")).into());
        }
        let detail = SkipDetail::from_chan_out(&skipped.chan_out)
            .filter(|d| d.code == SkipReason::DisclosureNothingLeft)
            .ok_or_else(|| ApiError::rule(steve_i18n::t!("channels.error.skip_only_disclosure")))?;
        let draft_text = detail
            .draft_text
            .filter(|t| !t.trim().is_empty())
            .ok_or_else(|| ApiError::rule(steve_i18n::t!("channels.error.skip_no_draft")))?;
        let command = chan["command"] == true;
        let as_you = plan.mode == Mode::Own;
        let target = if command && as_you {
            crate::command_skill::target(ch, &plan)?
        } else {
            OutTarget::reply(&plan)
        };
        let purpose = if command && as_you {
            Purpose::Trigger
        } else {
            Purpose::Reply
        };
        let req = OutRequest {
            target,
            text: draft_text,
            purpose,
            approve: true,
            generation: composed.map(|c| c.generation),
            auth: Auth::None,
            operation_id: Some(op),
        };
        let outcome = self.deliver_enveloped_ex(ch, &req, None).await?;
        let delivered = outcome.delivered;
        match &delivered {
            Delivered::Drafted { decision_id, .. } => {
                if let Some(answer_msg) = ch.store().messages().get(&skipped.answer_id)? {
                    ch.mark_out(&answer_msg, &delivered)?;
                }
                ch.store().write(|w| {
                    respond::promote_message_event(
                        w,
                        source_message_id,
                        "need",
                        "",
                        "",
                        Some(decision_id),
                    )
                })?;
                let result = if outcome.reused {
                    SkipRecoveryResult::Reused
                } else {
                    SkipRecoveryResult::Ok
                };
                Ok((delivered, result))
            }
            _ => {
                // Keep the stored DisclosureNothingLeft skip detail intact when delivery did not
                // produce an approval draft (e.g. Skipped(NotAsYou) or Blocked).
                let result = if outcome.reused {
                    SkipRecoveryResult::Reused
                } else {
                    SkipRecoveryResult::Error
                };
                Ok((delivered, result))
            }
        }
    }

    /// Recalls a sent message (`POST /chan-messages/:id/recall`) through the connection it went out
    /// on (`sent_via`; the space's voice for messages sent before it was recorded): as you when it
    /// was sent as you, as the connection's account otherwise. `400 这个渠道不支持撤回` when that
    /// side can't.
    pub async fn recall(
        &self,
        ch: &Channels,
        ws: &str,
        actor: &str,
        id: &str,
    ) -> ChannelResult<()> {
        let (row, conn, adapter, mode, msg) = ch.store().read(|r| -> ChannelResult<_> {
            let row = channel_message_repo::outbound::send_row(r, id)?
                .filter(|r| r.ws == ws)
                .ok_or_else(|| ApiError::not_found("消息"))?;
            let space = steve_store::channel_spaces::rows::get(r, &row.space_id)?
                .ok_or_else(|| ApiError::not_found("空间"))?;
            let conn = message_repo::sent_connection(r, id)?
                .filter(|conn| !conn.is_empty())
                .unwrap_or(space.connection_id);
            let adapter = steve_store::connections::connection_kind(r, &conn)?
                .filter(|(workspace, _)| workspace == ws)
                .map(|(_, adapter)| adapter)
                .unwrap_or_default();
            let mode = bindings::connection_account(r, ws, &conn)
                .map(|(_, m)| m)
                .unwrap_or(Mode::Bot);
            let msg = crate::messages::message_ref(r, id, &conn)?
                .ok_or_else(|| ApiError::not_found("消息"))?;
            Ok((row, conn, adapter, mode, msg))
        })?;
        let no_recall = || ApiError::rule(steve_i18n::t!("channels.error.no_recall"));
        let not_sent = || ApiError::conflict(steve_i18n::t!("channels.error.not_sent"));
        let recaller = match (mode, self.as_user.get(&adapter)) {
            (Mode::Own, Some(u)) if u.supports_recall() => Recaller::AsUser(u.clone()),
            (Mode::Own, Some(_)) => return Err(no_recall()),
            _ => Recaller::Adapter(
                ch.adapter(&adapter)
                    .filter(|a| a.features().recall)
                    .ok_or_else(no_recall)?,
            ),
        };
        if row.status != "sent" {
            return Err(not_sent());
        }
        let cx = ch
            .connections()
            .cx_for(ws, &conn, None)
            .map_err(|e| ApiError::rule(e.to_string()))?;
        let done = match recaller {
            // without ids the adapter still has the time (`created_exact`) and the text to find it by
            Recaller::AsUser(u) => u.recall(&cx, &msg).await,
            Recaller::Adapter(a) => {
                let ext = msg.ext_id.clone().ok_or_else(not_sent)?;
                a.recall(&cx, &ext).await
            }
        };
        done.map_err(|e| {
            ApiError::rule(steve_i18n::t!("channels.error.recall_failed", error = e))
        })?;
        ch.store().write(|w| -> ChannelResult<()> {
            delivery_repo::transition(w, id, &[], "recalled", SentAt::Keep)?;
            steve_store::audit_repo::record(w, ws, actor, "chan_message.recall", id, &json!({}))?;
            channel_message_repo::emit(w, ws, &row.space_id, id);
            Ok(())
        })
    }
}

/// Resolves the workspace user owning `account_id` via `Accounts -> parties::user_id` (falling
/// back only to that account's own live connection owner, never to a shared space's default
/// connection).
fn account_owner_user(
    r: &mut impl steve_store::Read,
    ws: &str,
    account_id: &str,
) -> ChannelResult<Option<String>> {
    let Some(acc) = steve_store::Accounts(r).get(account_id)? else {
        return Ok(None);
    };
    if acc.workspace_id != ws {
        return Ok(None);
    }
    if let Some(uid) = steve_store::parties::user_id(r, &acc.party_id)? {
        return Ok(Some(uid));
    }
    if let Some(conn) = steve_store::Connections(r).brief(account_id)?
        && let Some(owner) = steve_store::connections::owner(r, ws, &conn.id)?
    {
        return Ok(Some(owner.user));
    }
    Ok(None)
}

/// Returns `true` if caller `me` is forbidden from reusing an existing `skip_draft` operation's
/// outbound row `op_msg_id` (`Mode::Own` / `on_behalf == "proxy"` drafts belong strictly to that
/// personal account's owner, even after discard or account disconnect — never falling back to
/// `space.connection_id`).
fn existing_skip_draft_forbidden(
    r: &mut impl steve_store::Read,
    ws: &str,
    me: &str,
    op_msg_id: &str,
) -> ChannelResult<bool> {
    let Some(row) = message_repo::send_row(r, op_msg_id)? else {
        return Ok(true);
    };
    if row.ws != ws {
        return Ok(true);
    }
    if row.on_behalf == "proxy" {
        let owner = match row.sender_account_id.as_deref() {
            Some(acc) => account_owner_user(r, ws, acc)?,
            None => None,
        };
        return Ok(owner.as_deref() != Some(me));
    }
    let conn = row
        .sender_account_id
        .as_deref()
        .map(|acc| steve_store::Connections(r).brief(acc))
        .transpose()?
        .flatten()
        .map(|c| c.id)
        .or_else(|| {
            message_repo::sent_connection(r, op_msg_id)
                .ok()
                .flatten()
                .filter(|c| !c.is_empty())
        });
    if let Some(conn) = conn {
        match bindings::connection_account(r, ws, &conn) {
            Ok((_, Mode::Bot)) => return Ok(false),
            Ok((_, Mode::Own)) => {
                let owner = compose::owner_user(r, ws, &conn).ok();
                return Ok(owner.as_deref() != Some(me));
            }
            Err(_) => {}
        }
    }
    // Disconnected or unresolvable connection: inspect the row's own sender account and fail
    // closed unless it is explicitly a bot account or owned by `me`.
    let Some(acc_id) = row.sender_account_id.as_deref() else {
        return Ok(true);
    };
    let Some(acc) = steve_store::Accounts(r).get(acc_id)? else {
        return Ok(true);
    };
    if acc.workspace_id != ws {
        return Ok(true);
    }
    if matches!(acc.kind.as_str(), "bot" | "app_bot") {
        return Ok(false);
    }
    let owner = steve_store::parties::user_id(r, &acc.party_id)?;
    Ok(owner.as_deref() != Some(me))
}

/// Who recalls a message: you, or the connection's account through its channel adapter.
enum Recaller {
    AsUser(Arc<dyn ActAsUser>),
    Adapter(Arc<dyn crate::ChannelAdapter>),
}

/// An adapter's failure as the provider error the send path records.
fn provider_error(e: AdapterError) -> ProviderError {
    match e {
        AdapterError::Provider(p) => p,
        e => ProviderError::Rejected(e.to_string()),
    }
}

/// The message a reply as you answers (`ext` in space `space`), as the adapter of connection
/// `conn` acts on it; only its ids when it is not stored.
fn replied_ref(
    r: &mut impl steve_store::Read,
    space: &str,
    conn: &str,
    ext: &str,
) -> ChannelResult<MessageRef> {
    use steve_store::{channel_message_repo::provider, channel_spaces};

    if let Some(id) = provider::in_reply_to(r, space, ext)?
        && let Some(message) = crate::messages::message_ref(r, &id, conn)?
    {
        return Ok(message);
    }
    let chat =
        channel_spaces::platform_chat(r, space)?.ok_or_else(|| ApiError::not_found("空间"))?;
    let mut m = MessageRef::platform(chat.external_id, ext);
    m.ext_id = fallback::platform(m.ext_id);
    Ok(m)
}

#[async_trait]
impl Outbound for Outbox {
    async fn deliver(&self, ch: &Channels, req: &OutRequest) -> ChannelResult<Delivered> {
        Ok(self.deliver_checked(ch, req).await?.0)
    }
}

/// “<编号> 已完成：<结果>”.
pub fn done_text(item: &str, summary: &str) -> String {
    if summary.trim().is_empty() {
        format!("{item} 已完成。")
    } else {
        format!("{item} 已完成：{}", summary.trim())
    }
}

/// The chat message an item was made from (`links(item, 'from', 'chan_message', …)`).
pub fn source_message(
    r: &mut impl steve_store::Read,
    ws: &str,
    item: &str,
) -> ChannelResult<Option<String>> {
    Ok(steve_store::link_repo::item_channel_source(r, ws, item)?)
}

/// One sentence of what an item delivered: the summary of its last delivery (the `accept` decision's
/// draft without the checks), else its “现在”, else its title.
pub fn delivery_summary(r: &mut impl steve_store::Read, item: &Item) -> ChannelResult<String> {
    const MAX: usize = 120;
    let draft = steve_store::decision_repo::delivery_summary(r, &item.id)?;
    let s = draft
        .map(|d| {
            d.split("\n\n检查：")
                .next()
                .unwrap_or("")
                .trim()
                .to_string()
        })
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| item.title.trim().to_string());
    let flat = s.split_whitespace().collect::<Vec<_>>().join(" ");
    Ok(match flat.char_indices().nth(MAX) {
        Some((i, _)) => format!("{}…", &flat[..i]),
        None => flat,
    })
}

// ---------------------------------------------------------------- item hook

/// The B1 item hook for return-to-source: `registry.item_hooks(Box::new(ReturnToSource::new(…)))`.
/// The message is checked and drafted in a spawned task (hooks must not block the lifecycle).
pub struct ReturnToSource {
    outbox: Arc<Outbox>,
    late: Arc<LateChannels>,
}

impl ReturnToSource {
    pub fn new(outbox: Arc<Outbox>, late: Arc<LateChannels>) -> Self {
        Self { outbox, late }
    }
}

fn is_scope_task_bound(ch: &Channels, ws: &str, item_id: &str) -> bool {
    match ch
        .store()
        .read(|r| steve_store::conversation_scopes::get_task_by_item(r, ws, item_id))
    {
        Ok(Some(_)) => true,
        Ok(None) => false,
        Err(err) => {
            tracing::warn!(
                item = item_id,
                "failed to inspect conversation_scope_tasks before react_item_ended: {err}"
            );
            true
        }
    }
}

fn is_thread_append_bound(ch: &Channels, ws: &str, item_id: &str) -> bool {
    match ch
        .store()
        .read(|r| steve_store::channel_task_bindings::get(r, ws, item_id))
    {
        Ok(Some(binding)) => {
            binding.reporting_mode
                == steve_store::channel_task_bindings::TaskReportingMode::ThreadAppend
        }
        Ok(None) => false,
        Err(err) => {
            tracing::warn!(
                item = item_id,
                "failed to inspect channel_task_bindings before react_item_ended: {err}"
            );
            true
        }
    }
}

#[async_trait]
impl ItemHooks for ReturnToSource {
    fn name(&self) -> &'static str {
        "channels"
    }

    async fn on_finished(&self, item: &Item) {
        let Some(ch) = self.late.get() else {
            return;
        };
        let outbox = self.outbox.clone();
        let item = item.clone();
        tokio::spawn(async move {
            if let Err(e) = outbox.on_item_finished(&ch, &item).await {
                tracing::warn!(item = %item.id, "back to the chat failed: {e}");
            }
            if is_scope_task_bound(&ch, &item.workspace_id, &item.id)
                || is_thread_append_bound(&ch, &item.workspace_id, &item.id)
            {
                return;
            }
            // the item ended: the message it came from is answered
            ch.react_item_ended(&item.workspace_id, &item.id, true)
                .await;
        });
    }

    async fn on_dropped(&self, item: &Item) {
        let Some(ch) = self.late.get() else {
            return;
        };
        let item = item.clone();
        tokio::spawn(async move {
            if is_scope_task_bound(&ch, &item.workspace_id, &item.id)
                || is_thread_append_bound(&ch, &item.workspace_id, &item.id)
            {
                return;
            }
            ch.react_item_ended(&item.workspace_id, &item.id, false)
                .await;
        });
    }
}

// ---------------------------------------------------------------- not said in your name any more

/// Drops a message in your name that is not to be said any more ([`crate::presence::stop_out`]):
/// Discard the message and close outstanding cards. The decision currently being answered
/// is closed by its settlement transaction.
fn drop_for_you(
    w: &mut steve_store::W<'_>,
    row: &OutRow,
    from: &[&str],
    answering: Option<&str>,
    stop: &crate::presence::Stop,
) -> ChannelResult<()> {
    set_status(w, &row.id, from, DISCARDED)?;
    send_state::forget(w, &row.id)?;
    if let Some(d) = steve_store::DecisionRows(w).open_for(&row.ws, SUBJECT_MESSAGE, &row.id)?
        && Some(d.id.as_str()) != answering
    {
        crate::presence::settle(w, &d.id, stop.why())?;
    }
    steve_store::audit_repo::record(
        w,
        &row.ws,
        "steve",
        "chan_message.superseded",
        &row.id,
        &json!({"why": stop.why(), "reason": stop.reason()}),
    )?;
    channel_message_repo::emit(w, &row.ws, &row.space_id, &row.id);
    Ok(())
}

fn fail_orphaned_message(w: &mut steve_store::W<'_>, row: &OutRow) -> ChannelResult<()> {
    delivery_repo::transition(w, &row.id, &[], "failed", SentAt::Clear)?;
    let mut decisions = steve_store::DecisionRows(w);
    if let Some(d) = decisions.open_for(&row.ws, SUBJECT_MESSAGE, &row.id)? {
        decisions.apply(
            &d,
            steve_store::decision_repo::DecisionChange::Dismiss,
            &json!({"dismissed": true, "why": "connection_gone"}),
            None,
        )?;
    }
    steve_store::audit_repo::record(
        w,
        &row.ws,
        "steve",
        "chan_message.send.orphaned",
        &row.id,
        &json!({"space": row.space_id}),
    )?;
    channel_message_repo::emit(w, &row.ws, &row.space_id, &row.id);
    Ok(())
}

fn approve_message_text(
    w: &mut steve_store::W<'_>,
    message: &str,
    decision: &str,
    text: &str,
) -> ChannelResult<()> {
    delivery_repo::approve_edit(w, message, text)?;
    // Undo reopens this card: its formal draft must match the edited outbound body.
    steve_store::DecisionRows(w).edit_card(decision, None, Some(text), None)?;
    // approved before its check finished: the record says so
    basis::checking_stopped(w, message, R_DEALT_FIRST)?;
    Ok(())
}

/// The authorization is your own approval: what you approved goes out even after you spoke.
fn approved_by_you(r: &mut impl steve_store::Read, auth: &Auth) -> ChannelResult<bool> {
    let Auth::Decision { id } = auth else {
        return Ok(false);
    };
    Ok(steve_store::decision_repo::get(r, id)?
        .is_some_and(|d| d.status == steve_types::DecisionStatus::Resolved))
}

// ---------------------------------------------------------------- decisions

/// The `chan_message` decision handler: a draft's approval (`yes` sends the possibly edited text
/// after the delay, `no` discards), a failed send (`retry` / `rewrite` / `discard`), a handoff
/// (`send_draft`, `instruct`, `verbatim`, `to_item` makes an item, `done`).
pub struct MessageDecisions(OutLink);

impl MessageDecisions {
    fn approve(
        &self,
        w: &mut steve_store::W<'_>,
        cx: &DecisionCx,
        d: &Decision,
    ) -> ApiResult<DecisionOutcome> {
        let now = self.0.now();
        let row = own_out(w, cx.ws, &d.subject_id)?;
        if row.status != "draft" || row.decision_id.as_deref() != Some(d.id.as_str()) {
            return Err(ApiError::conflict(steve_i18n::t!("channels.error.handled")));
        }
        let mut result = choice_result(cx);
        if d.result["recovery_review"] == true {
            result["recovery_review"] = json!(true);
        }
        if d.result["escalated"] == true {
            result["escalated"] = json!(true);
            if let Some(at) = d.result.get("escalated_at") {
                result["escalated_at"] = at.clone();
            }
            if let Some(reason) = d.result.get("escalated_reason") {
                result["escalated_reason"] = reason.clone();
            }
        }
        match cx.choice {
            "yes" => {
                let edited = !cx.text.trim().is_empty();
                let text = if edited {
                    // your edit on the card is what you approve
                    if cx.text.chars().count() > TEXT_MAX {
                        return Err(ApiError::invalid("text"));
                    }
                    cx.text.trim().to_string()
                } else {
                    row.text.clone()
                };
                if text.trim().is_empty() {
                    return Err(ApiError::rule(steve_i18n::t!("channels.error.reply_empty")));
                }
                let send_at = now + send_delay_ms(w, &row)?;
                approve_message_text(w, &row.id, &d.id, &text)?;
                if edited && text.trim() != row.text.trim() {
                    self.0.push(After::DraftEdited {
                        ws: cx.ws.to_string(),
                        user: cx.actor.to_string(),
                        message_id: row.id.clone(),
                        space_id: row.space_id.clone(),
                        before: row.text.clone(),
                        after: text.clone(),
                    });
                }
                steve_store::audit_repo::record(
                    w,
                    cx.ws,
                    cx.actor,
                    "chan_message.approve",
                    &row.id,
                    &json!({"decision": d.id, "edited": edited}),
                )?;
                result["hash"] = json!(text_hash(&text));
                result["send_at"] = json!(send_at);
            }
            REWRITE if d.options.iter().any(|o| o == REWRITE) => {
                // the card closes; the queue finds the choice and the rewritten text comes back on a new one
                steve_store::audit_repo::record(
                    w,
                    cx.ws,
                    cx.actor,
                    "chan_message.rewrite",
                    &row.id,
                    &json!({"decision": d.id}),
                )?;
            }
            "no" => {
                set_status(w, &row.id, &["draft"], DISCARDED)?;
                result["ignored_at"] = json!(now);
                self.0.push(After::Discarded {
                    message_id: row.id.clone(),
                });
                steve_store::audit_repo::record(
                    w,
                    cx.ws,
                    cx.actor,
                    "chan_message.reject",
                    &row.id,
                    &json!({"decision": d.id}),
                )?;
                let _ = crate::rule_suggestions::on_message_ignored(
                    w,
                    cx.ws,
                    &row.space_id,
                    &row.id,
                    &d.id,
                    now,
                )?;
            }
            "to_item" if d.options.iter().any(|o| o == "to_item") => {
                let source = message_repo::draft_source(w, &row)?
                    .ok_or_else(|| ApiError::not_found("原消息"))?;
                plan_in(w, cx.ws, &source)?;
                set_status(w, &row.id, &["draft"], DISCARDED)?;
                result["source_message"] = json!(source);
                self.0.push(After::Discarded {
                    message_id: row.id.clone(),
                });
                steve_store::audit_repo::record(
                    w,
                    cx.ws,
                    cx.actor,
                    "chan_message.to_item",
                    &row.id,
                    &json!({"decision": d.id, "source": source}),
                )?;
            }
            _ => return Err(ApiError::invalid("choice")),
        }
        channel_message_repo::emit(w, cx.ws, &row.space_id, &row.id);
        Ok(result.into())
    }

    fn failed(
        &self,
        w: &mut steve_store::W<'_>,
        cx: &DecisionCx,
        d: &Decision,
    ) -> ApiResult<DecisionOutcome> {
        let now = self.0.now();
        let row = own_out(w, cx.ws, &d.subject_id)?;
        if row.decision_id.as_deref() != Some(d.id.as_str()) {
            return Err(ApiError::conflict(steve_i18n::t!("channels.error.handled")));
        }
        let mut result = choice_result(cx);
        result["was"] = json!(row.status);
        match (cx.choice, row.status.as_str()) {
            ("retry", "failed") => {
                if !cx.text.trim().is_empty() {
                    return Err(ApiError::invalid("text: use rewrite to edit and review"));
                }
                delivery_repo::transition_for_decision(
                    w,
                    &row.id,
                    &["failed"],
                    "pending",
                    SentAt::Clear,
                    Some(&d.id),
                )?;
                result["hash"] = json!(text_hash(&row.text));
                result["send_at"] = json!(now);
            }
            (REWRITE, "failed") if d.options.iter().any(|o| o == REWRITE) => {
                if cx.text.chars().count() > TEXT_MAX {
                    return Err(ApiError::invalid("text"));
                }
                set_status_for_decision(w, &row.id, &["failed"], "draft", Some(&d.id))?;
                result["rewrite_mode"] = json!(if cx.text.trim().is_empty() {
                    "model"
                } else {
                    "manual"
                });
            }
            ("discard", "failed") => {
                set_status_for_decision(w, &row.id, &["failed"], DISCARDED, Some(&d.id))?;
                send_state::forget(w, &row.id)?;
                self.0.push(After::Discarded {
                    message_id: row.id.clone(),
                });
            }
            // may be out (no answer): you looked
            ("sent", "unknown") => {
                set_status_for_decision(w, &row.id, &["unknown"], "sent", Some(&d.id))?;
                send_state::forget(w, &row.id)?;
            }
            ("retry", "unknown") => {
                if !cx.text.trim().is_empty() {
                    return Err(ApiError::invalid(
                        "text: an uncertain send cannot be edited",
                    ));
                }
                delivery_repo::transition_for_decision(
                    w,
                    &row.id,
                    &["unknown"],
                    "pending",
                    SentAt::Clear,
                    Some(&d.id),
                )?;
                result["hash"] = json!(text_hash(&row.text));
                result["send_at"] = json!(now);
            }
            ("discard", "unknown") => {
                set_status_for_decision(w, &row.id, &["unknown"], DISCARDED, Some(&d.id))?;
                // Keep the uncertainty evidence while discarded. An explicit undo must not turn
                // an unanswered send into a definitely-unsent failure with a fresh retry window.
            }
            _ => return Err(ApiError::conflict(steve_i18n::t!("channels.error.handled"))),
        }
        if let Some(recovery) = d.result.get("recovery") {
            result["recovery"] = recovery.clone();
        }
        if d.result["escalated"] == true {
            result["escalated"] = json!(true);
            if let Some(at) = d.result.get("escalated_at") {
                result["escalated_at"] = at.clone();
            }
            if let Some(reason) = d.result.get("escalated_reason") {
                result["escalated_reason"] = reason.clone();
            }
        }
        steve_store::audit_repo::record(
            w,
            cx.ws,
            cx.actor,
            &format!("chan_message.{}", cx.choice),
            &row.id,
            &json!({"decision": d.id}),
        )?;
        channel_message_repo::emit(w, cx.ws, &row.space_id, &row.id);
        Ok(result.into())
    }

    fn handoff(
        &self,
        w: &mut steve_store::W<'_>,
        cx: &DecisionCx,
        d: &Decision,
    ) -> ApiResult<Value> {
        let now = self.0.now();
        let mut result = choice_result(cx);
        let send = |r: &mut steve_store::W<'_>| -> ApiResult<respond::Plan> {
            let plan = plan_in(r, cx.ws, &d.subject_id)?;
            // Answering as a person is that account owner's own choice. No harness setting or
            // synthetic decision actor grants the channel's sending identity.
            if steve_store::Members::new(r)
                .role(cx.ws, cx.actor)?
                .is_none()
                || (plan.mode == Mode::Own
                    && compose::owner_user(r, cx.ws, &plan.connection_id)? != cx.actor)
            {
                return Err(ApiError::Forbidden(steve_i18n::t!(
                    "channels.error.yours_to_answer"
                )));
            }
            Ok(plan)
        };
        match cx.choice {
            respond::SEND_DRAFT => {
                // the card's draft is a model's text: the queue checks it for disclosure first and
                // sends it after the usual delay when it passes, else opens the approval with the
                // suspicious parts marked (send_chosen)
                let text = d.draft.trim();
                if text.is_empty() {
                    return Err(ApiError::rule(steve_i18n::t!("channels.error.reply_empty")));
                }
                if text.chars().count() > TEXT_MAX {
                    return Err(ApiError::invalid("text"));
                }
                send(w)?;
                result["by"] = json!(cx.actor);
            }
            respond::VERBATIM => {
                // your own words as you wrote them: approved by your click, after the usual delay
                let text = cx.text.trim();
                if text.is_empty() {
                    return Err(ApiError::rule(steve_i18n::t!("channels.error.reply_empty")));
                }
                if text.chars().count() > TEXT_MAX {
                    return Err(ApiError::invalid("text"));
                }
                let plan = send(w)?;
                let (m, dd, send_at) = self.approve_as_you(w, cx, &plan, text, &d.id, now)?;
                result["draft_message"] = json!(m);
                result["draft_decision"] = json!(dd);
                result["send_at"] = json!(send_at);
            }
            respond::INSTRUCT => {
                // your words go to the composer: the queue drafts with them (Outbox::send_due)
                if cx.text.trim().is_empty() {
                    return Err(ApiError::rule(steve_i18n::t!("channels.error.reply_empty")));
                }
                send(w)?;
            }
            "to_item" => {
                plan_in(w, cx.ws, &d.subject_id)?;
                result["source_message"] = json!(d.subject_id);
            }
            "done" => {
                result["ignored_at"] = json!(now);
                if let Some(space_id) = channel_message_repo::space_of(w, cx.ws, &d.subject_id)? {
                    let _ = crate::rule_suggestions::on_message_ignored(
                        w,
                        cx.ws,
                        &space_id,
                        &d.subject_id,
                        &d.id,
                        now,
                    )?;
                }
            }
            _ => return Err(ApiError::invalid("choice")),
        }
        Ok(result)
    }
}

impl MessageDecisions {
    /// Your click on a card that sends: `text` goes out as a reply to the plan's message, approved by
    /// you (a draft and its approval resolved `yes` at once, after the usual delay, undoable within
    /// it). Returns `(message, its approval, send_at)`.
    fn approve_as_you(
        &self,
        w: &mut steve_store::W<'_>,
        cx: &DecisionCx,
        plan: &respond::Plan,
        text: &str,
        card: &str,
        now: i64,
    ) -> ApiResult<(String, String, i64)> {
        let (m, dd) = respond::open_draft(w, plan, text, now)?;
        steve_store::channel_message_repo::reactions::expect_answer(w, &plan.message_id, &m)?;
        let send_at = approve_draft(w, cx, &m, &dd, text, card, now)?;
        steve_store::audit_repo::record(
            w,
            cx.ws,
            cx.actor,
            "chan_message.approve",
            &m,
            &json!({"decision": dd, "card": card, "choice": cx.choice}),
        )?;
        channel_message_repo::emit(w, cx.ws, &plan.space_id, &m);
        Ok((m, dd, send_at))
    }
}

impl DecisionHandler for MessageDecisions {
    fn reopen_result(&self, d: &Decision) -> Value {
        // Undo revokes the answer/hash/send_at. Keep only the non-authorizing review/refusal
        // facts for whoever reopens the card.
        let mut result = json!({});
        if d.result["recovery_review"] == true {
            result["recovery_review"] = json!(true);
        }
        if let Some(recovery) = d.result.get("recovery") {
            result["recovery"] = recovery.clone();
        }
        if d.result["escalated"] == true {
            result["escalated"] = json!(true);
            if let Some(at) = d.result.get("escalated_at") {
                result["escalated_at"] = at.clone();
            }
            if let Some(reason) = d.result.get("escalated_reason") {
                result["escalated_reason"] = reason.clone();
            }
        }
        if result == json!({}) {
            Value::Null
        } else {
            result
        }
    }

    fn resolve(&self, w: &mut W<'_>, cx: &DecisionCx, d: &Decision) -> ApiResult<DecisionOutcome> {
        match d.kind.as_str() {
            "approve" => self.approve(w, cx, d),
            "fail" => self.failed(w, cx, d),
            "ask" => self.handoff(w, cx, d).map(Into::into),
            _ => Err(ApiError::rule(steve_i18n::t!(
                "channels.error.unknown_decision"
            ))),
        }
    }

    /// An approval nobody answered expired: its draft is not sent and counts as discarded, so the
    /// message it answers loses its “收到” reaction instead of keeping it for good.
    fn expire(&self, w: &mut W<'_>, d: &Decision) -> ApiResult<()> {
        if d.kind != "approve" {
            return Ok(());
        }
        let Some(row) = channel_message_repo::outbound::send_row(w, &d.subject_id)? else {
            return Ok(());
        };
        if row.status == "draft" && row.decision_id.as_deref() == Some(d.id.as_str()) {
            set_status(w, &row.id, &["draft"], DISCARDED)?;
            self.0.push(After::Discarded {
                message_id: row.id.clone(),
            });
            steve_store::audit_repo::record(
                w,
                &row.ws,
                "steve",
                "chan_message.expired",
                &row.id,
                &json!({"decision": d.id}),
            )?;
            channel_message_repo::emit(w, &row.ws, &row.space_id, &row.id);
        }
        Ok(())
    }

    /// Undoing an approval within the delay puts the draft back; once it went out, `409`.
    fn before_undo(&self, w: &mut W<'_>, d: &Decision) -> ApiResult<()> {
        let now = self.0.now();
        if d.result["choice"] == "to_item" {
            return Err(ApiError::conflict("转事项不能作为发送批准撤销"));
        }
        if d.kind == "ask" {
            return Ok(());
        }
        let Some(row) = channel_message_repo::outbound::send_row(w, &d.subject_id)? else {
            return Ok(());
        };
        if row.decision_id.as_deref() != Some(&d.id) {
            return Err(ApiError::conflict(steve_i18n::t!("channels.error.handled")));
        }
        let choice = d.result["choice"].as_str().unwrap_or("");
        let in_window = row.status == "pending"
            && row.sent.is_none()
            && d.result["send_at"].as_i64().is_some_and(|t| now < t);
        match (d.kind.as_str(), choice) {
            ("approve", "yes") if in_window => {
                set_status(w, &row.id, &["pending"], "draft")?;
            }
            // the rewrite has not replaced this card yet: it stays open as it was
            ("approve", REWRITE)
                if row.status == "draft" && row.decision_id.as_deref() == Some(d.id.as_str()) => {}
            ("fail", REWRITE) if row.status == "draft" => {
                set_status(w, &row.id, &["draft"], "failed")?;
            }
            ("approve", "no") if row.status == DISCARDED => {
                set_status(w, &row.id, &[DISCARDED], "draft")?;
            }
            ("fail", "retry") if row.status == "pending" && row.sent.is_none() => {
                let was = if d.result["was"] == "unknown" || d.options.iter().any(|o| o == "sent") {
                    "unknown"
                } else {
                    "failed"
                };
                set_status(w, &row.id, &["pending"], was)?;
            }
            ("fail", "discard") if row.status == DISCARDED => {
                let uncertain =
                    d.result["was"] == "unknown" || d.options.iter().any(|o| o == "sent");
                if uncertain && send_state::get(w, &row.id)?.is_none_or(|s| s.first_at.is_none()) {
                    return Err(ApiError::conflict(
                        "原发送结果未知且去重依据已不可用，不能撤销后重新发送",
                    ));
                }
                set_status(
                    w,
                    &row.id,
                    &[DISCARDED],
                    if uncertain { "unknown" } else { "failed" },
                )?;
            }
            _ => {
                return Err(ApiError::conflict(steve_i18n::t!(
                    "channels.error.already_sent"
                )));
            }
        }
        steve_store::audit_repo::record(
            w,
            &row.ws,
            "me",
            "chan_message.undo",
            &row.id,
            &json!({"decision": d.id}),
        )?;
        channel_message_repo::emit(w, &row.ws, &row.space_id, &row.id);
        Ok(())
    }
}

// ---------------------------------------------------------------- reactions

/// The outbox reacts like it sends: as you on your own account (`/bot`: the reply is yours, so are
/// its “收到 → 完成” marks), as the bot through its channel adapter otherwise.
#[async_trait]
impl crate::reactions::Reactor for Outbox {
    async fn add(
        &self,
        ch: &Channels,
        ws: &str,
        conn: &str,
        msg: &MessageRef,
        kind: crate::channel::ReactionKind,
    ) -> Result<crate::reactions::Added, String> {
        let adapter = crate::reactions::adapter_of(ch, ws, conn)?;
        match self.as_user.get(&adapter) {
            Some(u) => {
                let cx = ch
                    .connections()
                    .cx_for(ws, conn, None)
                    .map_err(|e| e.to_string())?;
                let id = u
                    .add_reaction(&cx, msg, kind)
                    .await
                    .map_err(|e| e.to_string())?;
                Ok(crate::reactions::Added {
                    reaction_id: id,
                    emoji: u.reaction_emoji(kind).into(),
                    as_user: true,
                })
            }
            None => {
                crate::reactions::AdapterReactor
                    .add(ch, ws, conn, msg, kind)
                    .await
            }
        }
    }

    async fn remove(
        &self,
        ch: &Channels,
        ws: &str,
        conn: &str,
        msg: &MessageRef,
        reaction_id: &str,
        as_user: bool,
    ) -> Result<(), String> {
        let adapter = crate::reactions::adapter_of(ch, ws, conn)?;
        match (as_user, self.as_user.get(&adapter)) {
            (true, Some(u)) => {
                let cx = ch
                    .connections()
                    .cx_for(ws, conn, None)
                    .map_err(|e| e.to_string())?;
                u.remove_reaction(&cx, msg, reaction_id)
                    .await
                    .map_err(|e| e.to_string())
            }
            _ => {
                crate::reactions::AdapterReactor
                    .remove(ch, ws, conn, msg, reaction_id, as_user)
                    .await
            }
        }
    }
}

#[cfg(test)]
mod permission_tests {
    use super::missing_permission;

    #[test]
    fn a_missing_permission_is_not_retried() {
        assert!(missing_permission(
            "飞书应用没有开通这个权限（99991679）：im:message.send_as_user"
        ));
        assert!(missing_permission("飞书拒绝了请求（99991672）"));
        assert!(missing_permission(
            "你本人的授权里没有“以你本人身份发送”（im:message.send_as_user），请重新授权"
        ));
        assert!(!missing_permission("连接超时"));
        assert!(!missing_permission("飞书限流（99991400）"));
    }

    #[test]
    fn internal_skip_matrix_covers_owner_trigger_bot_proxy_and_untracked() {
        use super::{allow_internal_skip_delivery, allow_internal_skip_later};
        use crate::deliver::{Auth, Generation, OutRequest, OutTarget, Purpose};
        use crate::spaces::Mode;

        let req = |mode: Mode, purpose: Purpose, auth: Auth, tracked: bool| OutRequest {
            target: OutTarget {
                ws: "ws_1".into(),
                connection_id: "conn_1".into(),
                mode,
                space_id: "spc_1".into(),
                space_name: "DM".into(),
                reply_to: None,
                thread_key: None,
                persona_id: None,
                source_message_id: Some("cm_in".into()),
                burst_id: None,
            },
            text: "好的".into(),
            purpose,
            approve: false,
            generation: tracked.then(Generation::default),
            auth,
            operation_id: None,
        };
        let trig_auth = Auth::Trigger {
            source: "cm_in".into(),
        };

        // Tracked bot reply (not proxy) -> eligible.
        assert!(allow_internal_skip_delivery(
            Mode::Bot,
            &req(Mode::Bot, Purpose::Reply, Auth::None, true)
        ));
        // Bot proxy-on-behalf (`Purpose::Trigger` or `Auth::Trigger`) -> never eligible.
        assert!(!allow_internal_skip_delivery(
            Mode::Bot,
            &req(Mode::Bot, Purpose::Trigger, Auth::None, true)
        ));
        assert!(!allow_internal_skip_delivery(
            Mode::Bot,
            &req(Mode::Bot, Purpose::Reply, trig_auth.clone(), true)
        ));
        // Tracked owner-identity reply and owner-account trigger reply -> eligible.
        assert!(allow_internal_skip_delivery(
            Mode::Own,
            &req(Mode::Own, Purpose::Reply, Auth::None, true)
        ));
        assert!(allow_internal_skip_delivery(
            Mode::Own,
            &req(Mode::Own, Purpose::Trigger, trig_auth.clone(), true)
        ));
        // Owner and bot non-reply/non-trigger purposes (agent updates, flows, done notes, items) -> ineligible.
        for purpose in [Purpose::Source, Purpose::Flow, Purpose::Done, Purpose::Item] {
            assert!(!allow_internal_skip_delivery(
                Mode::Own,
                &req(Mode::Own, purpose, Auth::None, true)
            ));
            assert!(!allow_internal_skip_delivery(
                Mode::Bot,
                &req(Mode::Bot, purpose, Auth::None, true)
            ));
        }
        // Untracked text (`generation = None`) -> never eligible regardless of mode/purpose.
        for (mode, purpose, auth) in [
            (Mode::Bot, Purpose::Reply, Auth::None),
            (Mode::Own, Purpose::Reply, Auth::None),
            (Mode::Own, Purpose::Trigger, trig_auth),
        ] {
            assert!(!allow_internal_skip_delivery(
                mode,
                &req(mode, purpose, auth, false)
            ));
        }

        // Untracked prompt inputs (every variant) -> never eligible for `Mode::Bot` or `Mode::Own`.
        for marker in [
            crate::deliver::UntrackedInput::Research,
            crate::deliver::UntrackedInput::ContactCardAttr,
            crate::deliver::UntrackedInput::PendingDraft,
            crate::deliver::UntrackedInput::CrossContextItem,
            crate::deliver::UntrackedInput::UnresolvedAnchor,
            crate::deliver::UntrackedInput::IneligibleDelivery,
            crate::deliver::UntrackedInput::EditedDraft,
            crate::deliver::UntrackedInput::Unknown,
        ] {
            for (mode, purpose, auth) in [
                (Mode::Bot, Purpose::Reply, Auth::None),
                (Mode::Own, Purpose::Reply, Auth::None),
                (
                    Mode::Own,
                    Purpose::Trigger,
                    Auth::Trigger {
                        source: "cm_in".into(),
                    },
                ),
            ] {
                let mut r = req(mode, purpose, auth, true);
                r.generation
                    .as_mut()
                    .unwrap()
                    .record_untracked_input(marker);
                assert!(
                    !allow_internal_skip_delivery(mode, &r),
                    "{mode:?} {purpose:?} with {marker:?} must not skip"
                );
            }
        }

        // Deferred/recheck (`later_of`) matrix (including `has_untracked_inputs` for both modes).
        assert!(allow_internal_skip_later(
            true,
            Mode::Bot,
            "none",
            false,
            false
        ));
        assert!(allow_internal_skip_later(
            true,
            Mode::Bot,
            "persona",
            false,
            false
        ));
        assert!(!allow_internal_skip_later(
            true,
            Mode::Bot,
            "none",
            true,
            true
        ));
        assert!(!allow_internal_skip_later(
            true,
            Mode::Bot,
            "persona",
            true,
            true
        ));
        assert!(!allow_internal_skip_later(
            true,
            Mode::Bot,
            "proxy",
            true,
            false
        ));
        assert!(!allow_internal_skip_later(
            false,
            Mode::Bot,
            "none",
            true,
            false
        ));
        assert!(allow_internal_skip_later(
            true,
            Mode::Own,
            "none",
            true,
            false
        ));
        assert!(!allow_internal_skip_later(
            true,
            Mode::Own,
            "none",
            true,
            true
        ));
        assert!(!allow_internal_skip_later(
            true,
            Mode::Own,
            "none",
            false,
            false
        ));
        assert!(!allow_internal_skip_later(
            true,
            Mode::Own,
            "proxy",
            true,
            false
        ));
        assert!(!allow_internal_skip_later(
            false,
            Mode::Own,
            "none",
            true,
            false
        ));

        // JSON fail-closed parsing for `chan_messages.composed.untracked_inputs`.
        assert!(!super::has_untracked_inputs_in_json(
            &serde_json::json!({"outcome": "reply"})
        ));
        assert!(!super::has_untracked_inputs_in_json(
            &serde_json::json!({"outcome": "reply", "untracked_inputs": []})
        ));
        assert!(super::has_untracked_inputs_in_json(
            &serde_json::json!({"outcome": "reply", "untracked_inputs": ["research"]})
        ));
        assert!(super::has_untracked_inputs_in_json(
            &serde_json::json!({"outcome": "reply", "untracked_inputs": ["future_unknown"]})
        ));
        assert!(super::has_untracked_inputs_in_json(
            &serde_json::json!({"outcome": "reply", "untracked_inputs": "corrupt"})
        ));

        // `merge_untracked_input_into_json` creates/appends idempotently while preserving metadata,
        // and leaves malformed non-object/non-array payloads untouched so fail-closed holds.
        let from_null = super::merge_untracked_input_into_json(
            serde_json::Value::Null,
            crate::deliver::UntrackedInput::EditedDraft,
        )
        .unwrap()
        .expect("null composed initializes object");
        assert_eq!(
            from_null,
            serde_json::json!({"untracked_inputs": ["edited_draft"]})
        );

        let preserved = super::merge_untracked_input_into_json(
            serde_json::json!({
                "outcome": "reply",
                "style_samples": ["sample 1"],
                "untracked_inputs": ["research"]
            }),
            crate::deliver::UntrackedInput::EditedDraft,
        )
        .unwrap()
        .expect("object composed appends EditedDraft");
        assert_eq!(preserved["outcome"], "reply");
        assert_eq!(preserved["style_samples"], serde_json::json!(["sample 1"]));
        assert_eq!(
            preserved["untracked_inputs"],
            serde_json::json!(["research", "edited_draft"])
        );

        let deduped = super::merge_untracked_input_into_json(
            preserved,
            crate::deliver::UntrackedInput::EditedDraft,
        )
        .unwrap()
        .expect("duplicate append remains valid");
        assert_eq!(
            deduped["untracked_inputs"],
            serde_json::json!(["research", "edited_draft"])
        );
        assert!(
            super::merge_untracked_input_into_json(
                serde_json::json!({"outcome": "reply", "untracked_inputs": "corrupt"}),
                crate::deliver::UntrackedInput::EditedDraft,
            )
            .unwrap()
            .is_none()
        );
    }

    #[test]
    fn composed_json_malformed_and_null_untracked_inputs_fail_closed_in_both_modes() {
        use super::{
            allow_internal_skip_later, composed_of, has_untracked_inputs_in_json,
            merge_untracked_input_into_json, record_composed_untracked_input,
        };
        use crate::deliver::{Generation, Outcome, UntrackedInput};
        use crate::spaces::Mode;
        use serde_json::json;
        use steve_modules::testkit::{TestEnv, WS};

        // Whole `composed` = null stays false (absent provenance, not a malformed payload).
        assert!(!has_untracked_inputs_in_json(&serde_json::Value::Null));

        // Pure JSON checks for G2-1 (`untracked_inputs: null`) and G2-2 (non-object JSON).
        for bad in [
            json!("corrupt"),
            json!([1, 2]),
            json!(42),
            json!(true),
            json!({"outcome": "reply", "untracked_inputs": null}),
        ] {
            let has_untracked = has_untracked_inputs_in_json(&bad);
            assert!(has_untracked, "expected fail-closed for composed={bad}");
            let composed = bad["outcome"] == "reply";
            for mode in [Mode::Own, Mode::Bot] {
                assert!(
                    !allow_internal_skip_later(true, mode, "none", composed, has_untracked),
                    "expected no skip for mode={mode:?}, composed={bad}"
                );
            }
        }

        // G2-1: `merge_untracked_input_into_json` normalizes `untracked_inputs: null` to `[]`
        // before appending `EditedDraft`, preserving `outcome` and `style_samples`.
        let normalized = merge_untracked_input_into_json(
            json!({
                "outcome": "reply",
                "style_samples": ["sample 1"],
                "untracked_inputs": null
            }),
            UntrackedInput::EditedDraft,
        )
        .unwrap()
        .expect("null untracked_inputs should normalize and append");
        assert_eq!(normalized["outcome"], "reply");
        assert_eq!(normalized["style_samples"], json!(["sample 1"]));
        assert_eq!(normalized["untracked_inputs"], json!(["edited_draft"]));
        assert!(has_untracked_inputs_in_json(&normalized));

        // G2-2: non-null non-object payloads stay untouched and fail closed.
        for non_obj in [json!("corrupt"), json!([1, 2]), json!(42), json!(true)] {
            assert!(
                merge_untracked_input_into_json(non_obj, UntrackedInput::EditedDraft)
                    .unwrap()
                    .is_none()
            );
        }

        // End-to-end SQLite round-trip (`composer_result` -> `composed_of` -> `allow_internal_skip_later`),
        // covering O1 (syntactically broken raw JSON), G2-1, G2-2, SQL NULL, and normal `keep_composed`.
        let env = TestEnv::new(|_| {});
        steve_store::testkit::channels::seed::messages::seed_outbound_drafts_with_raw_composed(
            env.store(),
            WS,
            "spc_g2",
            &[
                ("cm_sql_null", None),
                ("cm_json_null", Some("null")),
                ("cm_str", Some(r#""corrupt""#)),
                ("cm_arr", Some("[1,2]")),
                ("cm_num", Some("42")),
                ("cm_bool", Some("true")),
                (
                    "cm_null_field",
                    Some(r#"{"outcome":"reply","style_samples":["s1"],"untracked_inputs":null}"#),
                ),
                (
                    "cm_non_array",
                    Some(r#"{"outcome":"reply","untracked_inputs":"corrupt"}"#),
                ),
                ("cm_bad_syntax", Some("{not valid json")),
                ("cm_empty_raw", Some("")),
                ("cm_clean", None),
                ("cm_tracked_research", None),
            ],
        )
        .unwrap();
        env.store()
            .write(|w| {
                let clean_gen = Generation {
                    outcome: Outcome::Reply,
                    model: "m1".into(),
                    style_samples: vec!["s1".into()],
                    ..Generation::default()
                };
                crate::decide::keep_composed(w, "cm_clean", &clean_gen)?;

                let mut research_gen = clean_gen;
                research_gen.record_untracked_input(UntrackedInput::Research);
                crate::decide::keep_composed(w, "cm_tracked_research", &research_gen)?;
                Ok::<_, crate::ChannelError>(())
            })
            .unwrap();

        env.store()
            .read(|r| {
                for id in ["cm_sql_null", "cm_json_null"] {
                    let meta = composed_of(r, id)?;
                    assert!(!meta.composed, "{id} should not be marked composed");
                    assert!(
                        !meta.has_untracked_inputs,
                        "{id} whole-null composed must stay false"
                    );
                }

                for id in [
                    "cm_str",
                    "cm_arr",
                    "cm_num",
                    "cm_bool",
                    "cm_null_field",
                    "cm_non_array",
                    "cm_bad_syntax",
                    "cm_empty_raw",
                    "cm_tracked_research",
                ] {
                    let meta = composed_of(r, id)?;
                    assert!(meta.has_untracked_inputs, "{id} must fail closed");
                    for mode in [Mode::Own, Mode::Bot] {
                        assert!(
                            !allow_internal_skip_later(
                                true,
                                mode,
                                "none",
                                meta.composed,
                                meta.has_untracked_inputs
                            ),
                            "{id} must refuse internal_skip for mode={mode:?}"
                        );
                    }
                }

                // Normal `keep_composed` output behaves identically to before.
                let clean = composed_of(r, "cm_clean")?;
                assert!(clean.composed);
                assert!(!clean.has_untracked_inputs);
                assert_eq!(clean.style_samples, ["s1"]);
                for mode in [Mode::Own, Mode::Bot] {
                    assert!(
                        allow_internal_skip_later(
                            true,
                            mode,
                            "none",
                            clean.composed,
                            clean.has_untracked_inputs
                        ),
                        "clean keep_composed output must remain eligible for mode={mode:?}"
                    );
                }
                Ok::<_, crate::ChannelError>(())
            })
            .unwrap();

        // Recording `EditedDraft` normalizes `untracked_inputs: null` in DB and leaves malformed
        // raw JSON intact while keeping both fail-closed.
        env.store()
            .write(|w| {
                record_composed_untracked_input(w, "cm_null_field", UntrackedInput::EditedDraft)?;
                record_composed_untracked_input(w, "cm_non_array", UntrackedInput::EditedDraft)?;
                record_composed_untracked_input(w, "cm_bad_syntax", UntrackedInput::EditedDraft)?;
                Ok::<_, crate::ChannelError>(())
            })
            .unwrap();
        env.store()
            .read(|r| {
                let updated = steve_store::channel_message_repo::outbound::composer_result(
                    r,
                    "cm_null_field",
                )?;
                assert_eq!(updated["outcome"], "reply");
                assert_eq!(updated["style_samples"], json!(["s1"]));
                assert_eq!(updated["untracked_inputs"], json!(["edited_draft"]));

                let non_array = steve_store::channel_message_repo::outbound::composer_result(
                    r,
                    "cm_non_array",
                )?;
                assert_eq!(
                    non_array,
                    json!({"outcome": "reply", "untracked_inputs": "corrupt"})
                );
                let non_array_meta = composed_of(r, "cm_non_array")?;
                assert!(non_array_meta.has_untracked_inputs);
                for mode in [Mode::Own, Mode::Bot] {
                    assert!(!allow_internal_skip_later(
                        true,
                        mode,
                        "none",
                        non_array_meta.composed,
                        non_array_meta.has_untracked_inputs
                    ));
                }

                let bad_raw = steve_store::channel_message_repo::outbound::composer_result(
                    r,
                    "cm_bad_syntax",
                )?;
                assert_eq!(bad_raw, serde_json::Value::String("{not valid json".into()));
                let bad_meta = composed_of(r, "cm_bad_syntax")?;
                assert!(bad_meta.has_untracked_inputs);
                for mode in [Mode::Own, Mode::Bot] {
                    assert!(!allow_internal_skip_later(
                        true,
                        mode,
                        "none",
                        bad_meta.composed,
                        bad_meta.has_untracked_inputs
                    ));
                }
                Ok::<_, crate::ChannelError>(())
            })
            .unwrap();
    }

    #[test]
    fn contact_card_file_memories_load_as_memory_entry_and_missing_anchors_fail_closed() {
        use super::knowledge_of;
        use crate::deliver::Generation;
        use crate::disclosure;
        use serde_json::json;
        use steve_modules::contacts::{CardMemSource, contact_cards};
        use steve_modules::outbound::Audience;
        use steve_modules::testkit::{ME, TestEnv, WS, WS2, caller};
        use steve_store::base::mems::NewMem;
        use steve_store::base::{Level, ObjRef, Viewer, Visibility};
        use steve_store::knowledge::{
            ChunkMeta, Chunks, ConfidenceTier, Documents, EntryStatus, IndexChunk, Memories,
            MemoryEntries, MemoryKind, NewMemoryEntry, OriginClass, SourceRole, SourceTrustTier,
            WriteMode,
        };

        let env = TestEnv::new(|_| {});
        let now = steve_store::now();
        let secret_text = "主人私密薪酬底线是每年88万元绝对不对外说";
        let (owner_party_id, legacy_id, file_entry_id, stale_entry_id, other_ws_entry_id) = env
            .store()
            .write(|w| -> steve_modules::ApiResult<_> {
                let owner = steve_modules::contacts::service::ensure_base(w, &caller(WS, ME))?;
                let legacy = Memories(w).create(
                    WS,
                    &NewMem {
                        kind: "fact".into(),
                        text: "公开协作习惯：周四下午同步发布清单。".into(),
                        source_type: "manual".into(),
                        source_id: None,
                        source_label: "test".into(),
                        visibility: Visibility::Workspace,
                        level: Level::Public,
                        status: "confirmed".into(),
                        valid_until: None,
                        writer: "manual".into(),
                        decision_id: None,
                        created_by: ME.into(),
                        pinned: false,
                        about: vec![ObjRef::new("party", &owner.id)],
                    },
                )?;
                Documents(w).insert_source(
                    "src_mem_ws1",
                    WS,
                    "folder",
                    "Owner Memory",
                    &json!({}),
                    &Visibility::Private,
                    Level::Reasoning,
                    SourceRole::Memory,
                    WriteMode::DirectWrite,
                    ME,
                    now,
                )?;
                Documents(w).insert_source(
                    "src_mem_ws2",
                    WS2,
                    "folder",
                    "Other WS Memory",
                    &json!({}),
                    &Visibility::Workspace,
                    Level::Public,
                    SourceRole::Memory,
                    WriteMode::DirectWrite,
                    ME,
                    now,
                )?;
                let mk_entry =
                    |id: &'static str,
                     ws: &'static str,
                     src: &'static str,
                     level: Level,
                     vis: &'static Visibility,
                     status: EntryStatus| NewMemoryEntry {
                        id: Some(id),
                        workspace_id: ws,
                        source_id: src,
                        doc_id: None,
                        rel_path: "me.md",
                        block_anchor: id,
                        obsidian_id: None,
                        heading_path: "me",
                        line_start: 1,
                        line_end: 2,
                        content_sha256: id,
                        simhash: 1,
                        bigram_fingerprint: "",
                        kind: MemoryKind::Fact,
                        subject_type: "me",
                        subject_id: "me",
                        scope_hint: "",
                        confidence_tier: ConfidenceTier::Verified,
                        origin_class: OriginClass::OwnerFile,
                        source_tier: SourceTrustTier::Tier1Owner,
                        episode_count: 1,
                        correction_count: 0,
                        has_conflict: false,
                        level,
                        visibility: vis,
                        pinned: false,
                        status,
                        verified_at: Some(now),
                        created_by: ME,
                        now,
                    };
                static VIS_PRIVATE: Visibility = Visibility::Private;
                static VIS_WORKSPACE: Visibility = Visibility::Workspace;
                let file_e = MemoryEntries(w).insert(&mk_entry(
                    "me_priv_owner",
                    WS,
                    "src_mem_ws1",
                    Level::Reasoning,
                    &VIS_PRIVATE,
                    EntryStatus::Active,
                ))?;
                Chunks(w).append(
                    &ChunkMeta {
                        ws: WS,
                        kind: "memory_entry",
                        id: &file_e.id,
                        visibility: &Visibility::Private,
                        level: Level::Reasoning,
                        created_by: ME,
                        source_kind: "memory",
                        label: "me.md",
                        updated: now,
                    },
                    "me.md",
                    IndexChunk {
                        seq: 0,
                        heading: "",
                        text: secret_text.into(),
                        start: 0,
                        end: secret_text.len() as i64,
                        terms: String::new(),
                    },
                )?;
                let stale_e = MemoryEntries(w).insert(&mk_entry(
                    "me_stale_owner",
                    WS,
                    "src_mem_ws1",
                    Level::Public,
                    &VIS_WORKSPACE,
                    EntryStatus::Stale,
                ))?;
                let other_e = MemoryEntries(w).insert(&mk_entry(
                    "me_other_ws",
                    WS2,
                    "src_mem_ws2",
                    Level::Public,
                    &VIS_WORKSPACE,
                    EntryStatus::Active,
                ))?;
                Chunks(w).append(
                    &ChunkMeta {
                        ws: WS2,
                        kind: "memory_entry",
                        id: &other_e.id,
                        visibility: &Visibility::Workspace,
                        level: Level::Public,
                        created_by: ME,
                        source_kind: "memory",
                        label: "me.md",
                        updated: now,
                    },
                    "me.md",
                    IndexChunk {
                        seq: 0,
                        heading: "",
                        text: "跨工作区记忆".into(),
                        start: 0,
                        end: 18,
                        terms: String::new(),
                    },
                )?;
                Ok((owner.id, legacy.id, file_e.id, stale_e.id, other_e.id))
            })
            .expect("seed d2a memories");

        // 1. Contact card tags legacy vs file-backed memories with distinct `CardMemSource`.
        let viewer = Viewer::bare(WS, ME);
        let cards = env
            .store()
            .read(|r| contact_cards(r, &viewer, std::slice::from_ref(&owner_party_id)))
            .expect("contact_cards");
        let card = cards.first().expect("owner card");
        let leg = card
            .mems
            .iter()
            .find(|m| m.id == legacy_id)
            .expect("legacy mem on card");
        assert_eq!(leg.source, CardMemSource::Memory);
        assert_eq!(leg.anchor_id(), format!("mem:{legacy_id}"));
        let fil = card
            .mems
            .iter()
            .find(|m| m.id == file_entry_id)
            .expect("private file me memory on owner card");
        assert_eq!(fil.source, CardMemSource::MemoryEntry);
        assert_eq!(fil.anchor_id(), format!("memory_entry:{file_entry_id}"));

        // 2. `knowledge_of` loads both legacy and file-backed card memories with real level +
        //    visibility so step 2 (`rule_check`) AND step 3 (`internal_public`) both see them.
        let mut anchors = vec![format!("party:{owner_party_id}")];
        anchors.extend(
            card.mems
                .iter()
                .map(steve_modules::contacts::CardMem::anchor_id),
        );
        let generation = Generation {
            anchors,
            ..Default::default()
        };
        let loaded = env
            .store()
            .read(|r| knowledge_of(r, WS, Some(&generation)))
            .expect("knowledge_of");
        assert!(loaded.anchors_complete);
        let loaded_file = loaded
            .entries
            .iter()
            .find(|k| k.source_type == "memory_entry" && k.source_id == file_entry_id)
            .expect("file memory must load into KnowledgeUse");
        assert_eq!(loaded_file.level, Level::Reasoning);
        assert_eq!(loaded_file.visibility, "private");
        let ws_audience = Audience {
            external: false,
            description: "内部群".into(),
            scopes: vec!["workspace".into()],
            accounts: Vec::new(),
            parties: Vec::new(),
        };
        assert!(
            !disclosure::internal_public(&ws_audience, &loaded.entries),
            "private file memory anchor must block internal_public skip"
        );
        let (spans, _) = disclosure::rule_check(
            "其实主人私密薪酬底线是每年88万元。",
            &ws_audience,
            &loaded.entries,
            &disclosure::Names::default(),
        );
        assert!(
            !spans.is_empty(),
            "step 2 rule_check must catch leaks of file-backed contact card memories"
        );

        // 3. Any unloadable memory anchor fails closed (`anchors_complete == false`):
        //    - stale `memory_entry`
        //    - missing `memory_entry`
        //    - cross-workspace `memory_entry`
        //    - missing legacy `mem:` (including legacy-buggy `mem:<file_entry_id>`)
        //    - unknown prefix
        for bad in [
            format!("memory_entry:{stale_entry_id}"),
            "memory_entry:me_does_not_exist".to_string(),
            format!("memory_entry:{other_ws_entry_id}"),
            format!("mem:{file_entry_id}"),
            "mem:mm_does_not_exist".to_string(),
            "mystery_anchor:123".to_string(),
        ] {
            let g_bad = Generation {
                anchors: vec![format!("party:{owner_party_id}"), bad.clone()],
                ..Default::default()
            };
            let res = env
                .store()
                .read(|r| knowledge_of(r, WS, Some(&g_bad)))
                .expect("knowledge_of bad anchor");
            assert!(
                !res.anchors_complete,
                "anchor {bad} must fail closed (anchors_complete = false)"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::panic::{AssertUnwindSafe, catch_unwind};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Barrier, Mutex};

    use super::{BusyGuard, claim_pending, lock};

    #[test]
    fn claim_pending_serializes_store_read_with_in_flight_release() {
        const ROUNDS: usize = 250;
        for _ in 0..ROUNDS {
            let busy = Arc::new(Mutex::new(HashSet::new()));
            let committed = Arc::new(AtomicBool::new(false));
            let initial =
                claim_pending(&busy, || Ok::<_, ()>(vec!["d1"]), |row| (*row).to_owned()).unwrap();
            assert_eq!(initial.len(), 1);
            let guard = initial.into_iter().next().unwrap().0;

            let ready = Arc::new(Barrier::new(2));
            let (busy2, committed2, ready2) = (busy.clone(), committed.clone(), ready.clone());
            let sweeper = std::thread::spawn(move || {
                ready2.wait();
                claim_pending(
                    &busy2,
                    || {
                        if committed2.load(Ordering::SeqCst) {
                            Ok::<_, ()>(vec![])
                        } else {
                            Ok(vec!["d1"])
                        }
                    },
                    |row| (*row).to_owned(),
                )
                .unwrap()
                .len()
            });

            ready.wait();
            committed.store(true, Ordering::SeqCst);
            drop(guard);

            assert_eq!(sweeper.join().unwrap(), 0);
            assert!(lock(&busy).is_empty());
        }
    }

    #[test]
    fn claim_pending_skips_held_keys_and_busy_guard_cleans_up_on_drop_and_panic() {
        let busy = Arc::new(Mutex::new(HashSet::new()));
        let first =
            claim_pending(&busy, || Ok::<_, ()>(vec!["d1"]), |row| (*row).to_owned()).unwrap();
        assert_eq!(first.len(), 1);
        assert!(lock(&busy).contains("d1"));

        let second = claim_pending(
            &busy,
            || Ok::<_, ()>(vec!["d1", "d2"]),
            |row| (*row).to_owned(),
        )
        .unwrap();
        assert_eq!(second.len(), 1);
        assert_eq!(second[0].1, "d2");
        assert!(lock(&busy).contains("d2"));

        let caught = catch_unwind(AssertUnwindSafe(|| {
            let _panicking = second;
            panic!("worker aborted");
        }));
        assert!(caught.is_err());
        assert!(!lock(&busy).contains("d2"));
        assert!(lock(&busy).contains("d1"));

        drop(first);
        let manual = BusyGuard::new(busy.clone(), "d3".into());
        assert!(lock(&busy).insert("d3".into()));
        drop(manual);
        assert!(lock(&busy).is_empty());
    }
}

/// Authoritative commit hints for the durable send source, shared with its wake regressions.
pub const QUEUE_WAKE_TABLES: &[&str] = &[
    "chan_messages",
    "decisions",
    "chan_send_state",
    "personal_notifications",
    "notification_policies",
    "output_deliveries",
];

/// Approved sends and abandoned direct claims: the earliest executable durable deadline.
/// A refused send already enters the existing failed/manual-review state; no migration is needed.
pub struct QueueDue {
    pub channels: crate::WeakChannels,
    pub outbox: Arc<Outbox>,
}
impl steve_runtime::due::DueSource for QueueDue {
    fn name(&self) -> &'static str {
        "channels.send"
    }
    async fn next_due(&self) -> Result<Option<i64>, steve_runtime::due::DueError> {
        let Some(channels) = self.channels.upgrade() else {
            return Ok(None);
        };
        let deferred = self.outbox.retry_deadlines(channels.now());
        channels
            .store()
            .read(|r| self.outbox.scan(&deferred).next_at(r))
            .map_err(|e| steve_runtime::due::DueError(e.to_string()))
    }
    async fn run_due(&self, now: i64) -> Result<(), steve_runtime::due::DueError> {
        let Some(channels) = self.channels.upgrade() else {
            return Ok(());
        };
        self.outbox.bind(&channels);
        self.outbox
            .send_ready(&channels, now)
            .await
            .map(|_| ())
            .map_err(|e| steve_runtime::due::DueError(e.to_string()))
    }
}

#[cfg(test)]
mod reaction_r2_tests {
    use super::*;
    use crate::fake::channel::FakeChannel;
    use crate::reactions::tests::setup_harness;
    use steve_channel_api::{ReactionOp, ReactionValue, SemanticReaction};
    use steve_modules::testkit::WS;
    use steve_store::NewItem;
    use steve_store::base::ObjRef;
    use steve_store::base::links::{self, NewLink};
    use steve_store::channel_message_repo::reactions as rx_repo;
    use steve_store::channel_task_bindings::{BindTaskChannel, TaskReportingMode};
    use steve_types::ReactionIntent;

    #[tokio::test]
    async fn return_to_source_skips_thread_append_bound_items_on_finish_and_drop() {
        let h = setup_harness().await;
        let now = h.ch.now();
        let inbound =
            h.ch.on_message(
                WS,
                &h.bot_conn,
                FakeChannel::message("C_OPS", "m_ta_hook", "ulilei", "修一下构建"),
            )
            .await
            .expect("ingest");
        h.ch.react_instant_intent(&inbound.message_id, ReactionIntent::Action)
            .await;
        h.ch.react_settled(&inbound.message_id).await;
        assert_eq!(h.bot_driver.recorded().len(), 1);

        let item = h
            .env
            .store()
            .items()
            .create(
                WS,
                &NewItem {
                    title: "修一下构建".into(),
                    goal: "修复失败".into(),
                    bot_id: String::new(),
                    project_id: None,
                    kind: None,
                    phase: None,
                    source: None,
                    parent: None,
                    tags: Vec::new(),
                    requested_by: None,
                    title_fallback: false,
                    origin: steve_types::ItemOrigin::Requested {
                        by: steve_types::RequestedBy::Member { id: "me".into() },
                    },
                },
            )
            .expect("create item")
            .expect("item row");
        let item_id = item.id.clone();
        h.env
            .store()
            .write(|w| {
                let mut links = links::Links(w);
                links.add(
                    WS,
                    &NewLink::new(
                        ObjRef::new("item", &item_id),
                        "from",
                        ObjRef::new("chan_message", &inbound.message_id),
                        crate::replies::LINK_SOURCE,
                    ),
                )?;
                steve_store::channel_message_repo::ingress::link_item(
                    w,
                    &inbound.message_id,
                    &item_id,
                )?;
                Ok::<_, steve_store::StoreError>(())
            })
            .expect("link item");

        assert!(!is_thread_append_bound(&h.ch, WS, &item_id));
        h.env
            .store()
            .write(|w| {
                steve_store::channel_task_bindings::bind(
                    w,
                    &BindTaskChannel {
                        task_id: &item_id,
                        workspace_id: WS,
                        connection_id: &h.bot_conn,
                        space_id: &inbound.space_id,
                        thread_key: Some("th_1"),
                        root_message_id: Some(&inbound.message_id),
                        status_message_id: None,
                        reporting_mode: TaskReportingMode::ThreadAppend,
                        requester_principal_id: Some("ulilei"),
                        requester_name: Some("李雷"),
                        now_ms: now,
                    },
                )
            })
            .expect("bind thread append");
        assert!(is_thread_append_bound(&h.ch, WS, &item_id));

        let item = h.env.store().items().get(&item_id).unwrap().unwrap();
        let late = LateChannels::new();
        late.set(&h.ch);
        let outbox = Arc::new(Outbox::new(OutLink::new()));
        let hooks = ReturnToSource::new(outbox, late);
        hooks.on_finished(&item).await;
        hooks.on_dropped(&item).await;
        tokio::time::sleep(std::time::Duration::from_millis(80)).await;
        h.ch.react_settled(&inbound.message_id).await;

        assert_eq!(
            h.bot_driver.recorded().len(),
            1,
            "ReturnToSource must not remove or double-append reactions for ThreadAppend items"
        );
        let row = h
            .env
            .store()
            .read(|r| rx_repo::get(r, &inbound.message_id))
            .unwrap()
            .unwrap();
        assert_eq!(row.state, "ack");
    }

    #[tokio::test]
    async fn owner_trigger_attempt_covers_decision_proxy_and_skipped_failed_does_not_append() {
        let h = setup_harness().await;
        let inbound =
            h.ch.on_message(
                WS,
                &h.self_conn,
                FakeChannel::message("C_SELF", "m_dec_owner", "upx", "/bot 帮我发通知"),
            )
            .await
            .expect("ingest owner cmd");
        let out_msg =
            h.ch.on_message(
                WS,
                &h.self_conn,
                FakeChannel::message("C_SELF", "m_dec_out", "upx", "outbound row"),
            )
            .await
            .expect("ingest out placeholder");
        steve_store::testkit::channels::seed::connections::set_channel_trigger(
            h.env.store(),
            &serde_json::json!({
                "on": true,
                "words": ["/bot"],
                "where": [inbound.space_id],
                "mark": true
            })
            .to_string(),
            &h.self_conn,
        )
        .expect("trigger");

        h.ch.react_instant_intent(&inbound.message_id, ReactionIntent::Action)
            .await;
        h.ch.react_settled(&inbound.message_id).await;
        h.env
            .store()
            .write(|w| rx_repo::expect_answer(w, &inbound.message_id, &out_msg.message_id))
            .expect("bind answer");

        let space = h
            .env
            .store()
            .read(|r| steve_store::channel_spaces::rows::get_in_workspace(r, WS, &inbound.space_id))
            .unwrap()
            .unwrap();
        let outbox = Outbox::new(OutLink::new());
        let auth = Auth::Decision {
            id: "dec_owner".into(),
        };
        let make_row = |on_behalf: &str| OutRow {
            id: out_msg.message_id.clone(),
            ws: WS.into(),
            space_id: inbound.space_id.clone(),
            text: "通知内容".into(),
            reply_to: Some("m_dec_owner".into()),
            thread_key: None,
            sender_account_id: None,
            persona_id: None,
            on_behalf: on_behalf.into(),
            status: "pending".into(),
            decision_id: Some("dec_owner".into()),
            sent: None,
        };
        let prepared_own = PreparedSend {
            space: space.clone(),
            mode: Mode::Own,
            adapter: FakeChannel::ID.into(),
            text: "通知内容".into(),
            at: Vec::new(),
            in_thread: false,
        };
        let prepared_bot = PreparedSend {
            space,
            mode: Mode::Bot,
            adapter: FakeChannel::ID.into(),
            text: "通知内容".into(),
            at: Vec::new(),
            in_thread: false,
        };

        let proxy_row = make_row("proxy");
        let self_attempt = SendAttempt {
            outbox: &outbox,
            ch: &h.ch,
            row: &proxy_row,
            auth: &auth,
            prepared: &prepared_own,
            claim: 1,
            again: false,
        };
        assert!(self_attempt.is_owner_trigger_attempt());

        let non_proxy_row = make_row("assistant");
        let non_proxy_attempt = SendAttempt {
            outbox: &outbox,
            ch: &h.ch,
            row: &non_proxy_row,
            auth: &auth,
            prepared: &prepared_own,
            claim: 1,
            again: false,
        };
        assert!(!non_proxy_attempt.is_owner_trigger_attempt());

        let bot_attempt = SendAttempt {
            outbox: &outbox,
            ch: &h.ch,
            row: &proxy_row,
            auth: &auth,
            prepared: &prepared_bot,
            claim: 1,
            again: false,
        };
        assert!(!bot_attempt.is_owner_trigger_attempt());

        // Claim-loss / discarded draft returning `SendOutcome::Skipped` must not append Failed.
        self_attempt
            .react_failed_if_terminal(&Ok(SendOutcome::Skipped))
            .await;
        assert_eq!(h.self_driver.recorded().len(), 1);
        let row_after_skip = h
            .env
            .store()
            .read(|r| rx_repo::get(r, &inbound.message_id))
            .unwrap()
            .unwrap();
        assert_eq!(row_after_skip.state, "ack");

        // Terminal `SendOutcome::Failed` appends Failed without removing the initial emoji.
        self_attempt
            .react_failed_if_terminal(&Ok(SendOutcome::Failed {
                error: "rejected".into(),
                decision_id: "dec_fail".into(),
            }))
            .await;
        let calls = h.self_driver.recorded();
        assert_eq!(calls.len(), 2);
        assert!(calls.iter().all(|c| c.op == ReactionOp::Add));
        assert_eq!(
            calls[1].reaction,
            ReactionValue::Semantic {
                semantic: SemanticReaction::Failed,
            }
        );
        let row_after_fail = h
            .env
            .store()
            .read(|r| rx_repo::get(r, &inbound.message_id))
            .unwrap()
            .unwrap();
        assert_eq!(row_after_fail.state, "failed");
    }
}
