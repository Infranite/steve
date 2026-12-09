//! Delegated-user (`Mode::Own` / `AccountMode::DelegatedUser`) long-task reporting via
//! same-thread key-node text appends (`ThreadAppend`).
//!
//! When an account runs as `DelegatedUser` (or a plugin does not advertise `CapabilityKey::LiveTurn`),
//! platforms forbid interactive cards and in-place card patching. Instead, Steve appends concise
//! plain-text / lightweight structured messages into the bound thread strictly at key lifecycle
//! nodes:
//! 1. **Started**: immediate handoff confirmation (`🤖 收到，开始处理：<brief>` / `🤖 Got it, working on: <brief>`)
//!    plus `SemanticReaction::Ack` on the trigger message.
//! 2. **Milestone / Blocked**: at most one concise sentence per milestone (15s cooldown, content
//!    hash dedup) or blocked error (5min identical-error cooldown) — never tool/thought spam.
//! 3. **Terminal** (`Completed` / `Failed` / `Cancelled`): for `Completed` and `Failed`, mandatory
//!    single-delivery final summary beginning with optional `🤖 ` + real human `@requester`
//!    (`InlineNode::Mention`) followed by multi-paragraph plain text (result, cause, fix, evidence
//!    links), flipping the trigger message reaction from `Ack` to `Done` or `Failed`. `Cancelled`
//!    items deactivate silently without sending any chat message; internal owner-facing
//!    `item.closed_reason` strings are never relayed to external chats, and non-human requesters
//!    are never bound or `@`-mentioned.
//!
//! Safety guarantees:
//! - **Withdrawn-root fail-closed**: if the upstream returns `MessageNotFound` or `ThreadNotFound`
//!   (or if no thread/root anchor exists), immediately deactivate the binding and stop — NEVER fall
//!   back to `ThreadTarget::MainTimeline`.
//! - **Unified outbound write gate**: every delegated-user proxy append enforces `AuthState::Ready`,
//!   `WritePolicy != Forbidden`, Hub connection identity/mode match, `msg.send_as_user`,
//!   `write_blocks`, space policy (`attention` / `reply_as_you`), and audience-aware `Disclosure`.
//! - **Per-task serialization**: async mutex per `(workspace_id, task_id)` guarantees terminal
//!   summaries never overtake in-flight handoff or milestone appends.
//! - **Deterministic paragraph & code-fence chunking**: messages exceeding `max_chunk_chars`
//!   (default `4000`) split cleanly at paragraph, newline, or fenced code-block boundaries with
//!   `(k/N)` continuation badges, applying `🤖 ` to every chunk when enabled and `@requester` to
//!   chunk 1 only.
//! - **Zero auto-redaction**: preserves all human content and evidence URLs untouched.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

use sha2::{Digest, Sha256};
use steve_channel_api::{
    ChannelError, ChannelErrorCode, ContentBlock, ContentProvenance, IdempotencyKey, InlineNode,
    MAX_TEXT_CHARS_DEFAULT, MentionTarget, MessageContent, MessageLocator, MessageSourceId,
    OutboundTarget, PlatformMessageId, PrincipalId, PrincipalKind, PrincipalRef, RemoteSpaceId,
    SendMessageReq, SpaceKind, ThreadId, ThreadTarget,
};
use steve_store::channel_message_repo::v2::{SentOutboundV2, record_sent_v2};
use steve_store::channel_task_bindings::{
    self as bindings_repo, BindTaskChannel, RecordTaskReport, TaskChannelBinding,
    TaskReportingMode, TaskStage,
};
use steve_store::{Item, Read, Store};
use tokio::sync::Mutex as AsyncMutex;

use crate::ChannelResult;
use crate::drivers::{BoundDriver, DriverRegistry};
use crate::outbound_v2::{WriteGateCx, WriteGatePath, WriteGateRequirement, enforce_write_gate};
use crate::reactions::{
    AppendV2Terminal, Finish, Locks as ReactionLocks, REACTION_SURFACE_CHANNEL, ReactionMessageRef,
    ScopeReactionOutcome, append_v2_terminal, persist_v2_instant_outcome, record_emoji_outcome,
    record_scope_reaction, run_timed_emoji_or_ack,
};

/// Visual AI attribution prefix placed at the start of every delegated-user append when
/// `show_ai_mark` is enabled for the space/account.
pub const AI_MARK_PREFIX: &str = "🤖 ";

/// Maximum characters included in the single-line `<brief>` excerpt of a handoff message.
pub const MAX_HANDOFF_BRIEF_CHARS: usize = 120;

/// Minimum debounce cooldown between two mid-flight milestone appends in the same thread (`15s`).
pub const THREAD_APPEND_MILESTONE_COOLDOWN_MS: i64 = 15_000;

/// Minimum dedup cooldown before repeating the exact same blocked error message (`5min`).
pub const THREAD_APPEND_SAME_ERROR_COOLDOWN_MS: i64 = 300_000;

/// Default maximum characters per appended chunk before deterministic paragraph/code-fence split.
pub const THREAD_APPEND_MAX_TEXT_CHARS: usize = MAX_TEXT_CHARS_DEFAULT as usize;

/// Reserved character budget for a multi-chunk continuation footer (`\n(12/12)`).
const CHUNK_BADGE_RESERVE_CHARS: usize = 12;

/// Minimum effective per-chunk text budget after reserving prefix/badge overhead.
const MIN_EFFECTIVE_CHUNK_CHARS: usize = 64;

/// Hex prefix length from a SHA-256 digest used to derive deterministic idempotency keys.
const IDEMPOTENCY_HASH_PREFIX_CHARS: usize = 12;

/// Character overhead added by a leading `@name ` mention prefix (`@` + separator spacing).
const MENTION_PREFIX_OVERHEAD_CHARS: usize = 3;

/// Minimum inner text budget inside a split fenced code block chunk.
const MIN_CODE_FENCE_INNER_CHARS: usize = 16;

/// Conversation language enforced uniformly across handoff, milestone, blocked, and terminal
/// appends so delegated-user messages never mix languages inside one thread.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConversationLanguage {
    Zh,
    En,
}

impl ConversationLanguage {
    pub const fn as_locale(self) -> &'static str {
        match self {
            Self::Zh => "zh-CN",
            Self::En => "en-US",
        }
    }
}

/// Deterministically detects the conversation language from explicit locale or trigger text
/// using Unicode script ranges (zero regexes or hardcoded phrase tables).
pub fn detect_conversation_language(
    sample: &str,
    explicit_locale: Option<&str>,
) -> ConversationLanguage {
    if let Some(loc) = explicit_locale
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_ascii_lowercase)
    {
        if loc.starts_with("zh") {
            return ConversationLanguage::Zh;
        }
        if loc.starts_with("en") {
            return ConversationLanguage::En;
        }
    }

    let mut cjk = 0usize;
    let mut latin = 0usize;
    for ch in sample.chars() {
        if matches!(
            ch,
            '\u{3400}'..='\u{4DBF}' | '\u{4E00}'..='\u{9FFF}' | '\u{F900}'..='\u{FAFF}'
        ) {
            cjk += 1;
        } else if ch.is_ascii_alphabetic() {
            latin += 1;
        }
    }

    if cjk > 0 {
        ConversationLanguage::Zh
    } else if latin > 0 {
        ConversationLanguage::En
    } else {
        ConversationLanguage::Zh
    }
}

/// Structured multi-paragraph sections for a final delegated-user task report.
///
/// Renders strictly in [`ConversationLanguage`] with zero mixed languages and preserves all
/// evidence URLs verbatim.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TerminalSummarySections<'a> {
    pub result: &'a str,
    pub cause: Option<&'a str>,
    pub fix: Option<&'a str>,
    pub evidence_urls: &'a [&'a str],
}

impl<'a> TerminalSummarySections<'a> {
    /// Formats clean multi-paragraph plain text in `lang`.
    pub fn render(&self, lang: ConversationLanguage) -> String {
        let mut paragraphs = Vec::new();
        let res = self.result.trim();
        if !res.is_empty() {
            paragraphs.push(res.to_owned());
        }
        if let Some(cause) = self.cause.map(str::trim).filter(|s| !s.is_empty()) {
            let label = match lang {
                ConversationLanguage::Zh => "原因：",
                ConversationLanguage::En => "Cause: ",
            };
            paragraphs.push(format!("{label}{cause}"));
        }
        if let Some(fix) = self.fix.map(str::trim).filter(|s| !s.is_empty()) {
            let label = match lang {
                ConversationLanguage::Zh => "修复：",
                ConversationLanguage::En => "Fix: ",
            };
            paragraphs.push(format!("{label}{fix}"));
        }
        let urls: Vec<&str> = self
            .evidence_urls
            .iter()
            .map(|u| u.trim())
            .filter(|u| !u.is_empty())
            .collect();
        if !urls.is_empty() {
            let header = match lang {
                ConversationLanguage::Zh => "参考链接：",
                ConversationLanguage::En => "References:",
            };
            let mut block = String::from(header);
            for url in urls {
                block.push('\n');
                block.push_str(url);
            }
            paragraphs.push(block);
        }
        paragraphs.join("\n\n")
    }
}

/// Explicit policy parameters governing delegated-user thread-append delivery.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ThreadAppendPolicy {
    pub milestone_cooldown_ms: i64,
    pub same_error_cooldown_ms: i64,
    pub max_chunk_chars: usize,
}

impl Default for ThreadAppendPolicy {
    fn default() -> Self {
        Self {
            milestone_cooldown_ms: THREAD_APPEND_MILESTONE_COOLDOWN_MS,
            same_error_cooldown_ms: THREAD_APPEND_SAME_ERROR_COOLDOWN_MS,
            max_chunk_chars: THREAD_APPEND_MAX_TEXT_CHARS,
        }
    }
}

/// Parameters to bind a long-running task to a delegated-user thread and send the immediate
/// handoff confirmation (`Started`).
#[derive(Debug, Clone)]
pub struct ThreadAppendStartParams {
    pub workspace_id: String,
    pub task_id: String,
    pub connection_id: String,
    pub hub_space_id: String,
    pub remote_space_id: RemoteSpaceId,
    pub space_kind: SpaceKind,
    pub existing_thread_id: Option<ThreadId>,
    pub trigger_locator: Option<MessageLocator>,
    pub trigger_message_id: Option<String>,
    pub sender_account_id: Option<String>,
    pub requester: PrincipalRef,
    pub trigger_text: String,
    pub locale: Option<String>,
    /// Explicit override for `🤖 ` AI mark; when `None`, resolved from space/account settings.
    pub show_ai_mark: Option<bool>,
    pub idempotency_key: Option<String>,
}

/// Subsequent key-node update appended into an already-bound delegated-user thread.
#[derive(Debug, Clone)]
pub enum ThreadAppendNode {
    /// Concise single-sentence milestone/progress update (subject to 15s cooldown + dedup).
    Milestone {
        text: String,
        idempotency_key: Option<String>,
    },
    /// Blocked or error notice (subject to 5min identical-error cooldown).
    Blocked {
        error: String,
        diag_seq: Option<i64>,
        idempotency_key: Option<String>,
    },
    /// Mandatory single-delivery terminal summary (`Completed`, `Failed`, or `Cancelled`).
    Terminal {
        stage: TaskStage,
        body: String,
        mention_requester: bool,
        diag_seq: Option<i64>,
        idempotency_key: Option<String>,
    },
}

/// Result of a delegated-user thread-append operation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ThreadAppendOutcome {
    Sent {
        thread_id: Option<ThreadId>,
        chunks_sent: usize,
        first_message_id: Option<String>,
    },
    SkippedCooldown,
    SkippedDuplicate,
    SkippedAlreadyTerminal,
    SkippedInactive,
    /// Upstream reported that the thread/root message was withdrawn (`MessageNotFound` or
    /// `ThreadNotFound`); binding was deactivated fail-closed without falling back to main timeline.
    StoppedRootWithdrawn {
        error_code: ChannelErrorCode,
    },
}

/// Maximum dedup hashes remembered in memory per `(workspace_id, task_id)` so intervening
/// `Blocked` notices never reset `Milestone` dedup while bounding memory usage.
const MAX_DEDUP_HASHES_PER_TASK: usize = 64;

#[derive(Default)]
struct TaskDedupState {
    seen_stage_hashes: HashSet<(TaskStage, String)>,
    last_milestone_at: Option<i64>,
}

/// Coordinator serializing per-task delegated-user thread appends and caching detected conversation
/// languages and stage-scoped dedup history across key nodes.
#[derive(Default)]
pub struct ThreadAppendCoordinator {
    task_locks: Mutex<HashMap<(String, String), Arc<AsyncMutex<()>>>>,
    reaction_locks: Arc<ReactionLocks>,
    languages: Mutex<HashMap<(String, String), ConversationLanguage>>,
    dedup: Mutex<HashMap<(String, String), TaskDedupState>>,
}

impl ThreadAppendCoordinator {
    pub fn new() -> Self {
        Self::default()
    }

    pub(crate) fn with_reaction_locks(reaction_locks: Arc<ReactionLocks>) -> Self {
        Self {
            reaction_locks,
            ..Self::default()
        }
    }

    fn lock_for(&self, ws: &str, task_id: &str) -> Arc<AsyncMutex<()>> {
        let mut guard = self.task_locks.lock().unwrap_or_else(|e| e.into_inner());
        Arc::clone(
            guard
                .entry((ws.to_owned(), task_id.to_owned()))
                .or_insert_with(|| Arc::new(AsyncMutex::new(()))),
        )
    }

    fn remember_language(&self, ws: &str, task_id: &str, lang: ConversationLanguage) {
        let mut guard = self.languages.lock().unwrap_or_else(|e| e.into_inner());
        guard.insert((ws.to_owned(), task_id.to_owned()), lang);
    }

    fn cached_language(&self, ws: &str, task_id: &str) -> Option<ConversationLanguage> {
        let guard = self.languages.lock().unwrap_or_else(|e| e.into_inner());
        guard.get(&(ws.to_owned(), task_id.to_owned())).copied()
    }

    fn has_seen_stage_hash(&self, ws: &str, task_id: &str, stage: TaskStage, hash: &str) -> bool {
        let guard = self.dedup.lock().unwrap_or_else(|e| e.into_inner());
        guard
            .get(&(ws.to_owned(), task_id.to_owned()))
            .is_some_and(|st| st.seen_stage_hashes.contains(&(stage, hash.to_owned())))
    }

    fn last_milestone_at(&self, ws: &str, task_id: &str) -> Option<i64> {
        let guard = self.dedup.lock().unwrap_or_else(|e| e.into_inner());
        guard
            .get(&(ws.to_owned(), task_id.to_owned()))
            .and_then(|st| st.last_milestone_at)
    }

    fn record_sent_stage_hash(
        &self,
        ws: &str,
        task_id: &str,
        stage: TaskStage,
        hash: &str,
        now_ms: i64,
    ) {
        let mut guard = self.dedup.lock().unwrap_or_else(|e| e.into_inner());
        let st = guard
            .entry((ws.to_owned(), task_id.to_owned()))
            .or_default();
        if st.seen_stage_hashes.len() >= MAX_DEDUP_HASHES_PER_TASK {
            st.seen_stage_hashes.clear();
        }
        st.seen_stage_hashes.insert((stage, hash.to_owned()));
        if matches!(stage, TaskStage::Milestone | TaskStage::Progress) {
            st.last_milestone_at = Some(now_ms);
        }
    }

    fn cleanup_task(&self, ws: &str, task_id: &str) {
        let key = (ws.to_owned(), task_id.to_owned());
        self.languages
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&key);
        self.dedup
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&key);
        self.task_locks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&key);
    }

    /// Binds a long-running task in `ThreadAppend` mode, sends the immediate handoff confirmation
    /// inside the bound thread, and places `SemanticReaction::Ack` on the trigger message.
    pub async fn start_bound_task(
        &self,
        store: &Store,
        bound: &BoundDriver,
        params: ThreadAppendStartParams,
        policy: ThreadAppendPolicy,
        now_ms: i64,
    ) -> ChannelResult<ThreadAppendOutcome> {
        let task_mu = self.lock_for(&params.workspace_id, &params.task_id);
        let _serial = task_mu.lock().await;

        // Defense-in-depth: never bind or announce delegated tasks for bot/system senders.
        if !matches!(
            params.requester.kind,
            PrincipalKind::Human | PrincipalKind::ExternalGuest
        ) {
            let intent = crate::fast_reaction::pick(&params.trigger_text);
            record_scope_reaction(
                REACTION_SURFACE_CHANNEL,
                intent.as_str(),
                ScopeReactionOutcome::SilentGuard,
            );
            record_append_metrics(TaskStage::Started, "non_human_requester", 0);
            self.cleanup_task(&params.workspace_id, &params.task_id);
            return Ok(ThreadAppendOutcome::SkippedInactive);
        }

        // Fail-closed: NEVER start a delegated-user thread append without a thread or root anchor
        // (prevents silent fallback to `ThreadTarget::MainTimeline`).
        if params.existing_thread_id.is_none() && params.trigger_locator.is_none() {
            record_append_metrics(TaskStage::Started, "root_withdrawn", 0);
            self.cleanup_task(&params.workspace_id, &params.task_id);
            return Ok(ThreadAppendOutcome::StoppedRootWithdrawn {
                error_code: ChannelErrorCode::ThreadNotFound,
            });
        }

        let lang = detect_conversation_language(&params.trigger_text, params.locale.as_deref());
        self.remember_language(&params.workspace_id, &params.task_id, lang);

        let handoff_text = format_handoff_text(lang, &params.trigger_text);

        // Enforce unified DelegatedUser proxy write gate BEFORE binding or sending.
        let hello = enforce_write_gate(
            WriteGatePath::ThreadAppend,
            store,
            bound,
            &WriteGateCx {
                ws: &params.workspace_id,
                connection_id: &params.connection_id,
                hub_space_id: &params.hub_space_id,
                now_ms,
                requirement: WriteGateRequirement::DelegatedUserProxy,
                text: Some(&handoff_text),
            },
        )
        .map_err(|err| {
            record_append_metrics(TaskStage::Started, "write_gate_refused", 0);
            crate::ChannelError::forbidden(format!("thread_append refused: {err}"))
        })?;

        let show_ai_mark = match params.show_ai_mark {
            Some(v) => v,
            None => store
                .read(|r| {
                    resolve_show_ai_mark(
                        r,
                        &params.workspace_id,
                        &params.connection_id,
                        &params.hub_space_id,
                    )
                })
                .unwrap_or(true),
        };

        // Persist initial ThreadAppend binding before sending so concurrent WorkEvent::Item sees it.
        let initial_tk = params.existing_thread_id.as_ref().map(|t| t.as_str());
        store.write(|w| {
            bindings_repo::bind(
                w,
                &BindTaskChannel {
                    task_id: &params.task_id,
                    workspace_id: &params.workspace_id,
                    connection_id: &params.connection_id,
                    space_id: &params.hub_space_id,
                    thread_key: initial_tk,
                    root_message_id: params.trigger_message_id.as_deref(),
                    status_message_id: None,
                    reporting_mode: TaskReportingMode::ThreadAppend,
                    requester_principal_id: Some(params.requester.id.as_str()),
                    requester_name: params
                        .requester
                        .display_name
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty()),
                    now_ms,
                },
            )
        })?;

        let can_start_from_msg = hello
            .capabilities
            .threads
            .spec()
            .is_some_and(|t| t.can_start_from_message);
        let target = build_locked_thread_target(
            params.remote_space_id.clone(),
            params.existing_thread_id.as_ref(),
            params.trigger_locator.as_ref(),
            can_start_from_msg,
        );
        let idem_base = params
            .idempotency_key
            .unwrap_or_else(|| format!("ta-start:{}:{}", params.workspace_id, params.task_id));

        let max_chars = effective_chunk_chars(
            policy,
            hello.limits.clamped_to_ceiling().max_text_chars as usize,
        );
        let chunks = build_append_chunks(&handoff_text, show_ai_mark, None, max_chars);

        let send_res = send_locked_chunks(
            store,
            bound,
            &hello,
            &SendLockedParams {
                ws: &params.workspace_id,
                connection_id: &params.connection_id,
                hub_space_id: &params.hub_space_id,
                reply_to_message_id: params.trigger_message_id.as_deref(),
                sender_account_id: params.sender_account_id.as_deref(),
                target,
                idem_base: &idem_base,
            },
            &chunks,
        )
        .await;

        match send_res {
            Ok((locked_thread, first_cm_id, sent_count)) => {
                let sum_hash = sha256_hex(&handoff_text);
                let tk_str = locked_thread
                    .as_ref()
                    .or(params.existing_thread_id.as_ref())
                    .map(|t| t.as_str());
                store.write(|w| {
                    bindings_repo::record_report(
                        w,
                        &params.workspace_id,
                        &params.task_id,
                        &RecordTaskReport {
                            thread_key: tk_str,
                            status_message_id: first_cm_id.as_deref(),
                            stage: TaskStage::Started,
                            summary_hash: &sum_hash,
                            error_hash: None,
                            diag_seq: None,
                            terminal_delivered: false,
                            now_ms,
                        },
                    )
                })?;

                // Best-effort instant intent reaction on the trigger message when not already
                // acknowledged via `Channels::react_instant_intent`. Fast-path read before taking
                // `reaction_locks` avoids blocking under `task_mu` while an async instant reaction
                // RPC is already in flight; store read errors fail closed to avoid double-sending
                // or resetting settled terminal state.
                if let Some(trigger_loc) = &params.trigger_locator {
                    let read_skip = |phase: &str| -> bool {
                        let Some(mid) = params.trigger_message_id.as_deref() else {
                            return false;
                        };
                        match store
                            .read(|r| steve_store::channel_message_repo::reactions::get(r, mid))
                        {
                            Ok(Some(row)) => row.state != "cleared",
                            Ok(None) => false,
                            Err(err) => {
                                tracing::warn!(
                                    message = mid,
                                    task = %params.task_id,
                                    phase,
                                    "thread_append instant reaction skipped on chan_reactions read error: {err}"
                                );
                                true
                            }
                        }
                    };
                    if !read_skip("fast_path") {
                        let intent = crate::fast_reaction::pick(&params.trigger_text);
                        let msg_guard = match params.trigger_message_id.as_deref() {
                            Some(mid) => Some(self.reaction_locks.of(mid).lock_owned().await),
                            None => None,
                        };
                        if !read_skip("locked") {
                            let outcome = run_timed_emoji_or_ack(
                                bound,
                                trigger_loc,
                                intent,
                                format!("ta-ack:{}", params.task_id),
                            )
                            .await;
                            if let Some(mid) = params.trigger_message_id.as_deref()
                                && let Err(err) = persist_v2_instant_outcome(
                                    store,
                                    ReactionMessageRef {
                                        ws: &params.workspace_id,
                                        space_id: &params.hub_space_id,
                                        message_id: mid,
                                    },
                                    hello.account_mode
                                        == steve_channel_api::AccountMode::DelegatedUser,
                                    &outcome,
                                    now_ms,
                                )
                            {
                                tracing::debug!(
                                    message = mid,
                                    "thread_append instant reaction state not persisted: {err}"
                                );
                            }
                            record_emoji_outcome(intent, &outcome);
                        }
                        drop(msg_guard);
                    }
                }

                record_append_metrics(TaskStage::Started, "sent", sent_count);
                Ok(ThreadAppendOutcome::Sent {
                    thread_id: locked_thread.or(params.existing_thread_id),
                    chunks_sent: sent_count,
                    first_message_id: first_cm_id,
                })
            }
            Err(err) if is_withdrawn_root_error(&err) => {
                let _ = store.write(|w| {
                    bindings_repo::deactivate(w, &params.workspace_id, &params.task_id, now_ms)
                });
                record_append_metrics(TaskStage::Started, "root_withdrawn", 0);
                self.cleanup_task(&params.workspace_id, &params.task_id);
                Ok(ThreadAppendOutcome::StoppedRootWithdrawn {
                    error_code: err.code,
                })
            }
            Err(err) => {
                record_append_metrics(TaskStage::Started, "error", 0);
                Err(crate::ChannelError::Internal(format!(
                    "thread_append start failed: {err}"
                )))
            }
        }
    }

    /// Appends a key-node update (`Milestone`, `Blocked`, or `Terminal`) into an active
    /// `ThreadAppend` task binding, enforcing per-task ordering, cooldowns, dedup, single-delivery
    /// terminal guard, `[AI]` prefix toggle, language consistency, and withdrawn-root fail-closed.
    #[allow(clippy::too_many_arguments)]
    pub async fn append_node(
        &self,
        store: &Store,
        bound: &BoundDriver,
        ws: &str,
        task_id: &str,
        node: ThreadAppendNode,
        show_ai_mark_override: Option<bool>,
        policy: ThreadAppendPolicy,
        now_ms: i64,
    ) -> ChannelResult<ThreadAppendOutcome> {
        let task_mu = self.lock_for(ws, task_id);
        let _serial = task_mu.lock().await;

        let Some(binding) = store.read(|r| bindings_repo::get(r, ws, task_id))? else {
            return Ok(ThreadAppendOutcome::SkippedInactive);
        };
        if binding.reporting_mode != TaskReportingMode::ThreadAppend {
            return Ok(ThreadAppendOutcome::SkippedInactive);
        }
        if binding.terminal_delivered {
            record_append_metrics(node_stage(&node), "already_terminal", 0);
            return Ok(ThreadAppendOutcome::SkippedAlreadyTerminal);
        }
        if !binding.active {
            record_append_metrics(node_stage(&node), "inactive", 0);
            return Ok(ThreadAppendOutcome::SkippedInactive);
        }

        let show_ai_mark = match show_ai_mark_override {
            Some(v) => v,
            None => store
                .read(|r| resolve_show_ai_mark(r, ws, &binding.connection_id, &binding.space_id))
                .unwrap_or(true),
        };

        let Some(BindingContext {
            remote_space,
            root_locator,
            sender_account: sender_account_id,
            root_text,
            requester_is_bot,
        }) = store.read(|r| resolve_binding_context(r, &binding))?
        else {
            return Ok(ThreadAppendOutcome::SkippedInactive);
        };

        let lang = self.cached_language(ws, task_id).unwrap_or_else(|| {
            let detected = detect_conversation_language(root_text.as_deref().unwrap_or(""), None);
            self.remember_language(ws, task_id, detected);
            detected
        });

        let existing_thread = binding
            .thread_key
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ThreadId::new);

        let (stage, body_text, mention, diag_seq, error_hash, idem_base) = match node {
            ThreadAppendNode::Milestone {
                text,
                idempotency_key,
            } => {
                let normalized = normalize_single_sentence(&text);
                if normalized.is_empty() {
                    return Ok(ThreadAppendOutcome::SkippedDuplicate);
                }
                let hash = sha256_hex(&normalized);
                if self.has_seen_stage_hash(ws, task_id, TaskStage::Milestone, &hash)
                    || (matches!(
                        binding.last_stage,
                        Some(TaskStage::Milestone | TaskStage::Progress)
                    ) && binding.last_summary_hash.as_deref() == Some(hash.as_str()))
                {
                    record_append_metrics(TaskStage::Milestone, "duplicate", 0);
                    return Ok(ThreadAppendOutcome::SkippedDuplicate);
                }
                let last_ms_at = self.last_milestone_at(ws, task_id).or_else(|| {
                    matches!(
                        binding.last_stage,
                        Some(TaskStage::Milestone | TaskStage::Progress)
                    )
                    .then_some(binding.last_report_at)
                    .flatten()
                });
                if let Some(last_at) = last_ms_at
                    && now_ms.saturating_sub(last_at) < policy.milestone_cooldown_ms
                {
                    record_append_metrics(TaskStage::Milestone, "cooldown", 0);
                    return Ok(ThreadAppendOutcome::SkippedCooldown);
                }
                let idem = idempotency_key.unwrap_or_else(|| {
                    format!(
                        "ta-ms:{}:{}:{}",
                        ws,
                        task_id,
                        &hash[..IDEMPOTENCY_HASH_PREFIX_CHARS]
                    )
                });
                (TaskStage::Milestone, normalized, None, None, None, idem)
            }
            ThreadAppendNode::Blocked {
                error,
                diag_seq,
                idempotency_key,
            } => {
                let normalized = normalize_single_sentence(&error);
                if normalized.is_empty() {
                    return Ok(ThreadAppendOutcome::SkippedDuplicate);
                }
                let err_hash = sha256_hex(&normalized);
                if binding.last_error_hash.as_deref() == Some(err_hash.as_str())
                    && let Some(last_err_at) = binding.last_error_at
                    && now_ms.saturating_sub(last_err_at) < policy.same_error_cooldown_ms
                {
                    record_append_metrics(TaskStage::Blocked, "cooldown", 0);
                    return Ok(ThreadAppendOutcome::SkippedCooldown);
                }
                let line = format_blocked_text(lang, &normalized);
                let idem = idempotency_key.unwrap_or_else(|| {
                    format!(
                        "ta-blk:{}:{}:{}",
                        ws,
                        task_id,
                        &err_hash[..IDEMPOTENCY_HASH_PREFIX_CHARS]
                    )
                });
                (
                    TaskStage::Blocked,
                    line,
                    None,
                    diag_seq,
                    Some(err_hash),
                    idem,
                )
            }
            ThreadAppendNode::Terminal {
                stage,
                body,
                mention_requester,
                diag_seq,
                idempotency_key,
            } => {
                let terminal_stage = if stage.is_terminal() {
                    stage
                } else {
                    TaskStage::Completed
                };
                let trimmed = body.trim().to_owned();
                let final_body = if trimmed.is_empty() {
                    default_terminal_text(lang, terminal_stage).to_owned()
                } else {
                    trimmed
                };
                let mention = if mention_requester && !requester_is_bot {
                    binding
                        .requester_principal_id
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(|id| {
                            PrincipalRef::human(
                                PrincipalId::new(id),
                                binding
                                    .requester_name
                                    .clone()
                                    .filter(|n| !n.trim().is_empty())
                                    .unwrap_or_else(|| id.to_owned()),
                            )
                        })
                } else {
                    None
                };
                let idem = idempotency_key.unwrap_or_else(|| {
                    format!("ta-term:{}:{}:{}", ws, task_id, terminal_stage.as_str())
                });
                (terminal_stage, final_body, mention, diag_seq, None, idem)
            }
        };

        // Fail-closed: MUST lock to existing thread or root message — NEVER degrade to MainTimeline.
        if existing_thread.is_none() && root_locator.is_none() {
            let _ = store.write(|w| bindings_repo::deactivate(w, ws, task_id, now_ms));
            record_append_metrics(stage, "root_withdrawn", 0);
            self.cleanup_task(ws, task_id);
            return Ok(ThreadAppendOutcome::StoppedRootWithdrawn {
                error_code: ChannelErrorCode::ThreadNotFound,
            });
        }

        // Enforce unified DelegatedUser proxy write gate BEFORE claiming or sending.
        let hello = enforce_write_gate(
            WriteGatePath::ThreadAppend,
            store,
            bound,
            &WriteGateCx {
                ws,
                connection_id: &binding.connection_id,
                hub_space_id: &binding.space_id,
                now_ms,
                requirement: WriteGateRequirement::DelegatedUserProxy,
                text: Some(&body_text),
            },
        )
        .map_err(|err| {
            record_append_metrics(stage, "write_gate_refused", 0);
            crate::ChannelError::forbidden(format!("thread_append refused: {err}"))
        })?;

        let is_terminal = stage.is_terminal();
        let sum_hash = sha256_hex(&body_text);
        if is_terminal {
            let claimed = store.write(|w| {
                bindings_repo::claim_terminal_delivery(
                    w, ws, task_id, stage, &sum_hash, diag_seq, now_ms,
                )
            })?;
            if !claimed {
                record_append_metrics(stage, "already_terminal", 0);
                return Ok(ThreadAppendOutcome::SkippedAlreadyTerminal);
            }
        }

        let can_start_from_msg = hello
            .capabilities
            .threads
            .spec()
            .is_some_and(|t| t.can_start_from_message);
        let target = build_locked_thread_target(
            remote_space,
            existing_thread.as_ref(),
            root_locator.as_ref(),
            can_start_from_msg,
        );
        let max_chars = effective_chunk_chars(
            policy,
            hello.limits.clamped_to_ceiling().max_text_chars as usize,
        );
        let chunks = build_append_chunks(&body_text, show_ai_mark, mention.as_ref(), max_chars);

        let send_res = send_locked_chunks(
            store,
            bound,
            &hello,
            &SendLockedParams {
                ws,
                connection_id: &binding.connection_id,
                hub_space_id: &binding.space_id,
                reply_to_message_id: binding.root_message_id.as_deref(),
                sender_account_id: sender_account_id.as_deref(),
                target,
                idem_base: &idem_base,
            },
            &chunks,
        )
        .await;

        match send_res {
            Ok((locked_thread, first_cm_id, sent_count)) => {
                let tk_str = locked_thread
                    .as_ref()
                    .or(existing_thread.as_ref())
                    .map(|t| t.as_str());

                store.write(|w| {
                    bindings_repo::record_report(
                        w,
                        ws,
                        task_id,
                        &RecordTaskReport {
                            thread_key: tk_str,
                            status_message_id: first_cm_id.as_deref(),
                            stage,
                            summary_hash: &sum_hash,
                            error_hash: error_hash.as_deref(),
                            diag_seq,
                            terminal_delivered: is_terminal,
                            now_ms,
                        },
                    )
                })?;
                self.record_sent_stage_hash(ws, task_id, stage, &sum_hash, now_ms);

                if is_terminal {
                    let (how, intent_label) = match stage {
                        TaskStage::Completed => (Finish::Done, "done"),
                        _ => (Finish::Failed, "failed"),
                    };
                    if requester_is_bot {
                        record_scope_reaction(
                            REACTION_SURFACE_CHANNEL,
                            intent_label,
                            ScopeReactionOutcome::SilentGuard,
                        );
                    } else if let Some(root_loc) = &root_locator {
                        let target_ids =
                            binding
                                .root_message_id
                                .as_deref()
                                .map(|mid| ReactionMessageRef {
                                    ws,
                                    space_id: &binding.space_id,
                                    message_id: mid,
                                });
                        if let Err(err) = append_v2_terminal(
                            store,
                            &self.reaction_locks,
                            AppendV2Terminal {
                                bound,
                                target_ids,
                                locator: root_loc,
                                how,
                                idempotency_key: format!("ta-done:{}:{}", task_id, stage.as_str()),
                                require_existing_row: false,
                                now_ms,
                            },
                            || Ok(()),
                        )
                        .await
                        {
                            tracing::debug!(
                                message = binding.root_message_id.as_deref().unwrap_or(""),
                                "thread_append terminal reaction state not persisted: {err}"
                            );
                        }
                    }
                    self.cleanup_task(ws, task_id);
                }

                record_append_metrics(stage, "sent", sent_count);
                Ok(ThreadAppendOutcome::Sent {
                    thread_id: locked_thread.or(existing_thread),
                    chunks_sent: sent_count,
                    first_message_id: first_cm_id,
                })
            }
            Err(err) if is_withdrawn_root_error(&err) => {
                let _ = store.write(|w| bindings_repo::deactivate(w, ws, task_id, now_ms));
                record_append_metrics(stage, "root_withdrawn", 0);
                self.cleanup_task(ws, task_id);
                Ok(ThreadAppendOutcome::StoppedRootWithdrawn {
                    error_code: err.code,
                })
            }
            Err(err) => {
                if is_terminal {
                    let _ = store
                        .write(|w| bindings_repo::release_terminal_claim(w, ws, task_id, now_ms));
                }
                record_append_metrics(stage, "error", 0);
                Err(crate::ChannelError::Internal(format!(
                    "thread_append send failed: {err}"
                )))
            }
        }
    }

    /// Event-driven `WorkEvent::Item` handler for `TaskReportingMode::ThreadAppend` bindings.
    ///
    /// - Closed item (`Completed` / `Failed` / `Cancelled`) → appends the mandatory single-delivery
    ///   `@requester` terminal summary into the bound thread and updates the trigger reaction.
    /// - Paused / newly diagnosed failure → appends a concise blocked notice (deduplicated for 5m).
    #[allow(clippy::too_many_arguments)]
    pub async fn handle_item_event(
        &self,
        store: &Store,
        drivers: &DriverRegistry,
        ws: &str,
        item_id: &str,
        policy: ThreadAppendPolicy,
        now_ms: i64,
    ) -> ChannelResult<Option<ThreadAppendOutcome>> {
        struct ItemEventBinding {
            binding: TaskChannelBinding,
            diag_failure: Option<(i64, String)>,
            requester_is_bot: bool,
        }

        let Some(ItemEventBinding {
            binding,
            diag_failure,
            requester_is_bot,
        }) = store.read(|r| -> ChannelResult<Option<ItemEventBinding>> {
            if steve_store::conversation_scopes::get_task_by_item(r, ws, item_id)?.is_some() {
                return Ok(None);
            }
            let Some(b) = bindings_repo::get(r, ws, item_id)? else {
                return Ok(None);
            };
            if !b.active || b.reporting_mode != TaskReportingMode::ThreadAppend {
                return Ok(None);
            }
            let fail = latest_failure_summary(r, item_id, b.last_diag_seq)?;
            let is_bot = match b.root_message_id.as_deref() {
                Some(mid) => crate::membership::is_non_human_message_sender(r, ws, mid)?,
                None => false,
            };
            Ok(Some(ItemEventBinding {
                binding: b,
                diag_failure: fail,
                requester_is_bot: is_bot,
            }))
        })?
        else {
            return Ok(None);
        };

        let Some(item) = store.items().get(item_id)? else {
            return Ok(None);
        };
        let stage = item_stage(&item);

        // Pre-existing/unexpected bot-requester bindings and cancelled items (e.g. owner answered
        // "不需要" or dropped the item) must deactivate silently without relaying internal state or
        // owner-facing cancellation reasons into external chats.
        let silent_reason = if requester_is_bot {
            Some("bot_requester_suppressed")
        } else if stage == TaskStage::Cancelled {
            Some("suppressed_silent")
        } else {
            None
        };
        if let Some(reason) = silent_reason {
            if requester_is_bot {
                let intent_label = match stage {
                    TaskStage::Completed => "done",
                    TaskStage::Failed | TaskStage::Blocked => "failed",
                    _ => "inspect",
                };
                record_scope_reaction(
                    REACTION_SURFACE_CHANNEL,
                    intent_label,
                    ScopeReactionOutcome::SilentGuard,
                );
            }
            let task_mu = self.lock_for(ws, item_id);
            let _serial = task_mu.lock().await;
            let _ = store.write(|w| bindings_repo::deactivate(w, ws, item_id, now_ms));
            self.cleanup_task(ws, item_id);
            record_append_metrics(stage, reason, 0);
            return Ok(None);
        }

        let Some(bound) = drivers.get(&binding.connection_id) else {
            return Ok(None);
        };

        if stage.is_terminal() {
            let body = resolve_terminal_body(store, &item, stage, diag_failure.as_ref());
            let outcome = self
                .append_node(
                    store,
                    &bound,
                    ws,
                    item_id,
                    ThreadAppendNode::Terminal {
                        stage,
                        body,
                        mention_requester: true,
                        diag_seq: diag_failure.map(|(s, _)| s),
                        idempotency_key: None,
                    },
                    None,
                    policy,
                    now_ms,
                )
                .await?;
            return Ok(Some(outcome));
        }

        if let Some((seq, err_text)) = diag_failure {
            let outcome = self
                .append_node(
                    store,
                    &bound,
                    ws,
                    item_id,
                    ThreadAppendNode::Blocked {
                        error: err_text,
                        diag_seq: Some(seq),
                        idempotency_key: None,
                    },
                    None,
                    policy,
                    now_ms,
                )
                .await?;
            return Ok(Some(outcome));
        }

        // Active non-terminal item with completed plan steps: emit a single concise milestone
        // (15s cooldown + content-hash dedup inside `append_node`).
        if !item.plan.is_empty() {
            let done_count = item.plan.iter().filter(|s| s.done).count();
            if done_count > 0
                && let Some(latest_done) = item.plan.iter().rev().find(|s| s.done)
                && !latest_done.step.trim().is_empty()
            {
                let milestone_text = format!(
                    "({}/{}) {}",
                    done_count,
                    item.plan.len(),
                    latest_done.step.trim()
                );
                let outcome = self
                    .append_node(
                        store,
                        &bound,
                        ws,
                        item_id,
                        ThreadAppendNode::Milestone {
                            text: milestone_text,
                            idempotency_key: None,
                        },
                        None,
                        policy,
                        now_ms,
                    )
                    .await?;
                return Ok(Some(outcome));
            }
        }

        Ok(None)
    }
}

/// Resolves effective `show_ai_mark` for a space/connection: space override (`space_prefs.ai_mark`)
/// takes precedence over connection default (`channel_settings.ai_mark`), defaulting to `true`.
pub fn resolve_show_ai_mark(
    r: &mut impl Read,
    ws: &str,
    conn_id: &str,
    space_id: &str,
) -> steve_store::Result<bool> {
    if let Some(sp) = steve_store::channel_spaces::preferences::settings(r, space_id)?
        && let Some(override_mark) = sp.ai_mark
    {
        return Ok(override_mark);
    }
    if let Some(acct) = steve_store::channel_spaces::account_settings::get(r, ws, conn_id)? {
        return Ok(acct.ai_mark);
    }
    Ok(true)
}

/// Formats the immediate handoff confirmation message strictly in `lang`.
pub fn format_handoff_text(lang: ConversationLanguage, trigger_text: &str) -> String {
    let brief = excerpt_brief(trigger_text, MAX_HANDOFF_BRIEF_CHARS);
    match (lang, brief.is_empty()) {
        (ConversationLanguage::Zh, false) => format!("收到，开始处理：{brief}"),
        (ConversationLanguage::Zh, true) => "收到，开始处理。".to_owned(),
        (ConversationLanguage::En, false) => format!("Got it, working on: {brief}"),
        (ConversationLanguage::En, true) => "Got it, working on it.".to_owned(),
    }
}

fn format_blocked_text(lang: ConversationLanguage, error: &str) -> String {
    let trimmed = error.trim();
    match lang {
        ConversationLanguage::Zh => format!("处理受阻：{trimmed}"),
        ConversationLanguage::En => format!("Blocked: {trimmed}"),
    }
}

fn default_terminal_text(lang: ConversationLanguage, stage: TaskStage) -> &'static str {
    match (lang, stage) {
        (ConversationLanguage::Zh, TaskStage::Completed) => "处理已完成。",
        (ConversationLanguage::Zh, TaskStage::Failed) => "处理失败。",
        (ConversationLanguage::Zh, _) => "任务已取消。",
        (ConversationLanguage::En, TaskStage::Completed) => "Task completed.",
        (ConversationLanguage::En, TaskStage::Failed) => "Task failed.",
        (ConversationLanguage::En, _) => "Task cancelled.",
    }
}

fn excerpt_brief(text: &str, max_chars: usize) -> String {
    let normalized = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let trimmed = normalized.trim();
    if trimmed.chars().count() <= max_chars {
        return trimmed.to_owned();
    }
    let keep = max_chars.saturating_sub(1);
    let mut out: String = trimmed.chars().take(keep).collect();
    out.push('…');
    out
}

fn normalize_single_sentence(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn build_locked_thread_target(
    space_id: RemoteSpaceId,
    existing_thread: Option<&ThreadId>,
    root_locator: Option<&MessageLocator>,
    can_start_from_message: bool,
) -> OutboundTarget {
    match (existing_thread, root_locator) {
        (Some(tid), loc) => OutboundTarget {
            space_id,
            thread: ThreadTarget::Existing {
                thread_id: tid.clone(),
            },
            reply_to: loc.cloned(),
            broadcast_to_space: false,
        },
        (None, Some(loc)) if can_start_from_message => OutboundTarget {
            space_id,
            thread: ThreadTarget::StartFromMessage {
                locator: loc.clone(),
            },
            reply_to: Some(loc.clone()),
            broadcast_to_space: false,
        },
        (None, Some(loc)) => OutboundTarget {
            space_id,
            thread: ThreadTarget::MainTimeline,
            reply_to: Some(loc.clone()),
            broadcast_to_space: false,
        },
        (None, None) => OutboundTarget::main_timeline(space_id),
    }
}

fn is_withdrawn_root_error(err: &ChannelError) -> bool {
    matches!(
        err.code,
        ChannelErrorCode::MessageNotFound | ChannelErrorCode::ThreadNotFound
    )
}

fn effective_chunk_chars(policy: ThreadAppendPolicy, driver_limit: usize) -> usize {
    policy
        .max_chunk_chars
        .min(driver_limit)
        .max(MIN_EFFECTIVE_CHUNK_CHARS)
}

/// Deterministic paragraph + fenced code-block chunker for delegated-user plain-text appends.
///
/// Guarantees:
/// - Never creates `ContentBlock::Card`.
/// - Preserves fenced code blocks cleanly across chunk splits (closing ```` ``` ```` and reopening
///   ```` ```lang ```` on the continuation piece).
/// - Applies `🤖 ` prefix to EVERY chunk when `show_ai_mark == true`, and NEVER when `false`.
/// - Places real `InlineNode::Mention` on chunk 1 only when `mention` is `Some`.
/// - Appends `(k/N)` badge when split across multiple chunks.
pub fn build_append_chunks(
    body: &str,
    show_ai_mark: bool,
    mention: Option<&PrincipalRef>,
    max_chars: usize,
) -> Vec<MessageContent> {
    let human_mention =
        mention.filter(|m| matches!(m.kind, PrincipalKind::Human | PrincipalKind::ExternalGuest));
    let prefix_chars = if show_ai_mark {
        AI_MARK_PREFIX.chars().count()
    } else {
        0
    };
    let mention_chars = human_mention.map_or(0, |m| {
        m.readable_label().chars().count() + MENTION_PREFIX_OVERHEAD_CHARS
    });
    let body_budget_single = max_chars
        .saturating_sub(prefix_chars + mention_chars)
        .max(MIN_EFFECTIVE_CHUNK_CHARS);

    let normalized = body.replace("\r\n", "\n");
    let raw_pieces = if normalized.chars().count() <= body_budget_single {
        vec![normalized]
    } else {
        let multi_budget = max_chars
            .saturating_sub(prefix_chars + mention_chars + CHUNK_BADGE_RESERVE_CHARS)
            .max(MIN_EFFECTIVE_CHUNK_CHARS);
        split_preserving_code_fences(&normalized, multi_budget)
    };

    let total = raw_pieces.len();
    raw_pieces
        .into_iter()
        .enumerate()
        .map(|(idx, piece)| {
            let chunk_mention = if idx == 0 { human_mention } else { None };
            let badge = if total > 1 {
                Some(format!("({}/{})", idx + 1, total))
            } else {
                None
            };
            assemble_chunk_content(&piece, show_ai_mark, chunk_mention, badge.as_deref())
        })
        .collect()
}

/// Splits Markdown/plain text into pieces each ≤ `max_chars` without breaking fenced code blocks
/// or mid-paragraph lines unnecessarily.
pub fn split_preserving_code_fences(text: &str, max_chars: usize) -> Vec<String> {
    #[derive(Debug)]
    enum Unit {
        Paragraph(String),
        CodeFence { lang: String, lines: Vec<String> },
    }

    let mut units = Vec::new();
    let lines: Vec<&str> = text.lines().collect();
    let mut i = 0usize;
    let mut para_buf: Vec<&str> = Vec::new();

    let flush_para = |buf: &mut Vec<&str>, units: &mut Vec<Unit>| {
        if !buf.is_empty() {
            units.push(Unit::Paragraph(buf.join("\n")));
            buf.clear();
        }
    };

    while i < lines.len() {
        let trimmed = lines[i].trim();
        if let Some(rest) = trimmed.strip_prefix("```") {
            flush_para(&mut para_buf, &mut units);
            let lang = rest.trim().to_owned();
            i += 1;
            let mut code_lines = Vec::new();
            while i < lines.len() {
                if lines[i].trim() == "```" {
                    i += 1;
                    break;
                }
                code_lines.push(lines[i].to_owned());
                i += 1;
            }
            units.push(Unit::CodeFence {
                lang,
                lines: code_lines,
            });
            continue;
        }
        if trimmed.is_empty() {
            flush_para(&mut para_buf, &mut units);
            i += 1;
            continue;
        }
        para_buf.push(lines[i]);
        i += 1;
    }
    flush_para(&mut para_buf, &mut units);

    let mut chunks: Vec<String> = Vec::new();
    let mut cur = String::new();

    let push_cur = |cur: &mut String, chunks: &mut Vec<String>| {
        let t = cur.trim();
        if !t.is_empty() {
            chunks.push(t.to_owned());
        }
        cur.clear();
    };

    for unit in units {
        match unit {
            Unit::Paragraph(para) => {
                let sep = if cur.is_empty() { "" } else { "\n\n" };
                if cur.chars().count() + sep.len() + para.chars().count() <= max_chars {
                    cur.push_str(sep);
                    cur.push_str(&para);
                } else {
                    if !cur.is_empty() {
                        push_cur(&mut cur, &mut chunks);
                    }
                    for sub in split_plain_text(&para, max_chars) {
                        if !cur.is_empty() {
                            push_cur(&mut cur, &mut chunks);
                        }
                        cur.push_str(&sub);
                    }
                }
            }
            Unit::CodeFence { lang, lines } => {
                let open = format!("```{lang}");
                let close = "```";
                let full_code = format!("{open}\n{}\n{close}", lines.join("\n"));
                let sep = if cur.is_empty() { "" } else { "\n\n" };
                if cur.chars().count() + sep.len() + full_code.chars().count() <= max_chars {
                    cur.push_str(sep);
                    cur.push_str(&full_code);
                    continue;
                }
                if !cur.is_empty() {
                    push_cur(&mut cur, &mut chunks);
                }
                // Split code block across chunks while keeping valid opening/closing fences on EVERY piece.
                let fence_overhead = open.chars().count() + close.chars().count() + 2;
                let inner_budget = max_chars
                    .saturating_sub(fence_overhead)
                    .max(MIN_CODE_FENCE_INNER_CHARS);
                let mut code_buf = String::new();
                for line in lines {
                    for piece in split_single_line(&line, inner_budget) {
                        let line_sep = if code_buf.is_empty() { "" } else { "\n" };
                        if code_buf.chars().count() + line_sep.len() + piece.chars().count()
                            <= inner_budget
                        {
                            code_buf.push_str(line_sep);
                            code_buf.push_str(&piece);
                        } else {
                            if !code_buf.is_empty() {
                                chunks.push(format!("{open}\n{code_buf}\n{close}"));
                                code_buf.clear();
                            }
                            code_buf.push_str(&piece);
                        }
                    }
                }
                if !code_buf.is_empty() {
                    cur = format!("{open}\n{code_buf}\n{close}");
                }
            }
        }
    }
    push_cur(&mut cur, &mut chunks);

    if chunks.is_empty() {
        chunks.push(String::new());
    }
    chunks
}

fn split_plain_text(para: &str, max_chars: usize) -> Vec<String> {
    if para.chars().count() <= max_chars {
        return vec![para.to_owned()];
    }
    let mut out = Vec::new();
    let mut cur = String::new();
    for line in para.lines() {
        for piece in split_single_line(line, max_chars) {
            let sep = if cur.is_empty() { "" } else { "\n" };
            if cur.chars().count() + sep.len() + piece.chars().count() <= max_chars {
                cur.push_str(sep);
                cur.push_str(&piece);
            } else {
                if !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
                cur.push_str(&piece);
            }
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

fn split_single_line(line: &str, max_chars: usize) -> Vec<String> {
    if line.chars().count() <= max_chars {
        return vec![line.to_owned()];
    }
    let mut out = Vec::new();
    let mut rest = line;
    while !rest.is_empty() {
        if rest.chars().count() <= max_chars {
            out.push(rest.to_owned());
            break;
        }
        let end_byte = rest
            .char_indices()
            .nth(max_chars)
            .map_or(rest.len(), |(idx, _)| idx);
        let window = &rest[..end_byte];
        // Prefer breaking at whitespace so URLs and words stay intact whenever possible.
        let split_at = window
            .rfind(char::is_whitespace)
            .filter(|&pos| pos > end_byte / 2)
            .unwrap_or(end_byte);
        out.push(rest[..split_at].trim_end().to_owned());
        rest = rest[split_at..].trim_start();
    }
    out
}

fn assemble_chunk_content(
    piece: &str,
    show_ai_mark: bool,
    mention: Option<&PrincipalRef>,
    badge: Option<&str>,
) -> MessageContent {
    let mut blocks: Vec<ContentBlock> = Vec::new();
    let mut lead_inlines: Vec<InlineNode> = Vec::new();

    if show_ai_mark {
        lead_inlines.push(InlineNode::text(AI_MARK_PREFIX));
    }
    if let Some(req) =
        mention.filter(|m| matches!(m.kind, PrincipalKind::Human | PrincipalKind::ExternalGuest))
    {
        lead_inlines.push(InlineNode::Mention {
            target: MentionTarget::User {
                principal: req.clone(),
                is_self: false,
            },
        });
        let multi_line = piece.contains('\n');
        lead_inlines.push(InlineNode::text(if multi_line { "\n" } else { " " }));
    }

    // Parse piece into Paragraph + CodeBlock units (strictly ZERO Card blocks).
    let lines: Vec<&str> = piece.lines().collect();
    let mut i = 0usize;
    let mut para_lines: Vec<&str> = Vec::new();
    let mut lead_attached = lead_inlines.is_empty();

    let flush_para = |para_lines: &mut Vec<&str>,
                      blocks: &mut Vec<ContentBlock>,
                      lead_inlines: &mut Vec<InlineNode>,
                      lead_attached: &mut bool| {
        if para_lines.is_empty() {
            return;
        }
        let mut inlines = Vec::new();
        if !*lead_attached {
            inlines.append(lead_inlines);
            *lead_attached = true;
        }
        inlines.push(InlineNode::text(para_lines.join("\n")));
        blocks.push(ContentBlock::Paragraph { inlines });
        para_lines.clear();
    };

    while i < lines.len() {
        let trimmed = lines[i].trim();
        if let Some(rest) = trimmed.strip_prefix("```") {
            flush_para(
                &mut para_lines,
                &mut blocks,
                &mut lead_inlines,
                &mut lead_attached,
            );
            if !lead_attached {
                blocks.push(ContentBlock::Paragraph {
                    inlines: std::mem::take(&mut lead_inlines),
                });
                lead_attached = true;
            }
            let lang = rest.trim();
            let language = (!lang.is_empty()).then(|| lang.to_owned());
            i += 1;
            let mut code = Vec::new();
            while i < lines.len() {
                if lines[i].trim() == "```" {
                    i += 1;
                    break;
                }
                code.push(lines[i]);
                i += 1;
            }
            blocks.push(ContentBlock::CodeBlock {
                language,
                code: code.join("\n"),
            });
            continue;
        }
        if trimmed.is_empty() {
            flush_para(
                &mut para_lines,
                &mut blocks,
                &mut lead_inlines,
                &mut lead_attached,
            );
            i += 1;
            continue;
        }
        para_lines.push(lines[i]);
        i += 1;
    }
    flush_para(
        &mut para_lines,
        &mut blocks,
        &mut lead_inlines,
        &mut lead_attached,
    );

    if !lead_attached && !lead_inlines.is_empty() {
        blocks.push(ContentBlock::Paragraph {
            inlines: lead_inlines,
        });
    }
    if let Some(b) = badge {
        blocks.push(ContentBlock::Paragraph {
            inlines: vec![InlineNode::text(b)],
        });
    }

    MessageContent::from_blocks(blocks, ContentProvenance::default())
}

struct SendLockedParams<'a> {
    ws: &'a str,
    connection_id: &'a str,
    hub_space_id: &'a str,
    reply_to_message_id: Option<&'a str>,
    sender_account_id: Option<&'a str>,
    target: OutboundTarget,
    idem_base: &'a str,
}

async fn send_locked_chunks(
    store: &Store,
    bound: &BoundDriver,
    hello: &steve_channel_api::ChannelHello,
    params: &SendLockedParams<'_>,
    chunks: &[MessageContent],
) -> Result<(Option<ThreadId>, Option<String>, usize), ChannelError> {
    let mut locked_thread = match &params.target.thread {
        ThreadTarget::Existing { thread_id } => Some(thread_id.clone()),
        _ => None,
    };
    let mut first_cm_id = None;

    for (idx, content) in chunks.iter().enumerate() {
        let target = if idx == 0 {
            params.target.clone()
        } else if let Some(tid) = &locked_thread {
            OutboundTarget {
                space_id: params.target.space_id.clone(),
                thread: ThreadTarget::Existing {
                    thread_id: tid.clone(),
                },
                reply_to: params.target.reply_to.clone(),
                broadcast_to_space: false,
            }
        } else {
            // Chunk 1 did not return a thread ID: never re-issue `StartFromMessage` on subsequent
            // chunks (keep anchoring via `reply_to` on main timeline).
            OutboundTarget {
                space_id: params.target.space_id.clone(),
                thread: ThreadTarget::MainTimeline,
                reply_to: params.target.reply_to.clone(),
                broadcast_to_space: false,
            }
        };

        let idem = if chunks.len() == 1 {
            params.idem_base.to_owned()
        } else {
            format!("{}:p{}", params.idem_base, idx + 1)
        };
        let receipt = bound
            .driver()
            .send_message(SendMessageReq {
                idempotency_key: IdempotencyKey::new(idem),
                expected_sender: hello.self_principal.id.clone(),
                expected_mode: hello.account_mode,
                target: target.clone(),
                content: content.clone(),
                silent: false,
                suppress_link_previews: false,
            })
            .await?;

        if locked_thread.is_none()
            && let Some(tid) = receipt.thread_id.clone()
        {
            locked_thread = Some(tid);
        }

        let cm_id = steve_store::uid("cm");
        let thread_key = locked_thread.as_ref().map(|t| t.as_str());
        let reply_ext = target
            .reply_to
            .as_ref()
            .and_then(|l| l.platform_id.as_ref().map(|p| p.as_str()));
        let persisted = store.write(|w| {
            record_sent_v2(
                w,
                &SentOutboundV2 {
                    id: &cm_id,
                    ws: params.ws,
                    connection_id: params.connection_id,
                    space_id: params.hub_space_id,
                    thread_key,
                    reply_to_external: reply_ext,
                    reply_to_message_id: if idx == 0 {
                        params.reply_to_message_id
                    } else {
                        None
                    },
                    sender_account_id: params.sender_account_id,
                    on_behalf: "proxy",
                    content,
                    platform_id: receipt.locator.platform_id.as_ref().map(|p| p.as_str()),
                    source_id: receipt.locator.source_id.as_ref().map(|s| s.as_str()),
                    sent_at: receipt.sent_at.0,
                },
            )
        });
        if persisted.is_ok() && first_cm_id.is_none() {
            first_cm_id = Some(cm_id);
        } else if let Err(err) = persisted {
            tracing::warn!(
                space_id = %params.hub_space_id,
                "failed to persist delegated-user thread_append message: {err}"
            );
        }
    }

    Ok((locked_thread, first_cm_id, chunks.len()))
}

struct BindingContext {
    remote_space: RemoteSpaceId,
    root_locator: Option<MessageLocator>,
    sender_account: Option<String>,
    root_text: Option<String>,
    requester_is_bot: bool,
}

fn resolve_binding_context(
    r: &mut impl Read,
    binding: &TaskChannelBinding,
) -> ChannelResult<Option<BindingContext>> {
    let Some(space) = steve_store::channel_spaces::rows::get_in_workspace(
        r,
        &binding.workspace_id,
        &binding.space_id,
    )?
    else {
        return Ok(None);
    };
    let remote_space = RemoteSpaceId::new(space.external_id.clone());
    let mut root_text = None;
    let mut requester_is_bot = false;
    let root_locator = if let Some(mid) = binding.root_message_id.as_deref() {
        requester_is_bot =
            crate::membership::is_non_human_message_sender(r, &binding.workspace_id, mid)?;
        let ext = steve_store::channel_message_repo::ingress::external_id_in_space(
            r,
            &binding.workspace_id,
            &binding.space_id,
            mid,
        )?;
        let seen_source =
            steve_store::channel_message_repo::provider::source_id(r, mid, &binding.connection_id)?;
        if let Ok(map) =
            steve_store::channel_message_repo::v2::load_v2_by_ids(r, &[mid.to_owned()], -1)
            && let Some(msg) = map.get(mid)
        {
            root_text = Some(msg.content.plain_fallback.clone());
        }
        match (
            ext.filter(|s| !s.trim().is_empty()),
            seen_source.filter(|s| !s.trim().is_empty()),
        ) {
            (Some(pid), Some(sid)) => Some(MessageLocator::both(
                remote_space.clone(),
                MessageSourceId::from(sid),
                PlatformMessageId::from(pid),
            )),
            (Some(pid), None) => Some(MessageLocator::from_platform(
                remote_space.clone(),
                PlatformMessageId::from(pid),
            )),
            (None, Some(sid)) => Some(MessageLocator::from_source(
                remote_space.clone(),
                MessageSourceId::from(sid),
            )),
            (None, None) => None,
        }
    } else {
        None
    };

    let sender_account =
        crate::bindings::connection_account(r, &binding.workspace_id, &binding.connection_id)
            .ok()
            .map(|(acc, _)| acc);
    Ok(Some(BindingContext {
        remote_space,
        root_locator,
        sender_account,
        root_text,
        requester_is_bot,
    }))
}

/// Resolves an external-safe terminal body for a closed task.
///
/// Intentionally excludes `item.closed_reason` because `steve-core` stores internal owner-facing
/// lifecycle audit notes there (e.g. proposal rejection or cancellation text addressed to the
/// owner) that must never be relayed into external IM chats.
pub(crate) fn resolve_terminal_body(
    store: &Store,
    item: &Item,
    stage: TaskStage,
    diag_failure: Option<&(i64, String)>,
) -> String {
    match stage {
        TaskStage::Completed => store
            .read(|r| steve_store::decision_repo::delivery_summary(r, &item.id))
            .ok()
            .flatten()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| item.title.trim().to_owned()),
        TaskStage::Failed => diag_failure
            .map(|(_, err)| err.trim().to_owned())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| item.title.trim().to_owned()),
        TaskStage::Cancelled => String::new(),
        _ => item.title.trim().to_owned(),
    }
}

pub(crate) fn item_stage(item: &Item) -> TaskStage {
    if item.is_completed() {
        return TaskStage::Completed;
    }
    if item.is_closed() {
        return if item.outcome.as_deref() == Some("failed") {
            TaskStage::Failed
        } else {
            TaskStage::Cancelled
        };
    }
    if item.is_paused() {
        return TaskStage::Blocked;
    }
    TaskStage::Progress
}

pub(crate) fn latest_failure_summary(
    r: &mut impl Read,
    item_id: &str,
    after_seq: i64,
) -> steve_store::Result<Option<(i64, String)>> {
    let Some(failure) = steve_store::diagnostics::latest_item_failure(r, item_id, after_seq)?
    else {
        return Ok(None);
    };
    let text = match failure.session {
        Some(session) => steve_store::session_repo::latest_system_text(r, &session)?,
        None => None,
    };
    let reason = text
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| failure.kind.clone());
    Ok(Some((failure.seq, reason)))
}

fn node_stage(node: &ThreadAppendNode) -> TaskStage {
    match node {
        ThreadAppendNode::Milestone { .. } => TaskStage::Milestone,
        ThreadAppendNode::Blocked { .. } => TaskStage::Blocked,
        ThreadAppendNode::Terminal { stage, .. } => *stage,
    }
}

fn record_append_metrics(stage: TaskStage, outcome: &'static str, chunks: usize) {
    metrics::counter!(
        "steve_channel_thread_append_total",
        "stage" => stage.as_str(),
        "outcome" => outcome
    )
    .increment(1);
    if chunks > 0 {
        metrics::counter!("steve_channel_thread_append_chunks_total").increment(chunks as u64);
    }
}

fn sha256_hex(s: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(s.as_bytes());
    let digest = hasher.finalize();
    let mut out = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}
