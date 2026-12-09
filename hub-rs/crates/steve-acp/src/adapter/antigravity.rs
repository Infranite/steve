//! Antigravity (`agy acp`) runtime adapter.
//!
//! Verified empirically against `agy` 1.5.16 (`agy acp`):
//! - Does not advertise ACP RFD subagents; emits PascalCase root tool calls:
//!   - `invoke_subagent` (`TypeName`, `Role`, `Prompt`, `Model`, `Workspace`)
//!   - `manage_subagents` (`Action`, `ConversationIds`)
//!   - `run_command` (`CommandLine`, `WaitMsBeforeAsync`, `IsDaemon`, `toolSummary`)
//!   - `manage_task` (`Action: status|kill|send_input|list`, `TaskId`)
//!   - `schedule` (`DurationSeconds` / `CronExpression`, `Prompt`, `IsDaemon`)
//!   - `run_workflow` (`Description`, `ScriptPath`)
//!   - `swarm` (`action`, `name`, `brief`, `model`)
//! - Usage: `PromptResponse.usage` (`Main`) + `usage_update` (`used`/`size`). Per-subagent token
//!   attribution is not reported over ACP (remains `None`).

use serde_json::Value;
use steve_node_api::{
    AdapterCapabilities, BackgroundTaskCapability, EventBody, ResumeCapability, SubagentCapability,
    SubtaskOrigin, SubtaskStatus, ToolPhase, ToolView, UsageAttribution,
};

use crate::adapter::{
    AdapterContext, AdapterOutcome, HarnessAdapter, SUBTASK_TEXT_MAX, SUBTASK_TITLE_MAX,
    handle_rfd_child_update, handle_rfd_session_message, handle_rfd_subagent_update,
    tool_text_output,
};
use crate::normalize::{Fact, ToolFact, bound, call_id};

/// Threshold below which an in-flight `run_command` with `WaitMsBeforeAsync` is intended to
/// background immediately (e.g. `WaitMsBeforeAsync: 500` in agy's tool contract).
const ASYNC_WAIT_HINT_MS: u64 = 1_000;

pub struct AntigravityAdapter;

impl HarnessAdapter for AntigravityAdapter {
    fn id(&self) -> &'static str {
        "antigravity"
    }

    fn capabilities(&self) -> AdapterCapabilities {
        AdapterCapabilities {
            subagents: SubagentCapability::ToolFallback,
            subagent_cancel: false,
            background_tasks: BackgroundTaskCapability::ToolFallback,
            background_task_cancel: false,
            child_tool_nesting: false,
            usage_attribution: UsageAttribution::TurnLevel,
            resume: ResumeCapability::SessionLoad,
            upgrade: steve_node_api::UpgradeCapability::ExternalManaged,
            effort_mode: steve_node_api::EffortMode::AcpOption,
            verified: true,
        }
    }

    fn normalize_update(
        &self,
        ctx: &mut AdapterContext<'_>,
        session_id: Option<&str>,
        update: &Value,
    ) -> AdapterOutcome {
        // Forward-compatible with ACP RFD if a future agy release adds native subagent sessions.
        if ctx.is_child_session(session_id) {
            return handle_rfd_child_update(ctx, session_id.unwrap_or_default(), update);
        }
        let kind = update
            .get("sessionUpdate")
            .and_then(Value::as_str)
            .unwrap_or("");
        match kind {
            "subagent_update" => match handle_rfd_subagent_update(ctx, session_id, update) {
                Some(facts) => AdapterOutcome::Handled(facts),
                None => AdapterOutcome::Handled(vec![Fact::Nothing]),
            },
            "session_message" => match handle_rfd_session_message(ctx, update) {
                Some(facts) => AdapterOutcome::Handled(facts),
                None => AdapterOutcome::Handled(vec![Fact::Nothing]),
            },
            _ => AdapterOutcome::PassThrough,
        }
    }

    fn observe_tool(
        &self,
        ctx: &mut AdapterContext<'_>,
        session_id: Option<&str>,
        raw_id: &str,
        fact: &ToolFact,
        view: &mut ToolView,
    ) -> Vec<Fact> {
        view.parent = ctx
            .state
            .resolve_parent(ctx.root_session_id, session_id, None);
        if view.parent.is_some() {
            return vec![];
        }

        let input = fact.input();
        match fact.name.as_str() {
            "invoke_subagent" => self.observe_subagent(ctx, raw_id, fact, input),
            "manage_subagents" => self.observe_manage_subagents(ctx, fact, input),
            "run_command" => self.observe_run_command(ctx, raw_id, fact, input),
            "manage_task" => self.observe_manage_task(ctx, fact, input),
            "schedule" => self.observe_schedule(ctx, raw_id, fact, input),
            "run_workflow" => self.observe_workflow(ctx, raw_id, fact, input),
            "swarm" => self.observe_swarm(ctx, raw_id, fact, input),
            _ => vec![],
        }
    }
}

impl AntigravityAdapter {
    fn observe_subagent(
        &self,
        ctx: &mut AdapterContext<'_>,
        raw_id: &str,
        fact: &ToolFact,
        input: &Value,
    ) -> Vec<Fact> {
        let key = format!("tool:{raw_id}");
        let role = input
            .get("Role")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let type_name = input
            .get("TypeName")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let title = role.or(type_name).unwrap_or("Subagent");
        let output = tool_text_output(fact);
        let conversation_id = extract_conversation_id(fact, output.as_deref());
        let terminal_output_status = explicit_subagent_terminal_status(fact);
        let subtask = ctx.state.upsert(
            &key,
            fact.call.clone(),
            SubtaskOrigin::Subagent,
            title,
            |tracked| {
                let v = &mut tracked.view;
                v.title = bound(title, SUBTASK_TITLE_MAX);
                if let Some(tn) = type_name {
                    v.actor = Some(bound(tn, SUBTASK_TITLE_MAX));
                }
                if let Some(cid) = &conversation_id {
                    v.external_id = Some(cid.clone());
                }
                if let Some(model) = input
                    .get("Model")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty() && *s != "inherit")
                {
                    v.model = Some(model.to_string());
                }
                if let Some(prompt) = input
                    .get("Prompt")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    v.progress = Some(bound(prompt, SUBTASK_TEXT_MAX));
                }
                v.status = match fact.phase {
                    ToolPhase::Pending | ToolPhase::Running => SubtaskStatus::Running,
                    // `invoke_subagent` is asynchronous in agy: tool completion means the subagent
                    // launched and runs in the background unless rawOutput explicitly reports a
                    // terminal status.
                    ToolPhase::Succeeded => match terminal_output_status {
                        Some(SubtaskStatus::Done) => {
                            if let Some(out) = &output {
                                v.summary = Some(bound(out.trim(), SUBTASK_TEXT_MAX));
                            }
                            SubtaskStatus::Done
                        }
                        Some(SubtaskStatus::Failed) => {
                            if let Some(err) = fact.error.as_deref().or(output.as_deref()) {
                                v.error = Some(bound(err.trim(), SUBTASK_TEXT_MAX));
                            }
                            SubtaskStatus::Failed
                        }
                        Some(SubtaskStatus::Cancelled) => SubtaskStatus::Cancelled,
                        _ => SubtaskStatus::Running,
                    },
                    ToolPhase::Failed => {
                        v.error = fact
                            .error
                            .as_deref()
                            .or(output.as_deref())
                            .map(|e| bound(e.trim(), SUBTASK_TEXT_MAX));
                        SubtaskStatus::Failed
                    }
                };
            },
        );
        vec![Fact::Event(EventBody::SubtaskChanged { subtask })]
    }

    fn observe_manage_subagents(
        &self,
        ctx: &mut AdapterContext<'_>,
        fact: &ToolFact,
        input: &Value,
    ) -> Vec<Fact> {
        if fact.phase != ToolPhase::Succeeded {
            return vec![];
        }
        let action = input.get("Action").and_then(Value::as_str).unwrap_or("");
        let mut facts = Vec::new();
        match action {
            "kill" => {
                if let Some(ids) = input.get("ConversationIds").and_then(Value::as_array) {
                    for cid in ids.iter().filter_map(Value::as_str) {
                        if let Some(key) = ctx.state.lookup_key_by_external(cid)
                            && let Some(tracked) = ctx.state.subtasks.get_mut(&key)
                        {
                            tracked.view.status = SubtaskStatus::Cancelled;
                            tracked.view.can_cancel = false;
                            if tracked.view.duration_ms.is_none() {
                                tracked.view.duration_ms =
                                    Some(tracked.started_at.elapsed().as_millis() as u64);
                            }
                            facts.push(Fact::Event(EventBody::SubtaskChanged {
                                subtask: tracked.view.clone(),
                            }));
                        }
                    }
                }
            }
            "kill_all" => {
                let active_keys: Vec<String> = ctx
                    .state
                    .subtasks
                    .iter()
                    .filter(|(_, t)| {
                        t.view.origin == SubtaskOrigin::Subagent
                            && !crate::adapter::is_terminal(t.view.status)
                    })
                    .map(|(k, _)| k.clone())
                    .collect();
                for key in active_keys {
                    if let Some(tracked) = ctx.state.subtasks.get_mut(&key) {
                        tracked.view.status = SubtaskStatus::Cancelled;
                        tracked.view.can_cancel = false;
                        if tracked.view.duration_ms.is_none() {
                            tracked.view.duration_ms =
                                Some(tracked.started_at.elapsed().as_millis() as u64);
                        }
                        facts.push(Fact::Event(EventBody::SubtaskChanged {
                            subtask: tracked.view.clone(),
                        }));
                    }
                }
            }
            "list" => {
                let entries = fact.raw.get("rawOutput").and_then(|o| {
                    o.as_array()
                        .or_else(|| o.get("subagents").and_then(Value::as_array))
                });
                if let Some(entries) = entries {
                    for entry in entries {
                        let Some(cid) = entry
                            .get("conversationId")
                            .or_else(|| entry.get("conversation_id"))
                            .or_else(|| entry.get("id"))
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                        else {
                            continue;
                        };
                        let Some(status_raw) = entry
                            .get("state")
                            .or_else(|| entry.get("status"))
                            .and_then(Value::as_str)
                        else {
                            continue;
                        };
                        let Some(next_status) = parse_subagent_status(status_raw) else {
                            continue;
                        };
                        if let Some(key) = ctx.state.lookup_key_by_external(cid)
                            && let Some(tracked) = ctx.state.subtasks.get_mut(&key)
                            && tracked.view.status != next_status
                        {
                            tracked.view.status = next_status;
                            if crate::adapter::is_terminal(next_status) {
                                tracked.view.can_cancel = false;
                                if tracked.view.duration_ms.is_none() {
                                    tracked.view.duration_ms =
                                        Some(tracked.started_at.elapsed().as_millis() as u64);
                                }
                            }
                            if let Some(summary) = entry
                                .get("summary")
                                .or_else(|| entry.get("message"))
                                .and_then(Value::as_str)
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                            {
                                tracked.view.summary = Some(bound(summary, SUBTASK_TEXT_MAX));
                            }
                            if let Some(err) = entry
                                .get("error")
                                .and_then(Value::as_str)
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                            {
                                tracked.view.error = Some(bound(err, SUBTASK_TEXT_MAX));
                            }
                            facts.push(Fact::Event(EventBody::SubtaskChanged {
                                subtask: tracked.view.clone(),
                            }));
                        }
                    }
                }
            }
            _ => {}
        }
        facts
    }

    fn observe_run_command(
        &self,
        ctx: &mut AdapterContext<'_>,
        raw_id: &str,
        fact: &ToolFact,
        input: &Value,
    ) -> Vec<Fact> {
        let is_daemon = input
            .get("IsDaemon")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let wait_ms = input.get("WaitMsBeforeAsync").and_then(Value::as_u64);
        let output = tool_text_output(fact);
        let header = output.as_deref().map(|o| split_command_output(o).0);
        let exit_code = extract_exit_code(fact, header);
        let is_sync_exit = exit_code.is_some();
        let raw_indicates_bg = header.is_some_and(indicates_background_task);
        let structured_task_id = extract_structured_task_id(fact);
        let task_id = structured_task_id
            .clone()
            .or_else(|| extract_header_task_id(header));
        let key = format!("bg:{raw_id}");
        let already_tracked = ctx.state.subtasks.contains_key(&key);
        if (fact.phase == ToolPhase::Succeeded
            || (fact.phase == ToolPhase::Failed && structured_task_id.is_none()))
            && is_sync_exit
            && !is_daemon
            && !already_tracked
        {
            return vec![];
        }
        let output_indicates_bg = raw_indicates_bg && !(is_sync_exit && !is_daemon);
        let is_async_candidate = is_daemon
            || output_indicates_bg
            || task_id.is_some()
            || already_tracked
            || (wait_ms.is_some_and(|w| w <= ASYNC_WAIT_HINT_MS)
                && matches!(fact.phase, ToolPhase::Pending | ToolPhase::Running));
        if !is_async_candidate {
            return vec![];
        }
        let summary_title = input
            .get("toolSummary")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .or_else(|| input.get("CommandLine").and_then(Value::as_str))
            .unwrap_or("Command");
        let subtask = ctx.state.upsert(
            &key,
            call_id(&key),
            SubtaskOrigin::BackgroundTask,
            summary_title,
            |tracked| {
                let v = &mut tracked.view;
                v.actor = Some(if is_daemon { "daemon" } else { "run_command" }.into());
                v.title = bound(summary_title, SUBTASK_TITLE_MAX);
                if let Some(tid) = &task_id {
                    v.external_id = Some(tid.clone());
                }
                if let Some(cmd) = input
                    .get("CommandLine")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    v.progress = Some(bound(cmd, SUBTASK_TEXT_MAX));
                }
                v.status = match fact.phase {
                    ToolPhase::Pending | ToolPhase::Running => SubtaskStatus::Running,
                    ToolPhase::Succeeded
                        if is_daemon
                            || output_indicates_bg
                            || (task_id.is_some() && !is_sync_exit) =>
                    {
                        SubtaskStatus::Running
                    }
                    ToolPhase::Succeeded if exit_code.is_some_and(|c| c != 0) => {
                        if let Some(out) = &output {
                            v.error = Some(bound(out.trim(), SUBTASK_TEXT_MAX));
                        }
                        SubtaskStatus::Failed
                    }
                    ToolPhase::Succeeded => {
                        if let Some(out) = &output {
                            v.summary = Some(bound(out.trim(), SUBTASK_TEXT_MAX));
                        }
                        SubtaskStatus::Done
                    }
                    ToolPhase::Failed => {
                        v.error = fact.error.as_deref().map(|e| bound(e, SUBTASK_TEXT_MAX));
                        SubtaskStatus::Failed
                    }
                };
            },
        );
        vec![Fact::Event(EventBody::SubtaskChanged { subtask })]
    }

    fn observe_manage_task(
        &self,
        ctx: &mut AdapterContext<'_>,
        fact: &ToolFact,
        input: &Value,
    ) -> Vec<Fact> {
        let Some(task_id) = input
            .get("TaskId")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        else {
            return vec![];
        };
        let action = input.get("Action").and_then(Value::as_str).unwrap_or("");
        let key = ctx
            .state
            .lookup_key_by_external(task_id)
            .unwrap_or_else(|| format!("task:{task_id}"));
        let already_tracked = ctx.state.subtasks.contains_key(&key);
        let output = tool_text_output(fact);
        let short_name = task_id.rsplit('/').next().unwrap_or(task_id);
        match action {
            "kill" if fact.phase == ToolPhase::Succeeded || already_tracked => {
                let subtask = ctx.state.upsert(
                    &key,
                    call_id(&key),
                    SubtaskOrigin::BackgroundTask,
                    short_name,
                    |tracked| {
                        let v = &mut tracked.view;
                        v.external_id = Some(task_id.to_string());
                        if v.actor.is_none() {
                            v.actor = Some("task".into());
                        }
                        if fact.phase == ToolPhase::Succeeded {
                            v.status = SubtaskStatus::Cancelled;
                        }
                    },
                );
                vec![Fact::Event(EventBody::SubtaskChanged { subtask })]
            }
            "status" => {
                let Some(out) = output.as_deref() else {
                    // Omitted rawOutput on read-only status queries must never synthesize a phantom
                    // Running subtask.
                    return vec![];
                };
                let header = split_command_output(out).0;
                let lower = header.to_ascii_lowercase();
                let exit_code = extract_exit_code(fact, Some(header));
                let existing_active = ctx
                    .state
                    .subtasks
                    .get(&key)
                    .is_some_and(|t| !crate::adapter::is_terminal(t.view.status));
                let next_status = if exit_code == Some(0)
                    || lower.contains("completed")
                    || lower.contains("finished successfully")
                    || lower.contains("status: done")
                {
                    Some(SubtaskStatus::Done)
                } else if lower.contains("killed")
                    || lower.contains("cancelled")
                    || lower.contains("canceled")
                {
                    Some(SubtaskStatus::Cancelled)
                } else if exit_code.is_some_and(|c| c != 0)
                    || lower.contains("exited with code")
                    || lower.contains("status: failed")
                    || lower.contains("failed")
                {
                    Some(SubtaskStatus::Failed)
                } else if existing_active || lower.contains("status: running") {
                    Some(SubtaskStatus::Running)
                } else {
                    None
                };
                let Some(status) = next_status else {
                    return vec![];
                };
                let subtask = ctx.state.upsert(
                    &key,
                    call_id(&key),
                    SubtaskOrigin::BackgroundTask,
                    short_name,
                    |tracked| {
                        let v = &mut tracked.view;
                        v.external_id = Some(task_id.to_string());
                        if v.actor.is_none() {
                            v.actor = Some("task".into());
                        }
                        v.status = status;
                        match status {
                            SubtaskStatus::Done | SubtaskStatus::Cancelled => {
                                v.summary = Some(bound(out.trim(), SUBTASK_TEXT_MAX));
                            }
                            SubtaskStatus::Failed => {
                                v.error = Some(bound(out.trim(), SUBTASK_TEXT_MAX));
                            }
                            _ => {
                                v.progress = Some(bound(out.trim(), SUBTASK_TEXT_MAX));
                            }
                        }
                    },
                );
                vec![Fact::Event(EventBody::SubtaskChanged { subtask })]
            }
            _ => vec![],
        }
    }

    fn observe_schedule(
        &self,
        ctx: &mut AdapterContext<'_>,
        raw_id: &str,
        fact: &ToolFact,
        input: &Value,
    ) -> Vec<Fact> {
        let key = format!("schedule:{raw_id}");
        let output = tool_text_output(fact);
        let task_id = extract_task_id(fact, output.as_deref());
        let label = input
            .get("CronExpression")
            .and_then(Value::as_str)
            .map(|c| format!("cron {c}"))
            .or_else(|| {
                input
                    .get("DurationSeconds")
                    .and_then(Value::as_u64)
                    .map(|s| format!("timer {s}s"))
            })
            .unwrap_or_else(|| "Schedule".into());
        let subtask = ctx.state.upsert(
            &key,
            call_id(&key),
            SubtaskOrigin::BackgroundTask,
            &label,
            |tracked| {
                let v = &mut tracked.view;
                v.actor = Some("schedule".into());
                if let Some(tid) = &task_id {
                    v.external_id = Some(tid.clone());
                }
                if let Some(prompt) = input
                    .get("Prompt")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    v.progress = Some(bound(prompt, SUBTASK_TEXT_MAX));
                }
                v.status = match fact.phase {
                    ToolPhase::Failed => SubtaskStatus::Failed,
                    _ => SubtaskStatus::Running,
                };
            },
        );
        vec![Fact::Event(EventBody::SubtaskChanged { subtask })]
    }

    fn observe_workflow(
        &self,
        ctx: &mut AdapterContext<'_>,
        raw_id: &str,
        fact: &ToolFact,
        input: &Value,
    ) -> Vec<Fact> {
        let key = format!("workflow:{raw_id}");
        let title = input
            .get("Description")
            .or_else(|| input.get("ScriptPath"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("Workflow");
        let output = tool_text_output(fact);
        let header = output.as_deref().map(|o| split_command_output(o).0);
        let task_id = extract_task_id(fact, header);
        let wait_ms = input
            .get("WaitMsBeforeAsync")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let output_indicates_bg = header.is_some_and(indicates_background_task);
        let async_workflow_launch = output_indicates_bg || (wait_ms == 0 && output.is_none());
        let subtask = ctx.state.upsert(
            &key,
            call_id(&key),
            SubtaskOrigin::NativeWorkflow,
            title,
            |tracked| {
                let v = &mut tracked.view;
                v.actor = Some("workflow".into());
                v.title = bound(title, SUBTASK_TITLE_MAX);
                if let Some(tid) = &task_id {
                    v.external_id = Some(tid.clone());
                }
                v.status = match fact.phase {
                    ToolPhase::Pending | ToolPhase::Running => SubtaskStatus::Running,
                    ToolPhase::Succeeded if async_workflow_launch => SubtaskStatus::Running,
                    ToolPhase::Succeeded => {
                        if let Some(out) = &output {
                            v.summary = Some(bound(out.trim(), SUBTASK_TEXT_MAX));
                        }
                        SubtaskStatus::Done
                    }
                    ToolPhase::Failed => {
                        v.error = fact.error.as_deref().map(|e| bound(e, SUBTASK_TEXT_MAX));
                        SubtaskStatus::Failed
                    }
                };
            },
        );
        vec![Fact::Event(EventBody::SubtaskChanged { subtask })]
    }

    fn observe_swarm(
        &self,
        ctx: &mut AdapterContext<'_>,
        raw_id: &str,
        fact: &ToolFact,
        input: &Value,
    ) -> Vec<Fact> {
        let action = input.get("action").and_then(Value::as_str).unwrap_or("");
        let name = input
            .get("name")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());
        match action {
            "add" => {
                let worker = name.unwrap_or("worker");
                let key = format!("swarm:{worker}");
                let subtask = ctx.state.upsert(
                    &key,
                    call_id(&format!("swarm:{raw_id}:{worker}")),
                    SubtaskOrigin::Subagent,
                    worker,
                    |tracked| {
                        let v = &mut tracked.view;
                        v.external_id = Some(worker.to_string());
                        v.actor = Some("swarm".into());
                        if let Some(model) = input
                            .get("model")
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                        {
                            v.model = Some(model.to_string());
                        }
                        if let Some(brief) = input
                            .get("brief")
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                        {
                            v.progress = Some(bound(brief, SUBTASK_TEXT_MAX));
                        }
                        v.status = match fact.phase {
                            ToolPhase::Failed => SubtaskStatus::Failed,
                            _ => SubtaskStatus::Running,
                        };
                    },
                );
                vec![Fact::Event(EventBody::SubtaskChanged { subtask })]
            }
            "kill" if fact.phase == ToolPhase::Succeeded => {
                let Some(worker) = name else { return vec![] };
                let key = format!("swarm:{worker}");
                let Some(tracked) = ctx.state.subtasks.get_mut(&key) else {
                    return vec![];
                };
                tracked.view.status = SubtaskStatus::Cancelled;
                vec![Fact::Event(EventBody::SubtaskChanged {
                    subtask: tracked.view.clone(),
                })]
            }
            _ => vec![],
        }
    }
}

/// Splits agy command/task output into metadata header (status, exit code, task id) and command
/// stdout/log body so echoed stdout text like `"background task taskId=..."` is never inspected
/// as adapter metadata.
fn split_command_output(output: &str) -> (&str, &str) {
    let lower = output.to_ascii_lowercase();
    ["command output:", "log output:"]
        .into_iter()
        .filter_map(|marker| {
            let mut start = 0;
            while let Some(rel) = lower[start..].find(marker) {
                let idx = start + rel;
                let at_line_start = idx == 0 || matches!(output.as_bytes()[idx - 1], b'\n' | b'\r');
                if at_line_start {
                    return Some((idx, marker.len()));
                }
                start = idx + marker.len();
            }
            None
        })
        .min_by_key(|&(idx, _)| idx)
        .map_or((output, ""), |(idx, len)| {
            (&output[..idx], &output[idx + len..])
        })
}

fn extract_exit_code(fact: &ToolFact, header: Option<&str>) -> Option<i64> {
    if let Some(code) = fact
        .raw
        .pointer("/rawOutput/exit_code")
        .or_else(|| fact.raw.pointer("/rawOutput/exitCode"))
        .and_then(Value::as_i64)
    {
        return Some(code);
    }
    let header = header?;
    let lower = header.to_ascii_lowercase();
    let needle = "exited with code ";
    let pos = lower.find(needle)?;
    let rest = header[pos + needle.len()..].trim_start();
    let num: String = rest
        .chars()
        .enumerate()
        .take_while(|(i, c)| c.is_ascii_digit() || (*i == 0 && *c == '-'))
        .map(|(_, c)| c)
        .collect();
    num.parse::<i64>().ok()
}

fn indicates_background_task(header: &str) -> bool {
    let lower = header.to_ascii_lowercase();
    lower.contains("running in the background")
        || lower.contains("as a background task")
        || lower.contains("background task with task id")
        || lower.contains("backgrounded")
        || lower.contains("task id:")
        || lower.contains("taskid:")
}

fn explicit_subagent_terminal_status(fact: &ToolFact) -> Option<SubtaskStatus> {
    let out = fact.raw.get("rawOutput")?.as_object()?;
    if out.get("finished").and_then(Value::as_bool) == Some(true) {
        return Some(SubtaskStatus::Done);
    }
    let status = out
        .get("status")
        .or_else(|| out.get("state"))
        .and_then(Value::as_str)?;
    parse_subagent_status(status).filter(|s| crate::adapter::is_terminal(*s))
}

fn parse_subagent_status(raw: &str) -> Option<SubtaskStatus> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "queued" | "pending" => Some(SubtaskStatus::Queued),
        "running" | "in_progress" | "working" | "launched" | "started" => {
            Some(SubtaskStatus::Running)
        }
        "needs_you" | "requires_action" | "waiting_for_input" => Some(SubtaskStatus::NeedsYou),
        "done" | "completed" | "finished" | "succeeded" => Some(SubtaskStatus::Done),
        "failed" | "error" | "errored" => Some(SubtaskStatus::Failed),
        "cancelled" | "canceled" | "killed" | "stopped" => Some(SubtaskStatus::Cancelled),
        _ => None,
    }
}

fn extract_conversation_id(fact: &ToolFact, output: Option<&str>) -> Option<String> {
    if let Some(obj) = fact.raw.get("rawOutput").and_then(Value::as_object) {
        for key in ["conversationId", "conversation_id", "subagentId", "id"] {
            if let Some(id) = obj
                .get(key)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                return Some(id.to_string());
            }
        }
    }
    output.and_then(|text| {
        extract_labelled_token(
            text,
            &[
                "conversationid:",
                "conversation_id:",
                "conversation id:",
                "conversationid=",
            ],
        )
    })
}

fn extract_structured_task_id(fact: &ToolFact) -> Option<String> {
    let obj = fact.raw.get("rawOutput").and_then(Value::as_object)?;
    for key in ["taskId", "task_id", "TaskId", "workflowId", "workflow_id"] {
        if let Some(id) = obj
            .get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Some(id.to_string());
        }
    }
    None
}

fn extract_header_task_id(header: Option<&str>) -> Option<String> {
    header.and_then(|text| extract_labelled_token(text, &["task id:", "taskid:", "task_id:"]))
}

fn extract_task_id(fact: &ToolFact, header: Option<&str>) -> Option<String> {
    extract_structured_task_id(fact).or_else(|| extract_header_task_id(header))
}

fn extract_labelled_token(text: &str, labels: &[&str]) -> Option<String> {
    let lower = text.to_ascii_lowercase();
    for label in labels {
        let Some(pos) = lower.find(label) else {
            continue;
        };
        let rest = text[pos + label.len()..].trim_start();
        let token = rest
            .split(|c: char| {
                c.is_whitespace() || matches!(c, ',' | ';' | ')' | ']' | '"' | '\'' | '`')
            })
            .find(|s| !s.is_empty())
            .map(|s| s.trim_end_matches('.'))
            .filter(|s| !s.is_empty());
        if let Some(tok) = token {
            return Some(tok.to_string());
        }
    }
    None
}
