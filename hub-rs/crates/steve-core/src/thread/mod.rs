//! Thread runtime: durable per-space serial reply tasks (`thread_reply_tasks`), immutable reply
//! receipts (`thread_reply_receipts`), durable submit idempotency (`thread_submit_keys`),
//! origin-scoped item dispatch (`thread_dispatch_refs`), and bounded global concurrency.

mod a2ui;
pub mod decide;
#[cfg(test)]
mod eval;
pub mod flowback;
mod handle;
pub mod handoff;
mod offer;
pub mod onboard;
pub(crate) mod progress;
pub mod project_infer;
pub mod remote_node;
mod reroute;
pub mod research;
mod route_action;
pub mod tags;
pub mod title;

pub use a2ui::{A2uiActed, A2uiAction};
pub use offer::{Handled, OfferAction, OfferBatchItem, OfferOverride};
pub use progress::bound_chars;
pub use project_infer::ProjectCandidate;
pub use reroute::RerouteTo;
pub use research::{
    RESUME_WINDOW, ResearchOutcome, ResearchRequest, ResearchSink, Researcher, ResumeFrom, RunEnd,
    ToolRunningSeen, ToolSeen,
};
pub use title::{fallback_title, validate_generated_title};

use crate::Core;
use crate::error::{CoreError, Result};
use crate::gateway::{self, FocusItem, Route, RouteCtx, Said};
use crate::repo::{FileRef, Message};
use crate::util::{js_head, js_len, now};
use regex::Regex;
use serde_json::{Map, Value, json};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex, OnceLock};
use steve_modules::contacts::item_people::{self, Mention};
use steve_store::{
    EditQueuedOutcome, StopTaskOutcome, SubmitInput, SubmitOutcome, WithdrawOutcome, thread,
};
use steve_types::{MAX_THREAD_REFS, ThreadRef, ThreadRouteDelivery, ThreadRouteRefSource};
use tokio::sync::{Notify, Semaphore};
use tokio_util::sync::CancellationToken;

/// Maximum summary length displayed on a thread supplement/reopen card while full text lives in the item timeline.
pub(crate) const SUPPLEMENT_CARD_SUMMARY_CHARS: usize = 160;

pub(crate) fn make_card_summary(text: &str) -> (String, bool) {
    let compact: String = text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    let trimmed = text.trim();
    if js_len(&compact) <= SUPPLEMENT_CARD_SUMMARY_CHARS {
        (compact, js_len(trimmed) > SUPPLEMENT_CARD_SUMMARY_CHARS)
    } else {
        (
            format!("{}…", js_head(&compact, SUPPLEMENT_CARD_SUMMARY_CHARS - 1)),
            true,
        )
    }
}

pub(crate) fn record_route_metric(ref_source: ThreadRouteRefSource, delivery: ThreadRouteDelivery) {
    metrics::counter!(
        "steve_thread_route_total",
        "ref_source" => ref_source.as_str(),
        "delivery" => delivery.as_str(),
    )
    .increment(1);
}

pub(crate) fn record_route_ref_rejected(source: &'static str) {
    metrics::counter!("steve_thread_route_ref_rejected_total", "source" => source).increment(1);
}

pub(crate) fn record_route_split_tasks(count: usize) {
    metrics::histogram!("steve_thread_route_split_tasks").record(count as f64);
}

pub(crate) fn record_route_override(action: &'static str) {
    metrics::counter!("steve_thread_route_override_total", "action" => action).increment(1);
}

static AT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^@(\S+)\s*").expect("valid regex"));

/// Maximum number of spaces executing thread tasks concurrently across the Hub.
pub const MAX_CONCURRENT_SPACES: usize = 4;

/// The web conversation's `messages.space`.
pub const MAIN: &str = thread::MAIN_SPACE;

/// How often a chat answer being written goes out (`steve.draft`), in ms.
const DRAFT_EVERY: i64 = 50;

/// Text persisted when a user explicitly stops an in-progress or queued thread reply.
pub const STOPPED_REPLY_TEXT: &str = "好，停下了。要我换个方式就直接说。";

/// Outcome of requesting cancellation of in-progress work in a conversation space.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum StopSpaceOutcome {
    /// An active `claimed` task was marked for cancellation and signalled in memory.
    CancellingActive,
    /// A waiting `queued` task was settled directly as `stopped` without executing.
    StoppedQueued,
    /// No active or queued task existed (or it was already stopping/stopped).
    Idle,
}

impl StopSpaceOutcome {
    pub const fn stopped(self) -> bool {
        !matches!(self, Self::Idle)
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::CancellingActive => "cancelling_active",
            Self::StoppedQueued => "stopped_queued",
            Self::Idle => "idle",
        }
    }
}

/// What `thread_ready` woke on startup.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub struct ThreadReady {
    pub resumed: usize,
    pub held: usize,
    pub failed: usize,
}

/// Whether “@`at`” names the bot called `name`: “名字” or “名字Bot”, spaces ignored.
fn names_bot(name: &str, at: &str) -> bool {
    let squash = |s: &str| s.split_whitespace().collect::<String>();
    let n = squash(name);
    let a = squash(at);
    a == n || a == n.clone() + "Bot"
}

/// A message as the router reads it: attachments are noted; the bot gets the files themselves.
fn routed_text(text: &str, files: &[FileRef]) -> String {
    if files.is_empty() {
        return text.to_string();
    }
    let list = files
        .iter()
        .map(|f| format!("{} · {}", f.name, f.mime.split(';').next().unwrap_or("")))
        .collect::<Vec<_>>()
        .join("、");
    format!("{text}\n（附带 {} 个附件：{list}）", files.len())
}

/// A conversation: the web's (`steve`) or a guest one — an IM space's (`chan:<space>`).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Conv {
    pub space: String,
    /// read-only research may answer here
    pub research: bool,
    /// a turn may become an item here
    pub items: bool,
    /// only the workspace's owner reads it (their private chat with Steve)
    pub owner_only: bool,
    /// the person speaking may start work: the workspace's owner
    pub start: bool,
    /// tool-needing requests preflight directly to an item where `items` allows one
    #[serde(default)]
    pub hands_on: bool,
}

impl Default for Conv {
    fn default() -> Self {
        Self::main()
    }
}

impl Conv {
    pub fn main() -> Self {
        Self {
            space: MAIN.into(),
            research: true,
            items: true,
            owner_only: false,
            start: true,
            hands_on: false,
        }
    }
    /// A conversation whose turns are not the user's own (an IM space).
    pub fn guest(&self) -> bool {
        self.space != MAIN
    }
}

/// Structured category of a guest conversation step (aligned with ACP tool kinds).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GuestStepKind {
    Think,
    Read,
    Search,
    Exec,
    Edit,
    Fetch,
    Other,
}

impl GuestStepKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Think => "think",
            Self::Read => "read",
            Self::Search => "search",
            Self::Exec => "exec",
            Self::Edit => "edit",
            Self::Fetch => "fetch",
            Self::Other => "other",
        }
    }
}

/// Typed structured result payload attached to a [`GuestStep`].
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(untagged)]
pub enum GuestStepResult {
    ChannelCompose {
        outcome: String,
        model: Option<String>,
        hits: usize,
        anchors: usize,
    },
    CommandTool {
        tool: String,
        source: String,
        boundary: String,
        outcome: String,
    },
}

/// Structured step reported by a guest conversation host (e.g. channel composer).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GuestStep {
    pub name: String,
    pub kind: GuestStepKind,
    pub brief: String,
    pub description: String,
    pub ok: bool,
    pub error: Option<String>,
    pub ms: i64,
    pub result: Option<GuestStepResult>,
}

/// Result of a guest conversation host composing a reply (`ConvHost::answer` / `research_answer`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GuestAnswer {
    pub text: String,
    /// Actual model that generated the reply, if known.
    pub model: Option<String>,
    /// Brief reasoning behind the composed reply (bounded in length before persistence).
    pub thought: Option<String>,
    /// Structured channel-side steps executed while composing the reply.
    pub steps: Vec<GuestStep>,
}

impl From<String> for GuestAnswer {
    fn from(text: String) -> Self {
        Self {
            text,
            ..Self::default()
        }
    }
}

impl From<&str> for GuestAnswer {
    fn from(text: &str) -> Self {
        Self::from(text.to_string())
    }
}

/// What owns guest conversations (the channel module, through the hub).
#[async_trait::async_trait]
pub trait ConvHost: Send + Sync {
    async fn answer(
        &self,
        ws: &str,
        space: &str,
        origin: &str,
    ) -> std::result::Result<GuestAnswer, steve_modules::gateway::GatewayError>;

    fn research_context(&self, ws: &str, space: &str, origin: &str) -> String;

    /// Returns `true` when inline research for `origin` must remain strictly restricted to that
    /// channel space's own tools (`steve_im_history`, `steve_im_thread`, `steve_im_media`) with
    /// zero workspace memory, projects, or cross-source tools.
    fn space_only_research(&self, _ws: &str, _space: &str, _origin: &str) -> bool {
        false
    }

    /// Returns `true` when ambient workspace context (`chat_context`) must be omitted because
    /// the space is external/unknown and relies on explicitly tracked tool outputs instead.
    fn skip_workspace_context(&self, _ws: &str, _space: &str, _origin: &str) -> bool {
        false
    }

    /// Returns secret-free tool steps captured by the channel module for `(origin, run_id)`
    /// (for example external/unknown `/a` tool calls and `steve_tool_call` inner connector ops).
    fn command_tool_steps(
        &self,
        _ws: &str,
        _space: &str,
        _origin: &str,
        _run_id: &str,
    ) -> Vec<GuestStep> {
        vec![]
    }

    async fn research_answer(
        &self,
        _ws: &str,
        _space: &str,
        _origin: &str,
        text: &str,
    ) -> std::result::Result<GuestAnswer, String> {
        Ok(GuestAnswer::from(text))
    }

    fn said(&self, ws: &str, space: &str, id: &str);
}

/// Where a message goes besides the router: straight to an item, quoting a message, or structured refs.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct SayTo {
    pub item: Option<String>,
    pub reply_to: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub refs: Vec<ThreadRef>,
}

/// Maximum retries when the thread router returns unusable (malformed/invalid) output.
/// One retry recovers occasional bad JSON without hiding persistent failures or stalling turns.
pub(super) const ROUTE_UNUSABLE_OUTPUT_MAX_RETRIES: u32 = 1;
/// Maximum retries when a tool-less router call fails with `GatewayError::NeedsTools`.
/// One deterministic retry (preferring an alternate model if available, plus an explicit tool-ban
/// reminder) recovers occasional model slips without looping or reclassifying to research.
pub(super) const ROUTE_NEEDS_TOOLS_MAX_RETRIES: u32 = 1;

/// Prefix isolating promoted background `research` tasks from workspace `items.id` inside the
/// router allowlist and focus list.
const SCOPE_RESEARCH_TASK_PREFIX: &str = "task:";

/// Active background task presented to the owner-scope router (#1276).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScopeRouteTask {
    Item {
        item_id: String,
        ref_code: String,
        title: String,
        status: String,
        origin: String,
    },
    ResearchTask {
        ref_code: String,
        title: String,
        origin: String,
    },
}

impl ScopeRouteTask {
    fn ref_code(&self) -> &str {
        match self {
            Self::Item { ref_code, .. } | Self::ResearchTask { ref_code, .. } => ref_code,
        }
    }
}

/// Verified target emitted when the owner-scope router picks `supplement` (or `status`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScopeRouteTarget {
    Item { item_id: String },
    ResearchTask { ref_code: String },
}

/// Allowed routing classification inside an owner persistent conversation scope.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScopeRouteKind {
    Answer,
    Research,
    Item,
    Supplement,
    Ask,
    Status,
}

impl ScopeRouteKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Answer => "answer",
            Self::Research => "research",
            Self::Item => "item",
            Self::Supplement => "supplement",
            Self::Ask => "ask",
            Self::Status => "status",
        }
    }
}

/// Compact prior turn utterance passed to [`Core::route_scope_turn`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScopeRouteSaid {
    pub author: String,
    pub text: String,
}

/// Input contract for [`Core::route_scope_turn`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScopeRouteRequest {
    pub ws: String,
    pub text: String,
    pub history: Vec<ScopeRouteSaid>,
    pub active_tasks: Vec<ScopeRouteTask>,
    pub refs: Vec<ThreadRef>,
    /// Strips workspace-wide projects, bots, and tags from router context for external/unknown or
    /// `SpaceOnly` scopes.
    pub isolate_workspace_catalog: bool,
}

/// Resolved routing decision returned by [`Core::route_scope_turn`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScopeRouteOutcome {
    pub kind: ScopeRouteKind,
    pub target: Option<ScopeRouteTarget>,
    pub title: String,
    pub goal: String,
    pub reply: String,
    pub project: Option<String>,
    /// True when the caller should list running tasks (`ref_code` + title) for owner disambiguation.
    pub needs_task_clarify: bool,
    pub used_model: bool,
}

/// Typed failure surfaced by [`Core::route_scope_turn`] (never silently converted into an `Item`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScopeRouteError {
    LocalNodeUpdating(String),
    Failed(String),
}

impl std::fmt::Display for ScopeRouteError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::LocalNodeUpdating(msg) | Self::Failed(msg) => f.write_str(msg),
        }
    }
}

impl std::error::Error for ScopeRouteError {}

/// Optional per-turn offer, structured-reference, scope focus override, and retry options passed
/// into the thread router.
#[derive(Default)]
pub(crate) struct RouteTurnContext<'a> {
    pub active_offers: Option<gateway::ActiveOfferContext>,
    pub refs: &'a [ThreadRef],
    pub focus_override: Option<Vec<gateway::FocusItem>>,
    pub extra_item_ids: &'a [String],
    pub scope_isolated: bool,
    pub strip_workspace_catalog: bool,
    pub options: gateway::RouteOptions<'a>,
}

pub(crate) enum RouteRetryOutcome {
    Routed(Box<Route>),
    Stopped,
}

pub(crate) struct RouteRetryParams<'a> {
    pub run_id: &'a str,
    pub ws: &'a str,
    pub text: &'a str,
    pub history: &'a [Said],
    pub promote: bool,
    pub guest: bool,
    pub active_offers: Option<gateway::ActiveOfferContext>,
    pub refs: &'a [ThreadRef],
    pub focus_override: Option<Vec<gateway::FocusItem>>,
    pub extra_item_ids: &'a [String],
    pub scope_isolated: bool,
    pub strip_workspace_catalog: bool,
}

fn text_contains_ascii_ci(haystack: &str, needle: &str) -> bool {
    !needle.is_empty()
        && haystack
            .to_ascii_lowercase()
            .contains(&needle.to_ascii_lowercase())
}

fn resolve_scope_route_target(
    raw: Option<&str>,
    active_tasks: &[ScopeRouteTask],
) -> Option<ScopeRouteTarget> {
    let trimmed = raw?.trim().trim_start_matches('#');
    if trimmed.is_empty() {
        return None;
    }
    let prefix_len = SCOPE_RESEARCH_TASK_PREFIX.len();
    if trimmed.len() > prefix_len
        && trimmed.is_char_boundary(prefix_len)
        && trimmed[..prefix_len].eq_ignore_ascii_case(SCOPE_RESEARCH_TASK_PREFIX)
    {
        let raw_ref = trimmed[prefix_len..].trim();
        return active_tasks.iter().find_map(|task| match task {
            ScopeRouteTask::ResearchTask { ref_code, .. }
                if ref_code.eq_ignore_ascii_case(raw_ref) =>
            {
                Some(ScopeRouteTarget::ResearchTask {
                    ref_code: ref_code.clone(),
                })
            }
            _ => None,
        });
    }
    active_tasks.iter().find_map(|task| match task {
        ScopeRouteTask::Item { item_id, .. } if item_id.eq_ignore_ascii_case(trimmed) => {
            Some(ScopeRouteTarget::Item {
                item_id: item_id.clone(),
            })
        }
        _ => None,
    })
}

/// Outcome returned after submitting a message to a thread space.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SayReceipt {
    pub message_id: String,
    pub duplicate: bool,
    pub in_flight_duplicate: bool,
}

/// `meta.steps` on a Steve reply.
#[derive(Default)]
pub(crate) struct Steps {
    pub(crate) route: Option<Value>,
    pub(crate) answer: Option<Value>,
    pub(crate) research: Option<Value>,
    pub(crate) plan: Vec<steve_types::ThreadPlanEntry>,
    pub(crate) thoughts: Vec<steve_types::ThreadLiveThought>,
    pub(crate) subtasks: Vec<steve_types::ThreadSubtask>,
    pub(crate) tools: Vec<Value>,
}

impl Steps {
    pub(crate) fn json(&self, ms: i64) -> Value {
        let mut m = Map::new();
        if let Some(r) = &self.route {
            m.insert("route".into(), r.clone());
        }
        if let Some(a) = &self.answer {
            m.insert("answer".into(), a.clone());
        }
        if let Some(a) = &self.research {
            m.insert("research".into(), a.clone());
        }
        if !self.plan.is_empty() {
            m.insert("plan".into(), json!(self.plan));
        }
        if !self.thoughts.is_empty() {
            m.insert("thoughts".into(), json!(self.thoughts));
        }
        if !self.subtasks.is_empty() {
            m.insert("subtasks".into(), json!(self.subtasks));
        }
        m.insert("tools".into(), json!(self.tools));
        m.insert("ms".into(), json!(ms));
        Value::Object(m)
    }

    pub(crate) fn record_persisted_metrics(&self, space: &str) {
        let space_kind = if space == MAIN { "main" } else { "guest" };
        if !self.thoughts.is_empty() {
            metrics::counter!(
                "steve_thread_persisted_steps_total",
                "space_kind" => space_kind,
                "kind" => "thought",
            )
            .increment(self.thoughts.len() as u64);
        }
        if !self.plan.is_empty() {
            metrics::counter!(
                "steve_thread_persisted_steps_total",
                "space_kind" => space_kind,
                "kind" => "plan",
            )
            .increment(1);
        }
        if !self.subtasks.is_empty() {
            metrics::counter!(
                "steve_thread_persisted_steps_total",
                "space_kind" => space_kind,
                "kind" => "subtask",
            )
            .increment(self.subtasks.len() as u64);
        }
        if !self.tools.is_empty() {
            metrics::counter!(
                "steve_thread_persisted_steps_total",
                "space_kind" => space_kind,
                "kind" => "tool",
            )
            .increment(self.tools.len() as u64);
        }
    }

    pub(crate) fn begin(steps: &Mutex<Steps>, name: &str, args: Value) -> (usize, i64) {
        let mut s = lock(steps);
        s.tools
            .push(json!({"name": name, "args": args, "status": "ok", "ms": 0}));
        (s.tools.len() - 1, now())
    }

    pub(crate) fn end<T>(
        steps: &Mutex<Steps>,
        (i, t0): (usize, i64),
        r: Result<T>,
        result: impl Fn(&T) -> Value,
    ) -> Result<T> {
        let mut s = lock(steps);
        let t = &mut s.tools[i];
        match &r {
            Ok(x) => t["result"] = result(x),
            Err(e) => {
                t["status"] = json!("failed");
                t["error"] = json!(js_head(&e.to_string(), 200));
            }
        }
        t["ms"] = json!(now() - t0);
        r
    }
}

/// `meta.steps.route`: the model's choice and what the guards made of it.
pub(crate) fn route_step(r: &Route, d: Option<&decide::Decision>, ms: i64) -> Value {
    json!({
        "kind": d.map(|d| d.kind.as_str()).unwrap_or(r.kind.as_str()),
        "modelKind": r.kind,
        "confidence": r.confidence,
        "signals": r.signals,
        "guard": d.and_then(|d| d.guard),
        "title": r.title, "project": r.project, "tags": r.tag_ids,
        "newTags": r.new_tags.iter().map(|t| &t.name).collect::<Vec<_>>(),
        "refItems": r.items,
        "refWhy": r.item_why,
        "refRejected": r.item_ref_rejected,
        "relations": r.relations,
        "why": r.why, "model": r.model, "ms": ms
    })
}

pub(crate) fn stamp_route_step(
    step: &mut Value,
    ref_source: ThreadRouteRefSource,
    delivery: ThreadRouteDelivery,
    split_count: usize,
) {
    if let Some(obj) = step.as_object_mut() {
        obj.insert("refSource".into(), json!(ref_source));
        obj.insert("delivery".into(), json!(delivery));
        obj.insert("splitCount".into(), json!(split_count));
    }
}

/// In-memory cancellation signal for a running task (paired with durable `cancel_requested_at`).
#[derive(Clone, Default)]
pub(crate) struct Stop {
    flag: Arc<AtomicBool>,
    token: CancellationToken,
}

impl Stop {
    pub(crate) fn stop(&self) {
        self.flag.store(true, Ordering::SeqCst);
        self.token.cancel();
    }
    pub(crate) fn is_stopped(&self) -> bool {
        self.flag.load(Ordering::SeqCst)
    }
    pub(crate) async fn stopped(&self) {
        self.token.cancelled().await
    }
    pub(crate) fn flag(&self) -> Arc<AtomicBool> {
        self.flag.clone()
    }
}

/// A conversation message forwarded to an item (stored durably in `thread_forwarded`).
pub(crate) struct Forwarded {
    pub(crate) mid: String,
    pub(crate) asked: bool,
}

struct LiveMainEntry {
    task_id: String,
    snapshot: steve_types::ThreadLiveSnapshot,
}

/// Ephemeral execution runtime; all durable state lives in `steve-store` (`thread_*` tables).
pub(crate) struct ThreadRuntime {
    workers: Mutex<HashMap<(String, String), Arc<Notify>>>,
    budget: Arc<Semaphore>,
    stops: Mutex<HashMap<String, Stop>>,
    running_phase: Mutex<HashMap<(String, String), &'static str>>,
    live_main: Mutex<HashMap<String, LiveMainEntry>>,
    researcher: OnceLock<Arc<dyn Researcher>>,
    host: OnceLock<Arc<dyn ConvHost>>,
    acting: Mutex<()>,
}

impl Default for ThreadRuntime {
    fn default() -> Self {
        Self {
            workers: Mutex::default(),
            budget: Arc::new(Semaphore::new(MAX_CONCURRENT_SPACES)),
            stops: Mutex::default(),
            running_phase: Mutex::default(),
            live_main: Mutex::default(),
            researcher: OnceLock::new(),
            host: OnceLock::new(),
            acting: Mutex::new(()),
        }
    }
}

pub(crate) fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// A message hidden from conversation views (folded flow-back, withdrawn tombstone).
pub fn hidden(m: &Message) -> bool {
    m.meta.get("hidden").is_some_and(gateway::truthy)
}

pub(crate) fn meta_of(m: &Message) -> Map<String, Value> {
    m.meta.as_object().cloned().unwrap_or_default()
}

fn submit_digest(text: &str, to: &SayTo, files: &[FileRef], mentions: &[Mention]) -> String {
    let file_ids: Vec<&str> = files.iter().map(|f| f.id.as_str()).collect();
    let payload = json!({
        "text": text,
        "item": to.item,
        "reply_to": to.reply_to,
        "refs": to.refs,
        "files": file_ids,
        "mentions": mentions,
    });
    steve_store::sha(&payload.to_string())
}

impl Core {
    /// Post the user's message and enqueue a durable reply task for its space.
    pub fn say(&self, ws: &str, text: &str, files: &[FileRef]) -> Result<String> {
        self.say_as(ws, None, text, files, &[])
    }

    pub fn say_as(
        &self,
        ws: &str,
        user: Option<&str>,
        text: &str,
        files: &[FileRef],
        mentions: &[Mention],
    ) -> Result<String> {
        self.say_to(ws, user, text, files, mentions, SayTo::default())
    }

    pub fn say_to(
        &self,
        ws: &str,
        user: Option<&str>,
        text: &str,
        files: &[FileRef],
        mentions: &[Mention],
        to: SayTo,
    ) -> Result<String> {
        self.say_with_key(ws, user, text, files, mentions, to, Map::new(), None)
    }

    /// [`Core::say_to`] with an explicit durable idempotency key (`client_msg_id`).
    #[allow(clippy::too_many_arguments)]
    pub fn say_to_with_key(
        &self,
        ws: &str,
        user: Option<&str>,
        text: &str,
        files: &[FileRef],
        mentions: &[Mention],
        to: SayTo,
        client_key: Option<&str>,
    ) -> Result<String> {
        self.say_to_with_key_receipt(ws, user, text, files, mentions, to, client_key)
            .map(|r| r.message_id)
    }

    /// [`Core::say_to_with_key`] returning full submission and deduplication status.
    #[allow(clippy::too_many_arguments)]
    pub fn say_to_with_key_receipt(
        &self,
        ws: &str,
        user: Option<&str>,
        text: &str,
        files: &[FileRef],
        mentions: &[Mention],
        to: SayTo,
        client_key: Option<&str>,
    ) -> Result<SayReceipt> {
        self.say_with_key_receipt(ws, user, text, files, mentions, to, Map::new(), client_key)
    }

    /// A turn in conversation `conv` (guest / channel space).
    pub fn say_in(&self, ws: &str, conv: Conv, text: &str, meta: &Value) -> Result<String> {
        self.say_in_as(ws, conv, text, meta, None, true)
            .map(|r| r.message_id)
    }

    pub fn say_in_as(
        &self,
        ws: &str,
        conv: Conv,
        text: &str,
        meta: &Value,
        user: Option<&str>,
        dedup_in_flight: bool,
    ) -> Result<SayReceipt> {
        if text.trim().is_empty() {
            return Err(CoreError::Status(
                400,
                steve_i18n::t!("core.error.invalid", fields = "text"),
            ));
        }
        let provider_key = meta
            .get("chan")
            .and_then(|c| c.get("message"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(|id| format!("chan:{id}"));
        let submit_key = provider_key.unwrap_or_else(|| steve_store::uid("sub"));
        let to = SayTo::default();
        let digest = submit_digest(text, &to, &[], &[]);
        let conv_json = serde_json::to_string(&conv)?;
        let chan_party = meta
            .get("chan")
            .and_then(|c| c.get("party"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(|p| format!("party:{p}"));
        let actor_key = user.or(chan_party.as_deref()).unwrap_or("");
        let outcome = self.store().store().write(|w| {
            thread::submit_message(
                w,
                &SubmitInput {
                    ws,
                    space: &conv.space,
                    actor_key,
                    submit_key: &submit_key,
                    payload_digest: &digest,
                    text,
                    item_id: None,
                    meta,
                    user_id: user,
                    project_id: None,
                    conv_json: Some(&conv_json),
                    to_item: None,
                    to_reply_to: None,
                    ref_item_ids: &[],
                    refs_json: None,
                    file_ids: &[],
                    files_json: None,
                    mentions_json: None,
                    enqueue_task: true,
                    dedup_in_flight,
                    validate_refs: true,
                },
            )
        })?;
        match outcome {
            SubmitOutcome::Accepted { message_id, .. } => {
                self.wake_space(ws, &conv.space);
                Ok(SayReceipt {
                    message_id,
                    duplicate: false,
                    in_flight_duplicate: false,
                })
            }
            SubmitOutcome::Duplicate {
                message_id,
                in_flight,
                ..
            } => Ok(SayReceipt {
                message_id,
                duplicate: true,
                in_flight_duplicate: in_flight,
            }),
            SubmitOutcome::Conflict { reason } => Err(conflict_err(reason)),
        }
    }

    fn normalize_thread_refs(&self, ws: &str, raw: Vec<ThreadRef>) -> Result<Vec<ThreadRef>> {
        if raw.len() > MAX_THREAD_REFS {
            return Err(CoreError::Status(
                400,
                steve_i18n::t!("core.error.invalid", fields = "refs"),
            ));
        }
        let mut out: Vec<ThreadRef> = Vec::with_capacity(raw.len());
        let mut seen: HashSet<String> = HashSet::new();
        for r in raw {
            match r {
                ThreadRef::Item {
                    id,
                    title,
                    relation,
                    why,
                } => {
                    let norm_id = id.as_str().trim().trim_start_matches('#').to_uppercase();
                    let Some(item) = self
                        .store()
                        .item(&norm_id)?
                        .filter(|i| i.workspace_id == ws && i.kind == "task")
                    else {
                        record_route_ref_rejected("structured");
                        return Err(CoreError::Status(
                            400,
                            steve_i18n::t!("core.error.invalid", fields = "refs"),
                        ));
                    };
                    if !seen.insert(item.id.clone()) {
                        continue;
                    }
                    let title = title
                        .map(|t| t.trim().to_string())
                        .filter(|t| !t.is_empty())
                        .or_else(|| Some(item.title.clone()));
                    let why = why
                        .map(|w| js_head(w.trim(), 200).to_string())
                        .filter(|w| !w.is_empty());
                    out.push(ThreadRef::Item {
                        id: item.id.into(),
                        title,
                        relation,
                        why,
                    });
                }
            }
        }
        Ok(out)
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn say_with_key(
        &self,
        ws: &str,
        user: Option<&str>,
        text: &str,
        files: &[FileRef],
        mentions: &[Mention],
        to: SayTo,
        meta: Map<String, Value>,
        client_key: Option<&str>,
    ) -> Result<String> {
        self.say_with_key_receipt(ws, user, text, files, mentions, to, meta, client_key)
            .map(|r| r.message_id)
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn say_with_key_receipt(
        &self,
        ws: &str,
        user: Option<&str>,
        text: &str,
        files: &[FileRef],
        mentions: &[Mention],
        mut to: SayTo,
        mut meta: Map<String, Value>,
        client_key: Option<&str>,
    ) -> Result<SayReceipt> {
        if text.trim().is_empty() {
            return Err(CoreError::Status(
                400,
                steve_i18n::t!("core.error.invalid", fields = "text"),
            ));
        }
        to.refs = self.normalize_thread_refs(ws, std::mem::take(&mut to.refs))?;
        if !files.is_empty() {
            meta.insert("files".into(), json!(files));
        }
        if let Some(r) = &to.reply_to {
            meta.insert("reply_to".into(), json!(r));
        }
        if let Some(i) = &to.item {
            meta.insert("to".into(), json!(i));
        }
        if !to.refs.is_empty() {
            meta.insert("refs".into(), json!(to.refs));
        }
        let meta_val = if meta.is_empty() {
            Value::Null
        } else {
            Value::Object(meta)
        };
        let submit_key = client_key
            .filter(|s| !s.is_empty())
            .map(String::from)
            .unwrap_or_else(|| steve_store::uid("sub"));
        let digest = submit_digest(text, &to, files, mentions);
        let conv = Conv::main();
        let conv_json = serde_json::to_string(&conv)?;
        let ref_item_ids: Vec<String> = to.refs.iter().map(|r| r.item_id().to_owned()).collect();
        let refs_json = (!to.refs.is_empty())
            .then(|| serde_json::to_string(&to.refs))
            .transpose()?;
        let file_ids: Vec<String> = files.iter().map(|f| f.id.clone()).collect();
        let files_json = (!files.is_empty())
            .then(|| serde_json::to_string(files))
            .transpose()?;
        let mentions_json = (!mentions.is_empty())
            .then(|| serde_json::to_string(mentions))
            .transpose()?;
        let actor_key = user.unwrap_or("");
        let outcome = self.store().store().write(|w| {
            thread::submit_message(
                w,
                &SubmitInput {
                    ws,
                    space: MAIN,
                    actor_key,
                    submit_key: &submit_key,
                    payload_digest: &digest,
                    text,
                    item_id: None,
                    meta: &meta_val,
                    user_id: user,
                    project_id: None,
                    conv_json: Some(&conv_json),
                    to_item: to.item.as_deref(),
                    to_reply_to: to.reply_to.as_deref(),
                    ref_item_ids: &ref_item_ids,
                    refs_json: refs_json.as_deref(),
                    file_ids: &file_ids,
                    files_json: files_json.as_deref(),
                    mentions_json: mentions_json.as_deref(),
                    enqueue_task: true,
                    dedup_in_flight: true,
                    validate_refs: true,
                },
            )
        })?;
        match outcome {
            SubmitOutcome::Accepted { message_id, .. } => {
                self.wake_space(ws, MAIN);
                Ok(SayReceipt {
                    message_id,
                    duplicate: false,
                    in_flight_duplicate: false,
                })
            }
            SubmitOutcome::Duplicate {
                message_id,
                in_flight,
                ..
            } => Ok(SayReceipt {
                message_id,
                duplicate: true,
                in_flight_duplicate: in_flight,
            }),
            SubmitOutcome::Conflict { reason } => Err(conflict_err(reason)),
        }
    }

    pub fn set_conv_host(&self, h: Arc<dyn ConvHost>) -> bool {
        self.0.thread.host.set(h).is_ok()
    }

    pub(crate) fn conv_host(&self) -> Option<Arc<dyn ConvHost>> {
        self.0.thread.host.get().cloned()
    }

    /// The conversation space of message `id`. Fails closed (empty string, never MAIN) when gone.
    pub(crate) fn conv_of(&self, id: &str) -> String {
        self.store()
            .message(id)
            .ok()
            .flatten()
            .map(|m| m.space)
            .unwrap_or_default()
    }

    /// The last 200 messages of conversation `space`, oldest first.
    pub(crate) fn conv_messages(&self, ws: &str, space: &str) -> Result<Vec<Message>> {
        if space.is_empty() {
            return Ok(vec![]);
        }
        self.store().messages_in(ws, space, 200)
    }

    /// Steve says `text` in conversation `space`; its host hears of guest or channel-sourced replies.
    pub(crate) fn post(
        &self,
        ws: &str,
        space: &str,
        text: &str,
        item: Option<&str>,
        meta: Option<&Value>,
    ) -> Result<String> {
        let id = self.store().message_add_in(
            ws,
            space,
            "steve",
            text,
            item,
            meta.unwrap_or(&Value::Null),
        )?;
        self.said(ws, space, &id);
        Ok(id)
    }

    /// Tells the host about a guest reply, or a main reply whose origin came from a channel.
    pub(crate) fn said(&self, ws: &str, space: &str, id: &str) {
        let Some(h) = self.conv_host() else {
            return;
        };
        if space == MAIN {
            let sourced = || -> Result<bool> {
                let Some(m) = self.store().message(id)? else {
                    return Ok(false);
                };
                let Some(origin) = m.meta["origin"].as_str() else {
                    return Ok(false);
                };
                Ok(m.workspace_id == ws
                    && m.space == MAIN
                    && self.store().message(origin)?.is_some_and(|o| {
                        o.workspace_id == ws && o.space == MAIN && o.meta["chan"].is_object()
                    }))
            };
            if !sourced().unwrap_or(false) {
                return;
            }
        }
        h.said(ws, space, id);
    }

    /// Whether the main conversation has any queued or claimed reply task.
    pub fn main_busy(&self, ws: &str) -> Result<bool> {
        Ok(self
            .store()
            .store()
            .read(|r| thread::has_active_or_queued(r, ws, MAIN))?)
    }

    /// Whether the main conversation has an active (claimed) reply task right now.
    pub fn thread_active(&self, ws: &str) -> bool {
        self.store()
            .store()
            .read(|r| thread::has_claimed(r, ws, MAIN))
            .unwrap_or(false)
    }

    /// Lightweight in-flight snapshot of the main conversation task for `/api/summary` hydration.
    pub fn thread_live(&self, ws: &str) -> Option<steve_types::ThreadLiveSnapshot> {
        lock(&self.0.thread.live_main)
            .get(ws)
            .map(|e| e.snapshot.clone())
    }

    pub(crate) fn begin_live_main(&self, ws: &str, task_id: &str, mid: Option<&str>, t0: i64) {
        let mut live = lock(&self.0.thread.live_main);
        live.insert(
            ws.to_string(),
            LiveMainEntry {
                task_id: task_id.to_string(),
                snapshot: steve_types::ThreadLiveSnapshot {
                    run: task_id.to_string(),
                    started_at: steve_types::Millis(t0),
                    last_activity_at: steve_types::Millis(t0),
                    stage: Some(steve_types::ThreadResearchStage::Triage),
                    phase: None,
                    plan: vec![],
                    thoughts: vec![],
                    tools: vec![],
                    subtasks: vec![],
                    draft_text: String::new(),
                    draft_thought: String::new(),
                    mid: mid.map(|m| m.to_owned().into()),
                },
            },
        );
    }

    pub(crate) fn update_live_main(
        &self,
        ws: &str,
        task_id: &str,
        f: impl FnOnce(&mut steve_types::ThreadLiveSnapshot),
    ) {
        let mut live = lock(&self.0.thread.live_main);
        if let Some(entry) = live.get_mut(ws)
            && entry.task_id == task_id
        {
            f(&mut entry.snapshot);
        }
    }

    pub(crate) fn end_live_main(&self, ws: &str, task_id: &str) {
        let mut live = lock(&self.0.thread.live_main);
        if live.get(ws).is_some_and(|e| e.task_id == task_id) {
            live.remove(ws);
        }
    }

    #[cfg(test)]
    pub(crate) fn routing(&self, ws: &str) -> bool {
        lock(&self.0.thread.running_phase)
            .get(&(ws.to_string(), MAIN.to_string()))
            .is_some_and(|p| *p == "route")
    }

    pub(crate) fn researching(&self, ws: &str) -> bool {
        lock(&self.0.thread.running_phase)
            .get(&(ws.to_string(), MAIN.to_string()))
            .is_some_and(|p| *p == "research")
    }

    /// The bot a message's “@名字 …” names.
    pub(super) fn named_bot(&self, ws: &str, text: &str) -> Result<Option<crate::repo::Bot>> {
        let Some(a) = AT.captures(text).map(|c| c[1].to_string()) else {
            return Ok(None);
        };
        Ok(self
            .store()
            .bots(ws)?
            .into_iter()
            .find(|b| names_bot(&b.name, &a)))
    }

    /// Rewrites a main-conversation message still waiting (`status = 'queued'`).
    pub fn thread_queued_edit(&self, ws: &str, mid: &str, text: &str) -> Result<bool> {
        if text.trim().is_empty() {
            return Err(CoreError::Status(
                400,
                steve_i18n::t!("core.error.invalid", fields = "text"),
            ));
        }
        let Some(m) = self.store().message(mid)? else {
            return Ok(false);
        };
        if m.workspace_id != ws || m.space != MAIN {
            return Ok(false);
        }
        let files: Vec<FileRef> = m
            .meta
            .get("files")
            .cloned()
            .and_then(|v| serde_json::from_value(v).ok())
            .unwrap_or_default();
        let to = SayTo {
            item: m.meta.get("to").and_then(Value::as_str).map(String::from),
            reply_to: m
                .meta
                .get("reply_to")
                .and_then(Value::as_str)
                .map(String::from),
            refs: m
                .meta
                .get("refs")
                .cloned()
                .and_then(|v| serde_json::from_value(v).ok())
                .unwrap_or_default(),
        };
        let new_digest = submit_digest(text, &to, &files, &[]);
        let outcome = self
            .store()
            .store()
            .write(|w| thread::edit_queued(w, ws, mid, text, &new_digest))?;
        Ok(outcome == EditQueuedOutcome::Updated)
    }

    /// Withdraws a main-conversation message still waiting (`status = 'queued'`), retaining its
    /// durable tombstone so retrying its `client_msg_id` never resurrects it.
    pub fn thread_queued_withdraw(
        &self,
        ws: &str,
        mid: &str,
    ) -> Result<Option<(String, Vec<FileRef>)>> {
        let Some(m) = self.store().message(mid)? else {
            return Ok(None);
        };
        if m.workspace_id != ws || m.space != MAIN {
            return Ok(None);
        }
        let files: Vec<FileRef> = m
            .meta
            .get("files")
            .cloned()
            .and_then(|v| serde_json::from_value(v).ok())
            .unwrap_or_default();
        let outcome = self
            .store()
            .store()
            .write(|w| thread::withdraw_queued(w, ws, mid))?;
        match outcome {
            WithdrawOutcome::Withdrawn { .. } => Ok(Some((m.text, files))),
            WithdrawOutcome::NotQueued => Ok(None),
        }
    }

    /// Enqueues a silent `TurnCause::GoalTick` planning turn in `(ws, MAIN)` and wakes the space worker.
    pub fn enqueue_goal_tick(
        &self,
        ws: &str,
        owner: &str,
        goal_id: &str,
        triggers: &[String],
        _now: i64,
    ) -> Result<String> {
        let payload = serde_json::json!({
            "goal_id": goal_id,
            "triggers": triggers,
        })
        .to_string();
        let task = self
            .store()
            .store()
            .write(|w| thread::enqueue_goal_tick_task(w, ws, owner, goal_id, &payload, now()))?;
        self.wake_space(ws, MAIN);
        Ok(task.id)
    }

    /// Wakes the per-space serial worker for `(ws, MAIN)`.
    pub fn wake_main_space(&self, ws: &str) {
        self.wake_space(ws, MAIN);
    }

    /// Wake (or start) the per-space serial worker for `(ws, space)`.
    pub(crate) fn wake_space(&self, ws: &str, space: &str) {
        if self.store().store().maintenance() {
            return;
        }
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let key = (ws.to_string(), space.to_string());
        let mut workers = lock(&self.0.thread.workers);
        if let Some(notify) = workers.get(&key) {
            notify.notify_one();
            return;
        }
        let notify = Arc::new(Notify::new());
        workers.insert(key.clone(), notify.clone());
        let core = self.clone();
        let (w, s) = key;
        handle.spawn(async move {
            core.space_worker(w, s, notify).await;
        });
    }

    async fn space_worker(&self, ws: String, space: String, notify: Arc<Notify>) {
        let key = (ws.clone(), space.clone());
        loop {
            if self.store().store().maintenance() {
                lock(&self.0.thread.workers).remove(&key);
                return;
            }
            // Acquire one global concurrency budget slot before claiming head work.
            let Ok(_permit) = self.0.thread.budget.clone().acquire_owned().await else {
                lock(&self.0.thread.workers).remove(&key);
                return;
            };
            let lease = steve_store::uid("lease");
            let claimed = match self
                .store()
                .store()
                .write(|w| thread::claim_head(w, &ws, &space, &lease, now()))
            {
                Ok(task) => task,
                Err(e) => {
                    tracing::error!(workspace = %ws, space = %space, "thread claim_head: {e}");
                    lock(&self.0.thread.workers).remove(&key);
                    return;
                }
            };
            let Some(task) = claimed else {
                drop(_permit);
                // Re-check under workers lock so a concurrent wake_space is never lost.
                let mut workers = lock(&self.0.thread.workers);
                let still_queued = self
                    .store()
                    .store()
                    .read(|r| thread::has_active_or_queued(r, &ws, &space))
                    .unwrap_or(false);
                if !still_queued {
                    workers.remove(&key);
                    return;
                }
                drop(workers);
                // Another worker currently owns the head claimed row (or a new row arrived);
                // wait briefly for a wake notification before rechecking.
                let _ =
                    tokio::time::timeout(std::time::Duration::from_millis(25), notify.notified())
                        .await;
                continue;
            };

            let stop = Stop::default();
            lock(&self.0.thread.stops).insert(task.id.clone(), stop.clone());
            // Sync durable cancel state in case `stop` / `stop_run` committed in the window
            // between `claim_head` and `stops.insert`.
            if task.cancel_requested_at.is_some()
                || self
                    .store()
                    .store()
                    .read(|r| thread::task_by_id(r, &task.id))
                    .ok()
                    .flatten()
                    .is_some_and(|t| t.cancel_requested_at.is_some())
            {
                stop.stop();
            }
            let _activity = self.store().store().activity("thread_task").await;
            let c = self.clone();
            let t_clone = task.clone();
            let l_clone = lease.clone();
            let s_clone = stop.clone();
            let run = tokio::spawn(async move {
                c.store()
                    .store()
                    .admitted(c.execute_task(&t_clone, &l_clone, &s_clone))
                    .await;
            });
            if let Err(e) = run.await {
                tracing::error!(task = %task.id, "thread task panicked: {e}");
                let _ = self.store().store().write(|w| {
                    thread::commit_reply(
                        w,
                        &steve_store::CommitReplyInput {
                            task_id: &task.id,
                            lease_token: &lease,
                            expected_generation: task.generation,
                            allow_cancelled_stop: true,
                            outcome: "failed",
                            reply_text: Some("（处理异常中断）"),
                            existing_reply_id: None,
                            reply_item_id: None,
                            reply_meta: &json!({
                                "origin": task.origin_message_id,
                                "error": true,
                                research::SYSTEM: true,
                            }),
                            error_code: Some("panic"),
                            route_kind: "unknown",
                            model_kind: "unknown",
                            route_guard: None,
                            route_model: None,
                            route_confidence: None,
                            route_signals: &[],
                            route_ms: 0,
                            route_outcome: None,
                            item_id: None,
                            dispatch: steve_store::ReceiptDispatch::NoDispatch,
                            delivery_ref_id: None,
                            model_call_id: None,
                            user_id: task.user_id.as_deref(),
                            project_id: task.project_id.as_deref(),
                            answer_model: None,
                            harness: None,
                            harness_session: None,
                            tools: 0,
                            turns: 0,
                            first_text_ms: None,
                            error_detail: Some(&e.to_string()),
                            record_attention_commit: task.space == MAIN && task.user_id.is_some(),
                        },
                    )
                });
            }
            lock(&self.0.thread.stops).remove(&task.id);
            lock(&self.0.thread.running_phase).remove(&key);
        }
    }

    /// Fence all active/queued tasks for `(ws, origin)` and trigger their in-memory stop signals.
    pub(crate) fn fence_origin(&self, ws: &str, origin: &str, reason: &str) -> Result<()> {
        let fenced = self
            .store()
            .store()
            .write(|w| thread::fence_origin_tasks(w, ws, origin, reason, now()))?;
        let stops = lock(&self.0.thread.stops);
        for id in fenced {
            if let Some(s) = stops.get(&id) {
                s.stop();
            }
        }
        Ok(())
    }

    /// Resolve an existing durable dispatch ref for `(ws, origin)` (falling back to the item's
    /// `create_item` dispatch ref when an already-handled branch only carries an item).
    pub(crate) fn existing_dispatch_id(
        &self,
        ws: &str,
        origin: &str,
        item_id: Option<&str>,
    ) -> Result<Option<String>> {
        Ok(self
            .store()
            .store()
            .read(|r| -> steve_store::Result<Option<String>> {
                if let Some(d) = thread::applied_dispatch_by_origin(r, ws, origin, "create_item")? {
                    return Ok(Some(d.id));
                }
                if let Some(d) = thread::applied_dispatch_by_origin(r, ws, origin, "append_item")? {
                    return Ok(Some(d.id));
                }
                if let Some(iid) = item_id
                    && let Some(d) = thread::dispatch_by_item(r, iid)?
                {
                    return Ok(Some(d.id));
                }
                Ok(None)
            })?)
    }

    /// Send a conversation message to an item; records a durable `append_item` dispatch ref
    /// (at most one per `(ws, origin, dispatch_slot)`) and `thread_forwarded` until the turn ends.
    /// Returns the durable `thread_dispatch_refs.id`.
    pub(crate) fn forward(
        &self,
        item: &str,
        text: &str,
        files: &[FileRef],
        mid: &str,
    ) -> Result<String> {
        self.forward_slot(item, text, files, mid, "")
    }

    pub(crate) fn forward_slot(
        &self,
        item: &str,
        text: &str,
        files: &[FileRef],
        mid: &str,
        dispatch_slot: &str,
    ) -> Result<String> {
        self.tx()
            .forward_slot(item, text, files, mid, dispatch_slot)
    }
}

impl crate::Tx<'_> {
    pub(crate) fn forward_slot(
        &mut self,
        item: &str,
        text: &str,
        files: &[FileRef],
        mid: &str,
        dispatch_slot: &str,
    ) -> Result<String> {
        let ws = self
            .db()
            .item(item)?
            .map(|i| i.workspace_id)
            .unwrap_or_else(|| crate::repo::WS.to_string());
        let from_question = decide::pure_question(text);
        let claim = self.db().store().write(|w| {
            thread::claim_dispatch_slot(
                w,
                &ws,
                mid,
                "append_item",
                dispatch_slot,
                from_question,
                now(),
            )
        })?;
        let disp = match claim {
            steve_store::DispatchClaim::Existing(existing) => {
                if existing.state == "applied" && existing.target_item_id.as_deref() == Some(item) {
                    return Ok(existing.id);
                }
                existing
            }
            steve_store::DispatchClaim::Claimed(d) => d,
        };
        if let Err(e) = self.supplement(
            item,
            text,
            crate::orchestrator::SupplementMode::Auto,
            files,
            "me",
        ) {
            let _ = self
                .db()
                .store()
                .write(|w| thread::settle_dispatch(w, &disp.id, "rejected", None, None, now()));
            return Err(e);
        }
        let asked = if from_question { "1" } else { "0" };
        let at = now();
        self.db().store().write(|w| {
            thread::settle_dispatch(w, &disp.id, "applied", Some(item), None, at)?;
            thread::set_forwarded(w, item, &ws, mid, asked, at)?;
            Ok::<_, steve_store::StoreError>(())
        })?;
        Ok(disp.id)
    }
}

impl Core {
    /// The forwarded message an item's turn answered, once.
    pub(crate) fn forwarded_take(&self, item: &str) -> Option<Forwarded> {
        self.store()
            .store()
            .write(|w| thread::take_forwarded(w, item))
            .ok()
            .flatten()
            .map(|(mid, asked)| Forwarded {
                mid,
                asked: asked == "1",
            })
    }

    pub fn set_researcher(&self, r: Arc<dyn Researcher>) -> bool {
        self.0.thread.researcher.set(r).is_ok()
    }

    pub fn route_ctx(&self, ws: &str) -> Result<RouteCtx> {
        self.route_ctx_in(ws, false)
    }

    pub(crate) fn route_ctx_in(&self, ws: &str, guest: bool) -> Result<RouteCtx> {
        let db = self.store();
        let projects = db.projects(ws)?;
        let repo = self.config().steve_repo.clone();
        let items = db.items(ws)?;
        let recent_items = if guest {
            vec![]
        } else {
            let mut recent: Vec<&crate::repo::Item> =
                items.iter().filter(|i| i.kind == "task").collect();
            recent.sort_by_key(|i| std::cmp::Reverse(i.updated));
            recent
                .into_iter()
                .take(gateway::ROUTE_CONTEXT_ITEMS_MAX)
                .map(|i| FocusItem {
                    id: i.id.clone(),
                    title: i.title.clone(),
                    status: i.outcome.clone().unwrap_or_else(|| i.phase.as_str().into()),
                    origin: String::new(),
                })
                .collect()
        };
        Ok(RouteCtx {
            bots: db
                .bots(ws)?
                .into_iter()
                .filter(|b| b.enabled && !b.main)
                .collect(),
            steve_project: projects
                .iter()
                .find(|p| crate::config::is_steve_project(&p.path, &repo))
                .map(|p| p.id.clone()),
            projects: projects.into_iter().filter(|p| !p.archived).collect(),
            tags: db.tags(ws)?,
            focus: if guest {
                vec![]
            } else {
                self.focus(ws, &items)?
            },
            recent_items,
            refs: vec![],
            items: if guest {
                vec![]
            } else {
                items.into_iter().map(|i| i.id).collect()
            },
            researching: self.researching(ws),
            pending: vec![],
            debug: self.config().debug_route,
            operator: !guest,
            active_offers: None,
        })
    }

    fn route_ctx_for_team(&self, ws: &str, guest: bool, team: Option<&str>) -> Result<RouteCtx> {
        let mut c = self.route_ctx_in(ws, guest)?;
        let selected = self
            .store()
            .store()
            .read(|db| steve_store::bot_dispatch::selected(db, ws, team))?;
        if let Some(team) = &selected {
            c.bots.retain(|b| team.member(&b.id).is_some());
            c.bots
                .sort_by_key(|b| team.members.iter().position(|m| m.bot == b.id));
        }
        Ok(c)
    }

    fn focus(&self, ws: &str, items: &[crate::repo::Item]) -> Result<Vec<FocusItem>> {
        let since = now() - 24 * 3600 * 1000;
        let dispatches = self
            .store()
            .store()
            .read(|r| thread::dispatches_of_workspace(r, ws))?;
        let mut out: Vec<(i64, FocusItem)> = vec![];
        for t in dispatches {
            let Some(ref item_id) = t.target_item_id else {
                continue;
            };
            let Some(i) = items.iter().find(|i| &i.id == item_id) else {
                continue;
            };
            if i.is_closed() || i.updated < since {
                continue;
            }
            let origin = self
                .store()
                .message(&t.origin_message_id)?
                .map(|m| m.text)
                .unwrap_or_default();
            out.push((
                i.updated,
                FocusItem {
                    id: i.id.clone(),
                    title: i.title.clone(),
                    status: i.outcome.clone().unwrap_or_else(|| i.phase.as_str().into()),
                    origin,
                },
            ));
        }
        out.sort_by_key(|(t, _)| std::cmp::Reverse(*t));
        Ok(out.into_iter().take(3).map(|(_, f)| f).collect())
    }

    pub async fn route(
        &self,
        ws: &str,
        text: &str,
        history: &[Said],
        promote: bool,
    ) -> Result<Route> {
        self.route_in(ws, text, history, promote, false).await
    }

    pub(crate) async fn route_in(
        &self,
        ws: &str,
        text: &str,
        history: &[Said],
        promote: bool,
        guest: bool,
    ) -> Result<Route> {
        Ok(self
            .route_in_with_context(
                ws,
                text,
                history,
                promote,
                guest,
                RouteTurnContext::default(),
            )
            .await?
            .map_err(|e| e.error)?)
    }

    pub(crate) async fn route_in_with_context(
        &self,
        ws: &str,
        text: &str,
        history: &[Said],
        promote: bool,
        guest: bool,
        extra: RouteTurnContext<'_>,
    ) -> Result<std::result::Result<Route, gateway::RouteAttemptError>> {
        let mut c = self.route_ctx_for_team(ws, guest, None)?;
        c.active_offers = extra.active_offers;
        c.refs = extra.refs.to_vec();
        if let Some(focus) = extra.focus_override {
            c.focus = focus;
        }
        if extra.scope_isolated {
            c.recent_items.clear();
            c.pending.clear();
            c.researching = false;
            c.items.clear();
        }
        for id in extra.extra_item_ids {
            if !c.items.iter().any(|existing| existing == id) {
                c.items.push(id.clone());
            }
        }
        if extra.strip_workspace_catalog {
            c.projects.clear();
            c.bots.clear();
            c.tags.clear();
            c.steve_project = None;
        }
        Ok(crate::stats::tagged(
            "route",
            ws,
            gateway::route_with_options(self.gw(), &c, text, history, promote, extra.options),
        )
        .await)
    }

    /// Runs [`Self::route_in_with_context`] with the shared single-retry contract for
    /// `RouteError::UnusableOutput` and `GatewayError::NeedsTools` (enforcing `exclude_model`,
    /// `no_tools_reminder`, and `steve_router_retries_total`).
    pub(crate) async fn route_with_needs_tools_retry<F>(
        &self,
        params: RouteRetryParams<'_>,
        mut stop_fut: F,
    ) -> Result<RouteRetryOutcome>
    where
        F: std::future::Future<Output = ()> + Unpin,
    {
        let mut unusable_retries = 0u32;
        let mut needs_tools_retries = 0u32;
        let mut excluded_model: Option<String> = None;
        let mut no_tools_reminder = false;
        loop {
            let options = gateway::RouteOptions {
                exclude_model: excluded_model.as_deref(),
                no_tools_reminder,
            };
            let routed = tokio::select! {
                res = self.route_in_with_context(
                    params.ws,
                    params.text,
                    params.history,
                    params.promote,
                    params.guest,
                    RouteTurnContext {
                        active_offers: params.active_offers.clone(),
                        refs: params.refs,
                        focus_override: params.focus_override.clone(),
                        extra_item_ids: params.extra_item_ids,
                        scope_isolated: params.scope_isolated,
                        strip_workspace_catalog: params.strip_workspace_catalog,
                        options,
                    },
                ) => res,
                _ = &mut stop_fut => return Ok(RouteRetryOutcome::Stopped),
            };
            match routed {
                Ok(Ok(r)) => return Ok(RouteRetryOutcome::Routed(Box::new(r))),
                Ok(Err(ref attempt_err))
                    if matches!(attempt_err.error, gateway::RouteError::UnusableOutput(_))
                        && unusable_retries < ROUTE_UNUSABLE_OUTPUT_MAX_RETRIES =>
                {
                    unusable_retries += 1;
                    tracing::warn!(
                        run = params.run_id,
                        ws = params.ws,
                        attempt = unusable_retries,
                        "thread router returned unusable output ({}); retrying",
                        attempt_err.error
                    );
                    metrics::counter!(
                        "steve_router_retries_total",
                        "reason" => "unusable_output"
                    )
                    .increment(1);
                }
                Ok(Err(ref attempt_err))
                    if matches!(
                        attempt_err.error,
                        gateway::RouteError::ModelCall(gateway::GatewayError::NeedsTools)
                    ) && needs_tools_retries < ROUTE_NEEDS_TOOLS_MAX_RETRIES =>
                {
                    needs_tools_retries += 1;
                    excluded_model =
                        (!attempt_err.model.is_empty()).then(|| attempt_err.model.clone());
                    no_tools_reminder = true;
                    tracing::warn!(
                        run = params.run_id,
                        ws = params.ws,
                        attempt = needs_tools_retries,
                        harness = %attempt_err.harness,
                        model = %attempt_err.model,
                        exclude_model = ?excluded_model,
                        "thread router attempted tool use under tools_off; retrying once"
                    );
                    metrics::counter!(
                        "steve_router_retries_total",
                        "reason" => "needs_tools"
                    )
                    .increment(1);
                }
                Ok(Err(attempt_err)) => return Err(attempt_err.error.into()),
                Err(err) => return Err(err),
            }
        }
    }

    /// Classifies an inbound owner turn inside a persistent IM conversation scope by reusing the
    /// shared `tools_off`-enforced thread router retry loop and [`decide::for_owner_command_scope`].
    pub async fn route_scope_turn(
        &self,
        req: ScopeRouteRequest,
    ) -> std::result::Result<ScopeRouteOutcome, ScopeRouteError> {
        let mentions_active_ref = req
            .active_tasks
            .iter()
            .any(|task| text_contains_ascii_ci(&req.text, task.ref_code()));
        if decide::obvious_reply(&req.text, false) && req.refs.is_empty() && !mentions_active_ref {
            return Ok(ScopeRouteOutcome {
                kind: ScopeRouteKind::Answer,
                target: None,
                title: String::new(),
                goal: req.text,
                reply: String::new(),
                project: None,
                needs_task_clarify: false,
                used_model: false,
            });
        }
        let mut focus_override = Vec::with_capacity(req.active_tasks.len());
        let mut extra_item_ids = Vec::with_capacity(req.active_tasks.len());
        for task in &req.active_tasks {
            match task {
                ScopeRouteTask::Item {
                    item_id,
                    title,
                    status,
                    origin,
                    ..
                } => {
                    focus_override.push(FocusItem {
                        id: item_id.clone(),
                        title: title.clone(),
                        status: status.clone(),
                        origin: origin.clone(),
                    });
                    // `gateway::parse_route` uppercases candidate ids before matching `RouteCtx::items`.
                    extra_item_ids.push(item_id.to_ascii_uppercase());
                }
                ScopeRouteTask::ResearchTask {
                    ref_code,
                    title,
                    origin,
                } => {
                    focus_override.push(FocusItem {
                        id: format!("{SCOPE_RESEARCH_TASK_PREFIX}{ref_code}"),
                        title: title.clone(),
                        status: "running_research".to_string(),
                        origin: origin.clone(),
                    });
                    extra_item_ids.push(format!(
                        "{}{}",
                        SCOPE_RESEARCH_TASK_PREFIX.to_ascii_uppercase(),
                        ref_code.to_ascii_uppercase()
                    ));
                }
            }
        }
        let history: Vec<Said> = req
            .history
            .into_iter()
            .map(|entry| Said {
                author: entry.author,
                text: entry.text,
            })
            .collect();
        let routed = self
            .route_with_needs_tools_retry(
                RouteRetryParams {
                    run_id: "scope_route",
                    ws: &req.ws,
                    text: &req.text,
                    history: &history,
                    promote: false,
                    guest: false,
                    active_offers: None,
                    refs: &req.refs,
                    focus_override: Some(focus_override),
                    extra_item_ids: &extra_item_ids,
                    scope_isolated: true,
                    strip_workspace_catalog: req.isolate_workspace_catalog,
                },
                std::future::pending(),
            )
            .await
            .map_err(|err| match err {
                crate::CoreError::Gateway(gateway::GatewayError::LocalNodeUpdating)
                | crate::CoreError::Route(gateway::RouteError::ModelCall(
                    gateway::GatewayError::LocalNodeUpdating,
                )) => ScopeRouteError::LocalNodeUpdating(err.to_string()),
                other => ScopeRouteError::Failed(other.to_string()),
            })?;
        let r = match routed {
            RouteRetryOutcome::Routed(r) => *r,
            RouteRetryOutcome::Stopped => {
                return Err(ScopeRouteError::Failed("scope route cancelled".to_string()));
            }
        };
        if r.item_ref_rejected || r.relations_rejected > 0 {
            record_route_ref_rejected("model");
        }
        let base = decide::decide(&r, &req.text, decide::DecideCtx { named_bot: false });
        let mut decision = decide::for_owner_command_scope(base, &r, req.active_tasks.len());
        if decision.kind == "answer"
            && (decide::needs_machine_tools(&req.text) || decide::wants_lookup_research(&r))
        {
            decision.kind = "research".into();
        }
        let (kind, target, needs_task_clarify) = match decision.kind.as_str() {
            "answer" => (ScopeRouteKind::Answer, None, false),
            "research" => (ScopeRouteKind::Research, None, false),
            "item" => (ScopeRouteKind::Item, None, false),
            "status" => (
                ScopeRouteKind::Status,
                resolve_scope_route_target(r.item.as_deref(), &req.active_tasks),
                false,
            ),
            "ask" => (
                ScopeRouteKind::Ask,
                None,
                decision.guard == Some("5") && req.active_tasks.len() >= 2,
            ),
            "supplement" => {
                match resolve_scope_route_target(r.item.as_deref(), &req.active_tasks) {
                    Some(target) => (ScopeRouteKind::Supplement, Some(target), false),
                    None if req.active_tasks.len() >= 2 => (ScopeRouteKind::Ask, None, true),
                    None => (ScopeRouteKind::Research, None, false),
                }
            }
            _ => (ScopeRouteKind::Answer, None, false),
        };
        let goal = if r.goal.trim().is_empty() {
            req.text
        } else {
            r.goal
        };
        Ok(ScopeRouteOutcome {
            kind,
            target,
            title: r.title,
            goal,
            reply: r.reply,
            project: r.project,
            needs_task_clarify,
            used_model: true,
        })
    }

    pub async fn route_for_team(
        &self,
        ws: &str,
        text: &str,
        history: &[Said],
        promote: bool,
        guest: bool,
        team: Option<&str>,
    ) -> Result<Route> {
        let c = self.route_ctx_for_team(ws, guest, team)?;
        let route = crate::stats::tagged(
            "route",
            ws,
            gateway::route(self.gw(), &c, text, history, promote),
        )
        .await?;
        Ok(route)
    }

    pub fn gateway(&self) -> &dyn crate::ModelGateway {
        self.gw()
    }

    pub(crate) fn chat_files(&self, files: &[FileRef], earlier: &[FileRef]) -> gateway::ChatFiles {
        if files.is_empty() && earlier.is_empty() {
            return gateway::ChatFiles::default();
        }
        let cfg = self.config();
        let copy = |fs: &[FileRef]| {
            crate::attachments::for_agent(self.store(), &cfg.data_dir, &cfg.scratch, fs, true)
        };
        let mut out = gateway::ChatFiles {
            count: files.len() + earlier.len(),
            ..Default::default()
        };
        for (fs, before) in [(files, false), (earlier, true)] {
            if fs.is_empty() {
                continue;
            }
            match copy(fs) {
                Ok(a) => {
                    let note = if before {
                        a.note.replacen("用户附带了", "用户在前面的消息里附带了", 1)
                    } else {
                        a.note
                    };
                    out.note.push_str(&note);
                    out.images
                        .extend(a.images.iter().map(crate::attachments::message_image));
                    out.readable.extend(a.readable);
                }
                Err(e) => out.note.push_str(&format!("\n（附件没能读取：{e}）")),
            }
        }
        out
    }

    pub(crate) fn earlier_files(
        &self,
        ws: &str,
        space: &str,
        mid: &str,
        files: &[FileRef],
        resume: Option<&research::ResumeFrom>,
    ) -> Result<Vec<FileRef>> {
        if !files.is_empty() {
            return Ok(vec![]);
        }
        let msgs = self.conv_messages(ws, space)?;
        let Some(at) = msgs.iter().position(|m| m.id == mid) else {
            return Ok(vec![]);
        };
        let t0 = msgs[at].created;
        let Some(m) = msgs[..at]
            .iter()
            .rev()
            .filter(|m| !hidden(m))
            .take(6)
            .take_while(|m| t0 - m.created <= 30 * 60 * 1000)
            .find(|m| {
                m.author == "me"
                    && m.meta
                        .get("files")
                        .is_some_and(|f| f.as_array().is_some_and(|a| !a.is_empty()))
            })
        else {
            return Ok(vec![]);
        };
        if let Some(r) = resume
            && self
                .store()
                .store()
                .read(|rd| thread::receipt_by_id(rd, &r.run))?
                .is_some_and(|rcpt| rcpt.origin_message_id == m.id)
        {
            return Ok(vec![]);
        }
        Ok(serde_json::from_value(m.meta["files"].clone()).unwrap_or_default())
    }

    pub(crate) fn phase_in(&self, ws: &str, space: Option<&str>, mid: Option<&str>, phase: &str) {
        let at = now();
        let started_at = if space.is_none() {
            let mut live = lock(&self.0.thread.live_main);
            if let Some(entry) = live.get_mut(ws) {
                entry.snapshot.phase = Some(phase.to_string());
                entry.snapshot.last_activity_at = steve_types::Millis(at);
                let stage = match phase {
                    "route" | "triage" => Some(steve_types::ThreadResearchStage::Triage),
                    "research" => Some(steve_types::ThreadResearchStage::Preparing),
                    "answer" => Some(steve_types::ThreadResearchStage::Submitted),
                    "supplement" | "config" | "item" => {
                        Some(steve_types::ThreadResearchStage::CallingTool)
                    }
                    _ => None,
                };
                if let Some(stage) = stage {
                    entry.snapshot.stage = Some(stage);
                }
                Some(entry.snapshot.started_at)
            } else {
                None
            }
        } else {
            None
        };
        self.store().store().publish(steve_types::LiveEvent::from(
            steve_types::WorkLiveEvent::SteveThinking {
                on: true,
                ws: ws.to_owned().into(),
                space: space.map(str::to_owned),
                mid: mid.map(|m| m.to_owned().into()),
                phase: Some(phase.into()),
                started_at,
                at: Some(steve_types::Millis(at)),
            },
        ));
    }

    pub(crate) fn history_before(&self, ws: &str, mid: &str) -> Result<Vec<Said>> {
        let db = self.store();
        let Some(origin) = db.message(mid)? else {
            return Ok(vec![]);
        };
        let at0 = origin.created;
        Ok(self
            .conv_messages(ws, &origin.space)?
            .into_iter()
            .filter(|m| m.id != mid && m.created <= at0 && !hidden(m))
            .map(|m| {
                let offer = m
                    .meta
                    .get("offers")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter(|o| o["state"] == "open")
                            .map(|o| format!("\n（提议：{}）", gateway::jstr(&o["goal"])))
                            .collect::<String>()
                    })
                    .unwrap_or_default();
                let files = m
                    .meta
                    .get("files")
                    .and_then(Value::as_array)
                    .filter(|a| !a.is_empty())
                    .map(|a| {
                        let names: Vec<String> =
                            a.iter().map(|f| gateway::jstr(&f["name"])).collect();
                        format!("\n（附带 {} 个附件：{}）", a.len(), names.join("、"))
                    })
                    .unwrap_or_default();
                Said {
                    author: m.author,
                    text: format!("{}{files}{offer}", m.text),
                }
            })
            .collect())
    }

    pub(crate) fn item_people(
        &self,
        ws: &str,
        user: Option<&str>,
        item: &str,
        text: &str,
        mentions: &[Mention],
    ) -> Option<String> {
        let (m, user) = (self.modules()?, user?);
        let who = steve_modules::Caller {
            ws: ws.into(),
            me: user.into(),
        };
        if mentions.is_empty() {
            if let Err(e) = item_people::infer_item_people(m, &who, item, text) {
                tracing::warn!(item, "infer item people: {e}");
            }
            return None;
        }
        match item_people::link_mentions(m, &who, item, mentions) {
            Ok(names) => item_people::mention_note(&names),
            Err(e) => {
                tracing::warn!(item, "link mentions: {e}");
                None
            }
        }
    }

    /// Atomically request cancellation of the active main-conversation task (idempotent).
    /// Waiting queued tasks remain queued and run next.
    pub fn stop(&self, ws: &str) -> Result<bool> {
        let outcome = self.stop_space(ws, MAIN, None)?;
        metrics::counter!(
            "steve_thread_stop_requests_total",
            "space_kind" => "main",
            "outcome" => outcome.as_str(),
        )
        .increment(1);
        Ok(outcome.stopped())
    }

    /// Atomically request cancellation of an in-progress or queued reply task in `(ws, space)`
    /// (idempotent). When `origin` is provided, targets only that specific origin turn's active
    /// or queued task; otherwise stops the active `claimed` task in `space` (and, for non-`MAIN`
    /// guest spaces, falls back to settling the head `queued` task when none is claimed).
    pub fn stop_space(
        &self,
        ws: &str,
        space: &str,
        origin: Option<&str>,
    ) -> Result<StopSpaceOutcome> {
        let outcome = self.store().store().write(|w| {
            if let Some(origin_id) = origin {
                let Some(task_id) =
                    thread::active_or_queued_task_for_origin(w, ws, space, origin_id)?
                else {
                    return Ok(StopTaskOutcome::AlreadyStopped);
                };
                return thread::request_stop_task(
                    w,
                    ws,
                    &task_id,
                    "user",
                    STOPPED_REPLY_TEXT,
                    now(),
                );
            }
            if let Some(task_id) = thread::request_stop_space(w, ws, space, "user", now())? {
                return Ok(StopTaskOutcome::CancelClaimed {
                    task_id,
                    space: space.to_string(),
                });
            }
            if thread::has_claimed_task_in_space(w, ws, space)? {
                return Ok(StopTaskOutcome::AlreadyStopped);
            }
            if space != MAIN
                && let Some(task_id) = thread::first_queued_task_in_space(w, ws, space)?
            {
                return thread::request_stop_task(
                    w,
                    ws,
                    &task_id,
                    "user",
                    STOPPED_REPLY_TEXT,
                    now(),
                );
            }
            Ok(StopTaskOutcome::AlreadyStopped)
        })?;
        match outcome {
            StopTaskOutcome::CancelClaimed { task_id, .. } => {
                if let Some(s) = lock(&self.0.thread.stops).get(&task_id) {
                    s.stop();
                }
                Ok(StopSpaceOutcome::CancellingActive)
            }
            StopTaskOutcome::StoppedQueued {
                reply_message_id,
                space,
                ..
            } => {
                self.said(ws, &space, &reply_message_id);
                Ok(StopSpaceOutcome::StoppedQueued)
            }
            StopTaskOutcome::AlreadyStopped => Ok(StopSpaceOutcome::Idle),
        }
    }

    /// Stop a specific task by id: cancels an active claimed task or settles a queued task directly
    /// with 0 execution (idempotent).
    pub fn stop_run(&self, ws: &str, task_id: &str) -> Result<bool> {
        let outcome = self.store().store().write(|w| {
            thread::request_stop_task(w, ws, task_id, "user", STOPPED_REPLY_TEXT, now())
        })?;
        match outcome {
            StopTaskOutcome::CancelClaimed { task_id, .. } => {
                if let Some(s) = lock(&self.0.thread.stops).get(&task_id) {
                    s.stop();
                }
                Ok(true)
            }
            StopTaskOutcome::StoppedQueued {
                reply_message_id,
                space,
                ..
            } => {
                self.said(ws, &space, &reply_message_id);
                Ok(true)
            }
            StopTaskOutcome::AlreadyStopped => Ok(false),
        }
    }

    /// At boot: settle any crashed `claimed` tasks to an explicit `unknown` receipt (never
    /// auto-replaying side effects or calling `host.said`). Proven `queued` tasks stay queued.
    pub fn thread_recover(&self) -> Result<()> {
        self.store().store().write(|w| {
            thread::recover_claimed_tasks(
                w,
                "（Hub 重启，本次处理状态未知，未自动重跑，需要时请显式重试）",
                now(),
            )
        })?;
        Ok(())
    }

    /// Listener-ready phase: wake per-space workers for any proven `queued` tasks.
    pub fn thread_ready(&self) -> Result<ThreadReady> {
        let mut out = ThreadReady::default();
        if self.config().no_resume || self.store().store().maintenance() {
            return Ok(out);
        }
        let spaces = self
            .store()
            .store()
            .read(|r| thread::list_queued_spaces(r))?;
        for (ws, space) in spaces {
            self.wake_space(&ws, &space);
            out.resumed += 1;
        }
        Ok(out)
    }

    /// `/汇报`: open decisions, running items, items finished today.
    pub fn digest_text(&self, ws: &str) -> Result<String> {
        let all = self.store().items(ws)?;
        let open = self.store().decisions_open(ws)?;
        let waiting: HashSet<Option<String>> = open.into_iter().map(|d| d.item_id).collect();
        let zone = self
            .store()
            .store()
            .read(|r| steve_modules::zone::Zone::for_owner(r, ws))?;
        let today = zone.day_start(steve_store::now()).unwrap_or(0);
        let run = all
            .iter()
            .filter(|i| i.phase == crate::cycle::ACTIVE)
            .count();
        let done = all
            .iter()
            .filter(|i| i.is_completed() && i.updated >= today)
            .count();
        Ok(format!(
            "现在：{} 件等你，{run} 件在进行，今天完成 {done} 件。",
            waiting.len()
        ))
    }
}

fn conflict_err(reason: &'static str) -> CoreError {
    match reason {
        "withdrawn" => CoreError::Status(409, "message was withdrawn".into()),
        "payload_mismatch" => {
            CoreError::Status(409, "client_id reused with a different payload".into())
        }
        "invalid_file" | "invalid_item" | "invalid_reply_to" => {
            CoreError::Status(404, steve_i18n::t!("core.message.not_found"))
        }
        _ => CoreError::Status(409, reason.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::names_bot;

    #[test]
    fn at_names_a_bot_with_or_without_spaces() {
        assert!(names_bot("Steve 开发", "Steve开发"));
        assert!(names_bot("Steve 开发", "Steve开发Bot"));
        assert!(names_bot("研究", "研究"));
        assert!(names_bot("研究", "研究Bot"));
        assert!(!names_bot("Steve 开发", "Steve"));
        assert!(!names_bot("研究", "研究员"));
    }

    #[test]
    fn routing_context_contains_only_visible_team_bots() {
        let k = crate::testkit::Kit::new();
        let ws = crate::repo::WS;
        steve_store::core_fixture::thread::default_team(k.db().store(), ws, "dev");
        let context = k.core.route_ctx_for_team(ws, false, None).unwrap();
        assert_eq!(context.bots.len(), 1);
        assert_eq!(context.bots[0].id, "dev");
    }
}
