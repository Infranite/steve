//! A channel conversation's full record, for 对话 (issue #243).
//!
//! The conversation of a space ([`crate::conversations`]) holds only the turns Steve was handed. Its
//! record is everything the space's chat had that the viewer may see: every channel message, received
//! or sent, and for each received one what Steve did with it ([`Handling`]): answered, waiting for
//! you (a draft or a card), handed off to an item, still working, failed (with the reason), skipped
//! or only recorded (with the label and reason its event got), or decided by you. Each sent one
//! carries its send state and, when it failed, the provider's last error. A message that has a turn in
//! the conversation names it (`turn`), so the page shows it once, with the turn. Your `/bot` command
//! where no identity of yours may answer goes to your web conversation instead
//! ([`crate::conversations::MAIN_CONV`]): what Steve said to that turn there is its answer, and the
//! handling names the turn (`main_turn`).
//!
//! The channel switcher ([`channels`]) lists the channel accounts the viewer sees with how many of
//! their conversations have new messages; “new” is counted from the viewer's read marker
//! (`conversation_preferences.read_up_to`, set by [`mark_read`] when a conversation is shown) and
//! never further back than [`UNREAD_HORIZON_MS`].
//!
//! Visibility is the conversation list's: the space must be one the viewer sees
//! ([`crate::spaces::own`]). Everything here is read-only but the viewer's own read marker.

use std::collections::{HashMap, HashSet};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use steve_store::Store;
use steve_store::base::Viewer;

use crate::conversations::{
    MAIN_CONV, NO_REPLY, conv_space, out_pending_send_at, out_state, shown_space,
};
use crate::skip::{SkipAction, SkipDetail, SkipReason};
use crate::{ChannelResult, Channels, messages, spaces};

/// Messages of a record page when the request names no limit.
pub const RECORD_PAGE: usize = 100;
/// The most messages one record request may ask for.
pub const RECORD_MAX: usize = 500;
/// Context messages loaded before the anchored message for `around` lookups when no `limit` is set.
pub const RECORD_AROUND_BEFORE: usize = 15;
/// Context messages loaded after the anchored message for `around` lookups when no `limit` is set.
pub const RECORD_AROUND_AFTER: usize = 15;
/// How far back a message still counts as new: a space never opened in 对话 does not count its
/// whole history.
pub const UNREAD_HORIZON_MS: i64 = 7 * 24 * 3_600_000;
/// New messages are counted up to this many per conversation (the page shows “99+” past it).
pub const UNREAD_MAX: i64 = 100;
/// Event labels that only say where a message came from (your own, Steve's own read back, already
/// stored through another identity): nothing was decided about it, so the record shows no handling.
const BOOKKEEPING: [&str; 3] = [
    crate::inbound::LABEL_OWN,
    crate::inbound::LABEL_ECHO,
    crate::inbound::LABEL_ELSEWHERE,
];
/// Characters of a failed turn's error kept as the reason.
const ERROR_CHARS: usize = 300;

/// The newest a message may be and still be new for a viewer whose marker is `read_up_to`.
pub(crate) fn new_since(read_up_to: Option<i64>, now: i64) -> i64 {
    read_up_to
        .unwrap_or(i64::MIN)
        .max(now.saturating_sub(UNREAD_HORIZON_MS))
}

/// New messages of space `space` for user `user` (marker `read_up_to`) at `now`, up to
/// [`UNREAD_MAX`]: received ones the user may see (live, gap-repair `"backfill"`, and `"late"`
/// arrivals, while excluding pre-watermark `"before"` history), within [`UNREAD_HORIZON_MS`],
/// newer than the marker, and not sent by the user themselves.
pub fn unread(
    r: &mut impl steve_store::Read,
    space: &str,
    user: &str,
    read_up_to: Option<i64>,
    now: i64,
) -> ChannelResult<i64> {
    Ok(steve_store::channel_spaces::conversations::count_unseen(
        r,
        space,
        user,
        new_since(read_up_to, now),
        UNREAD_MAX as u64,
    )?)
}

/// Batched equivalent of [`unread`] across multiple `(space_id, read_up_to)` targets.
pub fn unread_batch(
    r: &mut impl steve_store::Read,
    ws: &str,
    user: &str,
    targets: &[(&str, Option<i64>)],
    now: i64,
) -> ChannelResult<HashMap<String, i64>> {
    let mapped: Vec<(&str, i64)> = targets
        .iter()
        .map(|&(space, read_up_to)| (space, new_since(read_up_to, now)))
        .collect();
    Ok(
        steve_store::channel_spaces::conversations::count_unseen_batch(
            r,
            ws,
            user,
            &mapped,
            UNREAD_MAX as u64,
        )?,
    )
}

/// What Steve did with a received message, as the record shows it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Handling {
    /// Its answer went out.
    Answered,
    /// A reply was drafted, but has not been sent.
    Drafted,
    /// The channel or its permission boundary refused the send.
    Blocked,
    /// The provider has not confirmed whether the attempt went out.
    Unknown,
    /// The reply was recalled after sending.
    Recalled,
    /// An answer exists only in Steve, without a confirmed channel send.
    Local,
    /// A draft or a card waits for you.
    Waiting,
    /// Handed off to an item.
    Item,
    /// Steve is on it (the “处理中” reaction, or its answer is being sent).
    Working,
    /// Answering it failed.
    Failed,
    /// Steve looked at it and did not answer (or you discarded the draft).
    Skipped,
    /// Its card was answered by you.
    Decided,
    /// Only recorded, for the reason its event says (Steve's own message, quiet space, history…).
    Recorded,
    /// Nothing is known beyond the message.
    None,
}

/// What is known about a received message, from its event, reaction, decision, answer and turn.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Facts {
    /// `ext_events.outcome` (`pending | need | item | … | recorded | failed`).
    pub outcome: Option<String>,
    /// `ext_events.outcome_label`.
    pub label: String,
    /// `chan_reactions.state` (`ack | done | failed | cleared`).
    pub reaction: Option<String>,
    /// The item it was handed off to.
    pub item: Option<String>,
    /// One of its decisions (or its answer's) is open.
    pub decision_open: bool,
    /// It has a decision, none of them open.
    pub decision_closed: bool,
    /// The send state of its answer ([`out_state`]).
    pub answer: Option<String>,
    /// It was a turn of the space's conversation.
    pub turn: bool,
    /// That turn's answer was an error.
    pub turn_failed: bool,
    /// Steve has not said anything to that turn yet.
    pub turn_open: bool,
    /// The turn is in your web conversation, and Steve said something to it there: that is its
    /// answer (nothing goes back to the space, so its reaction says nothing about it).
    pub turn_answered_in_main: bool,
    /// The turn's Steve reply has a terminal `chan_out.status = "skipped"` record.
    pub turn_skipped: bool,
    /// Outbound delivery ref is currently claimed and running pre-send checks without `chan_out`.
    pub turn_checking: bool,
}

/// A retained outbound result decides delivery. Without one, processing failures, handoffs and
/// open cards take precedence; an explicit skip then wins over stale processing markers. A reply
/// available only in Steve stays separate from a confirmed channel send.
pub fn handling(f: &Facts) -> Handling {
    // A persisted outbound result wins over events and reaction lifecycle state. A failed
    // reaction cannot invalidate a confirmed send, nor can “done” send a draft. Generation
    // errors remain visible even when the fixed notice explaining the failure went out.
    match f.answer.as_deref() {
        // A fixed failure notice can be sent successfully while the answer itself failed.
        Some("sent") if f.turn_failed => return Handling::Failed,
        Some("sent") => return Handling::Answered,
        Some("draft") => return Handling::Drafted,
        Some("blocked") => return Handling::Blocked,
        Some("failed") => return Handling::Failed,
        Some("unknown") => return Handling::Unknown,
        Some("recalled") => return Handling::Recalled,
        Some("discarded" | "skipped") => return Handling::Skipped,
        Some("pending") => return Handling::Working,
        _ => {}
    }
    if f.turn_failed || f.outcome.as_deref() == Some("failed") {
        return Handling::Failed;
    }
    if f.item.is_some() {
        return Handling::Item;
    }
    if f.decision_open {
        return Handling::Waiting;
    }
    // A completed skip can leave an old acknowledgement or an unanswered turn behind. Keep
    // the recorded reason ahead of those stale markers; persisted outbound results above still
    // decide sent/draft/blocked/failed/unknown outcomes.
    if (f.outcome.as_deref() == Some("recorded") && f.label.starts_with(NO_REPLY))
        || f.reaction.as_deref() == Some("cleared")
        || f.outcome.as_deref() == Some("ignored")
        || f.turn_skipped
    {
        return Handling::Skipped;
    }
    if f.turn_answered_in_main {
        return Handling::Local;
    }
    if f.reaction.as_deref() == Some("ack") || f.turn_open || f.turn_checking {
        return Handling::Working;
    }
    if f.turn {
        return Handling::Skipped;
    }
    if f.decision_closed {
        return Handling::Decided;
    }
    if !f.label.is_empty() && !BOOKKEEPING.contains(&f.label.as_str()) {
        return Handling::Recorded;
    }
    Handling::None
}

/// `GET /conversations/:space/record`:
/// - default / `before`+`before_id`: up to `limit` messages strictly before `(before, before_id)`, oldest first;
/// - `after`+`after_id`: up to `limit` messages strictly after `(after, after_id)`, oldest first;
/// - `around`: centered window around message `around` (before + target + after, oldest first).
#[derive(Debug, Clone, Default, Deserialize)]
pub struct RecordQuery {
    pub before: Option<i64>,
    pub before_id: Option<String>,
    pub after: Option<i64>,
    pub after_id: Option<String>,
    pub around: Option<String>,
    pub limit: Option<usize>,
    #[serde(default)]
    pub include_remote: Option<bool>,
    pub remote_before: Option<i64>,
    pub remote_page_token: Option<String>,
}

impl RecordQuery {
    pub fn wants_remote(&self) -> bool {
        self.include_remote == Some(true)
    }

    pub fn trimmed_remote_page_token(&self) -> Option<String> {
        self.remote_page_token
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
    }

    pub fn is_initial_open(&self) -> bool {
        self.before.is_none()
            && self.before_id.is_none()
            && self.after.is_none()
            && self.after_id.is_none()
            && self.around.is_none()
            && !self.wants_remote()
    }

    /// Validates remote backward-paging parameters without performing I/O.
    pub fn validate_remote(&self) -> ChannelResult<()> {
        if (self.remote_before.is_some() || self.remote_page_token.is_some())
            && !self.wants_remote()
        {
            return Err(steve_modules::ApiError::invalid("include_remote"));
        }
        if self.wants_remote()
            && (self.after.is_some() || self.after_id.is_some() || self.around.is_some())
        {
            return Err(steve_modules::ApiError::invalid("include_remote"));
        }
        if let Some(before_ms) = self.remote_before
            && before_ms <= 0
        {
            return Err(steve_modules::ApiError::invalid("remote_before"));
        }
        if let Some(ref raw_token) = self.remote_page_token {
            let trimmed = raw_token.trim();
            if trimmed.is_empty()
                || trimmed.len() > crate::history_paging::REMOTE_PAGE_TOKEN_MAX_BYTES
            {
                return Err(steve_modules::ApiError::invalid("remote_page_token"));
            }
        }
        Ok(())
    }
}

/// Local SQLite conversation record slice paired with paging facts used by remote fallback.
pub struct RecordLocalPage {
    pub body: Value,
    pub space_id: String,
    pub has_more: bool,
    pub is_backward_page: bool,
    pub record_count: usize,
    pub limit: usize,
    pub oldest_local_ms: Option<i64>,
}

/// The conversation's turns and answers, by the channel messages they stand for; and the turns of the
/// space's messages that went to your web conversation, with what Steve said to them there.
#[derive(Default)]
struct Turns {
    /// received channel message → the turn posted for it
    turn_of: HashMap<String, String>,
    /// received channel message → its turn in your web conversation
    main_turn_of: HashMap<String, String>,
    /// sent channel message → Steve's conversation message it said
    said_by: HashMap<String, String>,
    /// turn → the error its answer was
    failed: HashMap<String, String>,
    /// turns Steve said something to
    answered: HashSet<String>,
    /// turns whose channel Steve reply already recorded `chan_out` or `out`
    has_chan_out: HashSet<String>,
    /// turns currently claimed in `thread_delivery_refs` without an outbound `chan_messages` row
    checking: HashSet<String>,
    /// turn → the item its answer handed it to
    item_of: HashMap<String, String>,
    /// turn → terminal structured skip detail from `messages.meta.chan_out`
    skipped: HashMap<String, SkipDetail>,
}

/// One message of a conversation as [`turns`] reads it.
use steve_store::channel_message_repo::records::{self as repo, Turn};

impl Turns {
    /// Takes in the rows of one conversation; `main`: they are your web conversation's.
    fn add(&mut self, rows: Vec<Turn>, main: bool) {
        for r in rows {
            if r.author == "me"
                && let Some(cm) = r.chan
            {
                if main {
                    self.main_turn_of.insert(cm, r.id.clone());
                } else {
                    self.turn_of.insert(cm, r.id.clone());
                }
            }
            if r.author == "steve" {
                if let Some(o) = &r.origin {
                    self.answered.insert(o.clone());
                    if !main && (r.chan_out.is_some() || r.out.is_some()) {
                        self.has_chan_out.insert(o.clone());
                    }
                    if let Some(i) = &r.item {
                        self.item_of.entry(o.clone()).or_insert_with(|| i.clone());
                    }
                    if !r.error {
                        self.failed.remove(o);
                    }
                    if let Some(detail) = r.chan_out.as_ref().and_then(SkipDetail::from_chan_out) {
                        self.skipped.insert(o.clone(), detail);
                    } else if r.chan_out.is_some() || r.out.is_some() {
                        self.skipped.remove(o);
                    }
                }
                if let Some(o) = r.out {
                    self.said_by.insert(o, r.id.clone());
                }
                if r.error
                    && let Some(o) = r.origin
                {
                    self.failed
                        .insert(o, r.text.trim().chars().take(ERROR_CHARS).collect());
                }
            }
        }
    }
}

fn turns(r: &mut impl steve_store::Read, ws: &str, space: &str) -> ChannelResult<Turns> {
    let mut turns = Turns::default();
    turns.add(repo::channel_turns(r, ws, &conv_space(space))?, false);
    turns.add(repo::web_turns(r, ws, MAIN_CONV, space)?, true);
    turns.checking = steve_store::thread::pending_checking_origins(r, ws, &conv_space(space))?;
    Ok(turns)
}

fn decision_open(
    r: &mut impl steve_store::Read,
    ws: &str,
    id: &str,
) -> ChannelResult<Option<bool>> {
    Ok(steve_store::decision_repo::get(r, id)?
        .filter(|decision| decision.workspace_id == ws)
        .map(|decision| decision.status == steve_types::DecisionStatus::Open))
}

pub(crate) fn linked_decision(
    r: &mut impl steve_store::Read,
    ws: &str,
    message: &str,
) -> ChannelResult<Option<steve_store::Decision>> {
    let Some(row) = steve_store::channel_message_repo::outbound::approval(r, ws, message)? else {
        return Ok(None);
    };
    match row.decision {
        Some(decision) => Ok(steve_store::decision_repo::get(r, &decision)?),
        None => Ok(None),
    }
}

/// The provider's last error, or the question on its failure card.
pub(crate) fn out_error(
    r: &mut impl steve_store::Read,
    ws: &str,
    id: &str,
) -> ChannelResult<Option<String>> {
    if let Some(error) = steve_store::channel_sends::last_error(r, id)? {
        return Ok(Some(error));
    }
    Ok(linked_decision(r, ws, id)?
        .filter(|decision| decision.kind == steve_store::base::DecisionKind::Fail.code())
        .map(|decision| decision.question))
}

fn open_fail(r: &mut impl steve_store::Read, ws: &str, id: &str) -> ChannelResult<Option<String>> {
    Ok(linked_decision(r, ws, id)?
        .filter(|decision| {
            decision.status == steve_types::DecisionStatus::Open
                && decision.kind == steve_store::base::DecisionKind::Fail.code()
        })
        .map(|decision| decision.id))
}

/// `handling` of received message `m`: `{state, label, reason, error, item, decision, main_turn, skip}`;
/// `decision` is an open one waiting for you, `main_turn` its turn in your web conversation.
fn received(
    r: &mut impl steve_store::Read,
    ws: &str,
    viewer: &Viewer,
    m: &messages::ChanMessage,
    t: &Turns,
) -> ChannelResult<Value> {
    let ev = match &m.event_id {
        Some(e) => steve_store::SignalRows(r).triage(ws, e)?,
        None => None,
    };
    let reaction = steve_store::channel_message_repo::reactions::get(r, &m.id)?;
    let main_turn = t.main_turn_of.get(&m.id);
    let turn = t.turn_of.get(&m.id).or(main_turn);
    let answer_id = steve_store::channel_message_repo::outbound::latest_answer(r, ws, &m.id)?;
    let answer = match &answer_id {
        Some(a) => out_state(r, ws, a)?,
        None => None,
    };
    let mut decisions: Vec<String> = Vec::new();
    decisions.extend(m.decision_id.clone());
    decisions.extend(ev.as_ref().and_then(|e| e.decision.clone()));
    let (mut open, mut closed) = (None, false);
    for d in &decisions {
        match decision_open(r, ws, d)? {
            Some(true) => open = open.or(Some(d.clone())),
            Some(false) => closed = true,
            None => {}
        }
    }
    if let Some((_, Some(d))) = &answer {
        open = open.or(Some(d.clone()));
    } else if let Some(id) = &answer_id {
        open = open.or(open_fail(r, ws, id)?);
    }
    let turn_error = turn.and_then(|x| t.failed.get(x));
    let item = m
        .work_item_id
        .clone()
        .or_else(|| ev.as_ref().and_then(|e| e.item.clone()))
        .or_else(|| turn.and_then(|x| t.item_of.get(x)).cloned());
    let (outcome, raw_label, raw_reason) = match &ev {
        Some(e) => (Some(e.outcome.clone()), e.label.clone(), e.reason.clone()),
        None => (None, String::new(), String::new()),
    };
    let turn_skip = turn.and_then(|x| t.skipped.get(x)).cloned();
    let ev_skip = ev.as_ref().and_then(|e| {
        if e.outcome == "ignored" {
            SkipReason::parse_code(&e.reason)
                .or_else(|| SkipReason::parse_code(&e.label))
                .map(|code| {
                    let mut d = SkipDetail::eligibility(code, "", Some(m.id.clone()));
                    d.stage = code.stage();
                    if code == SkipReason::WriteBlocked {
                        d.actions = vec![SkipAction::InspectSpace, SkipAction::ViewConnection];
                    } else if code == SkipReason::DisclosureNothingLeft {
                        d.actions = vec![SkipAction::InspectSpace];
                    }
                    d
                })
        } else {
            None
        }
    });
    // Once an outbound channel message exists with a non-skipped lifecycle (e.g. drafted, sent,
    // or later discarded by the owner), never fall back to an earlier skip detail from ext_events.
    let has_terminal_out = answer.as_ref().is_some_and(|(s, _)| s != "skipped");
    let mut skip_detail = if has_terminal_out {
        None
    } else {
        turn_skip.or(ev_skip)
    };
    let turn_checking = answer.is_none()
        && turn_error.is_none()
        && skip_detail.is_none()
        && item.is_none()
        && open.is_none()
        && main_turn.is_none_or(|mt| turn != Some(mt))
        && turn.is_some_and(|x| t.checking.contains(x) && !t.has_chan_out.contains(x));
    let facts = Facts {
        outcome,
        label: raw_label.clone(),
        reaction: reaction.as_ref().map(|r| r.state.clone()),
        item: item.clone(),
        decision_open: open.is_some(),
        decision_closed: closed && open.is_none(),
        answer: answer.as_ref().map(|(s, _)| s.clone()),
        turn: turn.is_some(),
        turn_failed: turn_error.is_some(),
        turn_open: turn.is_some_and(|x| !t.answered.contains(x)),
        turn_answered_in_main: main_turn.is_some_and(|x| t.answered.contains(x)),
        turn_skipped: skip_detail.is_some(),
        turn_checking,
    };
    let state = handling(&facts);
    let error = if matches!(
        state,
        Handling::Failed | Handling::Blocked | Handling::Unknown
    ) {
        match &answer_id {
            Some(a) => out_error(r, ws, a)?.or_else(|| turn_error.cloned()),
            None => turn_error.cloned(),
        }
    } else {
        None
    };
    let (label, reason, skip) = if state == Handling::Skipped {
        if let Some(mut detail) = skip_detail.take() {
            if detail.source_message_id.is_none() {
                detail.source_message_id = Some(m.id.clone());
            }
            let shown = if viewer.is_service() {
                detail.redacted_for_service()
            } else {
                detail
            };
            // Drop stale enqueue-time labels once a terminal skip reason exists; preserve the
            // composer's recorded label when the skip came from the composer itself.
            let keep_composer_label = shown.code == SkipReason::ComposerSkip
                && facts.outcome.as_deref() == Some("recorded");
            let out_label = if keep_composer_label {
                raw_label
            } else {
                String::new()
            };
            let out_reason = if !shown.summary.is_empty() {
                shown.summary.clone()
            } else if keep_composer_label {
                raw_reason
            } else {
                String::new()
            };
            (out_label, out_reason, Some(shown))
        } else {
            (raw_label, raw_reason, None)
        }
    } else {
        (raw_label, raw_reason, None)
    };
    let out_status = answer
        .as_ref()
        .map(|(status, _)| status.as_str())
        .or(turn_checking.then_some("checking"));
    let out_send_at = match (&answer_id, &answer) {
        (Some(id), Some((status, _))) if status == "pending" => out_pending_send_at(r, ws, id)?,
        _ => None,
    };
    Ok(json!({
        "state": state,
        "label": label,
        "reason": reason,
        "error": error,
        "item": item,
        "decision": open,
        "main_turn": main_turn,
        "out_message_id": answer_id,
        "out_status": out_status,
        "out_send_at": out_send_at,
        "skip": skip,
    }))
}

/// Matches `imTimeline`'s purged-message predicate: retention-cleared rows fold out of the chat
/// timeline and cannot be anchored individually.
fn is_purged_record(m: &messages::ChanMessage) -> bool {
    m.purged.is_some() || (m.text.is_none() && m.attachments.as_array().is_none_or(Vec::is_empty))
}

fn hydrate_records(
    r: &mut impl steve_store::Read,
    ws: &str,
    viewer: &Viewer,
    space: &str,
    page: &[messages::ChanMessage],
) -> ChannelResult<Vec<Value>> {
    let t = turns(r, ws, space)?;
    let mut out = Vec::with_capacity(page.len());
    for m in page {
        let mut v = serde_json::to_value(m).map_err(steve_modules::ApiError::from)?;
        if m.direction == "in" {
            v["turn"] = json!(t.turn_of.get(&m.id));
            v["handling"] = received(r, ws, viewer, m, &t)?;
        } else {
            v["turn"] = json!(t.said_by.get(&m.id));
            let (status, mut decision) =
                out_state(r, ws, &m.id)?.unwrap_or_else(|| (m.status.clone(), None));
            let error = if matches!(status.as_str(), "failed" | "blocked" | "unknown") {
                if decision.is_none() {
                    decision = open_fail(r, ws, &m.id)?;
                }
                out_error(r, ws, &m.id)?
            } else {
                None
            };
            let send_at = if status == "pending" && m.sent.is_none() {
                out_pending_send_at(r, ws, &m.id)?
            } else {
                None
            };
            v["out"] =
                json!({"status": status, "decision": decision, "error": error, "send_at": send_at});
        }
        out.push(v);
    }
    Ok(out)
}

/// `GET /conversations/:space/record`: a page of the space's record, oldest first, with cursors
/// for older (`next`) and newer (`newer`) pages. Supports `before`+`before_id`, `after`+`after_id`,
/// or `around` (context window centered on a specific message).
pub fn record(
    store: &Store,
    ws: &str,
    viewer: &Viewer,
    conv: &str,
    q: &RecordQuery,
) -> ChannelResult<Value> {
    Ok(record_local(store, ws, viewer, conv, q)?.body)
}

/// Reads the local page and paging metadata for `GET /conversations/:space/record`.
pub fn record_local(
    store: &Store,
    ws: &str,
    viewer: &Viewer,
    conv: &str,
    q: &RecordQuery,
) -> ChannelResult<RecordLocalPage> {
    q.validate_remote()?;
    store.read(|r| {
        let space = shown_space(r, ws, viewer, conv)?;
        let limit = q.limit.unwrap_or(RECORD_PAGE);
        if !(1..=RECORD_MAX).contains(&limit) {
            return Err(steve_modules::ApiError::invalid("limit"));
        }
        let before = match (q.before, q.before_id.as_deref()) {
            (Some(at), Some(id)) => Some((at, id)),
            (None, None) => None,
            _ => return Err(steve_modules::ApiError::invalid("before")),
        };
        let after = match (q.after, q.after_id.as_deref()) {
            (Some(at), Some(id)) => Some((at, id)),
            (None, None) => None,
            _ => return Err(steve_modules::ApiError::invalid("after")),
        };
        let around = match q.around.as_deref() {
            Some(raw) => {
                let trimmed = raw.trim();
                if trimmed.is_empty() {
                    return Err(steve_modules::ApiError::invalid("around"));
                }
                Some(trimmed)
            }
            None => None,
        };
        if around.is_some() && (before.is_some() || after.is_some()) {
            return Err(steve_modules::ApiError::invalid("around"));
        }
        if before.is_some() && after.is_some() {
            return Err(steve_modules::ApiError::invalid("after"));
        }

        if let Some(anchor_id) = around {
            let fallback_reason = match messages::get_in_space_on(r, space, anchor_id)? {
                Some(anchor) if !is_purged_record(&anchor) => {
                    metrics::counter!("steve_channel_record_around_total", "outcome" => "hit")
                        .increment(1);
                    let (before_limit, after_limit) = match q.limit {
                        Some(lim) => {
                            let surrounding = lim.saturating_sub(1);
                            let b = surrounding / 2;
                            (b, surrounding - b)
                        }
                        None => (RECORD_AROUND_BEFORE, RECORD_AROUND_AFTER),
                    };
                    let mut older = messages::page_before_on(
                        r,
                        space,
                        Some((anchor.created, anchor.id.as_str())),
                        before_limit + 1,
                    )?;
                    let has_more = older.len() > before_limit;
                    older.truncate(before_limit);
                    older.reverse();

                    let mut later = messages::page_after_on(
                        r,
                        space,
                        (anchor.created, anchor.id.as_str()),
                        after_limit + 1,
                    )?;
                    let has_newer = later.len() > after_limit;
                    later.truncate(after_limit);

                    let mut page = Vec::with_capacity(older.len() + 1 + later.len());
                    page.extend(older);
                    page.push(anchor);
                    page.extend(later);

                    let out = hydrate_records(r, ws, viewer, space, &page)?;
                    let next = if has_more {
                        page.first()
                            .map(|m| json!({"before": m.created, "before_id": m.id}))
                    } else {
                        None
                    };
                    let newer = if has_newer {
                        page.last()
                            .map(|m| json!({"after": m.created, "after_id": m.id}))
                    } else {
                        None
                    };
                    let record_count = page.len();
                    let oldest_local_ms = page.first().map(|m| m.created);
                    return Ok(RecordLocalPage {
                        body: json!({
                            "records": out,
                            "has_more": has_more,
                            "next": next,
                            "has_newer": has_newer,
                            "newer": newer,
                            "around_found": true,
                        }),
                        space_id: space.to_owned(),
                        has_more,
                        is_backward_page: false,
                        record_count,
                        limit,
                        oldest_local_ms,
                    });
                }
                Some(_) => {
                    metrics::counter!("steve_channel_record_around_total", "outcome" => "purged")
                        .increment(1);
                    "purged"
                }
                None => {
                    metrics::counter!("steve_channel_record_around_total", "outcome" => "miss")
                        .increment(1);
                    "missing"
                }
            };
            let mut page = messages::page_before_on(r, space, None, limit + 1)?;
            let has_more = page.len() > limit;
            page.truncate(limit);
            page.reverse();
            let out = hydrate_records(r, ws, viewer, space, &page)?;
            let next = if has_more {
                page.first()
                    .map(|m| json!({"before": m.created, "before_id": m.id}))
            } else {
                None
            };
            let record_count = page.len();
            let oldest_local_ms = page.first().map(|m| m.created);
            return Ok(RecordLocalPage {
                body: json!({
                    "records": out,
                    "has_more": has_more,
                    "next": next,
                    "has_newer": false,
                    "newer": null,
                    "around_found": false,
                    "around_reason": fallback_reason,
                }),
                space_id: space.to_owned(),
                has_more,
                is_backward_page: false,
                record_count,
                limit,
                oldest_local_ms,
            });
        }

        if let Some(after_cursor) = after {
            let mut page = messages::page_after_on(r, space, after_cursor, limit + 1)?;
            let has_newer = page.len() > limit;
            page.truncate(limit);
            let out = hydrate_records(r, ws, viewer, space, &page)?;
            let newer = if has_newer {
                page.last()
                    .map(|m| json!({"after": m.created, "after_id": m.id}))
            } else {
                None
            };
            let record_count = page.len();
            let oldest_local_ms = page.first().map(|m| m.created);
            return Ok(RecordLocalPage {
                body: json!({
                    "records": out,
                    "has_more": false,
                    "next": null,
                    "has_newer": has_newer,
                    "newer": newer,
                }),
                space_id: space.to_owned(),
                has_more: false,
                is_backward_page: false,
                record_count,
                limit,
                oldest_local_ms,
            });
        }

        let mut page = messages::page_before_on(r, space, before, limit + 1)?;
        let has_more = page.len() > limit;
        page.truncate(limit);
        page.reverse();
        let out = hydrate_records(r, ws, viewer, space, &page)?;
        let next = if has_more {
            page.first()
                .map(|m| json!({"before": m.created, "before_id": m.id}))
        } else {
            None
        };
        let record_count = page.len();
        let oldest_local_ms = page.first().map(|m| m.created);
        Ok(RecordLocalPage {
            body: json!({
                "records": out,
                "has_more": has_more,
                "next": next,
                "has_newer": false,
                "newer": null,
            }),
            space_id: space.to_owned(),
            has_more,
            is_backward_page: true,
            record_count,
            limit,
            oldest_local_ms,
        })
    })
}

/// `POST /conversations/:space/read`: the viewer was shown the conversation up to `at` (never
/// later than `now`); the marker only moves forward.
pub fn mark_read(
    w: &mut steve_store::W<'_>,
    ws: &str,
    viewer: &Viewer,
    conv: &str,
    at: i64,
    now: i64,
) -> ChannelResult<()> {
    let id = shown_space(w, ws, viewer, conv)?;
    if at < 0 {
        return Err(steve_modules::ApiError::invalid("at"));
    }
    Ok(steve_store::channel_spaces::conversations::advance_read(
        w,
        ws,
        &viewer.user,
        id,
        at.min(now),
    )?)
}

/// One entry of the channel switcher.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ChannelEntry {
    pub connection: String,
    pub name: String,
    pub provider: String,
    pub mode: spaces::Mode,
    /// `connections.status`
    pub status: String,
    /// Its conversations not closed by the viewer (spaces with something to show).
    pub conversations: i64,
    /// How many of them have new messages.
    pub unread: i64,
}

/// `GET /conversations/channels`: the channel accounts the viewer sees, oldest first.
pub fn channels(
    ch: &Channels,
    store: &steve_store::Store,
    viewer: &Viewer,
    now: i64,
) -> ChannelResult<Vec<ChannelEntry>> {
    use steve_store::channel_spaces::conversations as repo;
    store.read(|r| {
        crate::conversations::member(r, &viewer.ws, viewer)?;
        let mut out = Vec::new();
        for account in crate::channel_accounts::list(ch, r, viewer)? {
            let rows = repo::channel_spaces(r, &viewer.ws, &viewer.user, &account.connection_id)?;
            let mut unread = 0;
            for (space, read) in &rows {
                if repo::latest_unseen(r, space, &viewer.user, new_since(*read, now))?.is_some() {
                    unread += 1;
                }
            }
            // the platform's name, as the conversations say it (a plugin's Feishu account is 飞书)
            let provider = crate::spaces::provider_label(
                r,
                &viewer.ws,
                &account.system,
                &account.connection_id,
            )?;
            out.push(ChannelEntry {
                connection: account.connection_id,
                name: account.name,
                provider,
                mode: account.mode,
                status: account.status,
                conversations: rows.len() as i64,
                unread,
            });
        }
        Ok(out)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn f() -> Facts {
        Facts::default()
    }

    #[test]
    fn only_the_persisted_outbound_result_confirms_channel_delivery() {
        for (status, want) in [
            ("sent", Handling::Answered),
            ("draft", Handling::Drafted),
            ("blocked", Handling::Blocked),
            ("failed", Handling::Failed),
            ("pending", Handling::Working),
            ("unknown", Handling::Unknown),
            ("recalled", Handling::Recalled),
            ("discarded", Handling::Skipped),
        ] {
            for reaction in ["done", "ack", "failed", "cleared"] {
                assert_eq!(
                    handling(&Facts {
                        answer: Some(status.into()),
                        reaction: Some(reaction.into()),
                        decision_open: true,
                        turn: true,
                        turn_failed: false,
                        outcome: Some("failed".into()),
                        ..f()
                    }),
                    want
                );
            }
        }
        assert_eq!(
            handling(&Facts {
                answer: Some("sent".into()),
                turn_failed: true,
                ..f()
            }),
            Handling::Failed
        );
        assert_eq!(
            handling(&Facts {
                reaction: Some("done".into()),
                ..f()
            }),
            Handling::None
        );
        assert_eq!(
            handling(&Facts {
                reaction: Some("failed".into()),
                ..f()
            }),
            Handling::None
        );
        assert_eq!(
            handling(&Facts {
                turn: true,
                turn_answered_in_main: true,
                ..f()
            }),
            Handling::Local
        );
        assert_eq!(
            handling(&Facts {
                decision_open: true,
                ..f()
            }),
            Handling::Waiting
        );
        assert_eq!(
            handling(&Facts {
                turn_failed: true,
                ..f()
            }),
            Handling::Failed
        );
        assert_eq!(
            handling(&Facts {
                item: Some("ST-2".into()),
                ..f()
            }),
            Handling::Item
        );
        assert_eq!(
            handling(&Facts {
                turn_open: true,
                ..f()
            }),
            Handling::Working
        );
        assert_eq!(
            handling(&Facts {
                turn: true,
                turn_checking: true,
                ..f()
            }),
            Handling::Working
        );
        assert_eq!(handling(&Facts { turn: true, ..f() }), Handling::Skipped);
        assert_eq!(
            handling(&Facts {
                decision_closed: true,
                ..f()
            }),
            Handling::Decided
        );
        assert_eq!(
            handling(&Facts {
                label: crate::inbound::LABEL_QUIET.into(),
                ..f()
            }),
            Handling::Recorded
        );
        assert_eq!(
            handling(&Facts {
                label: crate::inbound::LABEL_OWN.into(),
                ..f()
            }),
            Handling::None
        );
    }

    #[test]
    fn a_finished_skip_wins_over_stale_processing_markers() {
        for finished in [
            Facts {
                outcome: Some("recorded".into()),
                label: format!("{}没有明确的请求", crate::conversations::NO_REPLY),
                ..f()
            },
            Facts {
                outcome: Some("ignored".into()),
                ..f()
            },
            Facts {
                reaction: Some("cleared".into()),
                ..f()
            },
            Facts {
                answer: Some(crate::outbound::DISCARDED.into()),
                ..f()
            },
        ] {
            let x = Facts {
                reaction: finished.reaction.or(Some("ack".into())),
                turn: true,
                turn_open: true,
                ..finished
            };
            assert_eq!(handling(&x), Handling::Skipped, "{x:?}");
        }
    }

    #[test]
    fn an_active_send_or_open_decision_keeps_its_priority() {
        for answer in ["pending", "unknown"] {
            let x = Facts {
                answer: Some(answer.into()),
                reaction: Some("cleared".into()),
                ..f()
            };
            let expected = if answer == "unknown" {
                Handling::Unknown
            } else {
                Handling::Working
            };
            assert_eq!(handling(&x), expected, "{x:?}");
        }
        let x = Facts {
            decision_open: true,
            answer: Some("draft".into()),
            reaction: Some("cleared".into()),
            turn: true,
            turn_open: true,
            ..f()
        };
        assert_eq!(handling(&x), Handling::Drafted);
        assert_eq!(
            handling(&Facts {
                decision_open: true,
                reaction: Some("cleared".into()),
                ..f()
            }),
            Handling::Waiting
        );
    }

    #[test]
    fn a_finished_skip_is_not_a_local_or_channel_reply() {
        let facts = Facts {
            outcome: Some("recorded".into()),
            label: format!("{NO_REPLY}nothing to add"),
            reaction: Some("ack".into()),
            turn: true,
            turn_open: true,
            turn_answered_in_main: true,
            ..f()
        };
        assert_eq!(handling(&facts), Handling::Skipped);
    }

    #[test]
    fn new_counts_from_the_marker_but_never_beyond_the_horizon() {
        let now = 10 * UNREAD_HORIZON_MS;
        assert_eq!(new_since(None, now), now - UNREAD_HORIZON_MS);
        assert_eq!(new_since(Some(0), now), now - UNREAD_HORIZON_MS);
        assert_eq!(new_since(Some(now - 5), now), now - 5);
    }
}
