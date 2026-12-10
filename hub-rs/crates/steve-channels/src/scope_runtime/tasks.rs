//! Explicit `/task` subcommand handling, scope-bound background `Item` spawning, shared chunked
//! outbound delivery helpers, and single-owner terminal `Item` reporting (#1275, part of #1262).

use std::sync::Arc;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use steve_channel_api::{PrincipalId, PrincipalKind, PrincipalRef};
use steve_flow::{Core, ScopeTaskCreated, SpawnScopeItemTask};
use steve_store::StoreError;
use steve_store::channel_message_repo::ingress;
use steve_store::channel_task_bindings::{self, BindTaskChannel, TaskReportingMode, TaskStage};
use steve_store::conversation_scopes::{
    self, ConversationScope, LiveScopeSessionState, RecordMutationOutcome, ScopeSessionRole,
    ScopeState, ScopeTask, ScopeTaskKind, ScopeTaskOrigin, ScopeTaskStatus, TurnStatus,
};
use steve_types::{
    DEFAULT_MAX_BACKGROUND_TASKS_PER_SCOPE, MAX_TASK_PROMPT_CHARS, ReactionIntent, ScopeKind,
    ScopeTaskError, mutation_hash,
};

use super::disclosure::{self, DisclosureDecision};
use super::queue::{build_scope_target, deliver_control_confirmation, map_v2_space_kind};
use super::resolve::{
    ScopeControlInput, TaskSubcommand, extract_thread_refs, resolve_live_target_scope,
};
use super::{
    LABEL_SCOPE_RESET_DEDUP, LABEL_SCOPE_SKIPPED_MERGE_ERROR, LABEL_SCOPE_SKIPPED_OWNER_MISMATCH,
    LABEL_SCOPE_TASK, LABEL_SCOPE_TASK_FAILED, ScopeRuntime, load_scope_surface_target,
    record_lifecycle,
};
use crate::deliver::{OutTarget, operation_message_id};
use crate::outbound_v2::degrade::{OutboundAttribution, OutboundBody, OutboundIntent};
use crate::outbound_v2::gate::{WriteGateCx, WriteGatePath, WriteGateRequirement};
use crate::outbound_v2::{PersistOutboundCx, send_intent};
use crate::reactions::Finish;
use crate::respond::{By, Response};
use crate::rules::Act;
use crate::spaces::Mode;
use crate::thread_append::{
    THREAD_APPEND_MAX_TEXT_CHARS, build_append_chunks, item_stage, latest_failure_summary,
    resolve_show_ai_mark, resolve_terminal_body,
};
use crate::{ChannelResult, Channels, bindings};

/// Maximum number of recent tasks displayed by `/task` and `/task list`.
pub(crate) const MAX_TASK_LIST_DISPLAY: u64 = 20;
/// Maximum character length of the single-line summary re-injected into the originating foreground
/// session when a background task finishes within the same generation.
pub(crate) const MAX_REINJECT_BRIEF_CHARS: usize = 200;

/// Strict JSON arguments accepted by the direct `steve_scope_spawn_task` scope tool.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScopeSpawnTaskRequest {
    pub prompt: String,
    #[serde(default)]
    pub bot: Option<String>,
    #[serde(default)]
    pub project: Option<String>,
    #[serde(default)]
    pub title: Option<String>,
}

/// Structured status payload returned by [`ScopeRuntime::scope_spawn_task`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum ScopeSpawnTaskOutcome {
    Started {
        ref_code: String,
        item_id: String,
        title: String,
    },
    Proposed {
        item_id: String,
        title: String,
    },
}

/// Typed failure returned by [`ScopeRuntime::scope_spawn_task`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScopeSpawnCallError {
    /// The caller's session was promoted to a background `research` task concurrently and may not
    /// spawn child background items.
    PromotedResearchForbidden,
    /// Human-readable rejection or persistence error message.
    Message(String),
}

impl std::fmt::Display for ScopeSpawnCallError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::PromotedResearchForbidden => {
                f.write_str("Promoted background research sessions may not spawn background tasks.")
            }
            Self::Message(msg) => f.write_str(msg),
        }
    }
}

impl std::error::Error for ScopeSpawnCallError {}

/// Failure category returned by [`send_chunked_scope_message`].
#[derive(Debug)]
pub(crate) enum ChunkSendError {
    DriverUnavailable,
    WriteGateBlocked(String),
    SendFailed(String),
}

pub(crate) fn task_settling_key(task_id: &str) -> String {
    format!("task:{task_id}")
}

pub(crate) fn sha256_hex(input: &str) -> String {
    let digest = Sha256::digest(input.as_bytes());
    let mut out = String::with_capacity(digest.len() * 2);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(out, "{b:02x}");
    }
    out
}

fn task_status_zh(status: ScopeTaskStatus) -> &'static str {
    match status {
        ScopeTaskStatus::Running => "运行中",
        ScopeTaskStatus::Completed => "已完成",
        ScopeTaskStatus::Failed => "失败",
        ScopeTaskStatus::Cancelled => "已停止",
        ScopeTaskStatus::Orphaned => "已失联",
    }
}

fn task_mutation_key(space_id: &str, external_id: &str) -> String {
    format!("task:{space_id}:{external_id}")
}

pub(crate) fn truncate_chars(text: &str, max_chars: usize) -> String {
    let single_line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut iter = single_line.chars();
    let prefix: String = iter.by_ref().take(max_chars).collect();
    if iter.next().is_some() {
        format!("{prefix}…")
    } else {
        prefix
    }
}

/// Resolves the inbound message sender for mention and human-only reaction/binding gating.
///
/// Returns `(mention_ref, is_human_or_external_guest)`. Principals outside
/// `Human | ExternalGuest` (such as bots or system accounts) always return `(None, false)`.
pub(crate) fn resolve_message_requester(
    r: &mut impl steve_store::Read,
    ws: &str,
    message_id: &str,
) -> ChannelResult<(Option<PrincipalRef>, bool)> {
    let Some(source) = ingress::source(r, ws, message_id)? else {
        return Ok((None, false));
    };
    let kind = crate::membership::classify_sender_kind(
        r,
        source.account.as_deref(),
        source.party.as_deref(),
    )?;
    if !matches!(kind, PrincipalKind::Human | PrincipalKind::ExternalGuest) {
        return Ok((None, false));
    }
    let mention = if let Some(aid) = source.account.as_deref()
        && let Some(acc) = steve_store::Accounts(r).get(aid)?
    {
        let handle = acc.handle.trim();
        if handle.is_empty() {
            None
        } else {
            let label = [acc.display_name.trim(), acc.handle_display.trim(), handle]
                .into_iter()
                .find(|s| !s.is_empty())
                .unwrap_or(handle)
                .to_string();
            Some(PrincipalRef {
                id: PrincipalId::new(handle),
                kind,
                display_name: Some(label),
                name_source: None,
                avatar_url: None,
                avatar_asset_id: None,
                is_external: kind == PrincipalKind::ExternalGuest,
                cross_app_keys: Vec::new(),
            })
        }
    } else {
        None
    };
    Ok((mention, true))
}

/// Persists (or idempotently reloads) a pending owner-approval draft keyed by `(ws, op_id)`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn persist_scope_draft(
    ch: &Channels,
    ws: &str,
    connection_id: &str,
    space: &crate::spaces::SpaceRow,
    scope: &ConversationScope,
    source_message_id: &str,
    reply_to_external_id: Option<String>,
    op_id: &str,
    text: &str,
    now_ms: i64,
) -> ChannelResult<(String, String)> {
    let msg_id = operation_message_id(ws, op_id);
    ch.store().write(|w| {
        if let Some(row) = steve_store::channel_message_repo::outbound::approval(w, ws, &msg_id)?
            && let Some(dec_id) = row.decision
        {
            return Ok((msg_id, dec_id));
        }
        let space_name = crate::spaces::display_title(w, space)?;
        let target = OutTarget {
            ws: ws.to_string(),
            connection_id: connection_id.to_string(),
            mode: Mode::Own,
            space_id: space.id.clone(),
            space_name,
            reply_to: reply_to_external_id,
            thread_key: (scope.scope_kind == ScopeKind::Topic).then(|| scope.scope_key.clone()),
            persona_id: None,
            source_message_id: Some(source_message_id.to_string()),
            burst_id: None,
        };
        crate::respond::open_draft_as(w, &target, text, now_ms, msg_id)
    })
}

/// Delivers `body` inside `scope` via the shared `thread_append::build_append_chunks` splitter
/// (`4_000`-char chunks, `(k/N)` badges, fenced code preservation, `resolve_show_ai_mark`, and
/// chunk-1 mention strictly restricted to `Human | ExternalGuest`), enforcing the synchronous
/// `channel.v2` `OwnerCommand` write gate before sending.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn send_chunked_scope_message(
    ch: &Channels,
    ws: &str,
    connection_id: &str,
    space: &crate::spaces::SpaceRow,
    scope: &ConversationScope,
    reply_to_message_id: &str,
    reply_to_external_id: Option<&str>,
    thread_key_override: Option<&str>,
    mention: Option<&PrincipalRef>,
    idempotency_base: &str,
    body: &str,
    now_ms: i64,
) -> Result<(Option<String>, usize), ChunkSendError> {
    let Some(bound) = ch.drivers().get(connection_id) else {
        return Err(ChunkSendError::DriverUnavailable);
    };
    let gate_cx = WriteGateCx {
        ws,
        connection_id,
        hub_space_id: &space.id,
        now_ms,
        requirement: WriteGateRequirement::OwnerCommand,
        text: Some(body),
    };
    if let Err(err) = crate::outbound_v2::gate::enforce_write_gate(
        WriteGatePath::SendIntent,
        ch.store(),
        &bound,
        &gate_cx,
    ) {
        return Err(ChunkSendError::WriteGateBlocked(err.to_string()));
    }
    let (sender_account_id, show_ai_mark) = ch
        .store()
        .read(|r| {
            let sender = bindings::connection_account(r, ws, connection_id)
                .ok()
                .map(|(acc, _)| acc);
            let ai_mark = resolve_show_ai_mark(r, ws, connection_id, &space.id).unwrap_or(true);
            Ok::<_, StoreError>((sender, ai_mark))
        })
        .unwrap_or((None, true));

    let chunks = build_append_chunks(body, show_ai_mark, mention, THREAD_APPEND_MAX_TEXT_CHARS);
    let total = chunks.len();
    let (remote_space, thread, reply_to) =
        build_scope_target(space, scope, reply_to_external_id, thread_key_override);
    let space_kind = map_v2_space_kind(&space.kind);
    let mut first_message_id: Option<String> = None;

    for (idx, content) in chunks.into_iter().enumerate() {
        let idempotency_key = if total == 1 {
            idempotency_base.to_string()
        } else {
            format!("{idempotency_base}:p{}", idx + 1)
        };
        let intent = OutboundIntent {
            space_id: remote_space.clone(),
            space_kind,
            thread: thread.clone(),
            reply_to: if idx == 0 { reply_to.clone() } else { None },
            broadcast_to_space: false,
            body: OutboundBody::Blocks(content.blocks),
            requester: None,
            // `build_append_chunks` already prepends the AI mark on every chunk when requested.
            attribution: OutboundAttribution {
                signature: None,
                recipient: None,
                show_ai_mark: false,
            },
            idempotency_key,
            silent: false,
            suppress_link_previews: true,
        };
        let persist = PersistOutboundCx {
            ws: ws.to_string(),
            connection_id: connection_id.to_string(),
            space_id: space.id.clone(),
            reply_to_message_id: Some(reply_to_message_id.to_string()),
            sender_account_id: sender_account_id.clone(),
            on_behalf: "none".to_string(),
            requirement: Some(WriteGateRequirement::OwnerCommand),
        };
        let delivery = send_intent(&bound, Some(ch.store()), Some(&persist), &intent)
            .await
            .map_err(|err| ChunkSendError::SendFailed(err.to_string()))?;
        if first_message_id.is_none() {
            first_message_id = delivery.chunks.first().and_then(|c| c.message_id.clone());
        }
    }
    Ok((first_message_id, total))
}

pub(crate) fn format_spawn_error_zh(err: &ScopeTaskError) -> String {
    match err {
        ScopeTaskError::CapExceeded => {
            format!(
                "当前会话最多同时运行 {DEFAULT_MAX_BACKGROUND_TASKS_PER_SCOPE} 个后台任务，请等待完成或先执行 `/task stop <编号>`。"
            )
        }
        ScopeTaskError::WorkspaceBusy {
            conflicting_ref: Some(ref_code),
        } => {
            format!(
                "目标工作目录正被后台任务 `{ref_code}` 占用，请等待其结束或先执行 `/task stop {ref_code}`。"
            )
        }
        ScopeTaskError::WorkspaceBusy {
            conflicting_ref: None,
        } => "目标工作目录正被其他运行中的后台任务占用，请稍后再试。".to_string(),
        ScopeTaskError::PromptTooLong => {
            format!("任务说明超过 {MAX_TASK_PROMPT_CHARS} 字符上限，请精简后再试。")
        }
        ScopeTaskError::ScopeNotOpen => "当前会话已关闭，无法启动后台任务。".to_string(),
        ScopeTaskError::StaleGeneration => "会话上下文已更新，请重新发起任务。".to_string(),
        ScopeTaskError::InvalidWorkspaceKey => {
            "目标工作目录标识无效，无法启动后台任务。".to_string()
        }
        ScopeTaskError::NotFound => "未找到指定的后台任务或关联对象。".to_string(),
        ScopeTaskError::NotRunning => "该后台任务已不在运行中。".to_string(),
        ScopeTaskError::Unwired => "后台任务服务暂未就绪，请稍后再试。".to_string(),
        ScopeTaskError::Internal(_) => "启动后台任务失败，请稍后重试。".to_string(),
    }
}

pub(crate) const MAX_DERIVED_TASK_TITLE_CHARS: usize = 60;

#[allow(clippy::too_many_arguments)]
pub(crate) async fn spawn_and_bind_scope_task(
    ch: &Channels,
    core: Arc<dyn Core>,
    ws: &str,
    scope: &ConversationScope,
    connection_id: &str,
    trigger_message_id: &str,
    trigger_external_id: Option<&str>,
    thread_key: Option<&str>,
    reply_to_message_id: Option<&str>,
    prompt: &str,
    bot: Option<String>,
    project: Option<String>,
    title: Option<String>,
    origin: ScopeTaskOrigin,
    propose: bool,
    now_ms: i64,
) -> Result<ScopeTaskCreated, ScopeTaskError> {
    let trimmed = prompt.trim();
    if trimmed.is_empty() {
        return Err(ScopeTaskError::Internal(
            "task prompt must not be empty".to_string(),
        ));
    }
    if trimmed.chars().count() > MAX_TASK_PROMPT_CHARS {
        return Err(ScopeTaskError::PromptTooLong);
    }
    let ((_primary, refs), (requester_mention, is_human)) = ch
        .store()
        .read(|r| {
            let extracted = extract_thread_refs(
                r,
                ws,
                Some(&scope.scope_hash),
                trimmed,
                reply_to_message_id,
                None,
            )?;
            let requester = resolve_message_requester(r, ws, trigger_message_id)?;
            Ok::<_, crate::ChannelError>((extracted, requester))
        })
        .map_err(|e| ScopeTaskError::Internal(e.to_string()))?;

    let resolved_title = title
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| truncate_chars(trimmed, MAX_DERIVED_TASK_TITLE_CHARS));
    let created = core
        .spawn_scope_item_task(SpawnScopeItemTask {
            ws: ws.to_string(),
            scope_hash: scope.scope_hash.clone(),
            generation: scope.generation,
            ref_code: conversation_scopes::new_ref_code(),
            origin,
            title: resolved_title,
            prompt: trimmed.to_string(),
            bot,
            project,
            trigger_message_id: trigger_message_id.to_string(),
            trigger_external_id: trigger_external_id.map(str::to_string),
            source_label: scope
                .title
                .clone()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| "channel scope".to_string()),
            actor: scope.owner_user_id.clone(),
            requester: Some(scope.owner_user_id.clone()),
            requested_by: steve_types::RequestedBy::Member {
                id: scope.owner_user_id.clone(),
            },
            propose,
            max_running: DEFAULT_MAX_BACKGROUND_TASKS_PER_SCOPE,
            refs,
            now_ms,
        })
        .await?;

    // Attach the task-channel anchor directly for non-proposed human-initiated background items
    // without emitting the fixed acknowledgement template; scope_runtime owns terminal reporting.
    if let ScopeTaskCreated::Started { ref item_id, .. } = created
        && !propose
        && is_human
    {
        let effective_thread = thread_key
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or_else(|| (scope.scope_kind == ScopeKind::Topic).then_some(scope.scope_key.as_str()));
        let req_id = requester_mention.as_ref().map(|p| p.id.as_str());
        let req_name = requester_mention
            .as_ref()
            .and_then(|p| p.display_name.as_deref());
        if let Err(err) = ch.store().write(|w| {
            channel_task_bindings::bind(
                w,
                &BindTaskChannel {
                    task_id: item_id,
                    workspace_id: ws,
                    connection_id,
                    space_id: &scope.container_id,
                    thread_key: effective_thread,
                    root_message_id: Some(trigger_message_id),
                    status_message_id: None,
                    reporting_mode: TaskReportingMode::ThreadAppend,
                    requester_principal_id: req_id,
                    requester_name: req_name,
                    now_ms,
                },
            )
        }) {
            tracing::warn!(
                ws,
                scope_hash = %scope.scope_hash,
                item_id,
                "failed to bind task_channel_bindings anchor for scope background item: {err}"
            );
        }
    }
    Ok(created)
}

pub(crate) fn format_task_list(tasks: &[ScopeTask]) -> String {
    if tasks.is_empty() {
        return "当前会话暂无后台任务。".to_string();
    }
    let mut lines = Vec::with_capacity(tasks.len() + 1);
    lines.push("当前会话后台任务：".to_string());
    for task in tasks {
        let title = task.title.trim();
        let display_title = if title.is_empty() {
            "（无标题）"
        } else {
            title
        };
        lines.push(format!(
            "- `{}` [{}] {}",
            task.ref_code,
            task_status_zh(task.status),
            display_title
        ));
    }
    lines.join("\n")
}

fn format_task_detail(task: &ScopeTask, item_phase: Option<&str>) -> String {
    let title = task.title.trim();
    let display_title = if title.is_empty() {
        "（无标题）"
    } else {
        title
    };
    let mut out = format!(
        "任务 `{}`\n- 状态：{}\n- 标题：{}",
        task.ref_code,
        task_status_zh(task.status),
        display_title
    );
    if let Some(phase) = item_phase {
        out.push_str(&format!("\n- 事项阶段：{phase}"));
    }
    out
}

pub(crate) async fn handle_task_command(
    rt: &ScopeRuntime,
    ch: &Channels,
    core: Arc<dyn Core>,
    initial_scope: ConversationScope,
    cmd: &ScopeControlInput,
    sub: TaskSubcommand,
    now_ms: i64,
) -> ChannelResult<Response> {
    if initial_scope.connection_id.as_deref() != Some(cmd.connection_id.as_str()) {
        record_lifecycle(initial_scope.scope_kind, "owner_mismatch");
        return Ok(Response::skipped(LABEL_SCOPE_SKIPPED_OWNER_MISMATCH));
    }
    let scope = if initial_scope.effective_state() == ScopeState::Merged {
        match ch
            .store()
            .read(|r| resolve_live_target_scope(r, &cmd.ws, &initial_scope.scope_hash))?
        {
            Ok(terminal) => {
                if terminal.owner_user_id != cmd.owner_user_id
                    || terminal.connection_id.as_deref() != Some(cmd.connection_id.as_str())
                {
                    record_lifecycle(terminal.scope_kind, "owner_mismatch");
                    return Ok(Response::skipped(LABEL_SCOPE_SKIPPED_OWNER_MISMATCH));
                }
                terminal
            }
            Err(_) => {
                record_lifecycle(initial_scope.scope_kind, "merge_resolve_error");
                return Ok(Response::skipped(LABEL_SCOPE_SKIPPED_MERGE_ERROR));
            }
        }
    } else {
        initial_scope
    };
    let Some(scope_conn) = scope.connection_id.as_deref() else {
        record_lifecycle(scope.scope_kind, "owner_mismatch");
        return Ok(Response::skipped(LABEL_SCOPE_SKIPPED_OWNER_MISMATCH));
    };

    if matches!(
        sub,
        TaskSubcommand::Run { .. } | TaskSubcommand::Stop { .. }
    ) {
        let mh = mutation_hash(
            &scope.scope_hash,
            &task_mutation_key(&cmd.space_id, &cmd.external_id),
        )
        .map_err(|e| steve_modules::ApiError::invalid(e.to_string()))?;
        let recorded = ch.store().write(|w| {
            conversation_scopes::record_mutation(w, &cmd.ws, &scope.scope_hash, &mh, now_ms)
        })?;
        if matches!(recorded, RecordMutationOutcome::Duplicate) {
            record_lifecycle(scope.scope_kind, "dedup_drop");
            return Ok(Response::skipped(LABEL_SCOPE_RESET_DEDUP));
        }
    }

    // Use the connection-bound scope control entry point (#1277) so secondary `Mode::Own`
    // connections sharing a `spaces` row receive the instant reaction without cross-posting.
    if !matches!(sub, TaskSubcommand::Invalid { .. }) {
        ch.react_instant_intent_for_scope_control(
            &cmd.message_id,
            scope_conn,
            ReactionIntent::Action,
        )
        .await;
    }

    let mut created_item_id: Option<String> = None;
    let mut label = LABEL_SCOPE_TASK;
    let reply_text = match sub {
        TaskSubcommand::Invalid { usage } => usage.to_string(),
        TaskSubcommand::List => {
            let tasks = ch.store().read(|r| {
                conversation_scopes::list_recent_tasks_by_scope(
                    r,
                    &cmd.ws,
                    &scope.scope_hash,
                    MAX_TASK_LIST_DISPLAY,
                )
            })?;
            format_task_list(&tasks)
        }
        TaskSubcommand::Inspect { ref_code } => {
            let found = ch.store().read(|r| {
                conversation_scopes::get_task_by_ref(r, &cmd.ws, &scope.scope_hash, &ref_code)
            })?;
            match found {
                None => format!("当前会话未找到任务 `{ref_code}`。"),
                Some(task) => {
                    let phase = match task.item_id.as_deref() {
                        Some(item_id) => ch
                            .store()
                            .items()
                            .get(item_id)?
                            .filter(|i| i.workspace_id == cmd.ws)
                            .map(|i| i.phase.as_str().to_string()),
                        None => None,
                    };
                    format_task_detail(&task, phase.as_deref())
                }
            }
        }
        TaskSubcommand::Run { prompt } => {
            let reply_to_mid = ch
                .store()
                .read(|r| ingress::stored(r, &cmd.message_id))?
                .and_then(|m| m.reply_to_message_id);
            match spawn_and_bind_scope_task(
                ch,
                core,
                &cmd.ws,
                &scope,
                scope_conn,
                &cmd.message_id,
                Some(&cmd.external_id),
                cmd.thread_key.as_deref(),
                reply_to_mid.as_deref(),
                &prompt,
                None,
                None,
                None,
                ScopeTaskOrigin::Explicit,
                false,
                now_ms,
            )
            .await
            {
                Ok(ScopeTaskCreated::Started {
                    task,
                    item_id,
                    title,
                }) => {
                    super::record_route("item", "explicit");
                    created_item_id = Some(item_id);
                    let display = title.trim();
                    if display.is_empty() {
                        format!("已启动后台任务 `{}`。", task.ref_code)
                    } else {
                        format!("已启动后台任务 `{}`：{display}", task.ref_code)
                    }
                }
                Ok(ScopeTaskCreated::Proposed { item_id, title }) => {
                    super::record_route("item", "explicit");
                    created_item_id = Some(item_id);
                    format!("已创建待审批任务提议：{}", title.trim())
                }
                Err(err) => {
                    label = LABEL_SCOPE_TASK_FAILED;
                    format_spawn_error_zh(&err)
                }
            }
        }
        TaskSubcommand::Stop { ref_code } => {
            let found = ch.store().read(|r| {
                conversation_scopes::get_task_by_ref(r, &cmd.ws, &scope.scope_hash, &ref_code)
            })?;
            match found {
                None => format!("当前会话未找到任务 `{ref_code}`。"),
                Some(task) if task.status != ScopeTaskStatus::Running => {
                    format!(
                        "任务 `{}` 当前状态为「{}」，无需停止。",
                        task.ref_code,
                        task_status_zh(task.status)
                    )
                }
                Some(task) => {
                    let guard_key = task_settling_key(&task.id);
                    let send_lock = rt.send_lock(&guard_key);
                    let send_guard = send_lock.lock_owned().await;
                    let Some(settling_guard) = rt.try_begin_settling(&guard_key) else {
                        drop(send_guard);
                        let settling_reply =
                            format!("任务 `{}` 正在结算中，请稍候查看结果。", task.ref_code);
                        let out_message_id = deliver_control_confirmation(
                            ch,
                            &cmd.ws,
                            scope_conn,
                            &cmd.space_id,
                            &scope,
                            &cmd.message_id,
                            &cmd.external_id,
                            cmd.thread_key.as_deref(),
                            "scope_task_ctrl",
                            &settling_reply,
                            now_ms,
                        )
                        .await;
                        return Ok(Response {
                            by: By::Trigger {
                                instruction: "/task".to_string(),
                            },
                            act: Act::Reply,
                            rule: None,
                            label: LABEL_SCOPE_TASK.to_string(),
                            decision_id: None,
                            out_message_id,
                            item_id: None,
                            composer_skip: None,
                        });
                    };
                    if let Some(item_id) = task.item_id.as_deref() {
                        match core.drop_item(&cmd.ws, item_id, &cmd.owner_user_id).await {
                            Ok(()) | Err(ScopeTaskError::NotRunning | ScopeTaskError::NotFound) => {
                            }
                            Err(err) => {
                                tracing::warn!(
                                    ws = %cmd.ws,
                                    task_id = %task.id,
                                    item_id,
                                    "failed to drop item for /task stop: {err}"
                                );
                                drop(settling_guard);
                                drop(send_guard);
                                label = LABEL_SCOPE_TASK_FAILED;
                                let out_message_id = deliver_control_confirmation(
                                    ch,
                                    &cmd.ws,
                                    scope_conn,
                                    &cmd.space_id,
                                    &scope,
                                    &cmd.message_id,
                                    &cmd.external_id,
                                    cmd.thread_key.as_deref(),
                                    "scope_task_ctrl",
                                    &format!("停止任务 `{}` 失败，请稍后重试。", task.ref_code),
                                    now_ms,
                                )
                                .await;
                                return Ok(Response {
                                    by: By::Trigger {
                                        instruction: "/task".to_string(),
                                    },
                                    act: Act::Reply,
                                    rule: None,
                                    label: label.to_string(),
                                    decision_id: None,
                                    out_message_id,
                                    item_id: None,
                                    composer_skip: None,
                                });
                            }
                        }
                    }
                    let stop_research_sid = (task.task_kind == ScopeTaskKind::Research)
                        .then(|| task.session_id.clone())
                        .flatten();
                    let stopped = ch.store().write(|w| {
                        let changed = conversation_scopes::transition_task_status(
                            w,
                            &cmd.ws,
                            &task.id,
                            ScopeTaskStatus::Running,
                            ScopeTaskStatus::Cancelled,
                            Some(now_ms),
                            now_ms,
                        )?;
                        if let Some(item_id) = task.item_id.as_deref() {
                            let _ = channel_task_bindings::deactivate(w, &cmd.ws, item_id, now_ms)?;
                        }
                        Ok::<_, StoreError>(changed)
                    })?;
                    if stopped {
                        rt.clear_turn_send_state(&guard_key);
                    }
                    drop(settling_guard);
                    drop(send_guard);
                    if stopped {
                        rt.notify_incoming(&cmd.ws, &scope.scope_hash);
                    }
                    if stopped && let Some(sid) = stop_research_sid.as_deref() {
                        rt.clear_session_cursor(sid);
                        if let Err(err) = core.end_scope_session(&cmd.ws, sid).await {
                            tracing::warn!(
                                ws = %cmd.ws,
                                task_id = %task.id,
                                session_id = sid,
                                "failed to end promoted research session after /task stop: {err}"
                            );
                        }
                    }
                    if stopped {
                        // Never include `item.closed_reason` in outbound confirmation text.
                        format!("已停止 `{}`。", task.ref_code)
                    } else {
                        format!("任务 `{}` 已结束，无需停止。", task.ref_code)
                    }
                }
            }
        }
    };

    let out_message_id = deliver_control_confirmation(
        ch,
        &cmd.ws,
        scope_conn,
        &cmd.space_id,
        &scope,
        &cmd.message_id,
        &cmd.external_id,
        cmd.thread_key.as_deref(),
        "scope_task_ctrl",
        &reply_text,
        now_ms,
    )
    .await;
    Ok(Response {
        by: By::Trigger {
            instruction: "/task".to_string(),
        },
        act: Act::Reply,
        rule: None,
        label: label.to_string(),
        decision_id: None,
        out_message_id,
        item_id: created_item_id,
        composer_skip: None,
    })
}

pub(crate) fn format_task_terminal_message(
    ref_code: &str,
    title: &str,
    stage: TaskStage,
    body: &str,
) -> String {
    let header = match stage {
        TaskStage::Completed => format!("后台任务 `{ref_code}` 已完成"),
        TaskStage::Failed => format!("后台任务 `{ref_code}` 执行失败"),
        _ => format!("后台任务 `{ref_code}` 状态已更新"),
    };
    let clean_title = title.trim();
    let clean_body = body.trim();
    if clean_body.is_empty() || clean_body == clean_title {
        if clean_title.is_empty() {
            format!("{header}。")
        } else {
            format!("{header}：{clean_title}")
        }
    } else if clean_title.is_empty() {
        format!("{header}：\n{clean_body}")
    } else {
        format!("{header}（{clean_title}）：\n{clean_body}")
    }
}

#[allow(clippy::too_many_arguments)]
fn close_task_and_binding(
    ch: &Channels,
    ws: &str,
    task_id: &str,
    item_id: &str,
    new_status: ScopeTaskStatus,
    stage: TaskStage,
    summary_hash: &str,
    diag_seq: Option<i64>,
    now_ms: i64,
) -> ChannelResult<bool> {
    Ok(ch.store().write(|w| {
        let changed = conversation_scopes::transition_task_status(
            w,
            ws,
            task_id,
            ScopeTaskStatus::Running,
            new_status,
            Some(now_ms),
            now_ms,
        )?;
        let _ = channel_task_bindings::claim_terminal_delivery(
            w,
            ws,
            item_id,
            stage,
            summary_hash,
            diag_seq,
            now_ms,
        )?;
        let _ = channel_task_bindings::deactivate(w, ws, item_id, now_ms)?;
        Ok::<_, StoreError>(changed)
    })?)
}

/// Handles terminal delivery for a background `ScopeTaskKind::Item` tracked in
/// `conversation_scope_tasks`. Serialized per task via [`ScopeRuntime::try_begin_settling`].
pub(crate) async fn handle_item_event(
    rt: &ScopeRuntime,
    ch: &Channels,
    _core: Arc<dyn Core>,
    ws: &str,
    item_id: &str,
    now_ms: i64,
) -> ChannelResult<()> {
    let Some(initial) = ch
        .store()
        .read(|r| conversation_scopes::get_task_by_item(r, ws, item_id))?
    else {
        return Ok(());
    };
    if initial.task_kind != ScopeTaskKind::Item
        || initial.status != ScopeTaskStatus::Running
        || initial.result_delivered_at.is_some()
    {
        return Ok(());
    }
    let guard_key = task_settling_key(&initial.id);
    let Some(settling_guard) = rt.try_begin_settling(&guard_key) else {
        return Ok(());
    };

    let Some(task) = ch
        .store()
        .read(|r| conversation_scopes::get_task(r, ws, &initial.id))?
    else {
        return Ok(());
    };
    if task.task_kind != ScopeTaskKind::Item
        || task.status != ScopeTaskStatus::Running
        || task.result_delivered_at.is_some()
    {
        return Ok(());
    }
    let Some(item) = ch
        .store()
        .items()
        .get(item_id)?
        .filter(|i| i.workspace_id == ws)
    else {
        return Ok(());
    };
    let stage = item_stage(&item);
    if !stage.is_terminal() {
        return Ok(());
    }

    if stage == TaskStage::Cancelled {
        // Silent deactivation: zero outbound message, zero `item.closed_reason`, zero reaction.
        let cancelled = ch.store().write(|w| {
            let changed = conversation_scopes::transition_task_status(
                w,
                ws,
                &task.id,
                ScopeTaskStatus::Running,
                ScopeTaskStatus::Cancelled,
                Some(now_ms),
                now_ms,
            )?;
            let _ = channel_task_bindings::deactivate(w, ws, item_id, now_ms)?;
            Ok::<_, StoreError>(changed)
        })?;
        drop(settling_guard);
        if cancelled {
            rt.notify_incoming(ws, &task.scope_hash);
        }
        return Ok(());
    }

    let (target_status, finish_reaction, status_word) = match stage {
        TaskStage::Completed => (ScopeTaskStatus::Completed, Finish::Done, "completed"),
        TaskStage::Failed => (ScopeTaskStatus::Failed, Finish::Failed, "failed"),
        _ => return Ok(()),
    };

    let diag_failure = ch.store().read(|r| latest_failure_summary(r, item_id, 0))?;
    let diag_seq = diag_failure.as_ref().map(|(seq, _)| *seq);
    let raw_body = resolve_terminal_body(ch.store(), &item, stage, diag_failure.as_ref());
    let title = if task.title.trim().is_empty() {
        item.title.as_str()
    } else {
        task.title.as_str()
    };
    let candidate_text = format_task_terminal_message(&task.ref_code, title, stage, &raw_body);
    let summary_hash = sha256_hex(&candidate_text);

    let Some(scope) = ch
        .store()
        .read(|r| conversation_scopes::get(r, ws, &task.scope_hash))?
    else {
        return Ok(());
    };
    let Some(connection_id) = scope.connection_id.as_deref() else {
        return Ok(());
    };
    let Some((space, trigger_ext, audience_said)) =
        load_scope_surface_target(ch, ws, &scope, &task.trigger_message_id)?
    else {
        return Ok(());
    };
    let (requester_mention, is_human_requester) = ch
        .store()
        .read(|r| resolve_message_requester(r, ws, &task.trigger_message_id))?;
    let effective_ext = trigger_ext.or_else(|| task.trigger_external_id.clone());

    let verdict = disclosure::check_effective_task_disclosure(
        ch,
        ws,
        connection_id,
        &space.id,
        &scope.scope_hash,
        &task.id,
        &candidate_text,
        audience_said,
        now_ms,
    )
    .await;

    let draft_op_id = format!("scope_task:{}:draft", task.id);
    match verdict {
        DisclosureDecision::AbortStaleGeneration => return Ok(()),
        DisclosureDecision::Draft { reason } => {
            tracing::info!(
                ws,
                task_id = %task.id,
                item_id,
                reason,
                "scope background task terminal reply diverted to approval draft"
            );
            let _ = persist_scope_draft(
                ch,
                ws,
                connection_id,
                &space,
                &scope,
                &task.trigger_message_id,
                effective_ext,
                &draft_op_id,
                &candidate_text,
                now_ms,
            )?;
            let won_cas = close_task_and_binding(
                ch,
                ws,
                &task.id,
                item_id,
                target_status,
                stage,
                &summary_hash,
                diag_seq,
                now_ms,
            )?;
            drop(settling_guard);
            if won_cas {
                rt.notify_incoming(ws, &task.scope_hash);
            }
            return Ok(());
        }
        DisclosureDecision::Allow => {}
    }

    let idempotency_base = format!("scope_task:{}:terminal", task.id);
    let send_res = send_chunked_scope_message(
        ch,
        ws,
        connection_id,
        &space,
        &scope,
        &task.trigger_message_id,
        effective_ext.as_deref(),
        None,
        requester_mention.as_ref(),
        &idempotency_base,
        &candidate_text,
        now_ms,
    )
    .await;

    match send_res {
        Err(
            ref err @ (ChunkSendError::DriverUnavailable | ChunkSendError::WriteGateBlocked(_)),
        ) => {
            tracing::warn!(
                ws,
                task_id = %task.id,
                item_id,
                reason = ?err,
                "scope background task terminal delivery diverted to approval draft"
            );
            let _ = persist_scope_draft(
                ch,
                ws,
                connection_id,
                &space,
                &scope,
                &task.trigger_message_id,
                effective_ext,
                &draft_op_id,
                &candidate_text,
                now_ms,
            )?;
            let won_cas = close_task_and_binding(
                ch,
                ws,
                &task.id,
                item_id,
                target_status,
                stage,
                &summary_hash,
                diag_seq,
                now_ms,
            )?;
            drop(settling_guard);
            if won_cas {
                rt.notify_incoming(ws, &task.scope_hash);
            }
            return Ok(());
        }
        Err(ChunkSendError::SendFailed(err)) => {
            tracing::warn!(
                ws,
                task_id = %task.id,
                item_id,
                "scope background task terminal delivery failed transiently; leaving running for retry: {err}"
            );
            return Ok(());
        }
        Ok(_) => {}
    }

    let won_cas = close_task_and_binding(
        ch,
        ws,
        &task.id,
        item_id,
        target_status,
        stage,
        &summary_hash,
        diag_seq,
        now_ms,
    )?;
    if !won_cas {
        return Ok(());
    }

    if is_human_requester {
        if space.connection_id == connection_id {
            ch.react_append_finish(&task.trigger_message_id, finish_reaction)
                .await;
        } else {
            tracing::debug!(
                ws,
                space_id = %space.id,
                scope_conn = connection_id,
                space_conn = %space.connection_id,
                message_id = %task.trigger_message_id,
                "skipping terminal task finish reaction because space.connection_id differs from scope.connection_id"
            );
        }
    }

    let latest_scope = ch
        .store()
        .read(|r| conversation_scopes::get(r, ws, &task.scope_hash))?;
    if let Some(live) = latest_scope
        && live.effective_state() == ScopeState::Open
        && live.generation == task.generation
    {
        let brief = truncate_chars(
            if raw_body.trim().is_empty() {
                title
            } else {
                &raw_body
            },
            MAX_REINJECT_BRIEF_CHARS,
        );
        let quoted_brief = steve_modules::outbound::quote_untrusted(&brief);
        let entry = format!(
            "- [background task {} {}] {}",
            task.ref_code, status_word, quoted_brief
        );
        rt.push_pending_task_summary(ws, &task.scope_hash, task.generation, entry);
    }
    drop(settling_guard);
    rt.notify_incoming(ws, &task.scope_hash);
    Ok(())
}

impl ScopeRuntime {
    /// Entry point invoked by the direct `steve_scope_spawn_task` MCP tool for an active persistent
    /// IM conversation scope session.
    #[allow(clippy::too_many_arguments)]
    pub async fn scope_spawn_task(
        &self,
        ch: &Channels,
        core: Arc<dyn Core>,
        ws: &str,
        scope_hash: &str,
        expected_generation: i64,
        session_id: &str,
        propose: bool,
        req: ScopeSpawnTaskRequest,
        now_ms: i64,
    ) -> Result<ScopeSpawnTaskOutcome, ScopeSpawnCallError> {
        type LoadedSpawnContext = (ConversationScope, String, Option<String>, Option<String>);
        enum SpawnLookup {
            Ready(Box<LoadedSpawnContext>),
            PromotedResearch,
            Unavailable,
        }
        let loaded = ch
            .store()
            .read(|r| -> steve_store::Result<SpawnLookup> {
                match conversation_scopes::validate_live_scope_session_in(r, ws, session_id)? {
                    LiveScopeSessionState::Active {
                        role: ScopeSessionRole::PromotedResearch { .. },
                        ..
                    } => return Ok(SpawnLookup::PromotedResearch),
                    LiveScopeSessionState::Active {
                        binding,
                        role: ScopeSessionRole::Foreground,
                        ..
                    } if binding.scope_hash == scope_hash
                        && binding.generation == expected_generation => {}
                    LiveScopeSessionState::Active { .. }
                    | LiveScopeSessionState::Denied { .. }
                    | LiveScopeSessionState::NotScope => return Ok(SpawnLookup::Unavailable),
                }
                let Some(scope) = conversation_scopes::get(r, ws, scope_hash)? else {
                    return Ok(SpawnLookup::Unavailable);
                };
                if scope.effective_state() != ScopeState::Open
                    || scope.generation != expected_generation
                {
                    return Ok(SpawnLookup::Unavailable);
                }
                let running = conversation_scopes::list_turns_by_scope_status(
                    r,
                    ws,
                    scope_hash,
                    TurnStatus::Running,
                    Some(expected_generation),
                    1,
                )?;
                let Some(turn) = running.into_iter().next() else {
                    return Ok(SpawnLookup::Unavailable);
                };
                let owns_foreground = scope.active_session_id.as_deref() == Some(session_id)
                    || (scope.active_session_id.is_none()
                        && self.is_turn_dispatching(ws, scope_hash, &turn.id));
                if !owns_foreground {
                    return Ok(SpawnLookup::Unavailable);
                }
                let stored = ingress::stored(r, &turn.trigger_message_id)?;
                let ext = turn
                    .trigger_external_id
                    .or_else(|| stored.as_ref().map(|m| m.external_id.clone()));
                let reply_to = stored.and_then(|m| m.reply_to_message_id);
                Ok(SpawnLookup::Ready(Box::new((
                    scope,
                    turn.trigger_message_id,
                    ext,
                    reply_to,
                ))))
            })
            .map_err(|e| {
                ScopeSpawnCallError::Message(format!("Failed to load scope state: {e}"))
            })?;
        let (scope, trigger_message_id, trigger_external_id, reply_to_message_id) = match loaded {
            SpawnLookup::Ready(ctx) => *ctx,
            SpawnLookup::PromotedResearch => {
                return Err(ScopeSpawnCallError::PromotedResearchForbidden);
            }
            SpawnLookup::Unavailable => {
                return Err(ScopeSpawnCallError::Message(
                    "Conversation scope is no longer open on this generation or has no running turn."
                        .to_string(),
                ));
            }
        };
        let Some(connection_id) = scope.connection_id.clone() else {
            return Err(ScopeSpawnCallError::Message(
                "Conversation scope has no bound channel connection.".to_string(),
            ));
        };
        let created = spawn_and_bind_scope_task(
            ch,
            core,
            ws,
            &scope,
            &connection_id,
            &trigger_message_id,
            trigger_external_id.as_deref(),
            None,
            reply_to_message_id.as_deref(),
            &req.prompt,
            req.bot,
            req.project,
            req.title,
            ScopeTaskOrigin::Explicit,
            propose,
            now_ms,
        )
        .await
        .map_err(|err| ScopeSpawnCallError::Message(err.to_string()))?;
        super::record_route("item", "explicit");
        Ok(match created {
            ScopeTaskCreated::Started {
                task,
                item_id,
                title,
            } => ScopeSpawnTaskOutcome::Started {
                ref_code: task.ref_code,
                item_id,
                title,
            },
            ScopeTaskCreated::Proposed { item_id, title } => {
                ScopeSpawnTaskOutcome::Proposed { item_id, title }
            }
        })
    }
}
