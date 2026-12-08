//! Whether you are there yourself: on your own account (`Mode::Own`) a reply drafted in your name is
//! wrong once you answered yourself, however well it is written. One function decides it,
//! [`engaged`] (over the store: [`owner_engaged`]; with the turn a message was merged into,
//! [`stop`]), and every step that would say something as you asks it again, because drafting takes
//! minutes and you may answer meanwhile:
//!
//! 1. before drafting ([`crate::respond`]: no composer runs, no card opens);
//! 2. after the composer answered, before its draft or question opens ([`crate::replies`]);
//! 3. before it is sent, unless you approved it yourself ([`crate::outbound`]'s send).
//!
//! The send check also holds what the space's `participation_mode` no longer allows (a draft made
//! before you changed it). And when your own message comes in, every draft and card about an
//! older message in that space that you are now there for closes as superseded ([`supersede`],
//! “你已亲自回复”).
//!
//! You are engaged for a message when you said something after it (`Replied`) — in a private chat
//! anything; in a group only what is linked to it ([`about`]): a reply to it or to its sender's
//! message in its reply chain or its turn, a sibling reply to the same parent message, a
//! same-thread reply that does not target a message outside the thread, @-mentioning its sender,
//! its sender going on right after you (nobody in between), or a direct unblocked reply within
//! [`OWNER_LIVE_MS`] right after a message that @-mentioned you. Merely speaking in a busy group
//! to someone else or after a third party interrupts is not an answer to earlier unrelated
//! messages (the owner's decision from the drafts they dismissed). Or you are engaged when you
//! said something shortly before it ([`OWNER_LIVE_MS`]) and it goes on with that conversation
//! (`Live`): in a private chat always; in a group when it answers or @-mentions you, is in the reply
//! chain of one of your messages, or nobody spoke between you and it. Spaces are judged by time, the
//! thread only adds a reply-chain signal: most messages are alone in their thread, and a private chat
//! gives every message its own. Only your own words count: what another assistant posted on your
//! account by itself ([`crate::arbiter::looks_automated`]) does not, nor what Steve sent as you.
//!
//! Times: a message's time is the provider's (when it was said); relations between messages compare
//! those. The moment a gate judges is the later of the Hub's clock and the newest time stored for
//! the space ([`owner_engaged`]): a message Steve has stored has happened, even when the provider's
//! clock runs ahead of the Hub's, and your own message that reached the Hub late (a rate-limited
//! gateway) counts as soon as it is stored. The send checks again, so one that missed an earlier
//! gate is still seen.
//!
//! Consecutive messages of one sender are one turn ([`burst`]) only while nobody else (you included)
//! speaks between them, each follows the one before within [`BURST_GAP_MS`], and none of them has a
//! reply in your name approved or sent already (that one was answered: it ends the turn and stays
//! out). The composer answers the turn together; the earlier messages are marked as taken by it
//! (`chan_messages.turn_of`), so their own drafts and cards close and are never opened or sent,
//! whichever composer finishes first.
//!
//! The window lengths were swept with the offline reply eval (`examples/reply_eval.rs sweep`) on the
//! operator's cases; see the constants. They are provisional: one day of cases.

use std::collections::{HashMap, HashSet};

use serde::Serialize;
use serde_json::json;
use steve_store::decision_repo::DecisionChange;
use steve_store::{ProposalStatus, Read, StoreError, W, channel_message_repo::presence as repo};
use steve_types::{
    DecisionStatus, ITEM_PROPOSAL_SUBJECT_TYPE, ItemIntakePath, ItemProposalSettledChoice,
};

use crate::ChannelResult;
use crate::respond::SUBJECT_MESSAGE;
use crate::spaces::ParticipationMode;

/// You said something in the space this long before the message, and it goes on with that
/// conversation: you are there. In a group, its sender answering you within this after you spoke is
/// still that conversation ([`about`]). In the eval sweep (`examples/reply_eval.rs sweep`, 44 cases of one day) every window
/// from 100 s to 9 min gave the same decisions; shorter ones missed you chatting a minute and a half
/// earlier, 10 min and more also silenced a message that needed you nine minutes after you last
/// spoke. 3 min sits inside, away from both ends. Revisit with more cases.
pub const OWNER_LIVE_MS: i64 = 180_000;
/// Two messages of one sender are one turn when the second follows within this (and nobody spoke
/// between). In the same sweep every gap from 10 s to 90 s gave the same decisions; from 100 s two
/// separate questions a minute and a half apart were answered as one, from 7.5 min an unrelated later
/// message took over one that needed you. 1 min sits inside.
pub const BURST_GAP_MS: i64 = 60_000;
/// Maximum total time span of a single burst from its first message to its last (3 min), so a slow
/// trickle of messages separated by < [`BURST_GAP_MS`] cannot coalesce indefinitely (#268).
pub const BURST_MAX_SPAN_MS: i64 = 180_000;
/// At most this many messages make one turn (the newest).
pub const BURST_MAX: usize = 10;
/// Live debounce settle window for rapid multi-message bursts from the same sender in a space
/// before invoking the composer (#268).
pub const BURST_SETTLE_MS: u64 = 2_500;
/// Maximum number of topic-split replies produced for a single multi-topic burst (#268).
pub const MAX_TOPIC_SPLITS: usize = 3;
/// Lines read around a message to decide (a busy group's minutes).
const AROUND_MAX: usize = 400;

/// `result.superseded` of a card closed because you answered yourself.
pub const BY_YOU: &str = "你已亲自回复";
/// `result.superseded` of a card closed because you reacted with an emoji (#277).
pub const BY_REACTED: &str = "你已用表情回应";
/// `result.superseded` of a card closed because the sender went on and the turn was answered as one.
pub const BY_LATER: &str = "对方接着发了消息，已合在一起处理";
/// `result.superseded` of a card closed because the space is set not to reply for you any more.
pub const BY_SETTING: &str = "这里已设为不替你回复";
/// What a message you were there for says on its event.
pub const LABEL_REPLIED: &str = "你已亲自回复，不替你起草";
pub const LABEL_REACTED: &str = "你已用表情回应，不替你起草";
pub const LABEL_LIVE: &str = "你正在这里聊，不替你起草";
/// The reason codes (logs, the eval, audit).
pub const REASON_REPLIED: &str = "owner_replied";
pub const REASON_REACTED: &str = "owner_reacted";
pub const REASON_LIVE: &str = "owner_live";
pub const REASON_MERGED: &str = "merged";
pub const REASON_SETTING: &str = "participation_mode";

/// One message of a space, as the presence rules see it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Said {
    pub id: String,
    /// When it was written (ms).
    pub at: i64,
    /// You wrote it yourself: from your account or contact, and not an automatic reply another
    /// assistant posted there ([`crate::arbiter::looks_automated`]).
    pub owner: bool,
    /// Who wrote it: equal for one sender.
    pub sender: String,
    /// The account that wrote it (what an @-mention names).
    pub sender_account: Option<String>,
    pub thread_key: Option<String>,
    /// Its provider id, and the provider id of the message it answers.
    pub external_id: Option<String>,
    pub reply_to: Option<String>,
    /// It @-mentions you.
    pub mentions_owner: bool,
    /// The accounts it @-mentions.
    pub mentions: Vec<String>,
    /// A reply to it in your name is approved or out already: it was answered.
    pub answered: bool,
}

/// You are there for a message.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Engaged {
    /// You said something about it after it: your latest such message.
    Replied { message_id: String, at: i64 },
    /// You reacted with an emoji to it (or, in a DM, to the end of its unanswered burst): never a
    /// live signal for later messages (#277).
    Reacted {
        message_id: String,
        at: i64,
        emoji: String,
    },
    /// You said something shortly before it and it goes on with that: your latest such message.
    Live { message_id: String, at: i64 },
}

impl Engaged {
    pub fn reason(&self) -> &'static str {
        match self {
            Self::Replied { .. } => REASON_REPLIED,
            Self::Reacted { .. } => REASON_REACTED,
            Self::Live { .. } => REASON_LIVE,
        }
    }

    pub fn label(&self) -> &'static str {
        match self {
            Self::Replied { .. } => LABEL_REPLIED,
            Self::Reacted { .. } => LABEL_REACTED,
            Self::Live { .. } => LABEL_LIVE,
        }
    }

    /// When you last spoke or reacted.
    pub fn at(&self) -> i64 {
        match self {
            Self::Replied { at, .. } | Self::Reacted { at, .. } | Self::Live { at, .. } => *at,
        }
    }
}

/// Why nothing is said in your name about a message any more (the gates).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Stop {
    /// You are there yourself.
    You { engaged: Engaged },
    /// The sender went on: the message is answered with their later one, `into`.
    Merged { into: String },
    /// The space no longer lets Steve reply for you (gates 3 and 4).
    Setting {
        participation_mode: ParticipationMode,
    },
}

impl Stop {
    pub fn reason(&self) -> &'static str {
        match self {
            Self::You { engaged } => engaged.reason(),
            Self::Merged { .. } => REASON_MERGED,
            Self::Setting { .. } => REASON_SETTING,
        }
    }

    /// What the message's event says.
    pub fn label(&self) -> &'static str {
        match self {
            Self::You { engaged } => engaged.label(),
            Self::Merged { .. } => BY_LATER,
            Self::Setting { .. } => BY_SETTING,
        }
    }

    /// `result.superseded` of the card it closes.
    pub fn why(&self) -> &'static str {
        match self {
            Self::You {
                engaged: Engaged::Reacted { .. },
            } => BY_REACTED,
            Self::You { .. } => BY_YOU,
            Self::Merged { .. } => BY_LATER,
            Self::Setting { .. } => BY_SETTING,
        }
    }
}

/// The provider ids of `target` and of its sender's messages linked to it: in its reply chain (the
/// same thread, the message it answers, one answering it) or in its turn (the sender's messages
/// right before and after it, nobody in between, each within [`BURST_GAP_MS`] of the next).
fn chain(target: &Said, around: &[&Said]) -> Vec<String> {
    let mut all: Vec<&Said> = around
        .iter()
        .copied()
        .filter(|s| s.id != target.id)
        .collect();
    all.push(target);
    all.sort_by_key(|s| s.at);
    let at = all.iter().position(|s| s.id == target.id).unwrap_or(0);
    let mut turn = vec![target];
    for w in all[..at].iter().rev() {
        let last = turn.last().map_or(target.at, |s| s.at);
        if w.sender != target.sender || last - w.at > BURST_GAP_MS {
            break;
        }
        turn.push(w);
    }
    let mut next = target.at;
    for w in &all[at + 1..] {
        if w.sender != target.sender || w.at - next > BURST_GAP_MS {
            break;
        }
        turn.push(w);
        next = w.at;
    }
    let linked = |s: &Said| {
        s.sender == target.sender
            && ((target.thread_key.is_some() && s.thread_key == target.thread_key)
                || (s.external_id.is_some() && s.external_id == target.reply_to)
                || (target.external_id.is_some() && s.reply_to == target.external_id))
    };
    turn.into_iter()
        .chain(around.iter().copied().filter(|s| linked(s)))
        .filter_map(|s| s.external_id.clone())
        .collect()
}

/// Is what you said in `o`, after `target`, an answer to it? In a group only by how it is linked,
/// never by unrelated chatter alone: `o` replies to it or to its sender's message in its reply
/// chain or turn ([`chain`]), replies to the same parent message as `target`, is in its thread
/// without replying outside the thread, @-mentions its sender, its sender goes on right after `o`
/// (the next message in the space is theirs, within `live_ms`), or `target` @-mentioned you and
/// `o` follows directly within `live_ms` without quoting/`@`-ing someone else and with no third
/// party speaking in between.
fn about(target: &Said, o: &Said, around: &[&Said], live_ms: i64) -> bool {
    let chain = chain(target, around);
    let replies = o.reply_to.as_ref().is_some_and(|r| chain.contains(r));
    let sibling_reply = target
        .reply_to
        .as_deref()
        .filter(|r| !r.is_empty())
        .is_some_and(|r| o.reply_to.as_deref() == Some(r));
    let same_thread = target
        .thread_key
        .as_deref()
        .filter(|tk| !tk.is_empty())
        .is_some_and(|tk| o.thread_key.as_deref() == Some(tk));
    let replies_outside_thread = o.reply_to.as_deref().is_some_and(|r| {
        around.iter().any(|s| {
            s.external_id.as_deref() == Some(r)
                && s.thread_key != target.thread_key
                && !chain.iter().any(|c| c == r)
        })
    });
    let in_thread = same_thread && !replies_outside_thread;
    let mentions = target
        .sender_account
        .as_ref()
        .is_some_and(|a| o.mentions.contains(a));
    let answered_back = around
        .iter()
        .filter(|s| s.id != o.id && s.at > o.at)
        .min_by_key(|s| s.at)
        .is_some_and(|n| n.sender == target.sender && n.at - o.at <= live_ms);
    let direct_unblocked_mention_reply = target.mentions_owner
        && o.at > target.at
        && o.at - target.at <= live_ms
        && o.reply_to.as_deref().is_none_or(str::is_empty)
        && (o.mentions.is_empty() || mentions)
        && !around.iter().any(|s| {
            s.id != target.id
                && s.id != o.id
                && !s.owner
                && (target.sender.is_empty() || s.sender != target.sender)
                && s.at > target.at
                && s.at < o.at
        });
    replies
        || sibling_reply
        || in_thread
        || mentions
        || answered_back
        || direct_unblocked_mention_reply
}

/// Are you there for `target` at `now`? `around`: the space's other messages from `live_ms` before
/// it up to `now` (any order; the target itself is ignored). `dm`: a private chat.
pub fn engaged(
    dm: bool,
    target: &Said,
    around: &[Said],
    now: i64,
    live_ms: i64,
) -> Option<Engaged> {
    let others: Vec<&Said> = around.iter().filter(|s| s.id != target.id).collect();
    // after it: in a private chat whatever you said (you saw it); in a group what is about it
    if let Some(r) = others
        .iter()
        .filter(|s| s.owner && s.at > target.at && s.at <= now)
        .filter(|s| dm || about(target, s, &others, live_ms))
        .max_by_key(|s| s.at)
    {
        return Some(Engaged::Replied {
            message_id: r.id.clone(),
            at: r.at,
        });
    }
    let before: Vec<&Said> = others
        .iter()
        .copied()
        .filter(|s| s.at <= target.at)
        .collect();
    let yours: Vec<&Said> = before
        .iter()
        .copied()
        .filter(|s| s.owner && target.at - s.at <= live_ms)
        .collect();
    let last = yours.iter().max_by_key(|s| s.at)?;
    let goes_on = dm
        || target.mentions_owner
        || yours.iter().any(|s| {
            let answers = target.reply_to.is_some() && target.reply_to == s.external_id;
            let thread = target.thread_key.is_some() && target.thread_key == s.thread_key;
            answers || thread
        })
        // nobody spoke between you and it
        || before
            .iter()
            .max_by_key(|s| s.at)
            .is_some_and(|s| s.owner);
    goes_on.then(|| Engaged::Live {
        message_id: last.id.clone(),
        at: last.at,
    })
}

/// The ids of the turn `target` ends, oldest first: it and the messages right before it from the same
/// sender, while nobody else spoke between, each follows the last within `gap_ms`, total span is
/// within [`BURST_MAX_SPAN_MS`], explicit reply targets or multi-message threads do not diverge,
/// and none was answered in your name already (at most [`BURST_MAX`]). `before`: the space's
/// messages before it, any order.
pub fn burst(target: &Said, before: &[Said], gap_ms: i64) -> Vec<String> {
    let mut earlier: Vec<&Said> = before
        .iter()
        .filter(|s| s.id != target.id && s.at <= target.at)
        .collect();
    earlier.sort_by_key(|s| std::cmp::Reverse(s.at));
    // A provider thread key splits bursts only when it actually groups multiple messages (not
    // per-message synthetic thread keys that platforms assign to unthreaded chat lines).
    let is_real_thread = |key: Option<&str>| -> bool {
        let Some(k) = key.filter(|k| !k.is_empty()) else {
            return false;
        };
        let mut count = usize::from(target.thread_key.as_deref() == Some(k));
        for s in before {
            if s.id != target.id && s.thread_key.as_deref() == Some(k) {
                count += 1;
                if count >= 2 {
                    return true;
                }
            }
        }
        false
    };
    let target_in_real_thread = is_real_thread(target.thread_key.as_deref());
    let mut out = vec![target.id.clone()];
    let mut next = target.at;
    for s in earlier {
        let distinct_reply = target.reply_to.is_some()
            && s.reply_to.is_some()
            && target.reply_to != s.reply_to
            && target.reply_to != s.external_id;
        let distinct_thread = target.thread_key != s.thread_key
            && (target_in_real_thread || is_real_thread(s.thread_key.as_deref()));
        if out.len() >= BURST_MAX
            || s.owner
            || s.answered
            || s.sender != target.sender
            || next - s.at > gap_ms
            || target.at - s.at > BURST_MAX_SPAN_MS
            || distinct_reply
            || distinct_thread
        {
            break;
        }
        out.push(s.id.clone());
        next = s.at;
    }
    out.reverse();
    out
}

// ---------------------------------------------------------------- over the store

fn said_of(row: repo::Line, my: &[String]) -> Said {
    Said {
        id: row.id,
        at: row.at,
        owner: row.owner && !crate::arbiter::looks_automated(&row.text),
        sender: row.sender,
        sender_account: row.sender_account,
        thread_key: row.thread,
        external_id: row.external,
        reply_to: row.reply_to,
        mentions_owner: row.mentions.iter().any(|account| my.contains(account)),
        mentions: row.mentions,
        answered: row.answered,
    }
}

/// An inbound message, its space and whether it is a private chat.
pub fn said(r: &mut impl Read, ws: &str, id: &str) -> ChannelResult<Option<(Said, String, bool)>> {
    let Some((space, kind)) = repo::inbound_location(r, ws, id)? else {
        return Ok(None);
    };
    let my = repo::accounts(r, ws, &space)?;
    Ok(repo::line_for(r, ws, &space, id)?.map(|row| (said_of(row, &my), space, kind == "dm")))
}

/// The space's inbound messages written from `from` to `to` (ms), oldest first.
fn lines(
    r: &mut impl Read,
    ws: &str,
    space: &str,
    from: i64,
    to: i64,
    my: &[String],
) -> ChannelResult<Vec<Said>> {
    Ok(repo::lines(r, ws, space, from, to, AROUND_MAX as i64)?
        .into_iter()
        .map(|line| said_of(line, my))
        .collect())
}

/// Whether you wrote anything yourself in the space within this interval.
pub fn you_spoke(
    r: &mut impl Read,
    ws: &str,
    space: &str,
    from: i64,
    to: i64,
) -> ChannelResult<bool> {
    Ok(repo::own_words(r, ws, space, from, to)?
        .iter()
        .any(|text| !crate::arbiter::looks_automated(text)))
}

/// [`engaged`] for stored inbound message `target` at `now`, with [`OWNER_LIVE_MS`]. `None` also for
/// a message that is yours or not found.
pub fn owner_engaged(
    c: &mut impl Read,
    ws: &str,
    target: &str,
    now: i64,
) -> ChannelResult<Option<Engaged>> {
    let Some((t, space, dm)) = said(c, ws, target)? else {
        return Ok(None);
    };
    if t.owner {
        return Ok(None);
    }
    let my = repo::accounts(c, ws, &space)?;
    // everything stored has happened: the moment judged is the later of the Hub's clock and the
    // newest time stored (a provider clock ahead of the Hub's does not hide your message)
    let around = lines(c, ws, &space, t.at - OWNER_LIVE_MS, i64::MAX, &my)?;
    let now = around.iter().map(|s| s.at).fold(now.max(t.at), i64::max);
    if let Some(e) = engaged(dm, &t, &around, now, OWNER_LIVE_MS) {
        return Ok(Some(e));
    }
    crate::incoming_reactions::owner_reacted(c, ws, target)
}

/// [`owner_engaged`] over the whole chat of inbound message `target`: the spaces every connection of
/// `ws` keeps for it (your own account's and a bot's see one chat as two spaces, each message stored
/// once, in whichever came first). What a starred contact's notification asks
/// ([`crate::starred`]): you may have answered through the other copy.
pub fn owner_engaged_chat(
    c: &mut impl Read,
    ws: &str,
    target: &str,
    now: i64,
) -> ChannelResult<Option<Engaged>> {
    let Some((mut t, space, dm)) = said(c, ws, target)? else {
        return Ok(None);
    };
    if t.owner {
        return Ok(None);
    }
    let others = steve_store::channel_spaces::rows::aliases(c, ws, &space)?;
    let (mut around, mut mine) = (Vec::new(), Vec::new());
    for sp in std::iter::once(space).chain(others) {
        let my = repo::accounts(c, ws, &sp)?;
        around.extend(lines(c, ws, &sp, t.at - OWNER_LIVE_MS, now.max(t.at), &my)?);
        mine.extend(my);
    }
    t.mentions_owner |= t.mentions.iter().any(|a| mine.contains(a));
    if let Some(e) = engaged(dm, &t, &around, now, OWNER_LIVE_MS) {
        return Ok(Some(e));
    }
    crate::incoming_reactions::owner_reacted_chat(c, ws, target)
}

/// The later message whose turn took inbound message `id` ([`take_turn`]), if one did.
pub fn merged_into(c: &mut impl Read, id: &str) -> ChannelResult<Option<String>> {
    Ok(repo::turn_of(c, id)?)
}

/// Gates 1 to 4 for stored inbound message `target` at `now`: taken by a later message's turn, or
/// you are there ([`owner_engaged`]).
pub fn stop(c: &mut impl Read, ws: &str, target: &str, now: i64) -> ChannelResult<Option<Stop>> {
    if let Some(into) = merged_into(c, target)? {
        return Ok(Some(Stop::Merged { into }));
    }
    Ok(owner_engaged(c, ws, target, now)?.map(|engaged| Stop::You { engaged }))
}

/// The ids of the turn stored inbound message `target` ends ([`burst`]), oldest first, without marking
/// anything: what the gates before drafting read ([`crate::decide::gate`]). Empty when it is not an
/// inbound message of `ws`.
pub fn turn(c: &mut impl Read, ws: &str, target: &str) -> ChannelResult<Vec<String>> {
    let Some((t, space, _)) = said(c, ws, target)? else {
        return Ok(Vec::new());
    };
    let my = repo::accounts(c, ws, &space)?;
    let from = t.at - BURST_GAP_MS * BURST_MAX as i64;
    let before = lines(c, ws, &space, from, t.at, &my)?;
    Ok(burst(&t, &before, BURST_GAP_MS))
}

/// The turn stored inbound message `target` ends ([`burst`]): the ids and what each says (with the
/// note on what Steve cannot read of its attachments), oldest first. The earlier messages are marked
/// as taken by it (`turn_of`) in the same transaction, so from now on no reply of their own is
/// opened or sent ([`stop`]); Releasing the turn undoes it.
pub fn take_turn(tx: &mut W<'_>, ws: &str, target: &str) -> ChannelResult<Vec<(String, String)>> {
    let Some((t, space, _)) = said(tx, ws, target)? else {
        return Ok(Vec::new());
    };
    let my = repo::accounts(tx, ws, &space)?;
    let from = t.at - BURST_GAP_MS * BURST_MAX as i64;
    let before = lines(tx, ws, &space, from, t.at, &my)?;
    let ids = burst(&t, &before, BURST_GAP_MS);
    let messages = steve_store::channel_message_repo::turns::claim(tx, target, ids)?;
    Ok(messages
        .into_iter()
        .map(|message| {
            (
                message.id,
                crate::media::with_unread_note(&message.text, &message.attachments),
            )
        })
        .collect())
}

/// What [`supersede`] closes.
pub enum Answering<'a> {
    /// The answers to messages written before `before` that you are there for at `now`
    /// ([`owner_engaged`]): after your own message.
    YouThere { before: i64, now: i64 },
    /// The answers to these messages (a turn answered as one).
    Messages(&'a [String]),
    /// The answers and open `item_proposal` cards covered by a qualifying owner reaction on these
    /// messages at `now`.
    ReactedMessages { ids: &'a [String], now: i64 },
    /// Every answer in the space (it no longer lets Steve reply for you).
    All,
}

/// Which code path initiated a supersession pass (`steve_channel_supersession_*` `caller` label).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SupersedeCaller {
    OwnerMessage,
    PeerFollowUp,
    Reaction,
    LaterTurn,
    Setting,
}

impl SupersedeCaller {
    pub const fn code(self) -> &'static str {
        match self {
            Self::OwnerMessage => "owner_message",
            Self::PeerFollowUp => "peer_follow_up",
            Self::Reaction => "reaction",
            Self::LaterTurn => "later_turn",
            Self::Setting => "setting",
        }
    }
}

/// Outcome of a supersession pass (`steve_channel_supersession_*` `outcome` label).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SupersedeOutcome {
    SkippedHistory,
    Empty,
    Applied,
    Error,
}

impl SupersedeOutcome {
    pub const fn code(self) -> &'static str {
        match self {
            Self::SkippedHistory => "skipped_history",
            Self::Empty => "empty",
            Self::Applied => "applied",
            Self::Error => "error",
        }
    }
}

pub(crate) fn record_supersession_metric(
    caller: SupersedeCaller,
    outcome: SupersedeOutcome,
    elapsed: std::time::Duration,
) {
    metrics::histogram!(
        "steve_channel_supersession_seconds",
        "caller" => caller.code(),
        "outcome" => outcome.code(),
    )
    .record(elapsed.as_secs_f64());
    metrics::counter!(
        "steve_channel_supersession_total",
        "caller" => caller.code(),
        "outcome" => outcome.code(),
    )
    .increment(1);
}

struct WriteLockTimer {
    caller: SupersedeCaller,
    started: std::time::Instant,
}

impl Drop for WriteLockTimer {
    fn drop(&mut self) {
        metrics::histogram!(
            "steve_channel_supersession_write_lock_seconds",
            "caller" => self.caller.code(),
        )
        .record(self.started.elapsed().as_secs_f64());
    }
}

/// Open `item_proposal` decision card in a channel space selected by [`plan_supersede`] to close.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingProposal {
    pub proposal_id: String,
    pub decision_id: String,
    pub path: ItemIntakePath,
    pub first_at: i64,
    pub last_at: i64,
    pub total_count: i64,
    pub reason: &'static str,
    pub source_messages: Vec<String>,
}

/// Pending drafts, hand-off cards, and `item_proposal` cards selected by [`plan_supersede`] to close.
#[derive(Default)]
pub struct SupersessionPlan {
    pub drafts: Vec<repo::PendingAnswer>,
    pub asks: Vec<repo::PendingHandoff>,
    pub proposals: Vec<PendingProposal>,
}

impl SupersessionPlan {
    pub fn is_empty(&self) -> bool {
        self.drafts.is_empty() && self.asks.is_empty() && self.proposals.is_empty()
    }
}

fn proposal_source_messages(links: &[steve_store::PendingLinkSpec]) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for link in links {
        if link.predicate == "from" && link.object_kind == "chan_message" {
            let id = link.object_id.trim();
            if !id.is_empty() && seen.insert(id.to_owned()) {
                out.push(id.to_owned());
            }
        }
    }
    out
}

fn cached_owner_engaged<'a>(
    r: &mut impl Read,
    ws: &str,
    src: &str,
    now: i64,
    cache: &'a mut HashMap<String, Option<Engaged>>,
) -> ChannelResult<&'a Option<Engaged>> {
    if !cache.contains_key(src) {
        let e = owner_engaged(r, ws, src, now)?;
        cache.insert(src.to_owned(), e);
    }
    Ok(cache.get(src).expect("inserted above"))
}

fn direct_handled_reason(
    r: &mut impl Read,
    ws: &str,
    src: &str,
    now: i64,
    cache: &mut HashMap<String, Option<Engaged>>,
) -> ChannelResult<Option<&'static str>> {
    let engaged = cached_owner_engaged(r, ws, src, now, cache)?.clone();
    match engaged {
        Some(Engaged::Replied { .. }) => Ok(Some(REASON_REPLIED)),
        Some(Engaged::Reacted { .. }) => Ok(Some(REASON_REACTED)),
        // `Engaged::Live` reflects owner speech *before* `src` and must not supersede proposals on
        // its own, but still re-check reactions in case `engaged` short-circuited on `Live`.
        Some(Engaged::Live { .. }) => Ok(crate::incoming_reactions::owner_reacted(r, ws, src)?
            .is_some()
            .then_some(REASON_REACTED)),
        None => Ok(None),
    }
}

fn owner_handled_proposal_source_with_cache(
    r: &mut impl Read,
    ws: &str,
    src: &str,
    now: i64,
    cache: &mut HashMap<String, Option<Engaged>>,
) -> ChannelResult<Option<&'static str>> {
    if let Some(reason) = direct_handled_reason(r, ws, src, now, cache)? {
        return Ok(Some(reason));
    }
    if let Some(into) = merged_into(r, src)? {
        return direct_handled_reason(r, ws, &into, now, cache);
    }
    Ok(None)
}

/// Returns `Some("owner_replied" | "owner_reacted")` when the owner explicitly replied to or
/// manually reacted to inbound channel message `src` (or the merged turn holding it). Never
/// treats pre-message [`Engaged::Live`] presence alone as handling an `item_proposal`.
pub(crate) fn owner_handled_proposal_source(
    r: &mut impl Read,
    ws: &str,
    src: &str,
    now: i64,
) -> ChannelResult<Option<&'static str>> {
    let mut cache = HashMap::new();
    owner_handled_proposal_source_with_cache(r, ws, src, now, &mut cache)
}

/// Read-only check for whether `space` has any pending draft/failed reply, open `ask` hand-off
/// card, or open `item_proposal` card for an inbound message written before `before`. Uses indexed
/// read queries without loading message history or acquiring the writer lock.
pub(crate) fn has_pending_supersession(
    r: &mut impl Read,
    ws: &str,
    space: &str,
    before: i64,
) -> ChannelResult<bool> {
    let (drafts, asks) = repo::supersession(
        r,
        ws,
        space,
        repo::Supersede::Before(before),
        SUBJECT_MESSAGE,
    )?;
    if !drafts.is_empty() || !asks.is_empty() {
        return Ok(true);
    }
    let scope_key = format!("space:{space}");
    let proposals = steve_store::item_proposal_repo::find_open_for_scope(r, ws, &scope_key)?;
    Ok(proposals.iter().any(|p| p.item_id.is_none()))
}

/// Read-only phase of supersession: finds pending drafts, open hand-off cards, and open
/// `item_proposal` cards in `space` covered by `what` without acquiring the SQLite writer lock.
pub fn plan_supersede(
    r: &mut impl Read,
    ws: &str,
    space: &str,
    what: Answering<'_>,
) -> ChannelResult<SupersessionPlan> {
    let filter = match &what {
        Answering::YouThere { before, .. } => repo::Supersede::Before(*before),
        Answering::Messages(ids) | Answering::ReactedMessages { ids, .. } => {
            repo::Supersede::Messages(ids)
        }
        Answering::All => repo::Supersede::All,
    };
    let (drafts, asks) = repo::supersession(r, ws, space, filter, SUBJECT_MESSAGE)?;
    let open_proposals = match &what {
        Answering::YouThere { .. } | Answering::ReactedMessages { .. } => {
            steve_store::item_proposal_repo::find_open_for_scope(r, ws, &format!("space:{space}"))?
        }
        Answering::Messages(_) | Answering::All => Vec::new(),
    };
    if drafts.is_empty() && asks.is_empty() && open_proposals.is_empty() {
        return Ok(SupersessionPlan::default());
    }
    let mut engagement: HashMap<String, Option<Engaged>> = HashMap::new();
    let mut closes = |r: &mut _, src: &str| -> ChannelResult<bool> {
        let Answering::YouThere { now, .. } = &what else {
            return Ok(true);
        };
        Ok(cached_owner_engaged(r, ws, src, *now, &mut engagement)?.is_some())
    };
    let mut planned_drafts = Vec::new();
    for row in drafts {
        if closes(r, &row.source)? {
            planned_drafts.push(row);
        }
    }
    let mut planned_asks = Vec::new();
    for row in asks {
        if closes(r, &row.source)? {
            planned_asks.push(row);
        }
    }
    let mut planned_proposals = Vec::new();
    for row in open_proposals {
        if row.status != ProposalStatus::Open
            || row.item_id.is_some()
            || row.candidate.chat_origin.is_some()
        {
            continue;
        }
        let source_messages = proposal_source_messages(&row.candidate.links);
        if source_messages.is_empty() {
            continue;
        }
        let mut src_ats = Vec::with_capacity(source_messages.len());
        let mut valid_sources = true;
        for src in &source_messages {
            let Some((s, msg_space, _)) = said(r, ws, src)? else {
                valid_sources = false;
                break;
            };
            if msg_space != space || s.owner {
                valid_sources = false;
                break;
            }
            src_ats.push((src.clone(), s.at));
        }
        if !valid_sources {
            continue;
        }
        let Some(decision) = steve_store::DecisionRows(r).get(&row.decision_id)? else {
            continue;
        };
        if decision.workspace_id != ws
            || decision.status != DecisionStatus::Open
            || decision.subject_type != ITEM_PROPOSAL_SUBJECT_TYPE
            || decision.item_id.is_some()
        {
            continue;
        }
        let reason = match &what {
            Answering::YouThere { before, now } => {
                if !src_ats.iter().any(|(_, at)| *at < *before) {
                    continue;
                }
                let mut any_replied = false;
                let mut all_covered = true;
                for (src, _) in &src_ats {
                    match owner_handled_proposal_source_with_cache(
                        r,
                        ws,
                        src,
                        *now,
                        &mut engagement,
                    )? {
                        Some(REASON_REPLIED) => any_replied = true,
                        Some(_) => {}
                        None => {
                            all_covered = false;
                            break;
                        }
                    }
                }
                if !all_covered {
                    continue;
                }
                if any_replied {
                    REASON_REPLIED
                } else {
                    REASON_REACTED
                }
            }
            Answering::ReactedMessages { ids, now } => {
                let mut touched_by_reaction = false;
                let mut all_covered = true;
                for (src, _) in &src_ats {
                    let in_reacted_ids = ids.iter().any(|id| id == src)
                        || merged_into(r, src)?
                            .is_some_and(|into| ids.iter().any(|id| id == &into));
                    if in_reacted_ids {
                        touched_by_reaction = true;
                        continue;
                    }
                    if owner_handled_proposal_source_with_cache(r, ws, src, *now, &mut engagement)?
                        .is_none()
                    {
                        all_covered = false;
                        break;
                    }
                }
                if !touched_by_reaction || !all_covered {
                    continue;
                }
                REASON_REACTED
            }
            Answering::Messages(_) | Answering::All => continue,
        };
        planned_proposals.push(PendingProposal {
            proposal_id: row.id,
            decision_id: row.decision_id,
            path: row.path,
            first_at: row.first_at,
            last_at: row.last_at,
            total_count: row.total_count,
            reason,
            source_messages,
        });
    }
    Ok(SupersessionPlan {
        drafts: planned_drafts,
        asks: planned_asks,
        proposals: planned_proposals,
    })
}

/// Counts of drafts discarded, hand-off/approval/proposal decisions closed by [`apply_supersede`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AppliedSupersession {
    pub discarded: usize,
    pub closed: usize,
    pub proposals_closed: usize,
}

impl AppliedSupersession {
    pub fn any(self) -> bool {
        self.discarded > 0 || self.closed > 0 || self.proposals_closed > 0
    }
}

/// Write phase of supersession: discards planned drafts and closes planned hand-off and
/// `item_proposal` cards inside an active write transaction. Every target is re-checked atomically
/// (`delivery::transition`, `item_proposals` state/fold identity, and [`DecisionRows::apply`]) so
/// concurrent state changes between [`plan_supersede`] and this write stay safe.
pub fn apply_supersede(
    tx: &mut W<'_>,
    ws: &str,
    space: &str,
    plan: &SupersessionPlan,
    why: &str,
    by: &str,
) -> ChannelResult<AppliedSupersession> {
    if plan.is_empty() {
        return Ok(AppliedSupersession::default());
    }
    let mut applied = AppliedSupersession::default();
    for row in &plan.drafts {
        let id = &row.message;
        use steve_store::channel_message_repo::delivery::{self, SentAt};
        // Accept both pending outbound states so a draft that moved `draft -> failed` between
        // `plan_supersede` and this write transaction is still discarded.
        if !delivery::transition(tx, id, &["draft", "failed"], "discarded", SentAt::Keep)? {
            continue;
        }
        applied.discarded += 1;
        // A draft settled before its disclosure check completed.
        crate::basis::checking_stopped(tx, id, crate::outbound::R_DEALT_FIRST)?;
        if let Some(d) = steve_store::decision_repo::open_for(tx, ws, SUBJECT_MESSAGE, id)? {
            applied.closed += settle(tx, &d.id, why)? as usize;
        }
        steve_store::audit_repo::record(
            tx,
            ws,
            "steve",
            "chan_message.superseded",
            id,
            &json!({"why": why, "by": by}),
        )?;
        steve_store::channel_message_repo::emit(tx, ws, space, id);
    }
    for row in &plan.asks {
        let src = &row.source;
        let d = &row.decision;
        if settle(tx, d, why)? {
            applied.closed += 1;
            steve_store::audit_repo::record(
                tx,
                ws,
                "steve",
                "chan_message.superseded",
                src,
                &json!({"why": why, "by": by, "decision": d}),
            )?;
            steve_store::channel_message_repo::emit(tx, ws, space, src);
        }
    }
    let mut settled_proposals: Vec<(ItemIntakePath, i64)> = Vec::new();
    for prop in &plan.proposals {
        let Some(current) = steve_store::item_proposal_repo::get(tx, ws, &prop.proposal_id)? else {
            continue;
        };
        if current.status != ProposalStatus::Open
            || current.item_id.is_some()
            || current.decision_id != prop.decision_id
            || current.last_at != prop.last_at
            || current.total_count != prop.total_count
        {
            continue;
        }
        let Some(decision) = steve_store::DecisionRows(tx).get(&prop.decision_id)? else {
            continue;
        };
        if decision.workspace_id != ws
            || decision.status != DecisionStatus::Open
            || decision.subject_type != ITEM_PROPOSAL_SUBJECT_TYPE
            || decision.item_id.is_some()
        {
            continue;
        }
        let prop_why = if prop.reason == REASON_REACTED {
            BY_REACTED
        } else {
            why
        };
        let result = json!({
            "reason": prop.reason,
            "superseded": prop_why,
            "by": by,
        });
        if !steve_store::DecisionRows(tx).apply(
            &decision,
            DecisionChange::Supersede,
            &result,
            None,
        )? {
            continue;
        }
        if !steve_store::item_proposal_repo::mark_status(
            tx,
            ws,
            &prop.proposal_id,
            ProposalStatus::Superseded,
        )? {
            return Err(StoreError::Rejected(format!(
                "item_proposal {} state changed during supersession",
                prop.proposal_id
            ))
            .into());
        }
        applied.closed += 1;
        applied.proposals_closed += 1;
        steve_store::audit_repo::record(
            tx,
            ws,
            "steve",
            "item_proposal.superseded",
            &prop.proposal_id,
            &json!({
                "why": prop_why,
                "reason": prop.reason,
                "by": by,
                "decision": prop.decision_id,
                "space": space,
                "messages": prop.source_messages,
            }),
        )?;
        for src in &prop.source_messages {
            steve_store::channel_message_repo::emit(tx, ws, space, src);
        }
        settled_proposals.push((current.path, current.first_at));
    }
    if !settled_proposals.is_empty() {
        let open_count = steve_store::item_proposal_repo::count_open(tx, ws)?;
        let now = steve_store::now();
        for (path, first_at) in settled_proposals {
            metrics::counter!(
                "steve_item_proposal_settled_total",
                "path" => path.as_str(),
                "choice" => ItemProposalSettledChoice::Superseded.as_str(),
            )
            .increment(1);
            metrics::histogram!("steve_item_proposal_age_seconds")
                .record(((now - first_at).max(0) as f64) / 1000.0);
        }
        metrics::gauge!("steve_item_proposals_open").set(open_count as f64);
    }
    Ok(applied)
}

/// Read-outside-lock supersession for callers not already holding a write transaction.
/// Runs [`plan_supersede`] on a read snapshot and acquires the SQLite writer lock only when at
/// least one waiting draft or hand-off card actually needs to close.
#[track_caller]
pub fn supersede_store(
    store: &steve_store::Store,
    ws: &str,
    space: &str,
    what: Answering<'_>,
    why: &str,
    by: &str,
    caller: SupersedeCaller,
) -> ChannelResult<usize> {
    let started = std::time::Instant::now();
    let plan = match store.read(|r| plan_supersede(r, ws, space, what)) {
        Ok(plan) => plan,
        Err(e) => {
            record_supersession_metric(caller, SupersedeOutcome::Error, started.elapsed());
            return Err(e);
        }
    };
    if plan.is_empty() {
        record_supersession_metric(caller, SupersedeOutcome::Empty, started.elapsed());
        return Ok(0);
    }
    let res = store.write(|tx| {
        let _hold = WriteLockTimer {
            caller,
            started: std::time::Instant::now(),
        };
        apply_supersede(tx, ws, space, &plan, why, by)
    });
    match res {
        Ok(applied) => {
            let outcome = if applied.any() {
                SupersedeOutcome::Applied
            } else {
                SupersedeOutcome::Empty
            };
            record_supersession_metric(caller, outcome, started.elapsed());
            Ok(applied.closed)
        }
        Err(e) => {
            record_supersession_metric(caller, SupersedeOutcome::Error, started.elapsed());
            Err(e)
        }
    }
}

/// Closes in `space` the drafts in your name (not your `/bot`'s) still waiting for you, the failed
/// ones waiting for a retry, and the hand-off cards about the messages `what` names that someone
/// else wrote: the draft is discarded, its card expires with `result.superseded = why`, `by` (your
/// message, the later one, the setting) goes to the audit. Returns how many cards closed.
///
/// For callers already inside an active write transaction; standalone callers should use
/// [`supersede_store`] so the read phase never holds the global write lock.
pub fn supersede(
    tx: &mut W<'_>,
    ws: &str,
    space: &str,
    what: Answering<'_>,
    why: &str,
    by: &str,
    caller: SupersedeCaller,
) -> ChannelResult<usize> {
    let started = std::time::Instant::now();
    let _hold = WriteLockTimer { caller, started };
    let res = (|| -> ChannelResult<AppliedSupersession> {
        let plan = plan_supersede(tx, ws, space, what)?;
        if plan.is_empty() {
            return Ok(AppliedSupersession::default());
        }
        apply_supersede(tx, ws, space, &plan, why, by)
    })();
    match res {
        Ok(applied) => {
            let outcome = if applied.any() {
                SupersedeOutcome::Applied
            } else {
                SupersedeOutcome::Empty
            };
            record_supersession_metric(caller, outcome, started.elapsed());
            Ok(applied.closed)
        }
        Err(e) => {
            record_supersession_metric(caller, SupersedeOutcome::Error, started.elapsed());
            Err(e)
        }
    }
}

/// Closes one open card as superseded (`expired`, `result.superseded = why`).
pub fn settle(tx: &mut W<'_>, decision: &str, why: &str) -> ChannelResult<bool> {
    Ok(steve_store::DecisionRows(tx).settle(
        decision,
        &json!({ "superseded": why }),
        steve_store::decision_repo::DecisionChange::Expire,
        None,
    )?)
}

/// The inbound message an outbound one answers (its `reply_to` in its space), when someone else wrote
/// it: what the gates of a draft in your name ask about. `None` for anything else (a new message, an
/// answer to your own `/bot`, a bot's reply).
pub fn answered_message(c: &mut impl Read, ws: &str, out: &str) -> ChannelResult<Option<String>> {
    let Some(row) = steve_store::channel_message_repo::outbound::send_row(c, out)?
        .filter(|row| row.ws == ws && row.on_behalf == "none" && row.persona_id.is_none())
    else {
        return Ok(None);
    };
    let Some(sender) = row.sender_account_id else {
        return Ok(None);
    };
    if !repo::accounts(c, ws, &row.space_id)?.contains(&sender) {
        return Ok(None);
    }
    if let Some(src_id) =
        steve_store::channel_message_repo::incoming_reactions::reply_source_of(c, out)?
    {
        return Ok(repo::another_senders_message_by_id(
            c,
            ws,
            &row.space_id,
            &src_id,
        )?);
    }
    let Some(external) = row.reply_to else {
        return Ok(None);
    };
    Ok(repo::another_senders_message(
        c,
        ws,
        &row.space_id,
        &external,
    )?)
}

/// Gates 3 and 4 for outbound message `out` in your name answering someone else's message: the
/// space's `participation_mode` (a reply in your name is your own account speaking), then [`stop`].
/// `None` for anything else.
pub fn stop_out(c: &mut impl Read, ws: &str, out: &str, now: i64) -> ChannelResult<Option<Stop>> {
    let Some(src) = answered_message(c, ws, out)? else {
        return Ok(None);
    };
    let space = steve_store::channel_message_repo::space_of(c, ws, out)?
        .ok_or_else(|| steve_modules::ApiError::not_found("消息"))?;
    let set = steve_store::channel_spaces::preferences::settings(c, &space)?
        .map(|settings| settings.participation_mode)
        .unwrap_or_default();
    if set != ParticipationMode::Active {
        return Ok(Some(Stop::Setting {
            participation_mode: set,
        }));
    }
    stop(c, ws, &src, now)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(id: &str, at: i64, owner: bool, sender: &str) -> Said {
        Said {
            id: id.into(),
            at,
            owner,
            sender: sender.into(),
            external_id: Some(format!("x_{id}")),
            thread_key: Some(format!("t_{id}")),
            ..Default::default()
        }
    }

    const W: i64 = OWNER_LIVE_MS;

    #[test]
    fn you_answered_after_it() {
        let t = s("t", 1_000_000, false, "a");
        let mut o = s("o", 1_030_000, true, "me");
        o.reply_to = t.external_id.clone();
        let around = [o];
        assert_eq!(
            engaged(false, &t, &around, 1_040_000, W),
            Some(Engaged::Replied {
                message_id: "o".into(),
                at: 1_030_000
            })
        );
        // not yet at the time asked
        assert_eq!(engaged(true, &t, &around, 1_020_000, W), None);
    }

    #[test]
    fn you_chatting_right_before_counts_in_a_private_chat() {
        let t = s("t", 1_000_000, false, "a");
        let around = [s("o", 1_000_000 - 60_000, true, "me")];
        assert!(matches!(
            engaged(true, &t, &around, 1_000_000, W),
            Some(Engaged::Live { .. })
        ));
        // too long ago
        let old = [s("o", 1_000_000 - W - 1, true, "me")];
        assert_eq!(engaged(true, &t, &old, 1_000_000, W), None);
    }

    #[test]
    fn in_a_group_only_when_it_goes_on_with_you() {
        let mut t = s("t", 1_000_000, false, "a");
        let you = s("o", 1_000_000 - 60_000, true, "me");
        let b = s("b", 1_000_000 - 30_000, false, "b");
        // someone else spoke between, and it neither answers nor mentions you
        assert_eq!(
            engaged(false, &t, &[you.clone(), b.clone()], 1_000_000, W),
            None
        );
        // nobody between
        assert!(engaged(false, &t, std::slice::from_ref(&you), 1_000_000, W).is_some());
        // it answers your message
        t.reply_to = you.external_id.clone();
        assert!(engaged(false, &t, &[you.clone(), b.clone()], 1_000_000, W).is_some());
        // or is in its reply chain
        t.reply_to = None;
        t.thread_key = you.thread_key.clone();
        assert!(engaged(false, &t, &[you.clone(), b.clone()], 1_000_000, W).is_some());
        // or @-mentions you
        t.thread_key = None;
        t.mentions_owner = true;
        assert!(engaged(false, &t, &[you, b], 1_000_000, W).is_some());
    }

    #[test]
    fn in_a_group_only_what_you_said_about_it_counts_as_an_answer() {
        let mut t = s("t", 1_000_000, false, "a");
        t.sender_account = Some("acc_a".into());
        let later = 1_000_000 + W + 60_000;
        let mut o = s("o", later, true, "me");
        // later, to someone else: not about it
        assert_eq!(engaged(false, &t, std::slice::from_ref(&o), later, W), None);
        // in a private chat whatever you said counts
        assert!(engaged(true, &t, std::slice::from_ref(&o), later, W).is_some());
        // soon after it is not enough by itself: your next line may be to anyone
        let mut soon = o.clone();
        soon.at = 1_000_000 + 5_000;
        assert_eq!(
            engaged(false, &t, std::slice::from_ref(&soon), later, W),
            None
        );
        // … unless its sender answers you right after it, nobody in between
        let back = s("a3", soon.at + 20_000, false, "a");
        assert!(engaged(false, &t, &[soon.clone(), back.clone()], later, W).is_some());
        let b0 = s("b0", soon.at + 10_000, false, "b");
        assert_eq!(
            engaged(false, &t, &[soon.clone(), b0, back], later, W),
            None
        );
        // an answer to it
        o.reply_to = t.external_id.clone();
        assert!(engaged(false, &t, std::slice::from_ref(&o), later, W).is_some());
        // in its reply chain
        o.reply_to = None;
        o.thread_key = t.thread_key.clone();
        assert!(engaged(false, &t, std::slice::from_ref(&o), later, W).is_some());
        // … but not when it replies to someone else's message there
        let c = s("c", 1_000_000 + 10_000, false, "c");
        o.reply_to = c.external_id.clone();
        assert_eq!(engaged(false, &t, &[c, o.clone()], later, W), None);
        // @-mentioning its sender
        o.thread_key = None;
        o.mentions = vec!["acc_a".into()];
        assert!(engaged(false, &t, std::slice::from_ref(&o), later, W).is_some());
        // an answer to another message of its sender in its turn (right after it, nobody between)
        o.mentions.clear();
        let a2 = s("a2", 1_000_000 + 30_000, false, "a");
        o.reply_to = a2.external_id.clone();
        assert!(engaged(false, &t, &[a2.clone(), o.clone()], later, W).is_some());
        // … not to a message of theirs about something else much later
        let a9 = s("a9", 1_000_000 + 3 * W, false, "a");
        let b1 = s("b1", 1_000_000 + 2 * W, false, "b");
        o.reply_to = a9.external_id.clone();
        let mut o9 = o.clone();
        o9.at = a9.at + 1_000;
        assert_eq!(engaged(false, &t, &[b1, a9, o9], o.at.max(later), W), None);
        // … not to someone else's
        let b = s("b", 1_000_000 + 30_000, false, "b");
        o.reply_to = b.external_id.clone();
        assert_eq!(engaged(false, &t, &[b, o], later, W), None);
    }

    /// A busy group (timelines shaped like the drafts the owner dismissed on 2026-11-17: only gaps,
    /// who spoke and the kind of chat). Five people talk; you say one line to one of them. It
    /// silences nobody else's message, before or after it; only the person you answered is.
    #[test]
    fn in_a_busy_group_your_remark_to_one_person_silences_nobody_else() {
        let t0 = 1_000_000;
        let mut msgs: Vec<Said> = Vec::new();
        for (i, (dt, who)) in [
            (0, "a"),
            (15_000, "b"),
            (30_000, "c"),
            (42_000, "d"),
            (55_000, "b"),
            (70_000, "e"),
        ]
        .iter()
        .enumerate()
        {
            let mut m = s(&format!("m{i}"), t0 + dt, false, who);
            m.sender_account = Some(format!("acc_{who}"));
            msgs.push(m);
        }
        // your one line, 80 s in, quoting c's message
        let mut you = s("you", t0 + 80_000, true, "me");
        you.reply_to = msgs[2].external_id.clone();
        let mut around = msgs.clone();
        around.push(you.clone());
        // the talk goes on after you: f right after you (nobody between: f is talking with you),
        // then d
        let mut next = s("m6", t0 + 90_000, false, "f");
        next.sender_account = Some("acc_f".into());
        let mut after = s("m7", t0 + 95_000, false, "d");
        after.sender_account = Some("acc_d".into());
        around.push(next.clone());
        around.push(after.clone());
        let now = t0 + 120_000;
        for m in msgs.iter().chain([&next, &after]) {
            let e = engaged(false, m, &around, now, W);
            match m.id.as_str() {
                "m2" => assert!(
                    matches!(e, Some(Engaged::Replied { .. })),
                    "the one you answered"
                ),
                "m6" => assert!(
                    matches!(e, Some(Engaged::Live { .. })),
                    "right after you, nobody between"
                ),
                _ => assert_eq!(e, None, "{} is not yours to have answered", m.id),
            }
        }
        // the old rule (anything you said within the window counts) silenced all of them
        assert!(
            msgs.iter()
                .filter(|m| you.at - m.at <= W && you.at > m.at)
                .count()
                >= 5
        );
        // an @ of the sender counts, and so does that sender answering you right back
        let mut at_e = s("you2", t0 + 100_000, true, "me");
        at_e.mentions = vec!["acc_e".into()];
        let mut around2 = around.clone();
        around2.push(at_e);
        assert!(engaged(false, &msgs[5], &around2, now, W).is_some());
        let mut back = s("m8", t0 + 101_000, false, "d");
        back.sender_account = Some("acc_d".into());
        around2.push(back);
        assert!(engaged(false, &after, &around2, now, W).is_some());
    }

    /// Case-shaped: a private chat, they write; you answer 38.5 s later, 1.7 s before the draft
    /// would open (your message reached the Hub after that). Whenever your answer is stored, the
    /// next gate sees it: in a private chat anything you said after their message is an answer.
    #[test]
    fn your_answer_that_reached_the_hub_late_still_stops_the_reply_in_a_private_chat() {
        let them = s("t", 1_000_000, false, "a");
        let you = s("o", 1_000_000 + 38_500, true, "me");
        // before it is stored: nothing to see
        assert_eq!(engaged(true, &them, &[], 1_000_000 + 40_200, W), None);
        // stored by the time the draft opens or the send would go
        for at in [1_000_000 + 40_200, 1_000_000 + 600_000] {
            assert!(engaged(true, &them, std::slice::from_ref(&you), at, W).is_some());
        }
    }

    /// Direct unblocked group reply after an @-mention counts within `W`; negative bounds
    /// (third-party interruption, non-@ message, past `W`, mentioning/quoting someone else) stay
    /// unanswered (`None`).
    #[test]
    fn in_a_group_unblocked_direct_reply_to_mention_counts_and_blockers_hold() {
        let mut t = s("t", 1_000_000, false, "b");
        t.mentions_owner = true;
        t.sender_account = Some("acc_b".into());
        let you1 = s("o1", 1_000_000 + 27_000, true, "me");
        let you2 = s("o2", 1_000_000 + 69_200, true, "me");
        let c = s("c", 1_000_000 + 241_300, false, "c");
        let d = s("d", 1_000_000 + 250_200, false, "d");

        // Positive: nobody spoke strictly between t and you1 -> unblocked direct reply.
        assert!(matches!(
            engaged(
                false,
                &t,
                &[you1.clone(), you2.clone(), c.clone(), d.clone()],
                1_000_000 + 600_000,
                W,
            ),
            Some(Engaged::Replied { .. })
        ));

        // Positive: same sender sending a burst follow-up before you1 does not block it.
        let b2 = s("b2", 1_000_000 + 10_000, false, "b");
        assert!(matches!(
            engaged(false, &t, &[b2, you1.clone()], 1_000_000 + 600_000, W,),
            Some(Engaged::Replied { .. })
        ));

        // Negative 1: third party interrupts strictly between t and you1 -> still unanswered.
        let blocker = s("blk", 1_000_000 + 12_000, false, "c");
        assert_eq!(
            engaged(
                false,
                &t,
                &[blocker.clone(), you1.clone(), c.clone(), d.clone()],
                1_000_000 + 600_000,
                W,
            ),
            None
        );
        // Explicitly quoting t still counts even after an interruption.
        let mut quoted = you2.clone();
        quoted.reply_to = t.external_id.clone();
        assert!(
            engaged(
                false,
                &t,
                &[blocker, you1.clone(), quoted, c, d],
                1_000_000 + 600_000,
                W,
            )
            .is_some()
        );

        // Negative 2: message did not @-mention you -> talking right after does not count.
        let mut no_at = t.clone();
        no_at.mentions_owner = false;
        assert_eq!(
            engaged(
                false,
                &no_at,
                std::slice::from_ref(&you1),
                1_000_000 + 600_000,
                W
            ),
            None
        );

        // Negative 3: owner reply arrives past OWNER_LIVE_MS -> does not count.
        let late_you = s("o_late", 1_000_000 + W + 1, true, "me");
        assert_eq!(
            engaged(
                false,
                &t,
                std::slice::from_ref(&late_you),
                1_000_000 + W + 10_000,
                W,
            ),
            None
        );

        // Negative 4: owner exclusively @-mentions someone else -> does not count for t.
        let mut at_other = you1.clone();
        at_other.mentions = vec!["acc_other".into()];
        assert_eq!(
            engaged(
                false,
                &t,
                std::slice::from_ref(&at_other),
                1_000_000 + 600_000,
                W,
            ),
            None
        );

        // Negative 5: owner quotes someone else's message -> does not count for t.
        let other = s("other_msg", 1_000_000 - 10_000, false, "c");
        let mut quote_other = you1;
        quote_other.reply_to = other.external_id.clone();
        assert_eq!(
            engaged(false, &t, &[other, quote_other], 1_000_000 + 600_000, W),
            None
        );
    }

    #[test]
    fn in_a_group_sibling_reply_and_same_thread_replies_count_as_answers() {
        let mut t = s("t", 1_000_000, false, "a");
        t.reply_to = Some("x_parent".into());
        t.thread_key = Some("th_shared".into());

        // Sibling reply to the same parent `x_parent` counts even when `parent` is absent from
        // `around` (or authored by anyone) and thread_keys differ or are empty.
        let mut o_sib = s("o_sib", 1_000_000 + 30_000, true, "me");
        o_sib.reply_to = Some("x_parent".into());
        o_sib.thread_key = Some("th_other".into());
        assert!(matches!(
            engaged(
                false,
                &t,
                std::slice::from_ref(&o_sib),
                1_000_000 + 600_000,
                W
            ),
            Some(Engaged::Replied { .. })
        ));

        // Same parent posted earlier by a third party in `around` also counts as sibling reply.
        let parent = s("parent", 1_000_000 - 500_000, false, "p");
        let mut t_p = s("t_p", 1_000_000, false, "a");
        t_p.reply_to = parent.external_id.clone();
        let mut o_p = s("o_p", 1_000_000 + 20_000, true, "me");
        o_p.reply_to = parent.external_id.clone();
        assert!(matches!(
            engaged(false, &t_p, &[parent, o_p], 1_000_000 + 600_000, W),
            Some(Engaged::Replied { .. })
        ));

        // Same thread_key where `o` quotes another message inside the same thread (`m_in_th`).
        let mut m_in_th = s("m_in_th", 1_000_000 + 5_000, false, "c");
        m_in_th.thread_key = Some("th_shared".into());
        let mut o_in_th = s("o_in_th", 1_000_000 + 20_000, true, "me");
        o_in_th.thread_key = Some("th_shared".into());
        o_in_th.reply_to = m_in_th.external_id.clone();
        assert!(matches!(
            engaged(false, &t, &[m_in_th, o_in_th], 1_000_000 + 600_000, W),
            Some(Engaged::Replied { .. })
        ));

        // Same thread_key where `o` quotes a thread root outside the loaded window also counts.
        let mut o_old_root = s("o_old_root", 1_000_000 + 20_000, true, "me");
        o_old_root.thread_key = Some("th_shared".into());
        o_old_root.reply_to = Some("x_root_outside_window".into());
        assert!(matches!(
            engaged(
                false,
                &t,
                std::slice::from_ref(&o_old_root),
                1_000_000 + 600_000,
                W
            ),
            Some(Engaged::Replied { .. })
        ));
    }

    #[test]
    fn a_turn_is_one_sender_without_interruption() {
        let t = s("t", 1_000_000, false, "a");
        let before = [
            s("a1", 1_000_000 - 30_000, false, "a"),
            s("a0", 1_000_000 - 60_000, false, "a"),
            s("b", 1_000_000 - 90_000, false, "b"),
            s("a_", 1_000_000 - 100_000, false, "a"),
        ];
        assert_eq!(burst(&t, &before, BURST_GAP_MS), ["a0", "a1", "t"]);
        // you between them ends it
        let before = [
            s("a1", 1_000_000 - 30_000, false, "a"),
            s("o", 1_000_000 - 40_000, true, "me"),
            s("a0", 1_000_000 - 60_000, false, "a"),
        ];
        assert_eq!(burst(&t, &before, BURST_GAP_MS), ["a1", "t"]);
        // so does a long pause
        let before = [s("a0", 1_000_000 - BURST_GAP_MS - 1, false, "a")];
        assert_eq!(burst(&t, &before, BURST_GAP_MS), ["t"]);
        // and a message already answered in your name: it ends the turn and stays out
        let mut a1 = s("a1", 1_000_000 - 20_000, false, "a");
        a1.answered = true;
        let before = [a1, s("a0", 1_000_000 - 40_000, false, "a")];
        assert_eq!(burst(&t, &before, BURST_GAP_MS), ["t"]);
    }
}
