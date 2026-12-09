//! The reaction lifecycle on an inbound message Steve answers: an
//! “acknowledged / working on it” reaction the moment Steve decides to respond, swapped for “done”
//! once the answer is out (or the item it became has ended), or for “failed” when it could not be
//! answered or sent. An answer that waits for your approval takes the acknowledgement off (nothing is
//! being worked on meanwhile); once approved it still ends “done” or “failed”, and a draft you
//! discard, or whose approval expires, stays without one.
//!
//! Reactions are best-effort: every provider call has a short timeout, a failure is logged and kept
//! in `chan_reactions.error`, and nothing here ever stops or delays a reply beyond that timeout.
//!
//! Who reacts: the space's voice, the identity that answers there. A bot account reacts as the bot (its channel
//! adapter, [`crate::ChannelAdapter::add_reaction`]); your own account (`mode=self`, voice where no bot
//! is) reacts as you through the outbox's send-as-you path ([`Outbox`](crate::Outbox) is a
//! [`Reactor`]), because the reply itself goes out as you and the bot may not be in that chat — and
//! there only on your own messages (your `/bot`), never on anybody else's.
//!
//! State (`chan_reactions`, migration 020): `ack → done | failed | cleared`; `failed → done` when a
//! retry gets the answer out; `cleared → done | failed` when a discarded draft is taken back (undo)
//! and then goes out or fails. `answer_id` is the outbound row whose sending completes it.

mod finish;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;

use crate::channel::{MessageRef, ReactionKind};
use crate::drivers::BoundDriver;
use crate::outbound_v2::{
    AppendReactionOutcome, EmojiReactionOutcome, WriteGateCx, WriteGatePath, WriteGateRequirement,
    append_semantic_reaction, enforce_write_gate, react_emoji_or_ack,
};
use crate::{ChannelResult, Channels};
use steve_channel_api::{
    AccountMode, MessageLocator, PrincipalKind, RemoteSpaceId, SemanticReaction,
};
use steve_store::Store;
use steve_store::channel_message_repo::{self, reactions as repo};
use steve_types::{ReactionIntent, ScopeSurface};

/// Bounded surface label for channel entries on `steve_scope_reaction_total`.
pub const REACTION_SURFACE_CHANNEL: &str = ScopeSurface::Channel.as_str();

/// Bounded low-cardinality outcome labels for `steve_scope_reaction_total`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScopeReactionOutcome {
    Sent,
    AppendedDone,
    AppendedFailed,
    FallbackAck,
    Skipped,
    SilentGuard,
}

impl ScopeReactionOutcome {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Sent => "sent",
            Self::AppendedDone => "appended_done",
            Self::AppendedFailed => "appended_failed",
            Self::FallbackAck => "fallback_ack",
            Self::Skipped => "skipped",
            Self::SilentGuard => "silent_guard",
        }
    }
}

/// Pure inputs evaluated by [`check_silence_guard`] to suppress instant reactions silently.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReactionSilenceInput {
    pub is_bot_notice: bool,
    pub acknowledge: bool,
    pub requester_kind: PrincipalKind,
    pub is_proposed: bool,
}

/// Records one sample on `steve_scope_reaction_total{surface, intent, outcome}`.
pub fn record_scope_reaction(
    surface: &'static str,
    intent: &'static str,
    outcome: ScopeReactionOutcome,
) {
    metrics::counter!(
        "steve_scope_reaction_total",
        "surface" => surface,
        "intent" => intent,
        "outcome" => outcome.as_str(),
    )
    .increment(1);
}

/// Evaluates the channel silence guard (bot notices, `acknowledge = false`, requesters outside
/// `Human | ExternalGuest`, and proposed items). When suppressed, records `outcome = "silent_guard"`
/// and returns `false` so callers emit zero provider reactions.
pub fn check_silence_guard(input: ReactionSilenceInput, intent: ReactionIntent) -> bool {
    let allowed = !input.is_bot_notice
        && input.acknowledge
        && matches!(
            input.requester_kind,
            PrincipalKind::Human | PrincipalKind::ExternalGuest
        )
        && !input.is_proposed;
    if !allowed {
        record_scope_reaction(
            REACTION_SURFACE_CHANNEL,
            intent.as_str(),
            ScopeReactionOutcome::SilentGuard,
        );
    }
    allowed
}

pub(crate) async fn run_timed_emoji_or_ack(
    bound: &BoundDriver,
    target: &MessageLocator,
    intent: ReactionIntent,
    idempotency_key: String,
) -> EmojiReactionOutcome {
    match tokio::time::timeout(
        REACTION_TIMEOUT,
        react_emoji_or_ack(bound, target, intent.emoji(), idempotency_key),
    )
    .await
    {
        Ok(outcome) => outcome,
        Err(_) => EmojiReactionOutcome::Skipped {
            reason: "表情回复超时".into(),
        },
    }
}

pub(crate) async fn run_timed_append_semantic(
    bound: &BoundDriver,
    target: &MessageLocator,
    semantic: SemanticReaction,
    idempotency_key: String,
) -> AppendReactionOutcome {
    match tokio::time::timeout(
        REACTION_TIMEOUT,
        append_semantic_reaction(bound, target, semantic, idempotency_key),
    )
    .await
    {
        Ok(outcome) => outcome,
        Err(_) => AppendReactionOutcome::Skipped {
            reason: "表情回复超时".into(),
        },
    }
}

pub(crate) fn record_emoji_outcome(intent: ReactionIntent, outcome: &EmojiReactionOutcome) {
    let label = match outcome {
        EmojiReactionOutcome::EmojiSent { .. } => ScopeReactionOutcome::Sent,
        EmojiReactionOutcome::FallbackAck { .. } => ScopeReactionOutcome::FallbackAck,
        EmojiReactionOutcome::Skipped { .. } => ScopeReactionOutcome::Skipped,
    };
    record_scope_reaction(REACTION_SURFACE_CHANNEL, intent.as_str(), label);
}

pub(crate) fn record_append_outcome(how: Finish, outcome: &AppendReactionOutcome) {
    let label = match (how, outcome) {
        (Finish::Done, AppendReactionOutcome::Appended { .. }) => {
            ScopeReactionOutcome::AppendedDone
        }
        (Finish::Failed, AppendReactionOutcome::Appended { .. }) => {
            ScopeReactionOutcome::AppendedFailed
        }
        _ => ScopeReactionOutcome::Skipped,
    };
    record_scope_reaction(REACTION_SURFACE_CHANNEL, how.state(), label);
}

fn emoji_outcome_change(
    as_user: bool,
    outcome: &EmojiReactionOutcome,
) -> (Option<&str>, Option<&str>, bool, Option<&str>) {
    match outcome {
        EmojiReactionOutcome::EmojiSent { emoji, reaction_id }
        | EmojiReactionOutcome::FallbackAck { emoji, reaction_id } => {
            (reaction_id.as_deref(), Some(emoji.as_str()), as_user, None)
        }
        EmojiReactionOutcome::Skipped { reason } => (None, None, false, Some(reason.as_str())),
    }
}

#[derive(Clone, Copy)]
pub(crate) struct ReactionMessageRef<'a> {
    pub ws: &'a str,
    pub space_id: &'a str,
    pub message_id: &'a str,
}

pub(crate) fn persist_v2_instant_outcome(
    store: &Store,
    target_ids: ReactionMessageRef<'_>,
    as_user: bool,
    outcome: &EmojiReactionOutcome,
    now_ms: i64,
) -> ChannelResult<()> {
    let (id, emoji, as_user, error) = emoji_outcome_change(as_user, outcome);
    store.write(|w| {
        if let Some(existing) = repo::get(w, target_ids.message_id)?
            && existing.state != "cleared"
        {
            return Ok(());
        }
        repo::acknowledge(w, target_ids.ws, target_ids.message_id, now_ms)?;
        repo::save_result(
            w,
            target_ids.message_id,
            repo::Change {
                id,
                emoji,
                as_user,
                error,
            },
            None,
            now_ms,
        )?;
        channel_message_repo::emit(w, target_ids.ws, target_ids.space_id, target_ids.message_id);
        Ok(())
    })
}

pub(crate) fn persist_v2_append_outcome(
    store: &Store,
    target_ids: ReactionMessageRef<'_>,
    how: Finish,
    as_user: bool,
    outcome: &AppendReactionOutcome,
    now_ms: i64,
) -> ChannelResult<()> {
    store.write(|w| {
        let Some(row) = repo::get(w, target_ids.message_id)? else {
            return Ok(());
        };
        if !finish::allowed(&row.state, how) {
            return Ok(());
        }
        let (id, emoji, saved_as_user, error) = match outcome {
            AppendReactionOutcome::Appended { emoji, reaction_id } => {
                (reaction_id.as_deref(), Some(emoji.as_str()), as_user, None)
            }
            AppendReactionOutcome::Skipped { reason } => (
                row.reaction_id.as_deref(),
                row.emoji.as_deref(),
                row.as_user,
                Some(reason.as_str()),
            ),
        };
        repo::save_result(
            w,
            target_ids.message_id,
            repo::Change {
                id,
                emoji,
                as_user: saved_as_user,
                error,
            },
            Some(how.state()),
            now_ms,
        )?;
        channel_message_repo::emit(w, target_ids.ws, target_ids.space_id, target_ids.message_id);
        Ok(())
    })
}

/// Parameters for [`append_v2_terminal`] / [`append_v2_terminal_locked`].
pub(crate) struct AppendV2Terminal<'a> {
    pub bound: &'a BoundDriver,
    pub target_ids: Option<ReactionMessageRef<'a>>,
    pub locator: &'a MessageLocator,
    pub how: Finish,
    pub idempotency_key: String,
    /// Require an existing `chan_reactions` row before dispatching `ReactionOp::Add`.
    /// `Channels::react_append_finish` passes `true` to skip never-acknowledged messages;
    /// `ThreadAppendCoordinator::append_node` passes `false` to preserve pre-existing thread-append
    /// bindings that lack a `chan_reactions` row while still guarding any existing row fail-closed.
    pub require_existing_row: bool,
    pub now_ms: i64,
}

/// Acquires `reaction_locks.of(message_id)` when `req.target_ids` is present and runs
/// [`append_v2_terminal_locked`].
pub(crate) async fn append_v2_terminal(
    store: &Store,
    reaction_locks: &Locks,
    req: AppendV2Terminal<'_>,
    gate: impl FnOnce() -> Result<(), String>,
) -> ChannelResult<()> {
    let _guard = match req.target_ids {
        Some(ids) => Some(reaction_locks.of(ids.message_id).lock_owned().await),
        None => None,
    };
    append_v2_terminal_locked(store, req, gate).await
}

/// Single shared append-only `channel.v2` terminal reaction routine. Caller must already hold
/// `reaction_locks.of(message_id)` whenever `req.target_ids` is `Some`.
///
/// Reads `chan_reactions` fail-closed before evaluating `gate` or issuing `ReactionOp::Add`, never
/// sends `ReactionOp::Remove`, emits `steve_scope_reaction_total`, and persists the terminal state
/// inside a single write transaction.
async fn append_v2_terminal_locked(
    store: &Store,
    req: AppendV2Terminal<'_>,
    gate: impl FnOnce() -> Result<(), String>,
) -> ChannelResult<()> {
    let semantic = match req.how {
        Finish::Done => SemanticReaction::Done,
        Finish::Failed => SemanticReaction::Failed,
        Finish::Clear => {
            record_scope_reaction(
                REACTION_SURFACE_CHANNEL,
                req.how.state(),
                ScopeReactionOutcome::Skipped,
            );
            return Ok(());
        }
    };
    if let Some(ids) = req.target_ids {
        let existing = match store.read(|r| repo::get(r, ids.message_id)) {
            Ok(row) => row,
            Err(err) => {
                tracing::warn!(
                    message = ids.message_id,
                    "append reaction {} skipped on chan_reactions read error: {err}",
                    req.how.state()
                );
                record_scope_reaction(
                    REACTION_SURFACE_CHANNEL,
                    req.how.state(),
                    ScopeReactionOutcome::Skipped,
                );
                return Ok(());
            }
        };
        let allowed = match existing {
            Some(row) => finish::allowed(&row.state, req.how),
            None => !req.require_existing_row,
        };
        if !allowed {
            record_scope_reaction(
                REACTION_SURFACE_CHANNEL,
                req.how.state(),
                ScopeReactionOutcome::Skipped,
            );
            return Ok(());
        }
    } else if req.require_existing_row {
        record_scope_reaction(
            REACTION_SURFACE_CHANNEL,
            req.how.state(),
            ScopeReactionOutcome::Skipped,
        );
        return Ok(());
    }
    let as_user = req.bound.effective_hello().account_mode == AccountMode::DelegatedUser;
    let outcome = match gate() {
        Ok(()) => {
            run_timed_append_semantic(req.bound, req.locator, semantic, req.idempotency_key).await
        }
        Err(reason) => AppendReactionOutcome::Skipped { reason },
    };
    if let AppendReactionOutcome::Skipped { reason } = &outcome {
        tracing::info!(
            message = req.target_ids.map(|ids| ids.message_id).unwrap_or(""),
            "append reaction {} not added: {reason}",
            req.how.state()
        );
    }
    record_append_outcome(req.how, &outcome);
    if let Some(ids) = req.target_ids {
        persist_v2_append_outcome(store, ids, req.how, as_user, &outcome, req.now_ms)?;
    }
    Ok(())
}

/// How long one provider call may take before it is given up on.
pub const REACTION_TIMEOUT: Duration = Duration::from_secs(4);

/// A reaction the provider accepted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Added {
    pub reaction_id: String,
    pub emoji: String,
    /// Added with your user token, not the bot's.
    pub as_user: bool,
}

/// Puts reactions on and takes them off, as the account of connection `conn`.
#[async_trait]
pub trait Reactor: Send + Sync {
    async fn add(
        &self,
        ch: &Channels,
        ws: &str,
        conn: &str,
        msg: &MessageRef,
        kind: ReactionKind,
    ) -> Result<Added, String>;

    /// `as_user`: it was added as you ([`Added::as_user`]).
    async fn remove(
        &self,
        ch: &Channels,
        ws: &str,
        conn: &str,
        msg: &MessageRef,
        reaction_id: &str,
        as_user: bool,
    ) -> Result<(), String>;
}

/// The default reactor: the connection's channel adapter (bot accounts only).
#[derive(Debug, Default, Clone, Copy)]
pub struct AdapterReactor;

/// `connections.adapter` of a connection.
pub(crate) fn adapter_of(ch: &Channels, ws: &str, conn: &str) -> Result<String, String> {
    ch.store()
        .read(|r| -> ChannelResult<String> {
            steve_store::connections::connection_kind(r, conn)?
                .filter(|(workspace, _)| workspace == ws)
                .map(|(_, adapter)| adapter)
                .ok_or_else(|| steve_modules::ApiError::not_found("连接"))
        })
        .map_err(|e| e.to_string())
}

#[async_trait]
impl Reactor for AdapterReactor {
    async fn add(
        &self,
        ch: &Channels,
        ws: &str,
        conn: &str,
        msg: &MessageRef,
        kind: ReactionKind,
    ) -> Result<Added, String> {
        let adapter = adapter_of(ch, ws, conn)?;
        let ext_msg_id = msg.id().ok_or_else(|| "这条消息没有消息 id".to_string())?;
        let a = ch
            .adapter(&adapter)
            .ok_or_else(|| "这个渠道不支持表情回复".to_string())?;
        if !a.features().reactions {
            return Err("这个渠道不支持表情回复".into());
        }
        let cx = ch
            .connections()
            .cx_for(ws, conn, None)
            .map_err(|e| e.to_string())?;
        let id = a
            .add_reaction(&cx, ext_msg_id, kind)
            .await
            .map_err(|e| e.to_string())?;
        Ok(Added {
            reaction_id: id,
            emoji: a.reaction_emoji(kind).into(),
            as_user: false,
        })
    }

    async fn remove(
        &self,
        ch: &Channels,
        ws: &str,
        conn: &str,
        msg: &MessageRef,
        reaction_id: &str,
        _as_user: bool,
    ) -> Result<(), String> {
        let adapter = adapter_of(ch, ws, conn)?;
        let ext_msg_id = msg.id().ok_or_else(|| "这条消息没有消息 id".to_string())?;
        let a = ch
            .adapter(&adapter)
            .ok_or_else(|| "这个渠道不支持表情回复".to_string())?;
        let cx = ch
            .connections()
            .cx_for(ws, conn, None)
            .map_err(|e| e.to_string())?;
        a.remove_reaction(&cx, ext_msg_id, reaction_id)
            .await
            .map_err(|e| e.to_string())
    }
}

/// How a reaction ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Finish {
    Done,
    Failed,
    /// Take the acknowledgement off (a draft you discarded, an item you dropped).
    Clear,
}

impl Finish {
    fn state(self) -> &'static str {
        match self {
            Self::Done => "done",
            Self::Failed => "failed",
            Self::Clear => "cleared",
        }
    }
}

/// Where a message is, for the provider calls.
struct Target {
    ws: String,
    space: String,
    account: Option<String>,
    party: Option<String>,
    /// The voice's connection and the message as its adapter acts on it; `None` once no identity
    /// of the space is connected any more (its connections removed: `spaces.connection_id` is
    /// NULL, migration 012). The state then changes here only, without a provider call.
    via: Option<(String, MessageRef)>,
    /// `channel.v2` locator matching `via`'s connection when available.
    locator: Option<MessageLocator>,
}

/// The message reacts as the space's voice (the identity that answers there,
/// [`crate::spaces::voice`]), whichever identity received it.
fn target(r: &mut impl steve_store::Read, message_id: &str) -> ChannelResult<Option<Target>> {
    let Some(target) = repo::inbound_target(r, message_id)? else {
        return Ok(None);
    };
    let space =
        steve_store::channel_spaces::rows::get_in_workspace(r, &target.workspace, &target.space)?;
    let (via, locator) = match space.filter(|s| !s.connection_id.is_empty()) {
        Some(space) => {
            let conn = space.connection_id;
            let Some(message) = crate::messages::message_ref(r, message_id, &conn)? else {
                return Ok(None);
            };
            let remote_space = RemoteSpaceId::new(space.external_id);
            let locator = crate::conversations::resolve_message_locator(
                r,
                &target.workspace,
                &conn,
                &target.space,
                &remote_space,
                message_id,
            )?;
            (Some((conn, message)), locator)
        }
        None => (None, None),
    };
    Ok(Some(Target {
        ws: target.workspace,
        space: target.space,
        account: target.account,
        party: target.party,
        via,
        locator,
    }))
}

/// A personal account only reacts to its owner's messages.
fn unasked_as_you(r: &mut impl steve_store::Read, target: &Target) -> ChannelResult<bool> {
    let Some((conn, _)) = &target.via else {
        return Ok(false);
    };
    if crate::arbiter::mode_of(r, &target.ws, conn)? != crate::spaces::Mode::Own {
        return Ok(false);
    }
    let (mine, _) = crate::bindings::connection_account(r, &target.ws, conn)?;
    let own = target.account.as_deref() == Some(mine.as_str())
        || crate::conversations::sender_is_owner(r, &target.ws, target.party.as_deref())?;
    Ok(!own)
}

/// One lock per message, so an acknowledgement and its ending never interleave.
#[derive(Default)]
pub(crate) struct Locks(Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>);

impl Locks {
    pub(crate) fn of(&self, id: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut m = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if m.len() > 1000 {
            m.retain(|_, l| Arc::strong_count(l) > 1);
        }
        m.entry(id.to_string()).or_default().clone()
    }
}

async fn timed<T>(f: impl std::future::Future<Output = Result<T, String>>) -> Result<T, String> {
    match tokio::time::timeout(REACTION_TIMEOUT, f).await {
        Ok(r) => r,
        Err(_) => Err("表情回复超时".into()),
    }
}

impl Channels {
    /// “收到”: Steve decided to respond to inbound `message_id`. Once per message; a failure of the
    /// provider is recorded (state `ack` without a reaction id) and does not stop anything. Returns as
    /// soon as the message's reaction lock is held: the provider call runs in the background holding it,
    /// so the answer is never kept waiting on it, and a finish of the same message waits for the
    /// acknowledgement to be on before it takes it off.
    pub async fn react_ack(&self, message_id: &str) {
        let guard = self.reaction_locks().of(message_id).lock_owned().await;
        // the record first, now: the answer may be bound to it (`expect_answer`) before the provider replies
        let t = match self.ack_record(message_id) {
            Ok(Some(t)) => t,
            Ok(None) => return,
            Err(e) => {
                tracing::warn!(message = message_id, "ack reaction: {e}");
                return;
            }
        };
        let (ch, id) = (self.clone(), message_id.to_string());
        tokio::spawn(async move {
            let _g = guard;
            if let Err(e) = ch.ack_provider(&id, &t).await {
                tracing::warn!(message = id, "ack reaction: {e}");
            }
        });
    }

    /// Acquires `message_id`'s per-message reaction lock synchronously, marks `ack` in
    /// `chan_reactions`, and spawns background provider dispatch of `intent.emoji()` (falling back
    /// to [`SemanticReaction::Ack`] when the driver rejects `ReactionValue::Emoji` or only a
    /// semantic adapter reactor is bound). Never blocks the caller on provider I/O while strictly
    /// ordering any subsequent [`Self::react_append_finish`] behind the spawned dispatch.
    pub async fn react_instant_intent(&self, message_id: &str, intent: ReactionIntent) {
        self.react_instant_intent_inner(message_id, intent, None, None)
            .await;
    }

    /// Persistent IM scope turn variant of [`Self::react_instant_intent`] called strictly after
    /// `scope_runtime` verifies connection-owner authorization on `connection_id` and records a
    /// newly queued turn row. Persists the applied emoji (fail-open, in its own write transaction)
    /// into `conversation_scope_turns.reaction_emoji`.
    pub(crate) async fn react_instant_intent_for_scope_turn(
        &self,
        message_id: &str,
        ws: &str,
        connection_id: &str,
        turn_id: &str,
        intent: ReactionIntent,
    ) {
        self.react_instant_intent_inner(
            message_id,
            intent,
            Some((ws.to_string(), turn_id.to_string())),
            Some(connection_id),
        )
        .await;
    }

    /// Persistent IM scope control (`/new`, `/clear`) variant of [`Self::react_instant_intent`]
    /// called strictly after `scope_runtime` verifies connection-owner authorization on
    /// `connection_id` and commits a non-duplicate reset mutation.
    pub(crate) async fn react_instant_intent_for_scope_control(
        &self,
        message_id: &str,
        connection_id: &str,
        intent: ReactionIntent,
    ) {
        self.react_instant_intent_inner(message_id, intent, None, Some(connection_id))
            .await;
    }

    async fn react_instant_intent_inner(
        &self,
        message_id: &str,
        intent: ReactionIntent,
        scope_turn: Option<(String, String)>,
        verified_owner_conn: Option<&str>,
    ) {
        let guard = self.reaction_locks().of(message_id).lock_owned().await;
        let t = match self.instant_ack_record(message_id, intent, verified_owner_conn) {
            Ok(Some(t)) => t,
            Ok(None) => return,
            Err(e) => {
                record_scope_reaction(
                    REACTION_SURFACE_CHANNEL,
                    intent.as_str(),
                    ScopeReactionOutcome::Skipped,
                );
                tracing::warn!(
                    message = message_id,
                    intent = intent.as_str(),
                    "instant reaction: {e}"
                );
                return;
            }
        };
        let (ch, id) = (self.clone(), message_id.to_string());
        let verified_owner_conn = verified_owner_conn.map(str::to_owned);
        tokio::spawn(async move {
            let _g = guard;
            if let Err(e) = ch
                .instant_ack_provider(&id, &t, intent, scope_turn, verified_owner_conn.as_deref())
                .await
            {
                tracing::warn!(
                    message = id,
                    intent = intent.as_str(),
                    "instant reaction: {e}"
                );
            }
        });
    }

    fn instant_ack_record(
        &self,
        message_id: &str,
        intent: ReactionIntent,
        verified_owner_conn: Option<&str>,
    ) -> ChannelResult<Option<Target>> {
        let (t, row, sender_kind, unasked) = self.store().read(|r| {
            let t = target(r, message_id)?;
            let row = repo::get(r, message_id)?;
            let (sender_kind, unasked) = match &t {
                Some(t) => {
                    let conn_verified = t
                        .via
                        .as_ref()
                        .is_some_and(|(conn, _)| verified_owner_conn == Some(conn.as_str()));
                    (
                        crate::membership::classify_sender_kind(
                            r,
                            t.account.as_deref(),
                            t.party.as_deref(),
                        )?,
                        // `scope_runtime` already verified connection-owner identity via
                        // `is_connection_owner_sender` for `verified_owner_conn`; skip the
                        // narrower `unasked_as_you` check only when target dispatch uses that
                        // exact connection.
                        if conn_verified {
                            false
                        } else {
                            unasked_as_you(r, t)?
                        },
                    )
                }
                None => (PrincipalKind::Human, false),
            };
            Ok::<_, crate::ChannelError>((t, row, sender_kind, unasked))
        })?;
        let Some(t) = t.filter(|t| {
            t.via
                .as_ref()
                .is_some_and(|(conn, _)| verified_owner_conn.is_none_or(|vc| vc == conn.as_str()))
        }) else {
            record_scope_reaction(
                REACTION_SURFACE_CHANNEL,
                intent.as_str(),
                ScopeReactionOutcome::Skipped,
            );
            return Ok(None);
        };
        if !check_silence_guard(
            ReactionSilenceInput {
                is_bot_notice: false,
                acknowledge: true,
                requester_kind: sender_kind,
                is_proposed: false,
            },
            intent,
        ) {
            return Ok(None);
        }
        if unasked {
            record_scope_reaction(
                REACTION_SURFACE_CHANNEL,
                intent.as_str(),
                ScopeReactionOutcome::SilentGuard,
            );
            return Ok(None);
        }
        if row.is_some_and(|r| r.state != "cleared") {
            record_scope_reaction(
                REACTION_SURFACE_CHANNEL,
                intent.as_str(),
                ScopeReactionOutcome::Skipped,
            );
            return Ok(None);
        }
        let now = self.now();
        self.store().write(|w| -> ChannelResult<()> {
            repo::acknowledge(w, &t.ws, message_id, now)?;
            channel_message_repo::emit(w, &t.ws, &t.space, message_id);
            Ok(())
        })?;
        Ok(Some(t))
    }

    fn check_v2_reaction_gate(
        &self,
        t: &Target,
        conn: &str,
        message_id: &str,
        bound: &BoundDriver,
        now_ms: i64,
        verified_owner_conn: Option<&str>,
    ) -> Result<(), String> {
        let (hub_mode, is_owner_cmd) = self
            .store()
            .read(|r| -> ChannelResult<(crate::spaces::Mode, bool)> {
                let mode = crate::arbiter::mode_of(r, &t.ws, conn)?;
                let owner_cmd = if mode == crate::spaces::Mode::Own {
                    steve_store::channel_spaces::rows::get_in_workspace(r, &t.ws, &t.space)?
                        .filter(|s| s.connection_id == conn)
                        .map(|space| {
                            if verified_owner_conn == Some(conn) {
                                Ok(true)
                            } else {
                                crate::outbound::is_owner_trigger_source(
                                    r, &t.ws, &space, message_id,
                                )
                            }
                        })
                        .transpose()?
                        .unwrap_or(false)
                } else {
                    false
                };
                Ok((mode, owner_cmd))
            })
            .map_err(|e| e.to_string())?;
        let (required_cap, requirement) = match hub_mode {
            crate::spaces::Mode::Bot => (crate::spaces::SEND_CAP, WriteGateRequirement::BotOnly),
            crate::spaces::Mode::Own if is_owner_cmd => (
                crate::spaces::SEND_AS_USER_CAP,
                WriteGateRequirement::OwnerCommand,
            ),
            crate::spaces::Mode::Own => (
                crate::spaces::SEND_AS_USER_CAP,
                WriteGateRequirement::DelegatedUserProxy,
            ),
        };
        self.connections()
            .cx_for(&t.ws, conn, Some(required_cap))
            .map_err(|e| e.to_string())?;
        let gate_cx = WriteGateCx {
            ws: &t.ws,
            connection_id: conn,
            hub_space_id: &t.space,
            now_ms,
            requirement,
            text: None,
        };
        enforce_write_gate(WriteGatePath::Reaction, self.store(), bound, &gate_cx)
            .map(|_| ())
            .map_err(|e| e.to_string())
    }

    async fn instant_ack_provider(
        &self,
        message_id: &str,
        t: &Target,
        intent: ReactionIntent,
        scope_turn: Option<(String, String)>,
        verified_owner_conn: Option<&str>,
    ) -> ChannelResult<()> {
        let Some((conn, msg)) = &t.via else {
            return Ok(());
        };
        let now = self.now();
        let (outcome, as_user) = match (self.drivers().get(conn), t.locator.as_ref()) {
            (Some(bound), Some(locator)) => {
                let as_user = bound.effective_hello().account_mode == AccountMode::DelegatedUser;
                let outcome = match self.check_v2_reaction_gate(
                    t,
                    conn,
                    message_id,
                    &bound,
                    now,
                    verified_owner_conn,
                ) {
                    Ok(()) => {
                        run_timed_emoji_or_ack(
                            &bound,
                            locator,
                            intent,
                            format!("scope-rx:{message_id}"),
                        )
                        .await
                    }
                    Err(reason) => EmojiReactionOutcome::Skipped { reason },
                };
                (outcome, as_user)
            }
            _ => match timed(
                self.reactor()
                    .add(self, &t.ws, conn, msg, ReactionKind::Ack),
            )
            .await
            {
                Ok(added) => (
                    EmojiReactionOutcome::FallbackAck {
                        emoji: added.emoji,
                        reaction_id: Some(added.reaction_id),
                    },
                    added.as_user,
                ),
                Err(reason) => (EmojiReactionOutcome::Skipped { reason }, false),
            },
        };
        if let EmojiReactionOutcome::Skipped { reason } = &outcome {
            tracing::info!(
                message = message_id,
                intent = intent.as_str(),
                "instant reaction not added: {reason}"
            );
        }
        record_emoji_outcome(intent, &outcome);
        let (id, emoji, saved_as_user, error) = emoji_outcome_change(as_user, &outcome);
        let now = self.now();
        self.store().write(|w| {
            repo::save_result(
                w,
                message_id,
                repo::Change {
                    id,
                    emoji,
                    as_user: saved_as_user,
                    error,
                },
                None,
                now,
            )?;
            channel_message_repo::emit(w, &t.ws, &t.space, message_id);
            Ok::<(), steve_store::StoreError>(())
        })?;
        // Persist the applied glyph in a separate write transaction so a database error (e.g.
        // PostgreSQL SQLSTATE 25P02 aborting the enclosing transaction) stays strictly fail-open
        // and can never roll back `chan_reactions`.
        if let Some((ref turn_ws, ref turn_id)) = scope_turn
            && error.is_none()
            && let Some(applied_emoji) = emoji.filter(|e| !e.trim().is_empty())
        {
            if t.ws != *turn_ws {
                tracing::warn!(
                    message = message_id,
                    target_ws = %t.ws,
                    turn_ws = %turn_ws,
                    turn_id = %turn_id,
                    "skipping scope turn reaction persistence due to workspace mismatch"
                );
            } else {
                match self.store().write(|w| {
                    steve_store::conversation_scopes::set_turn_reaction(
                        w,
                        turn_ws,
                        turn_id,
                        Some(applied_emoji),
                    )
                }) {
                    Ok(true) => {}
                    Ok(false) => tracing::debug!(
                        message = message_id,
                        turn_ws = %turn_ws,
                        turn_id = %turn_id,
                        "scope turn row not found while saving instant reaction"
                    ),
                    Err(err) => tracing::warn!(
                        message = message_id,
                        turn_ws = %turn_ws,
                        turn_id = %turn_id,
                        "failed to persist scope turn instant reaction: {err}"
                    ),
                }
            }
        }
        Ok(())
    }

    /// Appends a terminal reaction ([`Finish::Done`] `✅` or [`Finish::Failed`] `❌`) onto
    /// `message_id` without removing the initial acknowledgment reaction. Waits on `message_id`'s
    /// reaction lock so any in-flight [`Self::react_instant_intent`] settles strictly first.
    /// [`Finish::Clear`] is a no-op because append-only terminal updates never issue removal calls.
    pub async fn react_append_finish(&self, message_id: &str, how: Finish) {
        if let Err(e) = self.react_append_finish_inner(message_id, how).await {
            tracing::warn!(message = message_id, "append reaction {}: {e}", how.state());
        }
    }

    async fn react_append_finish_inner(&self, message_id: &str, how: Finish) -> ChannelResult<()> {
        let kind = match how {
            Finish::Done => ReactionKind::Done,
            Finish::Failed => ReactionKind::Failed,
            Finish::Clear => {
                record_scope_reaction(
                    REACTION_SURFACE_CHANNEL,
                    how.state(),
                    ScopeReactionOutcome::Skipped,
                );
                return Ok(());
            }
        };
        let lock = self.reaction_locks().of(message_id);
        let _g = lock.lock().await;
        let t = match self.store().read(|r| target(r, message_id)) {
            Ok(Some(t)) => t,
            Ok(None) => {
                record_scope_reaction(
                    REACTION_SURFACE_CHANNEL,
                    how.state(),
                    ScopeReactionOutcome::Skipped,
                );
                return Ok(());
            }
            Err(err) => {
                tracing::warn!(
                    message = message_id,
                    "append reaction {} skipped on target read error: {err}",
                    how.state()
                );
                record_scope_reaction(
                    REACTION_SURFACE_CHANNEL,
                    how.state(),
                    ScopeReactionOutcome::Skipped,
                );
                return Ok(());
            }
        };
        let now = self.now();
        let target_ids = ReactionMessageRef {
            ws: &t.ws,
            space_id: &t.space,
            message_id,
        };
        if let Some((conn, _)) = &t.via
            && let (Some(bound), Some(locator)) = (self.drivers().get(conn), t.locator.as_ref())
        {
            return append_v2_terminal_locked(
                self.store(),
                AppendV2Terminal {
                    bound: &bound,
                    target_ids: Some(target_ids),
                    locator,
                    how,
                    idempotency_key: format!("scope-done:{message_id}:{}", how.state()),
                    require_existing_row: true,
                    now_ms: now,
                },
                || self.check_v2_reaction_gate(&t, conn, message_id, &bound, now, None),
            )
            .await;
        }
        let row = match self.store().read(|r| repo::get(r, message_id)) {
            Ok(Some(row)) if finish::allowed(&row.state, how) => row,
            Ok(_) => {
                record_scope_reaction(
                    REACTION_SURFACE_CHANNEL,
                    how.state(),
                    ScopeReactionOutcome::Skipped,
                );
                return Ok(());
            }
            Err(err) => {
                tracing::warn!(
                    message = message_id,
                    "append reaction {} skipped on chan_reactions read error: {err}",
                    how.state()
                );
                record_scope_reaction(
                    REACTION_SURFACE_CHANNEL,
                    how.state(),
                    ScopeReactionOutcome::Skipped,
                );
                return Ok(());
            }
        };
        let Some((conn, msg)) = &t.via else {
            record_scope_reaction(
                REACTION_SURFACE_CHANNEL,
                how.state(),
                ScopeReactionOutcome::Skipped,
            );
            return self.store().write(|w| {
                let Some(row) = repo::get(w, message_id)? else {
                    return Ok(());
                };
                if !finish::allowed(&row.state, how) {
                    return Ok(());
                }
                repo::save_result(
                    w,
                    message_id,
                    repo::Change {
                        id: row.reaction_id.as_deref(),
                        emoji: row.emoji.as_deref(),
                        as_user: row.as_user,
                        error: row.error.as_deref(),
                    },
                    Some(how.state()),
                    now,
                )?;
                channel_message_repo::emit(w, &t.ws, &t.space, message_id);
                Ok(())
            });
        };
        let (outcome, as_user) = match timed(self.reactor().add(self, &t.ws, conn, msg, kind)).await
        {
            Ok(added) => (
                AppendReactionOutcome::Appended {
                    emoji: added.emoji,
                    reaction_id: Some(added.reaction_id),
                },
                added.as_user,
            ),
            Err(reason) => (AppendReactionOutcome::Skipped { reason }, row.as_user),
        };
        if let AppendReactionOutcome::Skipped { reason } = &outcome {
            tracing::info!(
                message = message_id,
                "append reaction {} not added: {reason}",
                how.state()
            );
        }
        record_append_outcome(how, &outcome);
        persist_v2_append_outcome(self.store(), target_ids, how, as_user, &outcome, now)
    }

    /// Marks inbound `message_id` settled as `done` locally inside a single write transaction,
    /// keeping the initial instant reaction intact with zero provider calls (no removal and no
    /// terminal `✅`).
    pub(crate) async fn react_inline_settle_message(&self, message_id: &str) {
        let lock = self.reaction_locks().of(message_id);
        let _g = lock.lock().await;
        let now = self.now();
        if let Err(e) = self.store().write(|w| -> ChannelResult<()> {
            let (Some(t), Some(row)) = (target(w, message_id)?, repo::get(w, message_id)?) else {
                return Ok(());
            };
            if !finish::allowed(&row.state, Finish::Done) {
                return Ok(());
            }
            repo::save_result(
                w,
                message_id,
                repo::Change {
                    id: row.reaction_id.as_deref(),
                    emoji: row.emoji.as_deref(),
                    as_user: row.as_user,
                    error: row.error.as_deref(),
                },
                Some(Finish::Done.state()),
                now,
            )?;
            channel_message_repo::emit(w, &t.ws, &t.space, message_id);
            Ok(())
        }) {
            tracing::warn!(message = message_id, "inline reaction settle: {e}");
        }
    }

    /// Marks an inline owner command reply settled locally once outbound row `out_id` has been
    /// sent, keeping the initial instant reaction intact with zero provider calls (no removal and
    /// no terminal `✅`).
    pub async fn react_inline_answered(&self, out_id: &str) {
        let src = match self.store().read(|r| repo::answered_by(r, out_id)) {
            Ok(Some(m)) => m,
            Ok(None) => return,
            Err(e) => {
                tracing::warn!(out = out_id, "inline reaction lookup: {e}");
                return;
            }
        };
        self.react_inline_settle_message(&src).await;
    }

    /// Appends `❌` (`Finish::Failed`) without removing the initial instant reaction when an
    /// inline owner command reply permanently fails delivery.
    pub async fn react_inline_failed(&self, out_id: &str) {
        match self.store().read(|r| repo::answered_by(r, out_id)) {
            Ok(Some(m)) => self.react_append_finish(&m, Finish::Failed).await,
            Ok(None) => {}
            Err(e) => tracing::warn!(out = out_id, "inline failed reaction lookup: {e}"),
        }
    }

    /// Waits for any in-flight reaction call on `message_id` (such as [`Self::react_ack`]'s
    /// background provider call, whose lock is acquired before `react_ack` returns) to settle.
    pub async fn react_settled(&self, message_id: &str) {
        let lock = self.reaction_locks().of(message_id);
        let _g = lock.lock().await;
    }

    /// Records state `ack` for `message_id` (no reaction id yet); `None` when there is nothing to
    /// acknowledge (no target, or acknowledged already). The caller holds the message's reaction lock.
    fn ack_record(&self, message_id: &str) -> ChannelResult<Option<Target>> {
        let (t, row) = self.store().read(|r| {
            Ok::<_, crate::ChannelError>((target(r, message_id)?, repo::get(r, message_id)?))
        })?;
        // no connected identity: nobody to react as, nothing to record
        let Some(t) = t.filter(|t| t.via.is_some()) else {
            return Ok(None);
        };
        if self.store().read(|r| unasked_as_you(r, &t))? {
            return Ok(None);
        }
        if row.is_some_and(|r| r.state != "cleared") {
            return Ok(None);
        }
        let now = self.now();
        self.store().write(|w| -> ChannelResult<()> {
            repo::acknowledge(w, &t.ws, message_id, now)?;
            channel_message_repo::emit(w, &t.ws, &t.space, message_id);
            Ok(())
        })?;
        Ok(Some(t))
    }

    /// Puts the acknowledgement on at the provider and records its id (or the failure). The caller holds
    /// the message's reaction lock, so nothing takes it off before it is on.
    async fn ack_provider(&self, message_id: &str, t: &Target) -> ChannelResult<()> {
        let Some((conn, msg)) = &t.via else {
            return Ok(());
        };
        let added = timed(
            self.reactor()
                .add(self, &t.ws, conn, msg, ReactionKind::Ack),
        )
        .await;
        if let Err(e) = &added {
            tracing::info!(message = message_id, "ack reaction not added: {e}");
        }
        let now = self.now();
        self.store().write(|w| {
            let (id, emoji, as_user, error) = match &added {
                Ok(a) => (
                    Some(a.reaction_id.as_str()),
                    Some(a.emoji.as_str()),
                    a.as_user,
                    None,
                ),
                Err(e) => (None, None, false, Some(e.as_str())),
            };
            repo::save_result(
                w,
                message_id,
                repo::Change {
                    id,
                    emoji,
                    as_user,
                    error,
                },
                None,
                now,
            )?;
            channel_message_repo::emit(w, &t.ws, &t.space, message_id);
            Ok(())
        })
    }

    /// Ends the reaction of `message_id`: the acknowledgement comes off, “done” or “failed” goes on
    /// (nothing goes on for [`Finish::Clear`]). No-op for a message never acknowledged, or one
    /// already in that state; `done` is final (a later failure of something else does not undo it).
    pub async fn react_finish(&self, message_id: &str, how: Finish) {
        if let Err(e) = self.react_finish_inner(message_id, how).await {
            tracing::warn!(message = message_id, "reaction {}: {e}", how.state());
        }
    }

    async fn react_finish_inner(&self, message_id: &str, how: Finish) -> ChannelResult<()> {
        let lock = self.reaction_locks().of(message_id);
        let _g = lock.lock().await;
        let (t, row) = self.store().read(|r| {
            Ok::<_, crate::ChannelError>((target(r, message_id)?, repo::get(r, message_id)?))
        })?;
        let (Some(t), Some(row)) = (t, row) else {
            return Ok(());
        };
        if !finish::allowed(&row.state, how) {
            return Ok(());
        }
        let finished = self.finish_provider(message_id, how, &t, &row).await;
        let now = self.now();
        self.store().write(|w| {
            let change = repo::Change {
                id: finished.id.as_deref(),
                emoji: finished.emoji.as_deref(),
                as_user: finished.as_user,
                error: finished.error.as_deref(),
            };
            repo::save_result(w, message_id, change, Some(how.state()), now)?;
            channel_message_repo::emit(w, &t.ws, &t.space, message_id);
            Ok(())
        })
    }

    /// The outbound row `out_id` went out (`true`) or could not (`false`): the inbound message it
    /// answers turns done or failed.
    pub async fn react_answered(&self, out_id: &str, sent: bool) {
        let src = self.store().read(|r| repo::answered_by(r, out_id));
        match src {
            Ok(Some(m)) => {
                self.react_finish(&m, if sent { Finish::Done } else { Finish::Failed })
                    .await
            }
            Ok(None) => {}
            Err(e) => tracing::warn!(out = out_id, "reaction of the answer: {e}"),
        }
    }

    /// A draft answer you discarded: its message's acknowledgement comes off.
    pub async fn react_discarded(&self, out_id: &str) {
        if let Ok(Some(m)) = self
            .store()
            .read(|r| repo::discarded_answer_source(r, out_id))
        {
            self.react_finish(&m, Finish::Clear).await;
        }
    }

    /// The item made from a message ended: done when it finished, the acknowledgement comes off when
    /// it was dropped. Every inbound message the item came from (`links … from chan_message`).
    pub async fn react_item_ended(&self, ws: &str, item_id: &str, finished: bool) {
        let ids = self.store().read(|r| {
            let sources = steve_store::link_repo::channel_sources(r, ws, &[item_id])?;
            let messages: Vec<_> = sources.into_iter().map(|(_, id)| id).collect();
            repo::for_messages(r, &messages)
        });
        for m in ids.unwrap_or_default() {
            if finished {
                self.react_append_finish(&m, Finish::Done).await;
            } else {
                self.react_finish(&m, Finish::Clear).await;
            }
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::collections::BTreeMap;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use steve_channel_api::{
        ChannelDriver, ChannelErrorCode, EmojiRef, PrincipalKind, ReactionOp, ReactionValue,
        SemanticReaction,
    };
    use steve_flow::testkit::FakeCore;
    use steve_flow::{FlowSetup, LinearExecutor};
    use steve_modules::accounts::connections::{self, Connections, ConnectionsConfig};
    use steve_modules::testkit::{ME, TestEnv, WS, caller};
    use steve_modules::vault::Vault;
    use steve_modules::vault::keystore::FileKeyStore;
    use steve_store::channel_message_repo::reactions as repo;
    use steve_types::{ParticipationMode, ReactionIntent};
    use tempfile::TempDir;

    use crate::drivers::BoundDriver;
    use crate::fake::channel::FakeChannel;
    use crate::fake::v2::CapabilityProfile;
    use crate::outbound_v2::sender::tests::RecordingReactionDriver;
    use crate::{Channels, SpaceKind, spaces};

    use super::{
        AppendV2Terminal, Finish, ReactionMessageRef, ReactionSilenceInput, append_v2_terminal,
        check_silence_guard, persist_v2_instant_outcome,
    };

    #[derive(Default)]
    struct CaptureCounters(Mutex<BTreeMap<String, u64>>);

    impl CaptureCounters {
        fn get(&self, key: &str) -> u64 {
            *self.0.lock().unwrap().get(key).unwrap_or(&0)
        }

        fn keys(&self) -> Vec<String> {
            self.0.lock().unwrap().keys().cloned().collect()
        }
    }

    struct CounterHandle(Arc<CaptureCounters>, String);

    impl metrics::CounterFn for CounterHandle {
        fn increment(&self, value: u64) {
            *self.0.0.lock().unwrap().entry(self.1.clone()).or_default() += value;
        }
        fn absolute(&self, value: u64) {
            self.0.0.lock().unwrap().insert(self.1.clone(), value);
        }
    }

    struct LocalRecorder(Arc<CaptureCounters>);

    impl metrics::Recorder for LocalRecorder {
        fn describe_counter(
            &self,
            _: metrics::KeyName,
            _: Option<metrics::Unit>,
            _: metrics::SharedString,
        ) {
        }
        fn describe_gauge(
            &self,
            _: metrics::KeyName,
            _: Option<metrics::Unit>,
            _: metrics::SharedString,
        ) {
        }
        fn describe_histogram(
            &self,
            _: metrics::KeyName,
            _: Option<metrics::Unit>,
            _: metrics::SharedString,
        ) {
        }
        fn register_counter(
            &self,
            key: &metrics::Key,
            _: &metrics::Metadata<'_>,
        ) -> metrics::Counter {
            let mut labels: Vec<String> = key
                .labels()
                .map(|l| format!("{}={}", l.key(), l.value()))
                .collect();
            labels.sort();
            let id = format!("{}[{}]", key.name(), labels.join(","));
            metrics::Counter::from_arc(Arc::new(CounterHandle(self.0.clone(), id)))
        }
        fn register_gauge(&self, _: &metrics::Key, _: &metrics::Metadata<'_>) -> metrics::Gauge {
            metrics::Gauge::noop()
        }
        fn register_histogram(
            &self,
            _: &metrics::Key,
            _: &metrics::Metadata<'_>,
        ) -> metrics::Histogram {
            metrics::Histogram::noop()
        }
    }

    pub(crate) struct ReactionHarness {
        pub(crate) env: TestEnv,
        _keys: TempDir,
        pub(crate) ch: Channels,
        pub(crate) bot_conn: String,
        pub(crate) self_conn: String,
        pub(crate) bot_driver: Arc<RecordingReactionDriver>,
        pub(crate) self_driver: Arc<RecordingReactionDriver>,
    }

    pub(crate) async fn setup_harness() -> ReactionHarness {
        setup_harness_with_thread(None).await
    }

    async fn setup_harness_with_thread(
        thread: Option<Arc<dyn crate::conversations::Thread>>,
    ) -> ReactionHarness {
        let core = Arc::new(FakeCore::default());
        let flow_setup = FlowSetup::new(core);
        let env = TestEnv::new(|r| {
            flow_setup.register(r);
            connections::register(r);
        });
        let keys = tempfile::tempdir().expect("tempdir");
        let vault = Vault::new(
            env.store().clone(),
            Arc::new(FileKeyStore::open(keys.path()).expect("keystore")),
        );
        let fake = Arc::new(FakeChannel::new());
        let conns = Connections::builder(
            env.modules.clone(),
            vault,
            ConnectionsConfig::new(Vec::new(), true, |_| None),
        )
        .provider(fake.clone())
        .build();
        let flow = flow_setup
            .connections(conns.clone())
            .build(env.modules.clone(), Arc::new(LinearExecutor));
        let mut builder = Channels::builder(env.modules.clone(), conns, Arc::new(flow.clone()))
            .adapter(fake.clone())
            .flow(flow);
        if let Some(t) = thread {
            builder = builder.thread(t);
        }
        let ch = builder.build();
        let (self_conn, _) =
            FakeChannel::seed_connection(env.store(), &caller(WS, ME), Some("upx")).expect("self");
        let (bot_conn, _) =
            FakeChannel::seed_bot_connection(env.store(), &caller(WS, ME), "uoncall", "值班小运")
                .expect("bot");
        let _ =
            FakeChannel::seed_bot_connection(env.store(), &caller(WS, ME), "uotherbot", "其他助手")
                .expect("other bot");
        fake.space(
            "C_OPS",
            "运维群",
            SpaceKind::Group,
            false,
            &[("ulilei", "李雷"), ("uotherbot", "其他助手")],
        );
        fake.space(
            "C_SELF",
            "个人群",
            SpaceKind::Group,
            false,
            &[("ulilei", "李雷")],
        );
        let now = ch.now();
        env.store()
            .write(|tx| {
                spaces::locate_or_create(
                    tx,
                    &spaces::NewSpace {
                        ws: WS,
                        system_id: FakeChannel::SYSTEM,
                        connection_id: &bot_conn,
                        kind: SpaceKind::Group,
                        external_id: "C_OPS",
                        name: "运维群",
                        member_count: 0,
                        bot_count: None,
                        membership_verified_conn: None,
                        has_external: false,
                        participation_mode: ParticipationMode::Active,
                        now,
                        platform: Some(FakeChannel::SYSTEM),
                    },
                )?;
                spaces::locate_or_create(
                    tx,
                    &spaces::NewSpace {
                        ws: WS,
                        system_id: FakeChannel::SYSTEM,
                        connection_id: &self_conn,
                        kind: SpaceKind::Group,
                        external_id: "C_SELF",
                        name: "个人群",
                        member_count: 0,
                        bot_count: None,
                        membership_verified_conn: None,
                        has_external: false,
                        participation_mode: ParticipationMode::Active,
                        now,
                        platform: Some(FakeChannel::SYSTEM),
                    },
                )
            })
            .expect("seed spaces");

        let bot_driver = Arc::new(RecordingReactionDriver::new(CapabilityProfile::FullBot));
        let bot_hello = bot_driver.hello().await.expect("bot hello");
        ch.drivers().register_bound(Arc::new(BoundDriver::new(
            &bot_conn,
            bot_driver.clone(),
            bot_hello,
        )));

        let self_driver = Arc::new(RecordingReactionDriver::new(
            CapabilityProfile::DelegatedUser,
        ));
        let self_hello = self_driver.hello().await.expect("self hello");
        ch.drivers().register_bound(Arc::new(BoundDriver::new(
            &self_conn,
            self_driver.clone(),
            self_hello,
        )));

        ReactionHarness {
            env,
            _keys: keys,
            ch,
            bot_conn,
            self_conn,
            bot_driver,
            self_driver,
        }
    }

    fn run_with_metrics<F, Fut>(f: F) -> Arc<CaptureCounters>
    where
        F: FnOnce(Arc<CaptureCounters>) -> Fut,
        Fut: std::future::Future<Output = ()>,
    {
        let counters = Arc::new(CaptureCounters::default());
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("current-thread runtime");
        metrics::with_local_recorder(&LocalRecorder(counters.clone()), || {
            rt.block_on(f(counters.clone()));
        });
        counters
    }

    #[test]
    fn instant_intent_acquires_lock_dispatches_async_and_orders_append_finish() {
        let counters = run_with_metrics(|_| async {
            let h = setup_harness().await;
            let inbound =
                h.ch.on_message(
                    WS,
                    &h.bot_conn,
                    FakeChannel::message("C_OPS", "m_order", "ulilei", "帮我改一下配置"),
                )
                .await
                .expect("ingest");
            let (started_rx, release_tx) = h.bot_driver.gate_next_reaction();

            // Must return immediately after grabbing the lock while provider RPC is paused.
            h.ch.react_instant_intent(&inbound.message_id, ReactionIntent::Action)
                .await;
            tokio::time::timeout(Duration::from_secs(2), started_rx)
                .await
                .expect("instant reaction dispatched in background")
                .expect("gate sender alive");

            let ack_row = h
                .env
                .store()
                .read(|r| repo::get(r, &inbound.message_id))
                .expect("read ack")
                .expect("ack row persisted before provider reply");
            assert_eq!(ack_row.state, "ack");

            let finish_task = {
                let ch = h.ch.clone();
                let mid = inbound.message_id.clone();
                tokio::spawn(async move {
                    ch.react_append_finish(&mid, Finish::Done).await;
                })
            };
            for _ in 0..8 {
                tokio::task::yield_now().await;
            }
            assert_eq!(
                h.bot_driver.recorded().len(),
                1,
                "terminal append must wait for in-flight instant reaction lock"
            );

            let _ = release_tx.send(());
            tokio::time::timeout(Duration::from_secs(2), finish_task)
                .await
                .expect("finish task completes")
                .expect("finish task join");

            let calls = h.bot_driver.recorded();
            assert_eq!(calls.len(), 2);
            assert!(calls.iter().all(|c| c.op == ReactionOp::Add));
            assert_eq!(
                calls[0].reaction,
                ReactionValue::Emoji {
                    emoji: EmojiRef::unicode("👌"),
                }
            );
            assert_eq!(
                calls[1].reaction,
                ReactionValue::Semantic {
                    semantic: SemanticReaction::Done,
                }
            );
            let final_row = h
                .env
                .store()
                .read(|r| repo::get(r, &inbound.message_id))
                .expect("read done")
                .expect("done row");
            assert_eq!(final_row.state, "done");
        });
        assert_eq!(
            counters.get("steve_scope_reaction_total[intent=action,outcome=sent,surface=channel]"),
            1
        );
        assert_eq!(
            counters.get(
                "steve_scope_reaction_total[intent=done,outcome=appended_done,surface=channel]"
            ),
            1
        );
    }

    #[test]
    fn instant_intent_records_fallback_ack_metric_when_emoji_rejected() {
        let counters = run_with_metrics(|_| async {
            let h = setup_harness().await;
            h.bot_driver
                .set_reject_emoji(Some(ChannelErrorCode::UnsupportedContent));
            let inbound =
                h.ch.on_message(
                    WS,
                    &h.bot_conn,
                    FakeChannel::message("C_OPS", "m_fb", "ulilei", "这是真的吗？不太确定"),
                )
                .await
                .expect("ingest");
            h.ch.react_instant_intent(&inbound.message_id, ReactionIntent::Questioning)
                .await;
            h.ch.react_settled(&inbound.message_id).await;

            let calls = h.bot_driver.recorded();
            assert_eq!(calls.len(), 2);
            assert!(calls.iter().all(|c| c.op == ReactionOp::Add));
            assert_ne!(calls[0].idempotency_key, calls[1].idempotency_key);
            assert_eq!(
                calls[0].reaction,
                ReactionValue::Emoji {
                    emoji: EmojiRef::unicode("🤔"),
                }
            );
            assert_eq!(
                calls[1].reaction,
                ReactionValue::Semantic {
                    semantic: SemanticReaction::Ack,
                }
            );
        });
        assert_eq!(
            counters.get(
                "steve_scope_reaction_total[intent=questioning,outcome=fallback_ack,surface=channel]"
            ),
            1
        );
        assert!(counters.keys().iter().all(|k| !k.contains("downgrad")));
    }

    #[test]
    fn inline_answered_keeps_initial_emoji_and_failed_appends_without_remove() {
        let counters = run_with_metrics(|_| async {
            let h = setup_harness().await;
            let m1 =
                h.ch.on_message(
                    WS,
                    &h.bot_conn,
                    FakeChannel::message("C_OPS", "m_inline_ok", "ulilei", "看下状态"),
                )
                .await
                .expect("m1");
            let out1 =
                h.ch.on_message(
                    WS,
                    &h.bot_conn,
                    FakeChannel::message("C_OPS", "m_out_1", "ulilei", "reply placeholder 1"),
                )
                .await
                .expect("out1");
            h.ch.react_instant_intent(&m1.message_id, ReactionIntent::Inspect)
                .await;
            h.ch.react_settled(&m1.message_id).await;
            let before = h
                .env
                .store()
                .read(|r| repo::get(r, &m1.message_id))
                .expect("read before")
                .expect("before row");
            h.env
                .store()
                .write(|w| repo::expect_answer(w, &m1.message_id, &out1.message_id))
                .expect("bind out1");

            h.ch.react_inline_answered(&out1.message_id).await;
            assert_eq!(
                h.bot_driver.recorded().len(),
                1,
                "inline reply completion must not remove the initial emoji or append done"
            );
            let after = h
                .env
                .store()
                .read(|r| repo::get(r, &m1.message_id))
                .expect("read after")
                .expect("after row");
            assert_eq!(after.state, "done");
            assert_eq!(after.reaction_id, before.reaction_id);
            assert_eq!(after.emoji, before.emoji);

            let m2 =
                h.ch.on_message(
                    WS,
                    &h.bot_conn,
                    FakeChannel::message("C_OPS", "m_inline_fail", "ulilei", "帮我发一下"),
                )
                .await
                .expect("m2");
            let out2 =
                h.ch.on_message(
                    WS,
                    &h.bot_conn,
                    FakeChannel::message("C_OPS", "m_out_2", "ulilei", "reply placeholder 2"),
                )
                .await
                .expect("out2");
            h.ch.react_instant_intent(&m2.message_id, ReactionIntent::Action)
                .await;
            h.ch.react_settled(&m2.message_id).await;
            h.env
                .store()
                .write(|w| repo::expect_answer(w, &m2.message_id, &out2.message_id))
                .expect("bind out2");

            h.ch.react_inline_failed(&out2.message_id).await;
            let m3 =
                h.ch.on_message(
                    WS,
                    &h.bot_conn,
                    FakeChannel::message("C_OPS", "m_clear_noop", "ulilei", "谢谢"),
                )
                .await
                .expect("m3");
            h.ch.react_instant_intent(&m3.message_id, ReactionIntent::Thanks)
                .await;
            h.ch.react_settled(&m3.message_id).await;
            h.ch.react_append_finish(&m3.message_id, Finish::Clear)
                .await;

            let calls = h.bot_driver.recorded();
            assert_eq!(calls.len(), 4);
            assert!(calls.iter().all(|c| c.op == ReactionOp::Add));
            assert_eq!(
                calls[2].reaction,
                ReactionValue::Semantic {
                    semantic: SemanticReaction::Failed,
                }
            );
            let m2_row = h
                .env
                .store()
                .read(|r| repo::get(r, &m2.message_id))
                .expect("read m2")
                .expect("m2 row");
            assert_eq!(m2_row.state, "failed");
            let m3_row = h
                .env
                .store()
                .read(|r| repo::get(r, &m3.message_id))
                .expect("read m3")
                .expect("m3 row");
            assert_eq!(m3_row.state, "ack");
        });
        assert_eq!(
            counters.get(
                "steve_scope_reaction_total[intent=failed,outcome=appended_failed,surface=channel]"
            ),
            1
        );
        assert_eq!(
            counters
                .get("steve_scope_reaction_total[intent=cleared,outcome=skipped,surface=channel]"),
            1
        );
        assert_eq!(
            counters.get(
                "steve_scope_reaction_total[intent=done,outcome=appended_done,surface=channel]"
            ),
            0
        );
    }

    #[test]
    fn silence_guards_emit_zero_reactions_and_record_silent_guard() {
        let counters = run_with_metrics(|_| async {
            assert!(!check_silence_guard(
                ReactionSilenceInput {
                    is_bot_notice: true,
                    acknowledge: true,
                    requester_kind: PrincipalKind::Human,
                    is_proposed: false,
                },
                ReactionIntent::Greeting,
            ));
            assert!(!check_silence_guard(
                ReactionSilenceInput {
                    is_bot_notice: false,
                    acknowledge: false,
                    requester_kind: PrincipalKind::Human,
                    is_proposed: false,
                },
                ReactionIntent::Inspect,
            ));
            assert!(!check_silence_guard(
                ReactionSilenceInput {
                    is_bot_notice: false,
                    acknowledge: true,
                    requester_kind: PrincipalKind::Bot,
                    is_proposed: false,
                },
                ReactionIntent::Action,
            ));
            assert!(!check_silence_guard(
                ReactionSilenceInput {
                    is_bot_notice: false,
                    acknowledge: true,
                    requester_kind: PrincipalKind::System,
                    is_proposed: false,
                },
                ReactionIntent::Action,
            ));
            assert!(!check_silence_guard(
                ReactionSilenceInput {
                    is_bot_notice: false,
                    acknowledge: true,
                    requester_kind: PrincipalKind::Human,
                    is_proposed: true,
                },
                ReactionIntent::Questioning,
            ));
            assert!(check_silence_guard(
                ReactionSilenceInput {
                    is_bot_notice: false,
                    acknowledge: true,
                    requester_kind: PrincipalKind::Human,
                    is_proposed: false,
                },
                ReactionIntent::Approve,
            ));
            assert!(check_silence_guard(
                ReactionSilenceInput {
                    is_bot_notice: false,
                    acknowledge: true,
                    requester_kind: PrincipalKind::ExternalGuest,
                    is_proposed: false,
                },
                ReactionIntent::Thanks,
            ));

            let h = setup_harness().await;
            let bot_msg =
                h.ch.on_message(
                    WS,
                    &h.bot_conn,
                    FakeChannel::message("C_OPS", "m_from_bot", "uotherbot", "ok"),
                )
                .await
                .expect("bot msg");
            h.ch.react_instant_intent(&bot_msg.message_id, ReactionIntent::Approve)
                .await;
            h.ch.react_settled(&bot_msg.message_id).await;

            let unasked_msg =
                h.ch.on_message(
                    WS,
                    &h.self_conn,
                    FakeChannel::message("C_SELF", "m_other_human", "ulilei", "谢谢"),
                )
                .await
                .expect("unasked msg");
            h.ch.react_instant_intent(&unasked_msg.message_id, ReactionIntent::Thanks)
                .await;
            h.ch.react_settled(&unasked_msg.message_id).await;

            assert!(h.bot_driver.recorded().is_empty());
            assert!(h.self_driver.recorded().is_empty());
            assert!(
                h.env
                    .store()
                    .read(|r| repo::get(r, &bot_msg.message_id))
                    .expect("read bot")
                    .is_none()
            );
            assert!(
                h.env
                    .store()
                    .read(|r| repo::get(r, &unasked_msg.message_id))
                    .expect("read unasked")
                    .is_none()
            );
        });
        assert_eq!(
            counters.get(
                "steve_scope_reaction_total[intent=greeting,outcome=silent_guard,surface=channel]"
            ),
            1
        );
        assert_eq!(
            counters.get(
                "steve_scope_reaction_total[intent=inspect,outcome=silent_guard,surface=channel]"
            ),
            1
        );
        assert_eq!(
            counters.get(
                "steve_scope_reaction_total[intent=action,outcome=silent_guard,surface=channel]"
            ),
            2
        );
        assert_eq!(
            counters.get(
                "steve_scope_reaction_total[intent=questioning,outcome=silent_guard,surface=channel]"
            ),
            1
        );
        assert_eq!(
            counters.get(
                "steve_scope_reaction_total[intent=approve,outcome=silent_guard,surface=channel]"
            ),
            1
        );
        assert_eq!(
            counters.get(
                "steve_scope_reaction_total[intent=thanks,outcome=silent_guard,surface=channel]"
            ),
            1
        );
    }

    #[test]
    fn v2_reactions_enforce_hub_write_gate_and_owner_command_off_precedence() {
        let counters = run_with_metrics(|_| async {
            let h = setup_harness().await;
            let self_msg =
                h.ch.on_message(
                    WS,
                    &h.self_conn,
                    FakeChannel::message("C_SELF", "m_gate_cap", "upx", "看下日志"),
                )
                .await
                .expect("self msg");
            let now = h.ch.now();

            // 1. Disabling `msg.send_as_user` blocks instant and append v2 reactions (0 RPCs).
            h.env
                .store()
                .write(|w| {
                    let mut row = steve_store::Connections(w).get(&h.self_conn)?.unwrap();
                    row.disabled_caps
                        .push(crate::spaces::SEND_AS_USER_CAP.into());
                    steve_store::Connections(w).update(&row, now + 1)
                })
                .expect("disable send_as_user");
            h.ch.react_instant_intent(&self_msg.message_id, ReactionIntent::Inspect)
                .await;
            h.ch.react_settled(&self_msg.message_id).await;
            h.ch.react_append_finish(&self_msg.message_id, Finish::Failed)
                .await;
            assert!(h.self_driver.recorded().is_empty());

            // Re-enable `msg.send_as_user`; flip `C_SELF` to `ParticipationMode::Off`.
            h.env
                .store()
                .write(|w| {
                    let mut row = steve_store::Connections(w).get(&h.self_conn)?.unwrap();
                    row.disabled_caps.clear();
                    steve_store::Connections(w).update(&row, now + 2)?;
                    steve_store::channel_spaces::preferences::set_participation_mode(
                        w,
                        &self_msg.space_id,
                        ParticipationMode::Off,
                        true,
                        1,
                        now + 2,
                    )
                })
                .expect("reenable and set off");

            let non_cmd =
                h.ch.on_message(
                    WS,
                    &h.self_conn,
                    FakeChannel::message("C_SELF", "m_gate_off_plain", "upx", "普通消息"),
                )
                .await
                .expect("non cmd");
            h.ch.react_instant_intent(&non_cmd.message_id, ReactionIntent::Inspect)
                .await;
            h.ch.react_settled(&non_cmd.message_id).await;
            assert!(
                h.self_driver.recorded().is_empty(),
                "non-command message on Mode::Own must stay blocked under ParticipationMode::Off"
            );

            let owner_cmd =
                h.ch.on_message(
                    WS,
                    &h.self_conn,
                    FakeChannel::message("C_SELF", "m_gate_off_cmd", "upx", "/bot 改一下配置"),
                )
                .await
                .expect("owner cmd");
            steve_store::testkit::channels::seed::connections::set_channel_trigger(
                h.env.store(),
                &serde_json::json!({
                    "on": true,
                    "words": ["/bot"],
                    "where": [owner_cmd.space_id],
                    "mark": true
                })
                .to_string(),
                &h.self_conn,
            )
            .expect("trigger");
            h.ch.react_instant_intent(&owner_cmd.message_id, ReactionIntent::Action)
                .await;
            h.ch.react_settled(&owner_cmd.message_id).await;
            assert_eq!(
                h.self_driver.recorded().len(),
                1,
                "authorized owner trigger on Mode::Own must bypass ParticipationMode::Off"
            );

            // 2. Paused bot connection emits 0 RPCs.
            h.env
                .store()
                .write(|w| {
                    let mut row = steve_store::Connections(w).get(&h.bot_conn)?.unwrap();
                    row.status = "paused".into();
                    steve_store::Connections(w).update(&row, now + 3)
                })
                .expect("pause bot");
            let bot_paused =
                h.ch.on_message(
                    WS,
                    &h.bot_conn,
                    FakeChannel::message("C_OPS", "m_gate_paused", "ulilei", "看下状态"),
                )
                .await
                .expect("bot paused");
            h.ch.react_instant_intent(&bot_paused.message_id, ReactionIntent::Inspect)
                .await;
            h.ch.react_settled(&bot_paused.message_id).await;
            assert!(h.bot_driver.recorded().is_empty());

            // 3. Config `write_policy = "forbidden"` emits 0 RPCs on both instant and append calls.
            h.env
                .store()
                .write(|w| {
                    let mut row = steve_store::Connections(w).get(&h.bot_conn)?.unwrap();
                    row.status = "ok".into();
                    row.config["write_policy"] = serde_json::json!("forbidden");
                    steve_store::Connections(w).update(&row, now + 4)
                })
                .expect("forbid write_policy");
            let bot_forbidden =
                h.ch.on_message(
                    WS,
                    &h.bot_conn,
                    FakeChannel::message("C_OPS", "m_gate_forbidden", "ulilei", "看下状态"),
                )
                .await
                .expect("bot forbidden");
            h.ch.react_instant_intent(&bot_forbidden.message_id, ReactionIntent::Inspect)
                .await;
            h.ch.react_settled(&bot_forbidden.message_id).await;
            h.ch.react_append_finish(&bot_forbidden.message_id, Finish::Done)
                .await;
            assert!(h.bot_driver.recorded().is_empty());
        });
        assert_eq!(
            counters.get("steve_scope_reaction_total[intent=action,outcome=sent,surface=channel]"),
            1
        );
        assert_eq!(
            counters
                .get("steve_scope_reaction_total[intent=inspect,outcome=skipped,surface=channel]"),
            4
        );
        assert_eq!(
            counters
                .get("steve_scope_reaction_total[intent=failed,outcome=skipped,surface=channel]"),
            1
        );
        assert_eq!(
            counters.get("steve_scope_reaction_total[intent=done,outcome=skipped,surface=channel]"),
            1
        );
    }

    #[test]
    fn on_command_starts_turn_without_waiting_for_blocked_reaction_rpc() {
        struct NotifyThread(Mutex<Option<tokio::sync::oneshot::Sender<()>>>);
        impl crate::conversations::Thread for NotifyThread {
            fn say(
                &self,
                _ws: &str,
                _turn: crate::conversations::Turn,
            ) -> Result<crate::conversations::SayReceipt, String> {
                if let Some(tx) = self.0.lock().unwrap().take() {
                    let _ = tx.send(());
                }
                Ok(crate::conversations::SayReceipt {
                    message_id: "msg_turn_1".into(),
                    duplicate: false,
                    in_flight_duplicate: false,
                })
            }
        }

        let _counters = run_with_metrics(|_| async {
            let (turn_tx, turn_rx) = tokio::sync::oneshot::channel();
            let thread = Arc::new(NotifyThread(Mutex::new(Some(turn_tx))));
            let h = setup_harness_with_thread(Some(thread)).await;
            let inbound =
                h.ch.on_message(
                    WS,
                    &h.self_conn,
                    FakeChannel::message("C_SELF", "m_cmd_async", "upx", "/bot 帮我改一下超时"),
                )
                .await
                .expect("ingest cmd");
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
            let (rx_started, rx_release) = h.self_driver.gate_next_reaction();
            let cmd_task = {
                let ch = h.ch.clone();
                let conn = h.self_conn.clone();
                let inbound = inbound.clone();
                tokio::spawn(async move { ch.on_command(WS, &conn, &inbound).await })
            };
            tokio::time::timeout(Duration::from_secs(1), rx_started)
                .await
                .expect("instant reaction dispatched in background")
                .expect("rx started sender alive");
            tokio::time::timeout(Duration::from_secs(1), turn_rx)
                .await
                .expect("main turn must start while instant reaction RPC is still blocked")
                .expect("turn sender alive");
            let _ = rx_release.send(());
            let resp = tokio::time::timeout(Duration::from_secs(2), cmd_task)
                .await
                .expect("on_command joins")
                .expect("join ok")
                .expect("on_command ok");
            assert!(resp.is_some());
            h.ch.react_settled(&inbound.message_id).await;
            let calls = h.self_driver.recorded();
            assert_eq!(calls.len(), 1);
            assert_eq!(calls[0].op, ReactionOp::Add);
            assert_eq!(
                calls[0].reaction,
                ReactionValue::Emoji {
                    emoji: EmojiRef::unicode("👌"),
                }
            );
        });
    }

    #[test]
    fn append_v2_terminal_skips_when_already_done_and_instant_persist_preserves_terminal() {
        let counters = run_with_metrics(|_| async {
            let h = setup_harness().await;
            let m1 =
                h.ch.on_message(
                    WS,
                    &h.bot_conn,
                    FakeChannel::message("C_OPS", "m_dedupe", "ulilei", "修一下"),
                )
                .await
                .expect("m1");
            let out1 =
                h.ch.on_message(
                    WS,
                    &h.bot_conn,
                    FakeChannel::message("C_OPS", "m_dedupe_out", "ulilei", "reply"),
                )
                .await
                .expect("out1");
            h.ch.react_instant_intent(&m1.message_id, ReactionIntent::Action)
                .await;
            h.ch.react_settled(&m1.message_id).await;
            h.env
                .store()
                .write(|w| repo::expect_answer(w, &m1.message_id, &out1.message_id))
                .expect("bind");
            h.ch.react_append_finish(&m1.message_id, Finish::Done).await;
            let settled = h
                .env
                .store()
                .read(|r| repo::get(r, &m1.message_id))
                .unwrap()
                .unwrap();
            assert_eq!(settled.state, "done");
            assert_eq!(settled.answer_id.as_deref(), Some(out1.message_id.as_str()));

            // P1-4: single-tx guard prevents resetting terminal `"done"` back to `"ack"` or wiping `answer_id`.
            persist_v2_instant_outcome(
                h.env.store(),
                ReactionMessageRef {
                    ws: WS,
                    space_id: &m1.space_id,
                    message_id: &m1.message_id,
                },
                false,
                &crate::outbound_v2::EmojiReactionOutcome::EmojiSent {
                    emoji: "👀".into(),
                    reaction_id: Some("rx_stale".into()),
                },
                h.ch.now() + 10,
            )
            .expect("persist_v2_instant_outcome");
            let after_instant = h
                .env
                .store()
                .read(|r| repo::get(r, &m1.message_id))
                .unwrap()
                .unwrap();
            assert_eq!(after_instant.state, "done");
            assert_eq!(
                after_instant.answer_id.as_deref(),
                Some(out1.message_id.as_str())
            );

            // P0-1: shared helper checks `finish::allowed` under lock before sending a second Done RPC.
            let bound = h.ch.drivers().get(&h.bot_conn).expect("bound");
            let loc = steve_channel_api::MessageLocator::from_platform(
                steve_channel_api::RemoteSpaceId::new("C_OPS"),
                steve_channel_api::PlatformMessageId::from("m_dedupe"),
            );
            append_v2_terminal(
                h.env.store(),
                h.ch.reaction_locks(),
                AppendV2Terminal {
                    bound: &bound,
                    target_ids: Some(ReactionMessageRef {
                        ws: WS,
                        space_id: &m1.space_id,
                        message_id: &m1.message_id,
                    }),
                    locator: &loc,
                    how: Finish::Done,
                    idempotency_key: "ta-done:task_1:completed".into(),
                    require_existing_row: false,
                    now_ms: h.ch.now() + 20,
                },
                || Ok(()),
            )
            .await
            .expect("append skipped");
            assert_eq!(h.bot_driver.recorded().len(), 2);

            // Missing row: `require_existing_row = true` skips; `false` appends once.
            let m2 =
                h.ch.on_message(
                    WS,
                    &h.bot_conn,
                    FakeChannel::message("C_OPS", "m_norow", "ulilei", "修一下"),
                )
                .await
                .expect("m2");
            let loc2 = steve_channel_api::MessageLocator::from_platform(
                steve_channel_api::RemoteSpaceId::new("C_OPS"),
                steve_channel_api::PlatformMessageId::from("m_norow"),
            );
            append_v2_terminal(
                h.env.store(),
                h.ch.reaction_locks(),
                AppendV2Terminal {
                    bound: &bound,
                    target_ids: Some(ReactionMessageRef {
                        ws: WS,
                        space_id: &m2.space_id,
                        message_id: &m2.message_id,
                    }),
                    locator: &loc2,
                    how: Finish::Done,
                    idempotency_key: "scope-done:m_norow:done".into(),
                    require_existing_row: true,
                    now_ms: h.ch.now() + 30,
                },
                || Ok(()),
            )
            .await
            .expect("require row skip");
            assert_eq!(h.bot_driver.recorded().len(), 2);
            append_v2_terminal(
                h.env.store(),
                h.ch.reaction_locks(),
                AppendV2Terminal {
                    bound: &bound,
                    target_ids: Some(ReactionMessageRef {
                        ws: WS,
                        space_id: &m2.space_id,
                        message_id: &m2.message_id,
                    }),
                    locator: &loc2,
                    how: Finish::Done,
                    idempotency_key: "ta-done:task_2:completed".into(),
                    require_existing_row: false,
                    now_ms: h.ch.now() + 40,
                },
                || Ok(()),
            )
            .await
            .expect("optional row append");
            assert_eq!(h.bot_driver.recorded().len(), 3);
        });
        assert_eq!(
            counters.get(
                "steve_scope_reaction_total[intent=done,outcome=appended_done,surface=channel]"
            ),
            2
        );
        assert_eq!(
            counters.get("steve_scope_reaction_total[intent=done,outcome=skipped,surface=channel]"),
            2
        );
    }

    #[tokio::test]
    async fn is_non_human_message_sender_flags_system_and_bot_but_not_human() {
        let h = setup_harness().await;
        h.env
            .store()
            .write(|w| {
                let org = w.contacts().own_org(WS)?.expect("own org");
                steve_store::Accounts(w).insert(
                    WS,
                    &steve_store::account_rows::NewAccount {
                        system_id: FakeChannel::SYSTEM.into(),
                        family: "slack_user".into(),
                        party_id: org.id,
                        kind: "system".into(),
                        handle: "usys".into(),
                        handle_display: "usys".into(),
                        display_name: "System".into(),
                        verified: true,
                        confidence: 1.0,
                        source: "test".into(),
                        source_label: String::new(),
                    },
                )
            })
            .expect("seed system account");
        let sys_msg =
            h.ch.on_message(
                WS,
                &h.bot_conn,
                FakeChannel::message("C_OPS", "m_sys", "usys", "automated notice"),
            )
            .await
            .expect("sys msg");
        let bot_msg =
            h.ch.on_message(
                WS,
                &h.bot_conn,
                FakeChannel::message("C_OPS", "m_bot_chk", "uotherbot", "bot notice"),
            )
            .await
            .expect("bot msg");
        let human_msg =
            h.ch.on_message(
                WS,
                &h.bot_conn,
                FakeChannel::message("C_OPS", "m_human_chk", "ulilei", "hi"),
            )
            .await
            .expect("human msg");
        h.env
            .store()
            .read(|r| {
                assert!(!crate::membership::is_bot_message_sender(
                    r,
                    WS,
                    &sys_msg.message_id
                )?);
                assert!(crate::membership::is_non_human_message_sender(
                    r,
                    WS,
                    &sys_msg.message_id
                )?);
                assert!(crate::membership::is_non_human_message_sender(
                    r,
                    WS,
                    &bot_msg.message_id
                )?);
                assert!(!crate::membership::is_non_human_message_sender(
                    r,
                    WS,
                    &human_msg.message_id
                )?);
                Ok::<(), crate::ChannelError>(())
            })
            .expect("checks");
    }

    #[tokio::test]
    async fn scope_turn_instant_reaction_persists_emoji_fallback_silence_failure_and_own_gate() {
        use steve_channel_api::{ChannelError, ErrorScope, RetryDirective};
        use steve_store::conversation_scopes::{self, NewScopeTurn, OpenScope, TurnRouteKind};
        use steve_types::ConversationScopeRef;

        let h = setup_harness().await;
        let now = h.ch.now();
        let scope_ref = ConversationScopeRef::web_topic(WS, "scope_rx_test");
        let scope = h
            .env
            .store()
            .write(|w| {
                conversation_scopes::open_or_get(
                    w,
                    &OpenScope {
                        scope_ref: &scope_ref,
                        title: Some("Scope Rx"),
                        connection_id: None,
                        owner_user_id: ME,
                        parent_scope_hash: None,
                        tool_scope: None,
                        now_ms: now,
                    },
                )
            })
            .expect("open scope")
            .scope;
        let mk_turn = |mid: &str, ext: &str, ts: i64| {
            h.env
                .store()
                .write(|w| {
                    conversation_scopes::enqueue_turn(
                        w,
                        WS,
                        &NewScopeTurn {
                            scope_hash: &scope.scope_hash,
                            generation: 0,
                            turn_seq: None,
                            trigger_message_id: mid,
                            trigger_external_id: Some(ext),
                            route_kind: TurnRouteKind::Answer,
                            target_item_id: None,
                            reaction_emoji: None,
                            now_ms: ts,
                        },
                    )
                })
                .expect("enqueue turn")
        };

        // 1. EmojiSent persists the actual applied unicode emoji onto `conversation_scope_turns`.
        let m_sent =
            h.ch.on_message(
                WS,
                &h.bot_conn,
                FakeChannel::message("C_OPS", "m_srx_sent", "ulilei", "修一下配置"),
            )
            .await
            .expect("m_sent");
        let t_sent = mk_turn(&m_sent.message_id, "m_srx_sent", now + 1);
        h.ch.react_instant_intent_for_scope_turn(
            &m_sent.message_id,
            WS,
            &h.bot_conn,
            &t_sent.id,
            ReactionIntent::Action,
        )
        .await;
        h.ch.react_settled(&m_sent.message_id).await;
        let saved_sent = h
            .env
            .store()
            .read(|r| conversation_scopes::get_turn(r, WS, &t_sent.id))
            .expect("get t_sent")
            .expect("t_sent row");
        assert_eq!(
            saved_sent.reaction_emoji.as_deref(),
            Some(ReactionIntent::Action.emoji())
        );

        // 2. FallbackAck records the applied fallback emoji, not the rejected initial emoji.
        h.bot_driver
            .set_reject_emoji(Some(ChannelErrorCode::UnsupportedContent));
        let m_fb =
            h.ch.on_message(
                WS,
                &h.bot_conn,
                FakeChannel::message("C_OPS", "m_srx_fb", "ulilei", "真的吗？"),
            )
            .await
            .expect("m_fb");
        let t_fb = mk_turn(&m_fb.message_id, "m_srx_fb", now + 2);
        h.ch.react_instant_intent_for_scope_turn(
            &m_fb.message_id,
            WS,
            &h.bot_conn,
            &t_fb.id,
            ReactionIntent::Questioning,
        )
        .await;
        h.ch.react_settled(&m_fb.message_id).await;
        let fb_rx_row = h
            .env
            .store()
            .read(|r| repo::get(r, &m_fb.message_id))
            .expect("get fb rx")
            .expect("fb rx row");
        let saved_fb = h
            .env
            .store()
            .read(|r| conversation_scopes::get_turn(r, WS, &t_fb.id))
            .expect("get t_fb")
            .expect("t_fb row");
        assert!(fb_rx_row.emoji.is_some());
        assert_eq!(saved_fb.reaction_emoji, fb_rx_row.emoji);
        assert_ne!(
            saved_fb.reaction_emoji.as_deref(),
            Some(ReactionIntent::Questioning.emoji())
        );

        // 3. Non-fallback provider failure leaves `reaction_emoji` as NULL.
        h.bot_driver
            .set_reject_emoji_error(Some(ChannelError::simple(
                ChannelErrorCode::RateLimited,
                RetryDirective::Never,
                ErrorScope::Connection,
            )));
        let m_fail =
            h.ch.on_message(
                WS,
                &h.bot_conn,
                FakeChannel::message("C_OPS", "m_srx_fail", "ulilei", "查一下日志"),
            )
            .await
            .expect("m_fail");
        let t_fail = mk_turn(&m_fail.message_id, "m_srx_fail", now + 3);
        h.ch.react_instant_intent_for_scope_turn(
            &m_fail.message_id,
            WS,
            &h.bot_conn,
            &t_fail.id,
            ReactionIntent::Inspect,
        )
        .await;
        h.ch.react_settled(&m_fail.message_id).await;
        assert_eq!(
            h.env
                .store()
                .read(|r| conversation_scopes::get_turn(r, WS, &t_fail.id))
                .expect("get t_fail")
                .expect("t_fail row")
                .reaction_emoji,
            None
        );
        h.bot_driver.set_reject_emoji(None);

        // 4. SilentGuard (bot requester) suppresses dispatch and leaves `reaction_emoji` NULL.
        let m_bot =
            h.ch.on_message(
                WS,
                &h.bot_conn,
                FakeChannel::message("C_OPS", "m_srx_bot", "uotherbot", "好的"),
            )
            .await
            .expect("m_bot");
        let t_bot = mk_turn(&m_bot.message_id, "m_srx_bot", now + 4);
        h.ch.react_instant_intent_for_scope_turn(
            &m_bot.message_id,
            WS,
            &h.bot_conn,
            &t_bot.id,
            ReactionIntent::Approve,
        )
        .await;
        h.ch.react_settled(&m_bot.message_id).await;
        assert_eq!(
            h.env
                .store()
                .read(|r| conversation_scopes::get_turn(r, WS, &t_bot.id))
                .expect("get t_bot")
                .expect("t_bot row")
                .reaction_emoji,
            None
        );

        // 5. Workspace mismatch fails open (keeps `chan_reactions` row) without mutating turn row.
        let m_ws =
            h.ch.on_message(
                WS,
                &h.bot_conn,
                FakeChannel::message("C_OPS", "m_srx_ws", "ulilei", "看一下"),
            )
            .await
            .expect("m_ws");
        let t_ws = mk_turn(&m_ws.message_id, "m_srx_ws", now + 5);
        h.ch.react_instant_intent_for_scope_turn(
            &m_ws.message_id,
            "ws_other",
            &h.bot_conn,
            &t_ws.id,
            ReactionIntent::Inspect,
        )
        .await;
        h.ch.react_settled(&m_ws.message_id).await;
        assert!(
            h.env
                .store()
                .read(|r| repo::get(r, &m_ws.message_id))
                .expect("get ws rx")
                .and_then(|r| r.emoji)
                .is_some()
        );
        assert_eq!(
            h.env
                .store()
                .read(|r| conversation_scopes::get_turn(r, WS, &t_ws.id))
                .expect("get t_ws")
                .expect("t_ws row")
                .reaction_emoji,
            None
        );

        // 6. `Mode::Own` under `ParticipationMode::Off`: unverified plain follow-up stays blocked,
        // verified owner scope follow-up passes via `WriteGateRequirement::OwnerCommand`, and a
        // space owned by another connection is ignored by `.filter(|s| s.connection_id == conn)`.
        let m_plain_blocked =
            h.ch.on_message(
                WS,
                &h.self_conn,
                FakeChannel::message("C_SELF", "m_srx_own_off_1", "upx", "继续查这个报错"),
            )
            .await
            .expect("m_plain_blocked");
        h.env
            .store()
            .write(|w| {
                steve_store::channel_spaces::preferences::set_participation_mode(
                    w,
                    &m_plain_blocked.space_id,
                    ParticipationMode::Off,
                    true,
                    1,
                    now + 6,
                )
            })
            .expect("set off");
        h.ch.react_instant_intent(&m_plain_blocked.message_id, ReactionIntent::Inspect)
            .await;
        h.ch.react_settled(&m_plain_blocked.message_id).await;
        assert!(h.self_driver.recorded().is_empty());

        let m_plain_scope =
            h.ch.on_message(
                WS,
                &h.self_conn,
                FakeChannel::message("C_SELF", "m_srx_own_off_2", "upx", "继续查这个报错"),
            )
            .await
            .expect("m_plain_scope");
        let t_own = mk_turn(&m_plain_scope.message_id, "m_srx_own_off_2", now + 7);
        h.ch.react_instant_intent_for_scope_turn(
            &m_plain_scope.message_id,
            WS,
            &h.self_conn,
            &t_own.id,
            ReactionIntent::Inspect,
        )
        .await;
        h.ch.react_settled(&m_plain_scope.message_id).await;
        assert_eq!(h.self_driver.recorded().len(), 1);
        assert_eq!(
            h.env
                .store()
                .read(|r| conversation_scopes::get_turn(r, WS, &t_own.id))
                .expect("get t_own")
                .expect("t_own row")
                .reaction_emoji
                .as_deref(),
            Some(ReactionIntent::Inspect.emoji())
        );

        h.env
            .store()
            .write(|w| {
                steve_store::channel_spaces::preferences::set_participation_mode(
                    w,
                    &m_sent.space_id,
                    ParticipationMode::Off,
                    true,
                    1,
                    now + 8,
                )
            })
            .expect("set C_OPS off");
        let self_bound = h.ch.drivers().get(&h.self_conn).expect("self driver");
        let bot_space_target = h
            .env
            .store()
            .read(|r| super::target(r, &m_sent.message_id))
            .expect("read target")
            .expect("target exists");
        assert!(
            h.ch.check_v2_reaction_gate(
                &bot_space_target,
                &h.self_conn,
                &m_sent.message_id,
                &self_bound,
                now + 8,
                Some(&h.self_conn),
            )
            .is_err(),
            "space row belonging to bot_conn must be ignored when checking gate for self_conn"
        );

        // 7. Shared `spaces` row bound to two `Mode::Own` connections (`conn_a` and `conn_b`, with
        // `spaces.connection_id = conn_b`): authorizing `conn_a` must skip instead of dispatching
        // through `conn_b` for both scope turn and scope control reactions, and
        // `check_v2_reaction_gate(..., conn_b, ..., Some(conn_a))` must fail under `Off`.
        let alice_id = h
            .env
            .store()
            .users()
            .create("alice_shared", "Alice", None, "member")
            .expect("create alice");
        h.env
            .store()
            .write(|w| {
                if w.members().role(WS, &alice_id)?.is_none() {
                    w.members().add(WS, &alice_id, "owner", now + 9)?;
                }
                Ok::<_, steve_store::StoreError>(())
            })
            .expect("add alice member");
        let (conn_a, _) =
            FakeChannel::seed_connection(h.env.store(), &caller(WS, &alice_id), Some("ualice"))
                .expect("seed conn_a");
        let conn_b = h.self_conn.clone();
        h.env
            .store()
            .write(|w| {
                steve_store::channel_spaces::registration::see(
                    w,
                    WS,
                    &m_plain_scope.space_id,
                    &conn_a,
                    Some(FakeChannel::SYSTEM),
                    now + 9,
                )?;
                steve_store::channel_spaces::registration::see(
                    w,
                    WS,
                    &m_plain_scope.space_id,
                    &conn_b,
                    Some(FakeChannel::SYSTEM),
                    now + 9,
                )
            })
            .expect("bind both Mode::Own connections onto shared space");
        let m_shared_turn =
            h.ch.on_message(
                WS,
                &conn_b,
                FakeChannel::message("C_SELF", "m_srx_shared_turn", "ualice", "继续跟进"),
            )
            .await
            .expect("m_shared_turn");
        let t_shared = mk_turn(&m_shared_turn.message_id, "m_srx_shared_turn", now + 10);
        let recorded_before = h.self_driver.recorded().len();
        h.ch.react_instant_intent_for_scope_turn(
            &m_shared_turn.message_id,
            WS,
            &conn_a,
            &t_shared.id,
            ReactionIntent::Inspect,
        )
        .await;
        h.ch.react_settled(&m_shared_turn.message_id).await;
        assert_eq!(
            h.self_driver.recorded().len(),
            recorded_before,
            "conn_b must not emit a reaction authorized only for conn_a"
        );
        assert_eq!(
            h.env
                .store()
                .read(|r| conversation_scopes::get_turn(r, WS, &t_shared.id))
                .expect("get t_shared")
                .expect("t_shared row")
                .reaction_emoji,
            None
        );

        let m_shared_ctrl =
            h.ch.on_message(
                WS,
                &conn_b,
                FakeChannel::message("C_SELF", "m_srx_shared_ctrl", "ualice", "/new"),
            )
            .await
            .expect("m_shared_ctrl");
        h.ch.react_instant_intent_for_scope_control(
            &m_shared_ctrl.message_id,
            &conn_a,
            ReactionIntent::Action,
        )
        .await;
        h.ch.react_settled(&m_shared_ctrl.message_id).await;
        assert_eq!(
            h.self_driver.recorded().len(),
            recorded_before,
            "conn_b must not emit a control reaction authorized only for conn_a"
        );

        let shared_target = h
            .env
            .store()
            .read(|r| super::target(r, &m_shared_turn.message_id))
            .expect("read shared target")
            .expect("shared target exists");
        assert!(
            h.ch.check_v2_reaction_gate(
                &shared_target,
                &conn_b,
                &m_shared_turn.message_id,
                &self_bound,
                now + 10,
                Some(&conn_a),
            )
            .is_err(),
            "check_v2_reaction_gate for conn_b must reject OwnerCommand escalation from conn_a"
        );
    }
}
