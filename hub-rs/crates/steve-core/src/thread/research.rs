//! Inline answers and read-only research executed under durable `thread_reply_tasks` leases,
//! with per-space `--resume` isolation, prompt stop cancellation, explicit failure marking,
//! and single-tx fenced receipt commits.

use super::handle::RouteInfo;
use super::{Conv, DRAFT_EVERY, Steps, Stop, decide, handoff, lock, meta_of};
use crate::Core;
use crate::error::Result;
use crate::gateway::{self, Offer, Said};
use crate::repo::{Bot, FileRef, Project};
use crate::util::{js_head, now};
use async_trait::async_trait;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use steve_store::{CommitOutcome, CommitReplyInput, ThreadTask, thread};

/// Where to look when a chat's answer could not be written.
const FIX_MODEL: &str = "到「设置 · 模型」看看回复用的模型是否可用，或稍后再发一次";
/// `meta` flag of a message Steve's thread writes about its own state rather than as an answer.
pub const SYSTEM: &str = "system";

/// One tool call of a research run, as the executor saw it.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolSeen {
    pub call: Option<u32>,
    pub name: String,
    pub kind: String,
    pub brief: String,
    pub ok: bool,
    pub error: Option<String>,
    pub ms: i64,
    pub description: String,
    pub step_started_at: Option<i64>,
    pub excerpt: Option<String>,
}

/// Running view of an in-flight tool call emitted by a research executor.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolRunningSeen<'a> {
    pub call: Option<u32>,
    pub name: &'a str,
    pub kind: &'a str,
    pub brief: &'a str,
    pub description: &'a str,
    pub step_started_at: i64,
}

/// How a research run ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RunEnd {
    #[default]
    Done,
    Stopped,
    Budget,
    Violated,
    Failed,
}

impl RunEnd {
    pub fn outcome(self) -> &'static str {
        match self {
            RunEnd::Done => "answered",
            RunEnd::Stopped => "stopped",
            RunEnd::Budget | RunEnd::Violated | RunEnd::Failed => "failed",
        }
    }

    fn note(self) -> Option<&'static str> {
        match self {
            RunEnd::Done | RunEnd::Failed => None,
            RunEnd::Stopped => Some("（已停下）"),
            RunEnd::Budget => Some("（没读完就停了）"),
            RunEnd::Violated => Some("（本次查询在工具检查时停止，尚未完成。）"),
        }
    }
}

/// Everything a research run needs; collected by the thread so the executor touches no state.
#[derive(Clone)]
pub struct ResearchRequest {
    pub run: String,
    pub ws: String,
    pub mid: String,
    pub user: Option<String>,
    pub question: String,
    pub history: Vec<Said>,
    pub main: Bot,
    pub context: String,
    pub project: Option<Project>,
    pub readable: Vec<Project>,
    pub files: Vec<FileRef>,
    pub earlier_files: Vec<FileRef>,
    pub resume: Option<ResumeFrom>,
    pub stop: Arc<AtomicBool>,
    pub mcp: Option<crate::McpEndpoint>,
    pub models: crate::models::Choice,
    pub ui: bool,
    pub full: bool,
    pub brief: String,
    pub turn_cause: steve_types::TurnCause,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ResumeFrom {
    pub run: String,
    pub session: String,
    pub harness: String,
    pub model: String,
}

/// How long a research answer can be followed up in the same harness session (per space).
pub const RESUME_WINDOW: i64 = 30 * 60 * 1000;

pub trait ResearchSink: Send + Sync {
    fn text(&self, text: &str);
    fn tool(&self, t: &ToolSeen);
    fn tool_running(&self, _t: &ToolRunningSeen<'_>) {}
    fn stage(&self, _stage: steve_types::ThreadResearchStage) {}
    fn thought(&self, _id: &str, _text: &str, _done: bool) {}
    fn plan(&self, _entries: &[steve_types::ThreadPlanEntry]) {}
    fn subtask(&self, _subtask: &steve_types::ThreadSubtask) {}
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct ResearchOutcome {
    pub text: String,
    pub offers: Vec<Offer>,
    pub end: RunEnd,
    pub model: Option<String>,
    pub session: Option<String>,
    pub turns: i64,
    pub first_text_ms: Option<i64>,
    pub error: Option<String>,
}

#[async_trait]
pub trait Researcher: Send + Sync {
    async fn shutdown(&self, _grace: std::time::Duration) -> bool {
        true
    }
    async fn research(&self, req: ResearchRequest, sink: &dyn ResearchSink) -> ResearchOutcome;
}

fn push_guest_steps(steps: &mut Steps, guest_steps: &[super::GuestStep]) {
    for gs in guest_steps {
        let brief =
            super::progress::bound_chars(&gs.brief, super::progress::MAX_TOOL_DESCRIPTION_CHARS);
        let description = super::progress::bound_chars(
            &gs.description,
            super::progress::MAX_TOOL_DESCRIPTION_CHARS,
        );
        let error = gs
            .error
            .as_deref()
            .map(|s| super::progress::bound_chars(s, super::progress::MAX_TOOL_ERROR_CHARS))
            .filter(|s| !s.is_empty());
        let mut entry = json!({
            "name": gs.name,
            "kind": gs.kind.as_str(),
            "args": {"brief": brief},
            "status": if gs.ok { "ok" } else { "failed" },
            "ms": gs.ms.max(0),
        });
        if !description.is_empty() {
            entry["description"] = json!(description);
        }
        if let Some(ref err) = error {
            entry["error"] = json!(err);
        }
        if let Some(ref result) = gs.result
            && let Ok(val) = serde_json::to_value(result)
        {
            entry["result"] = val;
        }
        steps.tools.push(entry);
    }
}

impl Core {
    pub async fn shutdown_research(&self, grace: std::time::Duration) -> bool {
        match self.0.thread.researcher.get() {
            Some(r) => r.shutdown(grace).await,
            None => true,
        }
    }
}

/// `steve.draft` throttled to [`DRAFT_EVERY`] ms, closed immediately on stop or completion.
struct Drafts<'a> {
    core: &'a Core,
    ws: &'a str,
    mid: &'a str,
    stop: &'a Stop,
    state: Arc<Mutex<DraftState>>,
    quiet: bool,
    task_id: Option<&'a str>,
    space: Option<&'a str>,
}

#[derive(Default)]
struct DraftState {
    sent: i64,
    thought: String,
    text: String,
    pending: bool,
    closed: bool,
}

impl<'a> Drafts<'a> {
    fn new(
        core: &'a Core,
        ws: &'a str,
        mid: &'a str,
        stop: &'a Stop,
        quiet: bool,
        task_id: Option<&'a str>,
        space: Option<&'a str>,
    ) -> Self {
        Self {
            core,
            ws,
            mid,
            stop,
            quiet,
            task_id,
            space,
            state: Default::default(),
        }
    }

    fn space_owned(&self) -> Option<String> {
        self.space.map(str::to_owned)
    }

    fn send(&self, thought: &str, text: &str) {
        let mut l = lock(&self.state);
        if self.quiet
            || l.closed
            || self.stop.is_stopped()
            || (l.thought == thought && l.text == text)
        {
            return;
        }
        l.thought = thought.into();
        l.text = text.into();
        if let Some(tid) = self.task_id {
            let at = now();
            self.core.update_live_main(self.ws, tid, |s| {
                s.mid = Some(self.mid.to_owned().into());
                s.draft_thought = l.thought.clone();
                s.draft_text = l.text.clone();
                s.last_activity_at = steve_types::Millis(at);
                if !l.text.is_empty() {
                    s.stage = Some(steve_types::ThreadResearchStage::Writing);
                } else if !l.thought.is_empty() {
                    s.stage = Some(steve_types::ThreadResearchStage::Thinking);
                }
            });
        }
        let wait = DRAFT_EVERY - (now() - l.sent);
        if l.pending {
            return;
        }
        if wait <= 0 {
            l.sent = now();
            self.core
                .store()
                .store()
                .publish(steve_types::LiveEvent::from(
                    steve_types::WorkLiveEvent::SteveDraft {
                        ws: self.ws.to_owned().into(),
                        space: self.space_owned(),
                        mid: self.mid.to_owned().into(),
                        thought: l.thought.clone(),
                        text: l.text.clone(),
                    },
                ));
            return;
        }
        l.pending = true;
        let (core, ws, space, mid, stop, state) = (
            self.core.clone(),
            self.ws.to_string(),
            self.space_owned(),
            self.mid.to_string(),
            self.stop.clone(),
            self.state.clone(),
        );
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(wait as u64)).await;
            let mut l = lock(&state);
            l.pending = false;
            if l.closed || stop.is_stopped() {
                return;
            }
            l.sent = now();
            core.store().store().publish(steve_types::LiveEvent::from(
                steve_types::WorkLiveEvent::SteveDraft {
                    ws: ws.into(),
                    space,
                    mid: mid.into(),
                    thought: l.thought.clone(),
                    text: l.text.clone(),
                },
            ));
        });
    }
}

impl Drop for Drafts<'_> {
    fn drop(&mut self) {
        lock(&self.state).closed = true;
    }
}

#[derive(Default)]
struct ThoughtTracker {
    started_at: HashMap<String, i64>,
    last_sent: HashMap<String, i64>,
}

fn stage_for_tool_kind(kind: &str) -> steve_types::ThreadResearchStage {
    match kind {
        "read" => steve_types::ThreadResearchStage::Reading,
        "search" => steve_types::ThreadResearchStage::Searching,
        "exec" => steve_types::ThreadResearchStage::Executing,
        "edit" | "delete" | "move" => steve_types::ThreadResearchStage::Editing,
        "fetch" => steve_types::ThreadResearchStage::Fetching,
        "think" => steve_types::ThreadResearchStage::Thinking,
        _ => steve_types::ThreadResearchStage::CallingTool,
    }
}

struct Sink<'a> {
    drafts: Drafts<'a>,
    run: &'a str,
    steps: &'a Mutex<Steps>,
    turn_t0: i64,
    t0: i64,
    first_text: Mutex<Option<i64>>,
    thoughts: Mutex<ThoughtTracker>,
}

impl ResearchSink for Sink<'_> {
    fn text(&self, text: &str) {
        lock(&self.first_text).get_or_insert_with(|| now() - self.t0);
        self.drafts.send("", text);
    }

    fn tool(&self, t: &ToolSeen) {
        let at = now();
        let description = super::progress::bound_chars(
            &t.description,
            super::progress::MAX_TOOL_DESCRIPTION_CHARS,
        );
        let excerpt = t
            .excerpt
            .as_deref()
            .map(|s| super::progress::bound_chars(s, super::progress::MAX_TOOL_EXCERPT_CHARS))
            .filter(|s| !s.is_empty());
        let error = t
            .error
            .as_deref()
            .map(|s| super::progress::bound_chars(s, super::progress::MAX_TOOL_ERROR_CHARS))
            .filter(|s| !s.is_empty());
        let brief =
            super::progress::bound_chars(&t.brief, super::progress::MAX_TOOL_DESCRIPTION_CHARS);

        let mut step = json!({
            "name": t.name,
            "args": {"brief": brief},
            "status": if t.ok { "ok" } else { "failed" },
            "ms": t.ms,
        });
        if let Some(call) = t.call {
            step["call"] = json!(call);
        }
        if !t.kind.is_empty() {
            step["kind"] = json!(t.kind);
        }
        if !description.is_empty() {
            step["description"] = json!(description);
        }
        if let Some(ref ex) = excerpt {
            step["excerpt"] = json!(ex);
        }
        if let Some(ref err) = error {
            step["error"] = json!(err);
        }
        lock(self.steps).tools.push(step);
        let d = &self.drafts;
        if d.quiet {
            return;
        }
        metrics::counter!("steve_thread_progress_events_total", "kind" => "tool_done").increment(1);
        if let Some(tid) = d.task_id {
            d.core.update_live_main(d.ws, tid, |s| {
                s.last_activity_at = steve_types::Millis(at);
                let live_tool = steve_types::ThreadLiveTool {
                    call: t.call,
                    name: t.name.clone(),
                    kind: t.kind.clone(),
                    brief: brief.clone(),
                    description: description.clone(),
                    running: false,
                    ok: t.ok,
                    started_at: t.step_started_at.map(steve_types::Millis),
                    at: Some(steve_types::Millis(at)),
                    ms: Some(t.ms.max(0) as u64),
                    excerpt: excerpt.clone(),
                    error: error.clone(),
                };
                if let Some(call) = t.call
                    && let Some(slot) = s
                        .tools
                        .iter_mut()
                        .rev()
                        .find(|item| item.call == Some(call) && item.running)
                {
                    *slot = live_tool;
                } else {
                    s.tools.push(live_tool);
                    if s.tools.len() > super::progress::MAX_TOOLS_IN_SNAPSHOT {
                        let excess = s.tools.len() - super::progress::MAX_TOOLS_IN_SNAPSHOT;
                        s.tools.drain(..excess);
                    }
                }
                if let Some(active_tool) = s.tools.iter().rev().find(|item| item.running) {
                    s.stage = Some(stage_for_tool_kind(&active_tool.kind));
                } else if s.thoughts.iter().any(|th| !th.done) {
                    s.stage = Some(steve_types::ThreadResearchStage::Thinking);
                } else if s.draft_text.is_empty() {
                    s.stage = Some(steve_types::ThreadResearchStage::Responding);
                }
            });
        }
        d.core.store().store().publish(steve_types::LiveEvent::from(
            steve_types::WorkLiveEvent::SteveTool {
                ws: d.ws.to_owned().into(),
                space: d.space_owned(),
                mid: d.mid.to_owned().into(),
                run: self.run.to_owned(),
                name: t.name.clone(),
                brief,
                ok: t.ok,
                kind: t.kind.clone(),
                running: false,
                call: t.call,
                started_at: Some(steve_types::Millis(self.turn_t0)),
                at: Some(steve_types::Millis(at)),
                description,
                step_started_at: t.step_started_at.map(steve_types::Millis),
                ms: Some(t.ms.max(0) as u64),
                excerpt,
                error,
            },
        ));
    }

    fn tool_running(&self, t: &ToolRunningSeen<'_>) {
        let d = &self.drafts;
        if d.quiet {
            return;
        }
        let at = now();
        let brief =
            super::progress::bound_chars(t.brief, super::progress::MAX_TOOL_DESCRIPTION_CHARS);
        let description = super::progress::bound_chars(
            t.description,
            super::progress::MAX_TOOL_DESCRIPTION_CHARS,
        );
        metrics::counter!("steve_thread_progress_events_total", "kind" => "tool_running")
            .increment(1);
        if let Some(tid) = d.task_id {
            let stage = stage_for_tool_kind(t.kind);
            d.core.update_live_main(d.ws, tid, |s| {
                s.last_activity_at = steve_types::Millis(at);
                s.stage = Some(stage);
                let live_tool = steve_types::ThreadLiveTool {
                    call: t.call,
                    name: t.name.into(),
                    kind: t.kind.into(),
                    brief: brief.clone(),
                    description: description.clone(),
                    running: true,
                    ok: true,
                    started_at: Some(steve_types::Millis(t.step_started_at)),
                    at: Some(steve_types::Millis(at)),
                    ms: None,
                    excerpt: None,
                    error: None,
                };
                if let Some(call) = t.call
                    && let Some(slot) = s
                        .tools
                        .iter_mut()
                        .rev()
                        .find(|item| item.call == Some(call))
                {
                    *slot = live_tool;
                } else {
                    s.tools.push(live_tool);
                    if s.tools.len() > super::progress::MAX_TOOLS_IN_SNAPSHOT {
                        let excess = s.tools.len() - super::progress::MAX_TOOLS_IN_SNAPSHOT;
                        s.tools.drain(..excess);
                    }
                }
            });
        }
        d.core.store().store().publish(steve_types::LiveEvent::from(
            steve_types::WorkLiveEvent::SteveTool {
                ws: d.ws.to_owned().into(),
                space: d.space_owned(),
                mid: d.mid.to_owned().into(),
                run: self.run.to_owned(),
                name: t.name.into(),
                brief,
                ok: true,
                kind: t.kind.into(),
                running: true,
                call: t.call,
                started_at: Some(steve_types::Millis(self.turn_t0)),
                at: Some(steve_types::Millis(at)),
                description,
                step_started_at: Some(steve_types::Millis(t.step_started_at)),
                ms: None,
                excerpt: None,
                error: None,
            },
        ));
    }

    fn stage(&self, stage: steve_types::ThreadResearchStage) {
        let d = &self.drafts;
        if d.quiet {
            return;
        }
        let at = now();
        metrics::counter!("steve_thread_progress_events_total", "kind" => "stage").increment(1);
        if let Some(tid) = d.task_id {
            d.core.update_live_main(d.ws, tid, |s| {
                s.stage = Some(stage);
                s.last_activity_at = steve_types::Millis(at);
            });
        }
        d.core.store().store().publish(steve_types::LiveEvent::from(
            steve_types::WorkLiveEvent::SteveProgress {
                ws: d.ws.to_owned().into(),
                space: d.space_owned(),
                mid: d.mid.to_owned().into(),
                run: self.run.to_owned(),
                started_at: Some(steve_types::Millis(self.turn_t0)),
                at: Some(steve_types::Millis(at)),
                body: steve_types::ThreadProgressKind::Stage { stage },
            },
        ));
    }

    fn thought(&self, id: &str, text: &str, done: bool) {
        let clean = super::progress::bound_chars(text, super::progress::MAX_THOUGHT_CHARS);
        if clean.is_empty() && !done {
            return;
        }
        let d = &self.drafts;
        let at = now();
        // Persist thoughts unconditionally (including guest/channel spaces); `quiet` only suppresses
        // main-thread live snapshot mutations and live SSE broadcasts.
        // Update `steps.thoughts` first so an empty completion marker (`done=true, text=""`) reuses
        // the buffered text for both live snapshot and SSE, and ignores unknown ids without
        // broadcasting a blank thought.
        let effective = {
            let mut st = lock(self.steps);
            if let Some(slot) = st.thoughts.iter_mut().find(|t| t.id == id) {
                if clean.is_empty() && done {
                    slot.done = true;
                    slot.at = Some(steve_types::Millis(at));
                } else {
                    slot.text = clean.clone();
                    slot.at = Some(steve_types::Millis(at));
                    slot.done = done;
                }
                Some((slot.started_at, slot.text.clone()))
            } else if !clean.is_empty() {
                let started_at = steve_types::Millis(at);
                st.thoughts.push(steve_types::ThreadLiveThought {
                    id: id.to_string(),
                    text: clean.clone(),
                    started_at,
                    at: Some(steve_types::Millis(at)),
                    done,
                });
                if st.thoughts.len() > super::progress::MAX_THOUGHTS_IN_SNAPSHOT {
                    let excess = st.thoughts.len() - super::progress::MAX_THOUGHTS_IN_SNAPSHOT;
                    st.thoughts.drain(..excess);
                }
                Some((started_at, clean))
            } else {
                None
            }
        };
        let Some((started_at, effective_text)) = effective else {
            return;
        };
        if d.quiet {
            return;
        }
        let should_emit = {
            let mut tracker = lock(&self.thoughts);
            tracker
                .started_at
                .entry(id.to_string())
                .or_insert(started_at.0);
            let emit = done
                || tracker
                    .last_sent
                    .get(id)
                    .is_none_or(|prev| at - *prev >= super::progress::THOUGHT_THROTTLE_MS);
            if emit {
                tracker.last_sent.insert(id.to_string(), at);
            }
            emit
        };
        let entry = steve_types::ThreadLiveThought {
            id: id.to_string(),
            text: effective_text.clone(),
            started_at,
            at: Some(steve_types::Millis(at)),
            done,
        };
        if let Some(tid) = d.task_id {
            d.core.update_live_main(d.ws, tid, |s| {
                s.last_activity_at = steve_types::Millis(at);
                if let Some(slot) = s.thoughts.iter_mut().find(|t| t.id == id) {
                    *slot = entry;
                } else {
                    s.thoughts.push(entry);
                    if s.thoughts.len() > super::progress::MAX_THOUGHTS_IN_SNAPSHOT {
                        let excess = s.thoughts.len() - super::progress::MAX_THOUGHTS_IN_SNAPSHOT;
                        s.thoughts.drain(..excess);
                    }
                }
                if !done {
                    s.stage = Some(steve_types::ThreadResearchStage::Thinking);
                } else if !s.tools.iter().any(|item| item.running)
                    && !s.thoughts.iter().any(|th| !th.done)
                    && s.draft_text.is_empty()
                    && s.stage == Some(steve_types::ThreadResearchStage::Thinking)
                {
                    s.stage = Some(steve_types::ThreadResearchStage::Responding);
                }
            });
        }
        if !should_emit {
            metrics::counter!("steve_thread_progress_throttled_total", "kind" => "thought")
                .increment(1);
            return;
        }
        metrics::counter!("steve_thread_progress_events_total", "kind" => "thought").increment(1);
        d.core.store().store().publish(steve_types::LiveEvent::from(
            steve_types::WorkLiveEvent::SteveProgress {
                ws: d.ws.to_owned().into(),
                space: d.space_owned(),
                mid: d.mid.to_owned().into(),
                run: self.run.to_owned(),
                started_at: Some(steve_types::Millis(self.turn_t0)),
                at: Some(steve_types::Millis(at)),
                body: steve_types::ThreadProgressKind::Thought {
                    id: id.to_string(),
                    text: effective_text,
                    done,
                },
            },
        ));
    }

    fn plan(&self, entries: &[steve_types::ThreadPlanEntry]) {
        let bounded: Vec<steve_types::ThreadPlanEntry> = entries
            .iter()
            .take(super::progress::MAX_PLAN_ENTRIES)
            .map(|e| steve_types::ThreadPlanEntry {
                content: super::progress::bound_chars(
                    &e.content,
                    super::progress::MAX_PLAN_ENTRY_CHARS,
                ),
                status: e.status,
            })
            .collect();
        // Persist plan unconditionally (including guest/channel spaces); `quiet` only suppresses
        // main-thread live snapshot mutations and live SSE broadcasts.
        lock(self.steps).plan = bounded.clone();
        let d = &self.drafts;
        if d.quiet {
            return;
        }
        let at = now();
        metrics::counter!("steve_thread_progress_events_total", "kind" => "plan").increment(1);
        if let Some(tid) = d.task_id {
            d.core.update_live_main(d.ws, tid, |s| {
                s.plan = bounded.clone();
                s.last_activity_at = steve_types::Millis(at);
            });
        }
        d.core.store().store().publish(steve_types::LiveEvent::from(
            steve_types::WorkLiveEvent::SteveProgress {
                ws: d.ws.to_owned().into(),
                space: d.space_owned(),
                mid: d.mid.to_owned().into(),
                run: self.run.to_owned(),
                started_at: Some(steve_types::Millis(self.turn_t0)),
                at: Some(steve_types::Millis(at)),
                body: steve_types::ThreadProgressKind::Plan { entries: bounded },
            },
        ));
    }

    fn subtask(&self, subtask: &steve_types::ThreadSubtask) {
        let bound_opt = |opt: &Option<String>| {
            opt.as_deref()
                .map(|s| super::progress::bound_chars(s, super::progress::MAX_SUBTASK_TEXT_CHARS))
                .filter(|s| !s.is_empty())
        };
        let mut bounded = steve_types::ThreadSubtask {
            id: subtask.id.clone(),
            origin: subtask.origin,
            status: subtask.status,
            title: super::progress::bound_chars(
                &subtask.title,
                super::progress::MAX_SUBTASK_TEXT_CHARS,
            ),
            actor: subtask.actor.clone(),
            progress: bound_opt(&subtask.progress),
            summary: bound_opt(&subtask.summary),
            error: bound_opt(&subtask.error),
            started_at: subtask.started_at,
            duration_ms: subtask.duration_ms,
        };
        // Persist subtasks unconditionally (including guest/channel spaces); `quiet` only suppresses
        // main-thread live snapshot mutations and live SSE broadcasts.
        {
            let mut st = lock(self.steps);
            if let Some(slot) = st.subtasks.iter_mut().find(|item| item.id == bounded.id) {
                if bounded.started_at.is_none() {
                    bounded.started_at = slot.started_at;
                }
                *slot = bounded.clone();
            } else {
                st.subtasks.push(bounded.clone());
                if st.subtasks.len() > super::progress::MAX_SUBTASKS_IN_SNAPSHOT {
                    let excess = st.subtasks.len() - super::progress::MAX_SUBTASKS_IN_SNAPSHOT;
                    st.subtasks.drain(..excess);
                }
            }
        }
        let d = &self.drafts;
        if d.quiet {
            return;
        }
        let at = now();
        metrics::counter!("steve_thread_progress_events_total", "kind" => "subtask").increment(1);
        if let Some(tid) = d.task_id {
            d.core.update_live_main(d.ws, tid, |s| {
                s.last_activity_at = steve_types::Millis(at);
                if let Some(slot) = s.subtasks.iter_mut().find(|item| item.id == bounded.id) {
                    if bounded.started_at.is_none() {
                        bounded.started_at = slot.started_at;
                    }
                    *slot = bounded.clone();
                } else {
                    s.subtasks.push(bounded.clone());
                    if s.subtasks.len() > super::progress::MAX_SUBTASKS_IN_SNAPSHOT {
                        let excess = s.subtasks.len() - super::progress::MAX_SUBTASKS_IN_SNAPSHOT;
                        s.subtasks.drain(..excess);
                    }
                }
            });
        }
        d.core.store().store().publish(steve_types::LiveEvent::from(
            steve_types::WorkLiveEvent::SteveProgress {
                ws: d.ws.to_owned().into(),
                space: d.space_owned(),
                mid: d.mid.to_owned().into(),
                run: self.run.to_owned(),
                started_at: Some(steve_types::Millis(self.turn_t0)),
                at: Some(steve_types::Millis(at)),
                body: steve_types::ThreadProgressKind::Subtask { subtask: bounded },
            },
        ));
    }
}

impl Core {
    /// Per-space isolated `--resume` lookup: only resumes a recent `answered` receipt from the
    /// exact same `(ws, space)` whose reply is the last visible Steve message before `mid`.
    pub(crate) fn resume_for(
        &self,
        ws: &str,
        space: &str,
        mid: &str,
    ) -> Result<Option<ResumeFrom>> {
        let Some(r) = self
            .store()
            .store()
            .read(|rd| thread::last_resumable_receipt(rd, ws, space))?
        else {
            return Ok(None);
        };
        let (Some(session), Some(model), Some(reply)) =
            (&r.harness_session, &r.answer_model, &r.reply_message_id)
        else {
            return Ok(None);
        };
        if now() - r.committed_at > RESUME_WINDOW {
            return Ok(None);
        }
        let msgs = self.conv_messages(ws, space)?;
        let at = msgs.iter().position(|m| m.id == mid).unwrap_or(msgs.len());
        let last_steve = msgs[..at]
            .iter()
            .rev()
            .find(|m| m.author == "steve" && !super::hidden(m));
        Ok(match last_steve {
            Some(m) if &m.id == reply => Some(ResumeFrom {
                run: r.id.clone(),
                session: session.clone(),
                harness: r.harness.clone().unwrap_or_default(),
                model: model.clone(),
            }),
            _ => None,
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn execute_inline(
        &self,
        task: &ThreadTask,
        lease: &str,
        stop: &Stop,
        conv: &Conv,
        text: &str,
        files: &[FileRef],
        info: RouteInfo,
        t0: i64,
    ) -> Result<()> {
        let researcher = self.0.thread.researcher.get().cloned();
        let want_research = info.kind == "research";
        match (want_research, researcher) {
            (true, Some(r)) => {
                self.research_now(task, lease, stop, text, files, info, r, t0)
                    .await
            }
            (true, None) => {
                tracing::error!(
                    run = %task.id,
                    ws = %task.workspace_id,
                    "research requested without a mounted researcher runtime"
                );
                metrics::counter!("steve_thread_research_unavailable_total").increment(1);
                let steps = Mutex::new(Steps {
                    route: info.step_json.clone(),
                    ..Default::default()
                });
                let mut meta = self.inline_meta(
                    task,
                    text,
                    files,
                    &info,
                    &info.offers,
                    lock(&steps).json(now() - t0),
                )?;
                meta["error"] = json!(true);
                meta[SYSTEM] = json!(true);
                meta["error_code"] = json!("researcher_unavailable");
                let reply_text = if conv.guest() {
                    steve_i18n::t!("core.thread.researcher_unavailable_guest")
                } else {
                    steve_i18n::t!("core.thread.researcher_unavailable")
                };
                let committed = self.commit_inline_reply(
                    task,
                    lease,
                    false,
                    "failed",
                    &reply_text,
                    meta.clone(),
                    &info,
                    None,
                    None,
                    None,
                    0,
                    0,
                    None,
                    Some("researcher_unavailable: research runtime unavailable"),
                )?;
                if let CommitOutcome::Committed {
                    reply_message_id: Some(ref id),
                    ..
                } = committed
                {
                    self.after_inline_commit(&task.workspace_id, task, id, &meta)?;
                }
                Ok(())
            }
            (false, _) => {
                self.answer_now(task, lease, stop, conv, text, files, info, t0)
                    .await
            }
        }
    }

    fn inline_meta(
        &self,
        task: &ThreadTask,
        question: &str,
        files: &[FileRef],
        info: &RouteInfo,
        offers: &[Offer],
        steps: Value,
    ) -> Result<Value> {
        let mut m = serde_json::Map::new();
        m.insert("chat".into(), json!(question));
        if !files.is_empty() {
            m.insert("chatFiles".into(), json!(files));
        }
        m.insert("origin".into(), json!(task.origin_message_id));
        m.insert("run".into(), json!(task.id));
        m.insert("run_receipt".into(), json!(true));
        if let Some(ref r) = task.reply_to_message_id {
            m.insert("reply_to".into(), json!(r));
        }
        if !offers.is_empty() {
            let project = info.project.as_deref().or(task.project_id.as_deref());
            m.insert(
                "offers".into(),
                self.offers_meta(&task.workspace_id, offers, project, &info.tags)?,
            );
        }
        m.insert("steps".into(), steps);
        Ok(Value::Object(m))
    }

    pub(super) fn after_inline_commit(
        &self,
        ws: &str,
        task: &ThreadTask,
        reply_id: &str,
        meta: &Value,
    ) -> Result<()> {
        if meta.get("offers").is_some() {
            self.fold_offers(ws, reply_id)?;
        }
        if let Some(ref to) = task.reply_to_message_id
            && let Some(m) = self.store().message(to)?
        {
            let mut mmeta = meta_of(&m);
            mmeta.insert("answer".into(), json!(reply_id));
            self.store().message_patch_meta(to, &Value::Object(mmeta))?;
        }
        self.said(ws, &task.space, reply_id);
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    async fn answer_now(
        &self,
        task: &ThreadTask,
        lease: &str,
        stop: &Stop,
        conv: &Conv,
        text: &str,
        files: &[FileRef],
        info: RouteInfo,
        t0: i64,
    ) -> Result<()> {
        let ws = &task.workspace_id;
        let space = &task.space;
        let mid = &task.origin_message_id;

        // Capability preflight for hands-on spaces before any tool-less answer call (0 wasted probes).
        if conv.hands_on && decide::needs_machine_tools(text) {
            let steps = Mutex::new(Steps {
                route: info.step_json.clone(),
                ..Default::default()
            });
            if conv.items {
                return self
                    .preflight_hands_on_item(task, lease, conv, text, files, &info, &steps, t0);
            }
            let reply_text = if space == super::MAIN {
                handoff::NEEDS_TOOLS_ANSWER
            } else {
                handoff::NEEDS_TOOLS_HERE
            };
            let mut meta = self.inline_meta(
                task,
                text,
                files,
                &info,
                &info.offers,
                lock(&steps).json(now() - t0),
            )?;
            meta["error"] = json!(true);
            meta[SYSTEM] = json!(true);
            let committed = self.commit_inline_reply(
                task,
                lease,
                false,
                "failed",
                reply_text,
                meta.clone(),
                &info,
                None,
                None,
                None,
                0,
                0,
                None,
                Some("needs_tools"),
            )?;
            if let CommitOutcome::Committed {
                reply_message_id: Some(ref id),
                ..
            } = committed
            {
                self.after_inline_commit(ws, task, id, &meta)?;
            }
            return Ok(());
        }

        lock(&self.0.thread.running_phase).insert((ws.clone(), space.clone()), "answer");

        if space != super::MAIN
            && let Some(host) = self.conv_host()
        {
            return self
                .guest_answer(task, lease, stop, text, files, info, host, t0)
                .await;
        }

        let db = self.store();
        let main = db.main_bot()?;
        let history = self.history_before(ws, mid)?;
        let earlier = self.earlier_files(ws, space, mid, files, None)?;
        let cf = self.chat_files(files, &earlier);
        self.phase_in(
            ws,
            (space != super::MAIN).then_some(space),
            Some(mid),
            "answer",
        );
        let a0 = now();
        let cx = self.chat_context(ws, task.user_id.as_deref(), text);
        let extra = cx.as_ref().map(|(_, c)| c.text.as_str()).unwrap_or("");
        let drafts = Drafts::new(
            self,
            ws,
            mid,
            stop,
            false,
            (space == super::MAIN).then_some(task.id.as_str()),
            (space != super::MAIN).then_some(space),
        );
        let on_draft = |thought: &str, t: &str| drafts.send(thought, t);
        let a = tokio::select! {
            a = crate::stats::tagged(
                "chat",
                ws,
                gateway::answer(
                    self.gw(),
                    &main,
                    text,
                    &history,
                    &cf,
                    extra,
                    &on_draft,
                ),
            ) => Some(a),
            _ = stop.stopped() => None,
        };
        lock(&drafts.state).closed = true;
        let Some(a) = a.filter(|_| !stop.is_stopped()) else {
            let partial = lock(&drafts.state).text.trim().to_string();
            let reply_text = if partial.is_empty() {
                "好，停下了。要我换个方式就直接说。".to_string()
            } else {
                format!("{partial}\n\n（已停下）")
            };
            let mut meta = self.inline_meta(
                task,
                text,
                files,
                &info,
                &[],
                json!({"tools": [], "ms": now() - t0}),
            )?;
            meta["stopped"] = json!(true);
            meta[SYSTEM] = json!(true);
            let committed = self.commit_inline_reply(
                task,
                lease,
                true,
                "stopped",
                &reply_text,
                meta.clone(),
                &info,
                None,
                None,
                None,
                0,
                0,
                None,
                None,
            )?;
            if let CommitOutcome::Committed {
                reply_message_id: Some(ref id),
                ..
            } = committed
            {
                self.after_inline_commit(ws, task, id, &meta)?;
            }
            return Ok(());
        };

        let reply_text = if a.needs_tools {
            if space == super::MAIN {
                handoff::NEEDS_TOOLS_ANSWER.to_string()
            } else {
                handoff::NEEDS_TOOLS_HERE.to_string()
            }
        } else {
            a.text.clone()
        };
        let steps = Steps {
            route: info.step_json.clone(),
            answer: Some(
                json!({"thought": a.thought, "model": a.model, "ms": now() - a0, "failed": a.failed}),
            ),
            ..Default::default()
        };
        let offers = if a.failed {
            vec![]
        } else if !info.offers.is_empty() {
            info.offers.clone()
        } else {
            a.offers.clone()
        };
        let mut meta =
            self.inline_meta(task, text, files, &info, &offers, steps.json(now() - t0))?;
        let is_err = a.failed || a.needs_tools;
        if is_err {
            meta["error"] = json!(true);
        }
        let outcome = if is_err { "failed" } else { "answered" };
        let committed = self.commit_inline_reply(
            task,
            lease,
            false,
            outcome,
            &reply_text,
            meta.clone(),
            &info,
            a.model.as_deref(),
            None,
            None,
            0,
            1,
            None,
            if a.needs_tools {
                Some("needs_tools")
            } else {
                a.failed.then_some("answer_failed")
            },
        )?;
        if let CommitOutcome::Committed {
            reply_message_id: Some(ref id),
            ..
        } = committed
        {
            self.after_inline_commit(ws, task, id, &meta)?;
            if let Some((provider, c)) = &cx
                && !a.failed
                && let Err(e) = self.chat_done(ws, *provider, c, id, &a.text)
            {
                tracing::error!("chat context of {id}: {e}");
            }
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    async fn guest_answer(
        &self,
        task: &ThreadTask,
        lease: &str,
        stop: &Stop,
        text: &str,
        files: &[FileRef],
        info: RouteInfo,
        host: Arc<dyn super::ConvHost>,
        t0: i64,
    ) -> Result<()> {
        let ws = &task.workspace_id;
        let space = &task.space;
        let mid = &task.origin_message_id;
        self.phase_in(
            ws,
            (space != super::MAIN).then_some(space),
            Some(mid),
            "answer",
        );
        let a0 = now();
        // Race host.answer against stop so guest cancellation unblocks promptly.
        let r = tokio::select! {
            r = host.answer(ws, space, mid) => Some(r),
            _ = stop.stopped() => None,
        };
        let Some(r) = r.filter(|_| !stop.is_stopped()) else {
            let mut meta = self.inline_meta(
                task,
                text,
                files,
                &info,
                &[],
                json!({"tools": [], "ms": now() - t0}),
            )?;
            meta["stopped"] = json!(true);
            meta[SYSTEM] = json!(true);
            let committed = self.commit_inline_reply(
                task,
                lease,
                true,
                "stopped",
                "好，停下了。要我换个方式就直接说。",
                meta.clone(),
                &info,
                Some("channel"),
                None,
                None,
                0,
                0,
                None,
                None,
            )?;
            if let CommitOutcome::Committed {
                reply_message_id: Some(ref id),
                ..
            } = committed
            {
                self.after_inline_commit(ws, task, id, &meta)?;
            }
            return Ok(());
        };
        let (reply_text, failed, answer_model, answer_thought, guest_steps) = match r {
            Ok(ans) if !ans.text.trim().is_empty() => (
                ans.text,
                false,
                ans.model.filter(|m| !m.trim().is_empty()),
                ans.thought
                    .map(|t| super::progress::bound_chars(&t, super::progress::MAX_THOUGHT_CHARS))
                    .filter(|t| !t.is_empty()),
                ans.steps,
            ),
            Ok(ans) => (
                format!("（没能生成回答。{FIX_MODEL}）"),
                true,
                ans.model.filter(|m| !m.trim().is_empty()),
                ans.thought
                    .map(|t| super::progress::bound_chars(&t, super::progress::MAX_THOUGHT_CHARS))
                    .filter(|t| !t.is_empty()),
                ans.steps,
            ),
            Err(steve_modules::gateway::GatewayError::LocalNodeUpdating) => (
                steve_i18n::t!("core.node.local_updating"),
                true,
                None,
                None,
                Vec::new(),
            ),
            Err(e) if e.can_handoff() => (
                handoff::NEEDS_TOOLS_HERE.to_string(),
                true,
                None,
                None,
                Vec::new(),
            ),
            Err(e) => (
                format!(
                    "（没能生成回答：{}。{FIX_MODEL}）",
                    js_head(&e.to_string(), 80)
                ),
                true,
                None,
                None,
                Vec::new(),
            ),
        };
        let model_label = answer_model.as_deref().unwrap_or("channel");
        let answer_step = json!({
            "thought": answer_thought.as_deref().unwrap_or(""),
            "model": model_label,
            "ms": now() - a0,
            "failed": failed,
        });
        let mut steps = Steps {
            route: info.step_json.clone(),
            answer: Some(answer_step),
            ..Default::default()
        };
        push_guest_steps(&mut steps, &guest_steps);
        let tool_count = steps.tools.len() as i64;
        let mut meta = self.inline_meta(
            task,
            text,
            files,
            &info,
            if failed { &[] } else { &info.offers },
            steps.json(now() - t0),
        )?;
        if failed {
            meta["error"] = json!(true);
            meta[SYSTEM] = json!(true);
        }
        let outcome = if failed { "failed" } else { "answered" };
        let committed = self.commit_inline_reply(
            task,
            lease,
            false,
            outcome,
            &reply_text,
            meta.clone(),
            &info,
            Some(model_label),
            None,
            None,
            tool_count,
            1,
            None,
            failed.then_some("guest_answer_failed"),
        )?;
        if let CommitOutcome::Committed {
            reply_message_id: Some(ref id),
            ..
        } = committed
        {
            steps.record_persisted_metrics(space);
            self.after_inline_commit(ws, task, id, &meta)?;
        }
        Ok(())
    }

    /// Executes a silent `TurnCause::GoalTick` planning turn without posting any chat message.
    pub(super) async fn execute_goal_tick(
        &self,
        task: &ThreadTask,
        lease: &str,
        stop: &Stop,
        _t0: i64,
    ) -> Result<()> {
        struct SilentSink;
        impl ResearchSink for SilentSink {
            fn text(&self, _: &str) {}
            fn tool(&self, _: &ToolSeen) {}
        }

        let started_instant = std::time::Instant::now();
        let db = self.store();
        let ws = &task.workspace_id;
        let run = task.id.clone();
        let payload: Value = task
            .route_json
            .as_deref()
            .and_then(|s| serde_json::from_str(s).ok())
            .unwrap_or_else(|| json!({}));
        let goal_id = payload["goal_id"].as_str().unwrap_or_default();
        let triggers = payload["triggers"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join(", ")
            })
            .unwrap_or_default();

        let (mut turns, mut answer_model, mut harness_used, mut session_used) =
            (0_i64, None, None, None);

        if let Some(researcher) = self.0.thread.researcher.get().cloned() {
            let token = crate::util::token();
            let token_ok = db.store().write(|w| {
                thread::set_task_token(
                    w,
                    &run,
                    lease,
                    task.generation,
                    Some(&crate::util::sha(&token)),
                )
            })?;
            if !token_ok {
                return Ok(());
            }

            let readable: Vec<Project> = db
                .projects(ws)?
                .into_iter()
                .filter(|p| !p.archived && matches!(p.kind.as_str(), "git" | "dir"))
                .collect();
            let question = format!(
                "Silent GoalTick planning turn for goal `{goal_id}` (triggers: [{triggers}]). \
                 Inspect goal `{goal_id}` and its steps with `steve_todo_list`, update/add steps (`steve_todo_add` / `steve_todo_update`), \
                 or delegate concrete work with `steve_item_create`. \
                 Do NOT create new goals directly — if a new goal is discovered, calling `steve_todo_add(kind=\"goal\")` will propose it for owner approval."
            );
            let req = ResearchRequest {
                run: run.clone(),
                ws: ws.clone(),
                mid: task.origin_message_id.clone(),
                user: task.user_id.clone(),
                question,
                history: vec![],
                main: db.main_bot()?,
                context: format!("goal_tick: {goal_id} triggers: {triggers}"),
                project: None,
                readable,
                files: vec![],
                earlier_files: vec![],
                resume: None,
                stop: stop.flag(),
                mcp: Some(crate::McpEndpoint {
                    url: format!("http://127.0.0.1:{}/mcp", self.config().port),
                    token,
                }),
                models: self.models().for_purpose(ws, "research"),
                ui: false,
                full: true,
                brief: String::new(),
                turn_cause: steve_types::TurnCause::GoalTick,
            };
            let out = researcher.research(req, &SilentSink).await;
            let _ = db
                .store()
                .write(|w| thread::set_task_token(w, &run, lease, task.generation, None));
            turns = out.turns;
            answer_model = out.model;
            harness_used = out
                .session
                .as_ref()
                .map(|_| self.models().for_purpose(ws, "research").harness);
            session_used = out.session;
        }

        metrics::histogram!("steve_goal_plan_turn_seconds")
            .record(started_instant.elapsed().as_secs_f64());

        let meta = json!({
            "turn_cause": steve_types::TurnCause::GoalTick.as_str(),
            "goal_id": goal_id,
            "triggers": triggers,
            "turns": turns,
            "answer_model": answer_model,
            "harness": harness_used,
            "harness_session": session_used,
        });
        let route = RouteInfo {
            kind: "goal_tick".into(),
            model_kind: "research".into(),
            guard: Some("goal_tick".into()),
            ..Default::default()
        };
        self.commit_simple(
            task,
            lease,
            false,
            "answered",
            None,
            None,
            meta,
            &route,
            None,
            None,
            steve_store::ReceiptDispatch::NoDispatch,
            None,
            None,
        )?;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    async fn research_now(
        &self,
        task: &ThreadTask,
        lease: &str,
        stop: &Stop,
        text: &str,
        files: &[FileRef],
        info: RouteInfo,
        r: Arc<dyn Researcher>,
        t0: i64,
    ) -> Result<()> {
        let db = self.store();
        let ws = &task.workspace_id;
        let space = &task.space;
        let mid = &task.origin_message_id;
        let run = task.id.clone();
        let started = now();
        let token = crate::util::token();
        let token_ok = db.store().write(|w| {
            thread::set_task_token(
                w,
                &run,
                lease,
                task.generation,
                Some(&crate::util::sha(&token)),
            )
        })?;
        if !token_ok {
            return Ok(());
        }
        lock(&self.0.thread.running_phase).insert((ws.clone(), space.clone()), "research");
        self.phase_in(
            ws,
            (space != super::MAIN).then_some(space),
            Some(mid),
            "research",
        );

        let space_only = space != super::MAIN
            && self
                .conv_host()
                .is_some_and(|h| h.space_only_research(ws, space, mid));
        let own = !space_only && own_reader(db, space, mid)?;
        let projects: Vec<Project> = if own {
            db.projects(ws)?
                .into_iter()
                .filter(|p| !p.archived && matches!(p.kind.as_str(), "git" | "dir"))
                .collect()
        } else {
            vec![]
        };
        let repo = self.config().steve_repo.clone();
        let project = info
            .project
            .as_deref()
            .or(task.project_id.as_deref())
            .and_then(|id| projects.iter().find(|p| p.id == id))
            .or_else(|| {
                projects.iter().find(|p| {
                    crate::config::is_steve_project(&p.path, &repo) && p.device_id == "hub"
                })
            })
            .cloned();
        let skip_workspace_context = space_only
            || (space != super::MAIN
                && self
                    .conv_host()
                    .is_some_and(|h| h.skip_workspace_context(ws, space, mid)));
        let cx = if skip_workspace_context {
            None
        } else {
            self.chat_context(ws, task.user_id.as_deref().filter(|_| own), text)
        };
        let guest_frame = match (space != super::MAIN, self.conv_host()) {
            (true, Some(h)) => h.research_context(ws, space, mid),
            _ => String::new(),
        };
        let context = cx.as_ref().map(|(_, c)| c.text.clone()).unwrap_or_default();
        let context = if guest_frame.is_empty() {
            context
        } else {
            format!("{guest_frame}\n\n{context}")
        };
        let history = self.history_before(ws, mid)?;
        let named = if own {
            mentioned_items(db, ws, text, &history)?
        } else {
            String::new()
        };
        let context = if named.is_empty() {
            context
        } else {
            format!("{context}\n\n{named}")
        };
        let models = self.models().for_purpose(ws, "research");
        // Channel spaces (`chan:*`) track outbound disclosure per turn on `meta.chan_tool_uses`
        // and may change audience membership or Tier C policy between turns; never resume or
        // persist a harness session across channel turns.
        let allow_resume = space == super::MAIN;
        let resume = if allow_resume {
            self.resume_for(ws, space, mid)?
                .filter(|res| res.harness.eq(&models.harness))
        } else {
            None
        };
        let earlier = self.earlier_files(ws, space, mid, files, resume.as_ref())?;
        let full = own && asked_by_owner(db, task.user_id.as_deref());
        let req = ResearchRequest {
            run: run.clone(),
            ws: ws.clone(),
            mid: mid.clone(),
            user: task.user_id.clone(),
            question: text.to_string(),
            history,
            main: db.main_bot()?,
            context,
            project,
            readable: projects,
            files: files.to_vec(),
            earlier_files: earlier,
            resume,
            stop: stop.flag(),
            mcp: Some(crate::McpEndpoint {
                url: format!("http://127.0.0.1:{}/mcp", self.config().port),
                token,
            }),
            models: models.clone(),
            ui: space == super::MAIN,
            full,
            brief: if full && space == super::MAIN && self.meeting(ws)? {
                super::onboard::BRIEF.trim().to_string()
            } else {
                String::new()
            },
            turn_cause: if task.turn_cause == steve_types::TurnCause::GoalTick.as_str() {
                steve_types::TurnCause::GoalTick
            } else {
                steve_types::TurnCause::UserMessage
            },
        };
        let harness = models.harness.clone();
        let steps = Mutex::new(Steps {
            route: info.step_json.clone(),
            ..Default::default()
        });
        if space == super::MAIN {
            self.update_live_main(ws, &task.id, |s| {
                s.run = run.clone();
                s.mid = Some(mid.clone().into());
                s.stage = Some(steve_types::ThreadResearchStage::Preparing);
                s.last_activity_at = steve_types::Millis(started);
            });
        }
        let sink = Sink {
            drafts: Drafts::new(
                self,
                ws,
                mid,
                stop,
                false,
                (space == super::MAIN).then_some(task.id.as_str()),
                (space != super::MAIN).then_some(space),
            ),
            run: &run,
            steps: &steps,
            turn_t0: t0,
            t0: started,
            first_text: Mutex::new(None),
            thoughts: Mutex::default(),
        };
        let mut out = r.research(req, &sink).await;
        lock(&sink.drafts.state).closed = true;
        // Clear MCP token immediately after research finishes.
        let _ = db
            .store()
            .write(|w| thread::set_task_token(w, &run, lease, task.generation, None));

        if stop.is_stopped() && out.end == RunEnd::Done {
            out.end = RunEnd::Stopped;
        }
        let tools = lock(&steps).tools.len() as i64;
        let mut reply_text = out.text.trim().to_string();
        if out.end == RunEnd::Failed {
            if reply_text.is_empty() {
                reply_text = format!(
                    "（没查完：{}）",
                    js_head(out.error.as_deref().unwrap_or("研究失败"), 80)
                );
            } else {
                reply_text = format!("{reply_text}\n\n（研究中断，结果不完整）");
            }
        }
        if let Some(n) = out.end.note().filter(|n| !reply_text.ends_with(n)) {
            reply_text = if reply_text.is_empty() {
                n.to_string()
            } else {
                format!("{reply_text}\n\n{n}")
            };
        }
        // Stopped runs NEVER attach late offers.
        let mut offers = if stop.is_stopped() || out.end == RunEnd::Stopped {
            vec![]
        } else if !out.offers.is_empty() {
            out.offers.clone()
        } else {
            info.offers.clone()
        };
        if out.end == RunEnd::Budget && offers.is_empty() {
            let topic = super::title::fallback_title(text);
            offers.push(Offer {
                title: format!("继续深入：{topic}"),
                goal: text.into(),
                title_fallback: true,
                ..Offer::default()
            });
        }
        let first = (*lock(&sink.first_text)).or(out.first_text_ms);
        drop(sink);
        if space != super::MAIN
            && let Some(host) = self.conv_host()
        {
            push_guest_steps(
                &mut lock(&steps),
                &host.command_tool_steps(ws, space, mid, &run),
            );
        }
        {
            let mut s = lock(&steps);
            let mut research = json!({
                "run": run, "model": out.model, "ms": now() - started,
                "turns": out.turns, "tools": tools,
            });
            if out.end != RunEnd::Done {
                research["stopped"] = json!(match out.end {
                    RunEnd::Stopped => "user",
                    RunEnd::Budget => "budget",
                    RunEnd::Violated => "violation",
                    _ => "failed",
                });
            }
            s.research = Some(research);
        }

        let raw = reply_text.clone();
        let mut host_reply = None;
        if space != super::MAIN {
            if out.end == RunEnd::Done && !reply_text.is_empty() && !stop.is_stopped() {
                let compose_t0 = now();
                let prepared = match self.conv_host() {
                    Some(host) => tokio::select! {
                        res = host.research_answer(ws, space, mid, &raw) => res,
                        _ = stop.stopped() => Err("已停止，研究结果未进入发送流程".into()),
                    },
                    None => Err("对话渠道不可用，未核验研究结果的发送资格".into()),
                };
                let compose_ms = (now() - compose_t0).max(0);
                match prepared {
                    Ok(ans) if !ans.text.trim().is_empty() && !stop.is_stopped() => {
                        reply_text = ans.text;
                        host_reply = Some(json!({"status": "prepared"}));
                        let mut st = lock(&steps);
                        push_guest_steps(&mut st, &ans.steps);
                        let clean_thought = ans
                            .thought
                            .as_deref()
                            .map(|t| {
                                super::progress::bound_chars(t, super::progress::MAX_THOUGHT_CHARS)
                            })
                            .filter(|t| !t.is_empty());
                        if clean_thought.is_some()
                            || ans.model.as_deref().is_some_and(|m| !m.trim().is_empty())
                        {
                            st.answer = Some(json!({
                                "thought": clean_thought.as_deref().unwrap_or(""),
                                "model": ans.model.as_deref().filter(|m| !m.trim().is_empty()).unwrap_or("channel"),
                                "ms": compose_ms,
                                "failed": false,
                            }));
                        }
                    }
                    Ok(ans) => {
                        if !stop.is_stopped() && !ans.steps.is_empty() {
                            push_guest_steps(&mut lock(&steps), &ans.steps);
                        }
                        host_reply = Some(
                            json!({"status": "ineligible", "reason": "未获得可发送的正式回复"}),
                        );
                    }
                    Err(e) => {
                        host_reply = Some(json!({"status": "ineligible", "reason": e}));
                    }
                }
            } else {
                let why = match out.end {
                    RunEnd::Done => "研究未生成可用结果，未进入发送流程",
                    RunEnd::Stopped => "研究已停止，部分结果仅保留在 Steve 对话中",
                    RunEnd::Budget => "研究预算已用完，部分结果仅保留在 Steve 对话中",
                    RunEnd::Violated => "研究在工具检查时停止，部分结果仅保留在 Steve 对话中",
                    RunEnd::Failed => "研究失败，部分结果仅保留在 Steve 对话中",
                };
                host_reply = Some(json!({"status": "ineligible", "reason": why}));
            }
        }
        if stop.is_stopped() && out.end == RunEnd::Done {
            out.end = RunEnd::Stopped;
            offers.clear();
            reply_text = format!("{raw}\n\n（已停下）");
            if space != super::MAIN {
                host_reply = Some(
                    json!({"status": "ineligible", "reason": "已停止，研究结果未进入发送流程"}),
                );
            }
            if let Some(research) = lock(&steps).research.as_mut() {
                research["stopped"] = json!("user");
            }
        }

        let steps_json = lock(&steps).json(now() - t0);
        let mut meta = self.inline_meta(task, text, files, &info, &offers, steps_json)?;
        if out.end == RunEnd::Stopped {
            meta["stopped"] = json!(true);
        }
        if out.end == RunEnd::Failed {
            meta["error"] = json!(true);
        }
        if let Some(h) = host_reply {
            meta["host_reply"] = h;
            meta["research_result"] = json!(raw);
        }

        let keep_session = allow_resume.then_some(out.session.as_deref()).flatten();
        let committed = self.commit_inline_reply(
            task,
            lease,
            out.end == RunEnd::Stopped,
            out.end.outcome(),
            &reply_text,
            meta.clone(),
            &info,
            out.model.as_deref(),
            keep_session.map(|_| harness.as_str()),
            keep_session,
            tools,
            out.turns,
            first,
            out.error.as_deref(),
        )?;
        if let CommitOutcome::Committed {
            reply_message_id: Some(ref id),
            ..
        } = committed
        {
            lock(&steps).record_persisted_metrics(space);
            self.after_inline_commit(ws, task, id, &meta)?;
            if let Some((provider, c)) = &cx
                && out.end == RunEnd::Done
                && let Err(e) = self.chat_done(ws, *provider, c, id, &reply_text)
            {
                tracing::error!("chat context of {id}: {e}");
            }
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn commit_inline_reply(
        &self,
        task: &ThreadTask,
        lease: &str,
        allow_cancelled_stop: bool,
        outcome: &str,
        reply_text: &str,
        reply_meta: Value,
        info: &RouteInfo,
        answer_model: Option<&str>,
        harness: Option<&str>,
        harness_session: Option<&str>,
        tools: i64,
        turns: i64,
        first_text_ms: Option<i64>,
        error_detail: Option<&str>,
    ) -> Result<CommitOutcome> {
        Ok(self.store().store().write(|w| {
            thread::commit_reply(
                w,
                &CommitReplyInput {
                    task_id: &task.id,
                    lease_token: lease,
                    expected_generation: task.generation,
                    allow_cancelled_stop,
                    outcome,
                    reply_text: Some(reply_text),
                    existing_reply_id: None,
                    reply_item_id: None,
                    reply_meta: &reply_meta,
                    error_code: (outcome == "failed").then_some("inline_failed"),
                    route_kind: &info.kind,
                    model_kind: &info.model_kind,
                    route_guard: info.guard.as_deref(),
                    route_model: info.model.as_deref(),
                    route_confidence: info.confidence,
                    route_signals: &info.signals,
                    route_ms: info.ms,
                    route_outcome: None,
                    item_id: None,
                    dispatch: steve_store::ReceiptDispatch::NoDispatch,
                    delivery_ref_id: None,
                    model_call_id: None,
                    user_id: task.user_id.as_deref(),
                    project_id: info.project.as_deref().or(task.project_id.as_deref()),
                    answer_model,
                    harness,
                    harness_session,
                    tools,
                    turns,
                    first_text_ms,
                    error_detail,
                    record_attention_commit: task.space == super::MAIN && task.user_id.is_some(),
                },
            )
        })?)
    }
}

fn mentioned_items(
    db: &crate::repo::Db,
    ws: &str,
    question: &str,
    history: &[Said],
) -> Result<String> {
    let Some(w) = db.workspace(ws)? else {
        return Ok(String::new());
    };
    let prefix = w.item_prefix.to_uppercase();
    let texts =
        std::iter::once(question).chain(history.iter().rev().take(6).map(|h| h.text.as_str()));
    let mut ids: Vec<String> = vec![];
    for t in texts {
        for id in item_refs(t, &prefix) {
            if !ids.contains(&id) && ids.len() < 3 {
                ids.push(id);
            }
        }
    }
    let mut out = String::new();
    for id in ids {
        let Some(i) = db.item(&id)?.filter(|i| i.workspace_id == ws) else {
            continue;
        };
        let goal = db.goal(&i.id).unwrap_or_default();
        out.push_str(&format!(
            "{} {}\n状态：{}\n目标：{}\n",
            i.id,
            i.title,
            i.outcome.as_deref().unwrap_or_else(|| i.phase.as_str()),
            js_head(&goal, 300)
        ));
        if !i.plan.is_empty() {
            let done = i.plan.iter().filter(|p| p.done).count();
            out.push_str(&format!("计划：完成 {done}/{}\n", i.plan.len()));
        }
        let tl = db.timeline(&i.id)?;
        for t in tl.iter().rev().take(5).rev() {
            out.push_str(&format!("  {} {}\n", t.actor, js_head(&t.text, 160)));
        }
    }
    Ok(if out.is_empty() {
        out
    } else {
        format!("对话提到的事项（已读取）：\n{out}")
    })
}

pub(crate) fn asked_by_owner(db: &crate::repo::Db, user: Option<&str>) -> bool {
    let users = db.store().users();
    match user {
        Some(id) => matches!(
            users.get(id),
            Ok(Some(u)) if steve_store::is_hub_admin_role(Some(u.role.as_str()))
        ),
        None => matches!(users.count(), Ok(n) if n <= 1),
    }
}

pub(crate) fn own_reader(db: &crate::repo::Db, space: &str, origin: &str) -> Result<bool> {
    if space == super::MAIN {
        return Ok(true);
    }
    Ok(db
        .message(origin)?
        .is_some_and(|m| m.meta["chan"]["owner_only"] == json!(true)))
}

fn item_refs(t: &str, prefix: &str) -> Vec<String> {
    let up = t.to_uppercase();
    let pat = format!("{prefix}-");
    let mut out = vec![];
    let mut from = 0;
    while let Some(at) = up[from..].find(&pat) {
        let start = from + at;
        let before = up[..start].chars().next_back();
        let digits: String = up[start + pat.len()..]
            .chars()
            .take_while(|c| c.is_ascii_digit())
            .collect();
        if !digits.is_empty() && !before.is_some_and(|c| c.is_ascii_alphanumeric()) {
            out.push(format!("{prefix}-{digits}"));
        }
        from = start + pat.len();
    }
    out
}

#[cfg(test)]
mod mention_tests {
    #[test]
    fn item_refs_are_found_in_any_case_and_not_inside_words() {
        assert_eq!(
            super::item_refs("查一下 st-23 和 ST-7，还有 XST-9", "ST"),
            ["ST-23", "ST-7"]
        );
        assert!(super::item_refs("ST- 和 ST-x", "ST").is_empty());
    }
}

#[cfg(test)]
mod draft_tests {
    use super::*;
    use crate::repo::WS;
    use crate::testkit::Kit;

    async fn drained(state: &Arc<Mutex<DraftState>>) {
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while lock(state).pending {
                tokio::time::sleep(std::time::Duration::from_millis(1)).await;
            }
        })
        .await
        .expect("trailing draft task completed");
    }

    #[tokio::test]
    async fn draft_bursts_publish_the_complete_tail_during_a_pause() {
        let k = Kit::new();
        let stop = super::super::Stop::default();
        let drafts = Drafts::new(&k.core, WS, "question", &stop, false, None, None);
        for (head, tail) in [
            ("再交给", " Steve 开发排查。\n"),
            ("中文", "标点。！"),
            ("```rs\nlet n = 1;", "\n```"),
        ] {
            drafts.send("", head);
            lock(&drafts.state).sent = now() + 100;
            drafts.send("", &format!("{head}{}", tail.chars().next().unwrap()));
            drafts.send("", &format!("{head}{tail}"));
            assert!(lock(&drafts.state).pending);
            drained(&drafts.state).await;
            assert_eq!(
                k.events.lock().unwrap().last(),
                Some(&steve_types::BusEvent::Live(steve_types::LiveEvent::Work(
                    steve_types::WorkLiveEvent::SteveDraft {
                        ws: WS.to_owned().into(),
                        space: None,
                        mid: "question".to_owned().into(),
                        thought: String::new(),
                        text: format!("{head}{tail}")
                    }
                )))
            );
            let n = k.events.lock().unwrap().len();
            drafts.send("", &format!("{head}{tail}"));
            assert_eq!(
                k.events.lock().unwrap().len(),
                n,
                "unchanged snapshots are not repeated"
            );
        }
    }

    #[tokio::test]
    async fn pending_drafts_do_not_reappear_after_stop_or_completion() {
        for stopped in [true, false] {
            let k = Kit::new();
            let stop = super::super::Stop::default();
            let drafts = Drafts::new(&k.core, WS, "question", &stop, false, None, None);
            lock(&drafts.state).sent = now() + 100;
            drafts.send("", "尾字。");
            let state = drafts.state.clone();
            if stopped {
                stop.stop();
            } else {
                drop(drafts);
            }
            drained(&state).await;
            assert!(!k.events.lock().unwrap().iter().any(|e| matches!(
                e,
                steve_types::BusEvent::Live(steve_types::LiveEvent::Work(
                    steve_types::WorkLiveEvent::SteveDraft { .. }
                ))
            )));
            assert_eq!(lock(&state).text, "尾字。");
        }
        let k = Kit::new();
        let stop = super::super::Stop::default();
        let drafts = Drafts::new(&k.core, WS, "im", &stop, true, None, Some("chan:spc_quiet"));
        drafts.send("", "private reply");
        assert!(!lock(&drafts.state).pending);
        assert!(!k.events.lock().unwrap().iter().any(|e| matches!(
            e,
            steve_types::BusEvent::Live(steve_types::LiveEvent::Work(
                steve_types::WorkLiveEvent::SteveDraft { .. }
            ))
        )));
    }

    #[test]
    fn sink_keeps_turn_t0_bounds_updates_snapshot_and_isolates_guest() {
        use steve_types::{
            BusEvent, LiveEvent, ThreadPlanEntry, ThreadPlanStatus, ThreadProgressKind,
            ThreadResearchStage, ThreadSubtask, ThreadSubtaskOrigin, ThreadSubtaskStatus,
            WorkLiveEvent,
        };

        let k = Kit::new();
        let stop = super::super::Stop::default();
        let steps = Mutex::new(Steps::default());
        let turn_t0 = 1_000_000i64;
        k.core.begin_live_main(WS, "run-1", Some("m-1"), turn_t0);
        let sink = Sink {
            drafts: Drafts::new(&k.core, WS, "m-1", &stop, false, Some("run-1"), None),
            run: "run-1",
            steps: &steps,
            turn_t0,
            t0: turn_t0 + 250,
            first_text: Mutex::new(None),
            thoughts: Mutex::default(),
        };

        sink.stage(ThreadResearchStage::Submitted);
        sink.thought(
            "th-1",
            "https://example.com/item/42?id=99&token=url_tok_123 TOKEN_LIMIT=4000 分析流程",
            false,
        );
        sink.plan(&[ThreadPlanEntry {
            content: "检查接口 Authorization: Bearer abc.xyz".into(),
            status: ThreadPlanStatus::InProgress,
        }]);
        sink.tool_running(&ToolRunningSeen {
            call: Some(1),
            name: "read_file",
            kind: "read",
            brief: "src/main.rs",
            description: "读取主入口 Authorization: Bearer tok999",
            step_started_at: turn_t0 + 300,
        });
        assert_eq!(
            k.core.thread_live(WS).and_then(|s| s.stage),
            Some(ThreadResearchStage::Reading)
        );
        sink.tool(&ToolSeen {
            call: Some(1),
            name: "read_file".into(),
            kind: "read".into(),
            brief: "src/main.rs".into(),
            ok: true,
            error: None,
            ms: 42,
            description: "读取主入口".into(),
            step_started_at: Some(turn_t0 + 300),
            excerpt: Some("api_key=keep_literal_value\nTOKEN_LIMIT=4000\nfn main() {}".into()),
        });
        // Unfinished thought keeps stage on Thinking until the thought completes.
        assert_eq!(
            k.core.thread_live(WS).and_then(|s| s.stage),
            Some(ThreadResearchStage::Thinking)
        );
        sink.thought(
            "th-1",
            "https://example.com/item/42?id=99&token=url_tok_123 TOKEN_LIMIT=4000 分析流程完成",
            true,
        );
        assert_eq!(
            k.core.thread_live(WS).and_then(|s| s.stage),
            Some(ThreadResearchStage::Responding)
        );
        sink.subtask(&ThreadSubtask {
            id: "sub-1".into(),
            origin: ThreadSubtaskOrigin::Subagent,
            status: ThreadSubtaskStatus::Running,
            title: "扫描 ghp_0123456789abcdef".into(),
            actor: Some("Explore".into()),
            progress: Some("阅读代码".into()),
            summary: None,
            error: None,
            started_at: Some(steve_types::Millis(turn_t0 + 350)),
            duration_ms: None,
        });

        let snap = k.core.thread_live(WS).expect("main live snapshot");
        assert_eq!(snap.started_at, steve_types::Millis(turn_t0));
        assert_eq!(snap.plan.len(), 1);
        assert!(
            snap.plan[0]
                .content
                .contains("Authorization: Bearer abc.xyz")
        );
        assert_eq!(snap.thoughts.len(), 1);
        assert!(snap.thoughts[0].done);
        assert!(
            snap.thoughts[0]
                .text
                .contains("https://example.com/item/42?id=99&token=url_tok_123 TOKEN_LIMIT=4000")
        );
        assert_eq!(snap.tools.len(), 1);
        assert!(!snap.tools[0].running);
        assert_eq!(snap.tools[0].ms, Some(42));
        assert!(
            snap.tools[0]
                .excerpt
                .as_deref()
                .unwrap()
                .contains("api_key=keep_literal_value")
        );
        assert_eq!(snap.subtasks.len(), 1);
        assert!(snap.subtasks[0].title.contains("ghp_0123456789abcdef"));

        // Persisted steps keep verbatim bounded plan, thoughts and subtasks with zero auto-masking.
        let persisted = lock(&steps).json(500);
        assert_eq!(persisted["plan"].as_array().map(Vec::len), Some(1));
        assert_eq!(persisted["thoughts"].as_array().map(Vec::len), Some(1));
        assert_eq!(persisted["subtasks"].as_array().map(Vec::len), Some(1));
        let persisted_str = persisted.to_string();
        assert!(persisted_str.contains("url_tok_123"), "{persisted_str}");
        assert!(
            persisted_str.contains("TOKEN_LIMIT=4000"),
            "{persisted_str}"
        );
        assert!(persisted_str.contains("Bearer abc.xyz"), "{persisted_str}");
        assert!(
            persisted_str.contains("ghp_0123456789abcdef"),
            "{persisted_str}"
        );
        assert!(!persisted_str.contains("[REDACTED]"), "{persisted_str}");

        let events = k.events.lock().unwrap();
        assert!(events.iter().any(|e| matches!(
            e,
            BusEvent::Live(LiveEvent::Work(WorkLiveEvent::SteveTool {
                started_at: Some(steve_types::Millis(t)),
                step_started_at: Some(steve_types::Millis(st)),
                ms: Some(42),
                excerpt: Some(ex),
                ..
            })) if *t == turn_t0 && *st == turn_t0 + 300 && ex.contains("api_key=keep_literal_value")
        )));
        assert!(events.iter().any(|e| matches!(
            e,
            BusEvent::Live(LiveEvent::Work(WorkLiveEvent::SteveProgress {
                started_at: Some(steve_types::Millis(t)),
                body: ThreadProgressKind::Thought { text, .. },
                ..
            })) if *t == turn_t0 && text.contains("url_tok_123") && text.contains("TOKEN_LIMIT=4000")
        )));

        // Guest channel space (`space = Some("chan:spc_1")`, `task_id = None`) publishes
        // space-scoped live events without touching the main live snapshot.
        let k_guest = Kit::new();
        k_guest.events.lock().unwrap().clear();
        let guest_steps = Mutex::new(Steps::default());
        let guest_sink = Sink {
            drafts: Drafts::new(
                &k_guest.core,
                WS,
                "im-1",
                &stop,
                false,
                None,
                Some("chan:spc_1"),
            ),
            run: "run-guest",
            steps: &guest_steps,
            turn_t0,
            t0: turn_t0,
            first_text: Mutex::new(None),
            thoughts: Mutex::default(),
        };
        guest_sink.stage(ThreadResearchStage::Thinking);
        guest_sink.thought("th-g", "guest thought TOKEN_LIMIT=4000", false);
        // Empty done-marker must close the thought without erasing previously buffered text.
        guest_sink.thought("th-g", "", true);
        guest_sink.plan(&[ThreadPlanEntry {
            content: "guest plan step".into(),
            status: ThreadPlanStatus::Pending,
        }]);
        guest_sink.tool_running(&ToolRunningSeen {
            call: Some(1),
            name: "read_file",
            kind: "read",
            brief: "notes.txt",
            description: "read",
            step_started_at: turn_t0,
        });
        guest_sink.tool(&ToolSeen {
            call: Some(1),
            name: "read_file".into(),
            kind: "read".into(),
            brief: "notes.txt".into(),
            ok: true,
            error: None,
            ms: 10,
            description: "read".into(),
            step_started_at: Some(turn_t0),
            excerpt: Some("guest excerpt".into()),
        });
        guest_sink.subtask(&ThreadSubtask {
            id: "sub-g".into(),
            origin: ThreadSubtaskOrigin::Subagent,
            status: ThreadSubtaskStatus::Done,
            title: "guest subtask summary".into(),
            actor: None,
            progress: None,
            summary: None,
            error: None,
            started_at: None,
            duration_ms: Some(5),
        });
        let guest_events = k_guest.events.lock().unwrap();
        assert!(!guest_events.is_empty());
        assert!(guest_events.iter().all(|e| match e {
            BusEvent::Live(LiveEvent::Work(w)) => w.space() == Some("chan:spc_1"),
            _ => true,
        }));
        assert!(k_guest.core.thread_live(WS).is_none());
        let guest_persisted = lock(&guest_steps).json(500);
        assert_eq!(
            guest_persisted["thoughts"].as_array().map(Vec::len),
            Some(1)
        );
        assert!(
            guest_persisted["thoughts"][0]["text"]
                .as_str()
                .is_some_and(|t| t.contains("guest thought TOKEN_LIMIT=4000")),
            "{guest_persisted}"
        );
        assert_eq!(guest_persisted["thoughts"][0]["done"], true);
        assert_eq!(guest_persisted["plan"].as_array().map(Vec::len), Some(1));
        assert_eq!(guest_persisted["tools"].as_array().map(Vec::len), Some(1));
        assert_eq!(
            guest_persisted["subtasks"].as_array().map(Vec::len),
            Some(1)
        );
        let guest_persisted_str = guest_persisted.to_string();
        assert!(
            guest_persisted_str.contains("guest plan step"),
            "{guest_persisted_str}"
        );
        assert!(
            guest_persisted_str.contains("guest subtask summary"),
            "{guest_persisted_str}"
        );
        assert!(
            !guest_persisted_str.contains("[REDACTED]"),
            "{guest_persisted_str}"
        );
    }

    #[test]
    fn thought_empty_done_marker_preserves_sse_text_and_ignores_unknown_id() {
        use steve_store::BusEvent;
        use steve_types::{LiveEvent, ThreadProgressKind, WorkLiveEvent};

        let k = Kit::new();
        let stop = super::super::Stop::default();
        let steps = Mutex::new(Steps::default());
        let turn_t0 = now();
        k.core
            .begin_live_main(WS, "t-empty-done", Some("m-empty-done"), turn_t0);
        let sink = Sink {
            drafts: Drafts::new(
                &k.core,
                WS,
                "m-empty-done",
                &stop,
                false,
                Some("t-empty-done"),
                None,
            ),
            run: "t-empty-done",
            steps: &steps,
            turn_t0,
            t0: turn_t0,
            first_text: Mutex::new(None),
            thoughts: Mutex::default(),
        };

        // 1. Stream a thought, clear events, then emit an empty completion marker (`done = true`).
        sink.thought("th-keep", "先核对最新日志再确认范围", false);
        k.events.lock().unwrap().clear();
        sink.thought("th-keep", "", true);

        let events = k.events.lock().unwrap().clone();
        assert_eq!(
            events.len(),
            1,
            "must emit one completion event: {events:?}"
        );
        assert!(
            matches!(
                &events[0],
                BusEvent::Live(LiveEvent::Work(WorkLiveEvent::SteveProgress {
                    body: ThreadProgressKind::Thought { id, text, done: true },
                    ..
                })) if id == "th-keep" && text == "先核对最新日志再确认范围"
            ),
            "SSE completion event must carry preserved text, never empty string: {events:?}"
        );
        let snap = k.core.thread_live(WS).expect("live snapshot");
        assert_eq!(snap.thoughts.len(), 1);
        assert_eq!(snap.thoughts[0].text, "先核对最新日志再确认范围");
        assert!(snap.thoughts[0].done);
        let persisted = lock(&steps).json(100);
        assert_eq!(persisted["thoughts"][0]["text"], "先核对最新日志再确认范围");
        assert_eq!(persisted["thoughts"][0]["done"], true);

        // 2. Empty completion marker for an unknown id must NOT broadcast a blank ghost thought
        //    or pollute live_main / persisted steps.
        k.events.lock().unwrap().clear();
        sink.thought("th-unknown", "", true);
        assert!(
            k.events.lock().unwrap().is_empty(),
            "unknown empty done marker must not publish SSE events"
        );
        let snap2 = k.core.thread_live(WS).expect("live snapshot");
        assert_eq!(snap2.thoughts.len(), 1);
        assert_eq!(lock(&steps).thoughts.len(), 1);
    }
}
