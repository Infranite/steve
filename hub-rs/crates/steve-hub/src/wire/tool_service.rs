//! Steve's tools, independent of any tool protocol: the Steve tools (steve-mcp), the modules' tools
//! (`mcp_extra`), the remote agents' and the library MCP servers' tools a session's Bot uses, in one
//! registry ([`tool_registry`]), listed (the core and the Bot's pins) and run for one session. The Hub's MCP
//! endpoint is one way to reach them (for harnesses the in-process runner starts); a Node's
//! `tool.call` is the other. Both get the same definitions, checks and texts.

use futures::FutureExt;
use std::sync::Arc;

use serde_json::{Value, json};
use steve_modules::caps::tools::{CALL, SEARCH};
use steve_node_api::ToolDescriptor;

use super::core::CoreMcp;
use super::mcp_extra::{self, Extra};
use super::tool_registry::{self, Registry, Source};

pub struct ToolService {
    pub mcp: Arc<CoreMcp>,
    pub extra: Extra,
}

pub(super) const SCOPE_SEND: &str = "steve_scope_send";
pub(super) const SCOPE_SPAWN_TASK: &str = "steve_scope_spawn_task";

fn scope_send_tool() -> ToolDescriptor {
    ToolDescriptor {
        name: SCOPE_SEND.into(),
        description: "Send a mid-turn progress update, notice, or explicit final reply to the current conversation scope thread. For short single-part replies, finish the turn normally instead of calling this tool; call steve_scope_send only for multi-step progress or explicit mid-turn messages.".into(),
        input_schema: json!({
            "type": "object",
            "properties": {
                "text": {
                    "type": "string",
                    "description": "Non-empty message body to send to the scope thread."
                },
                "kind": {
                    "type": "string",
                    "enum": ["reply", "milestone", "notice"],
                    "description": "Message category (default: reply)."
                },
                "is_final": {
                    "type": "boolean",
                    "description": "Set true when delivering the turn's final message so turn end does not resend."
                },
                "mention_requester": {
                    "type": "boolean",
                    "description": "Mention the triggering human requester on chunk 1 when permitted."
                }
            },
            "required": ["text"],
            "additionalProperties": false
        }),
        read_only: false,
        annotations: Value::Null,
    }
}

fn scope_spawn_task_tool() -> ToolDescriptor {
    ToolDescriptor {
        name: SCOPE_SPAWN_TASK.into(),
        description: "Start a background task item attached to the current conversation scope. In external or unknown-audience scopes this creates an owner-approval proposal instead of launching workspace execution directly.".into(),
        input_schema: json!({
            "type": "object",
            "properties": {
                "prompt": {
                    "type": "string",
                    "maxLength": steve_types::MAX_TASK_PROMPT_CHARS,
                    "description": "Task instructions for the background item (at most 2000 characters)."
                },
                "bot": {
                    "type": "string",
                    "description": "Optional target bot identifier in the same workspace."
                },
                "project": {
                    "type": "string",
                    "description": "Optional target project identifier."
                },
                "title": {
                    "type": "string",
                    "description": "Optional short title for the background item."
                }
            },
            "required": ["prompt"],
            "additionalProperties": false
        }),
        read_only: false,
        annotations: Value::Null,
    }
}

fn scope_direct_descriptors(
    tier: steve_types::CommandToolTier,
    role: &steve_store::conversation_scopes::ScopeSessionRole,
) -> Vec<ToolDescriptor> {
    let mut out = vec![scope_send_tool()];
    if tier == steve_types::CommandToolTier::FullReadOnly
        && matches!(
            role,
            steve_store::conversation_scopes::ScopeSessionRole::Foreground
        )
    {
        out.push(scope_spawn_task_tool());
    }
    out
}

/// Tools the agent only reads with (they change nothing).
pub(super) const READ_ONLY: &[&str] = &[
    super::diagnostics::TOOL,
    "steve_items_search",
    "steve_item_read",
    "steve_event_get",
    "steve_knowledge_search",
    "steve_knowledge_read",
    steve_knowledge::steward::LIST,
    steve_digest::tools::READ,
    steve_digest::tools::REPORT,
    steve_digest::tools::MATTERS,
    steve_digest::tools::MATTER,
    steve_digest::todo_tools::LIST,
    "steve_contacts_find",
    "steve_contact_get",
    "steve_im_read",
    "steve_sessions_list",
    "steve_whois",
    "steve_person_holdings",
    "steve_secret_list",
    "steve_github_status",
    "steve_github_ci_log",
    "steve_mail_thread",
    "steve_mail_attachment",
    steve_calendar::tools::AGENDA,
    steve_calendar::tools::SEARCH,
    steve_calendar::tools::GET,
    steve_calendar::tools::FIND_TIME,
    "steve_proposals_search",
];

/// The most a tool's text may take once JSON-escaped: its answer to a Node goes in one frame
/// ([`steve_node_wire::envelope::MAX_FRAME`]), and the envelope around it needs the rest.
pub const RESULT_CAP: usize = steve_node_wire::envelope::BULK_CAP;

/// `text` as it fits in one answer: unchanged when it does, else its beginning and a note of what
/// was cut and how to get the rest. Any tool's result, so that none fails only for its size.
pub fn bound_result(tool: &str, text: String) -> String {
    bound_to(tool, text, RESULT_CAP)
}

fn bound_to(tool: &str, text: String, cap: usize) -> String {
    let escaped = |c: char| match c {
        '"' | '\\' | '\n' | '\r' | '\t' | '\u{8}' | '\u{c}' => 2,
        c if (c as u32) < 0x20 => 6,
        c => c.len_utf8(),
    };
    let size: usize = text.chars().map(escaped).sum();
    if size <= cap {
        return text;
    }
    let note = |kept: usize| {
        format!(
            "\n\n[Steve cut this {tool} result: it was {} bytes, more than the {cap} one tool \
             result may carry; only the first {kept} bytes are above. To read the rest, call {tool} \
             again for less at a time: a narrower query, a smaller limit or page, or one id or \
             field at a time.]",
            text.len()
        )
    };
    // the note's own size, with room for the numbers in it
    let room = cap.saturating_sub(note(text.len()).chars().map(escaped).sum::<usize>() + 16);
    let (mut used, mut end) = (0, 0);
    for (i, c) in text.char_indices() {
        used += escaped(c);
        if used > room {
            break;
        }
        end = i + c.len_utf8();
    }
    let mut out = text[..end].to_string();
    out.push_str(&note(end));
    out
}

/// How much of the library a registry needs: the servers a session lists (its Bot pinned them), or
/// every server it can use (a search, a call by name).
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Reach<'a> {
    Listed,
    All,
    Tool(&'a str),
}

/// A listing waits this long for a pinned server it has never listed; a search or call for any.
const LIST_WAIT: std::time::Duration = std::time::Duration::from_secs(20);
const SEARCH_WAIT: std::time::Duration = std::time::Duration::from_secs(45);

pub fn builtin_catalog() -> Vec<ToolDescriptor> {
    super::tool_families::catalog(raw_builtin_catalog())
}

/// Read-only built-in tools that strictly require an active item or session (`cx.item_id` or
/// `cx.session_id`). Item-less `/a` research runs omit them instead of fabricating fake sessions.
const SESSION_ONLY_READ_TOOLS: &[&str] = &[
    "steve_event_get",
    steve_digest::tools::READ,
    steve_digest::tools::REPORT,
    "steve_matters",
    steve_digest::tools::MATTERS,
    steve_digest::tools::MATTER,
    "steve_github_read",
    "steve_github_status",
    "steve_github_ci_log",
    "steve_mail_read",
    "steve_mail_thread",
    "steve_mail_attachment",
];

/// Read-only discovery registry for owner `/a` command research runs (excludes write, `as_you`,
/// session/item-only, A2A, and library MCP tools; gates `steve_calendar_*` and `steve_secret_list`).
pub(super) async fn research_registry(
    x: &Extra,
    scope: &steve_channels::conversations::CommandToolScope,
) -> Registry {
    let descriptors: Vec<ToolDescriptor> = super::tool_families::catalog(raw_builtin_catalog())
        .into_iter()
        .filter(|t| t.read_only)
        .filter(|t| !SESSION_ONLY_READ_TOOLS.contains(&t.name.as_str()))
        .filter(|t| t.name != super::diagnostics::TOOL)
        .filter(|t| scope.has_cal_read || !steve_calendar::tools::handles(&t.name))
        .filter(|t| scope.owner_only || t.name != "steve_secret_list")
        .collect();
    let mut entries = tool_registry::steve_entries(descriptors);
    let caller = steve_modules::Caller {
        ws: scope.ws.clone(),
        me: scope.user_id.clone(),
    };
    match x.tools.channels.connector_tools(&caller).await {
        Ok(tools) => entries.extend(
            tools
                .into_iter()
                .filter(|t| t.operation.read_only() && !t.operation.as_you())
                .map(tool_registry::connector_entry),
        ),
        Err(e) => tracing::warn!(space = %scope.space_id, "research connector catalog: {e}"),
    }
    Registry {
        entries,
        listed: vec![],
        unreachable: vec![],
    }
}

/// Re-authorizes a cached Node ledger `steve_tool_call` built-in target for an `/a` run.
pub(super) fn authorize_cached_research_builtin(
    name: &str,
    args: &Value,
    scope: &steve_channels::conversations::CommandToolScope,
    is_main: bool,
    was_owner_marked: bool,
    is_own_reader: bool,
) -> bool {
    if super::tool_families::canonical(name) != name || SESSION_ONLY_READ_TOOLS.contains(&name) {
        return false;
    }
    let raw = raw_builtin_catalog();
    let Ok(resolved) = super::tool_families::resolve(name, args, &raw) else {
        return false;
    };
    let target = resolved.as_ref().map(|(n, _)| *n).unwrap_or(name);
    if !READ_ONLY.contains(&target) || SESSION_ONLY_READ_TOOLS.contains(&target) {
        return false;
    }
    if target == "steve_secret_list" && !scope.owner_only {
        return false;
    }
    if target == super::diagnostics::TOOL || steve_calendar::tools::handles(target) {
        return false;
    }
    if matches!(
        target,
        super::research_mcp::SESSIONS_LIST
            | super::research_mcp::BOTS_LIST
            | super::research_mcp::NODES_LIST
    ) {
        return is_own_reader;
    }
    if !is_main
        && matches!(
            target,
            steve_knowledge::tools::SEARCH
                | steve_knowledge::tools::READ
                | steve_knowledge::steward::LIST
        )
    {
        return is_own_reader && scope.owner_only;
    }
    if !is_main
        && matches!(
            target,
            super::research_mcp::ITEMS_SEARCH | super::research_mcp::ITEM_READ
        )
    {
        return !was_owner_marked || is_own_reader;
    }
    true
}

/// Runs one read-only built-in tool for an owner `/a` research turn through `steve_tool_call`.
pub(super) async fn call_research_builtin(
    x: &Extra,
    run: &steve_store::ThreadTask,
    scope: &steve_channels::conversations::CommandToolScope,
    name: &str,
    args: Value,
    owner: &str,
) -> Result<String, String> {
    if super::tool_families::canonical(name) != name || SESSION_ONLY_READ_TOOLS.contains(&name) {
        return Err(super::research_mcp::REFUSED.into());
    }
    let raw = raw_builtin_catalog();
    let resolved = super::tool_families::resolve(name, &args, &raw)?;
    let (target, forwarded) = resolved
        .as_ref()
        .map(|(n, a)| (*n, a.clone()))
        .unwrap_or((name, args.clone()));
    if !READ_ONLY.contains(&target) || SESSION_ONLY_READ_TOOLS.contains(&target) {
        return Err(super::research_mcp::REFUSED.into());
    }
    if target == "steve_secret_list" && !scope.owner_only {
        return Err(super::research_mcp::REFUSED.into());
    }
    if target == super::diagnostics::TOOL {
        return Err(format!("Call {target} directly instead of through {CALL}."));
    }
    if steve_calendar::tools::handles(target) {
        return Err(if scope.has_cal_read {
            format!("Call {target} directly instead of through {CALL}.")
        } else {
            super::research_mcp::REFUSED.into()
        });
    }
    if let Some(t) = raw.iter().find(|t| t.name == target) {
        check_args(target, &t.input_schema, &forwarded)?;
    }
    if matches!(
        target,
        super::research_mcp::ITEMS_SEARCH
            | super::research_mcp::ITEM_READ
            | super::research_mcp::SESSIONS_LIST
            | steve_knowledge::tools::SEARCH
            | steve_knowledge::tools::READ
            | steve_channels::im_mcp::READ
    ) {
        return super::research_mcp::call_builtin_direct(x, run, scope, target, &forwarded, owner)
            .await;
    }
    let cx = steve_modules::contacts::mcp::McpCx {
        ws: scope.ws.clone(),
        user: scope.user_id.clone(),
        bot_id: "steve".into(),
        item_id: None,
        session_id: None,
        ..Default::default()
    };
    match target {
        steve_knowledge::steward::LIST => {
            let mem_cx = steve_modules::contacts::mcp::McpCx {
                user: if scope.owner_only {
                    scope.user_id.clone()
                } else {
                    String::new()
                },
                ..cx
            };
            steve_knowledge::tools::call(&x.modules, &x.kb, &mem_cx, target, &forwarded).await
        }
        steve_digest::todo_tools::LIST => {
            steve_digest::todo_tools::call(&x.modules, &cx, target, &forwarded).await
        }
        "steve_contacts_find" | "steve_whois" | "steve_person_holdings" => {
            steve_modules::contacts::mcp::call(&x.modules, &x.ports, &cx, target, &forwarded).await
        }
        "steve_secret_list" => {
            let ucx = steve_modules::vault::UseCx::from(&cx);
            steve_modules::vault::mcp::call(&x.tools.uses, &ucx, target, &forwarded)
                .await
                .map(|o| o.text)
        }
        _ => Err(super::research_mcp::REFUSED.into()),
    }
}

/// Every operation's own contract, as the families dispatch to them.
pub(super) fn raw_builtin_catalog() -> Vec<ToolDescriptor> {
    let mut out: Vec<ToolDescriptor> = steve_mcp::tools::list()
        .into_iter()
        .map(|t| ToolDescriptor {
            read_only: READ_ONLY.contains(&t.name.as_ref()),
            annotations: serde_json::Value::Null,
            name: t.name.to_string(),
            description: t.description.map(|d| d.to_string()).unwrap_or_default(),
            input_schema: Value::Object((*t.input_schema).clone()),
        })
        .collect();
    out.extend(mcp_extra::module_tools().into_iter().map(|t| {
        let name = t["name"].as_str().unwrap_or_default().to_string();
        ToolDescriptor {
            read_only: READ_ONLY.contains(&name.as_str()),
            annotations: serde_json::Value::Null,
            name,
            description: t["description"].as_str().unwrap_or_default().to_string(),
            input_schema: t["inputSchema"].clone(),
        }
    }));
    out
}

impl ToolService {
    /// Every built-in tool, in the order the MCP endpoint lists them.
    pub fn catalog(&self) -> Vec<ToolDescriptor> {
        super::tool_families::catalog(raw_builtin_catalog())
    }

    /// Use the same recorded session principal and live membership check as ordinary module tools.
    /// Neither a later item requester edit nor an owner audit may lend personal connector access.
    async fn connector_caller(
        &self,
        s: &steve_store::Session,
    ) -> Result<steve_modules::Caller, String> {
        let (store, sid, ws) = (self.mcp.store.clone(), s.id.clone(), s.workspace_id.clone());
        tokio::task::spawn_blocking(move || {
            let current = store
                .sessions()
                .get(&sid)
                .map_err(|e| e.to_string())?
                .filter(|row| row.workspace_id == ws && row.status != "ended")
                .ok_or_else(|| "Connector session no longer exists".to_string())?;
            store
                .read(|c| {
                    let (session_ws, principal) = super::principal::of_session(c, &current.id)?
                        .filter(|(session_ws, _)| session_ws == &ws)
                        .ok_or(steve_modules::ApiError::Unauthenticated)?;
                    let principal = super::principal::resolve(c, &session_ws, principal.user())?;
                    let user = principal
                        .user()
                        .ok_or(steve_modules::ApiError::Unauthenticated)?;
                    Ok(steve_modules::Caller {
                        ws: session_ws,
                        me: user.to_string(),
                    })
                })
                .map_err(|e: steve_modules::ApiError| e.to_string())
        })
        .await
        .map_err(|e| e.to_string())?
    }

    async fn scope_session_state(
        &self,
        s: &steve_store::Session,
    ) -> Result<steve_store::conversation_scopes::LiveScopeSessionState, &'static str> {
        let (store, ws, sid) = (self.mcp.store.clone(), s.workspace_id.clone(), s.id.clone());
        let allow_cross_source = self
            .extra
            .tools
            .channels
            .allow_external_command_cross_source_tools();
        let mut state = tokio::task::spawn_blocking(move || {
            steve_store::conversation_scopes::validate_live_scope_session(&store, &ws, &sid)
        })
        .await
        .map_err(|_| "scope_validation_join_failed")?
        .map_err(|_| "scope_validation_store_error")?;
        if let steve_store::conversation_scopes::LiveScopeSessionState::Active {
            effective_tool_scope,
            ..
        } = &mut state
            && !allow_cross_source
            && effective_tool_scope.external_or_unknown
        {
            effective_tool_scope.tier = steve_types::CommandToolTier::SpaceOnly;
        }
        Ok(state)
    }

    async fn scope_registry(
        &self,
        scope: &steve_types::CommandToolScope,
        role: &steve_store::conversation_scopes::ScopeSessionRole,
    ) -> Registry {
        let mut direct_descriptors = super::research_mcp::im_descriptors();
        direct_descriptors.extend(scope_direct_descriptors(scope.tier, role));
        let im_entries = tool_registry::steve_entries(direct_descriptors.clone());
        if scope.tier == steve_types::CommandToolTier::SpaceOnly {
            let listed = im_entries.iter().map(|e| e.name.clone()).collect();
            return Registry {
                entries: im_entries,
                listed,
                unreachable: vec![],
            };
        }
        let mut r = research_registry(&self.extra, scope).await;
        let mut entries = im_entries;
        entries.extend(tool_registry::steve_entries(vec![
            tool_registry::search_tool(),
            tool_registry::call_tool(),
        ]));
        for entry in r.entries {
            if !entries.iter().any(|existing| existing.name == entry.name) {
                entries.push(entry);
            }
        }
        let mut listed: Vec<String> = direct_descriptors.into_iter().map(|d| d.name).collect();
        listed.push(SEARCH.to_string());
        listed.push(CALL.to_string());
        if scope.has_cal_read {
            for entry in &entries {
                if steve_calendar::tools::handles(&entry.name) && !listed.contains(&entry.name) {
                    listed.push(entry.name.clone());
                }
            }
        }
        r.entries = entries;
        r.listed = listed;
        r
    }

    async fn call_scope_tool(
        &self,
        s: steve_store::Session,
        binding: steve_store::conversation_scopes::ScopeSessionBinding,
        scope: steve_types::CommandToolScope,
        role: steve_store::conversation_scopes::ScopeSessionRole,
        name: &str,
        args: Value,
    ) -> Result<String, String> {
        match name {
            SCOPE_SEND => {
                check_args(SCOPE_SEND, &scope_send_tool().input_schema, &args)?;
                let req: steve_channels::scope_runtime::send::ScopeSendRequest =
                    serde_json::from_value(args).map_err(|e| format!("{SCOPE_SEND}: {e}"))?;
                let channels = &self.extra.tools.channels;
                let Some(scope_rt) = channels.scope_runtime() else {
                    return Err("Conversation scope runtime is not wired.".into());
                };
                let observation =
                    super::diagnostics::ToolObservation::new(&self.mcp.store, &s, name);
                observation
                    .run(async {
                        let out = match &role {
                            steve_store::conversation_scopes::ScopeSessionRole::Foreground => {
                                scope_rt
                                    .scope_send(
                                        channels,
                                        &s.workspace_id,
                                        &binding.scope_hash,
                                        binding.generation,
                                        req,
                                        channels.now(),
                                    )
                                    .await?
                            }
                            steve_store::conversation_scopes::ScopeSessionRole::PromotedResearch {
                                task_id,
                                ..
                            } => {
                                scope_rt
                                    .scope_send_for_promoted_task(
                                        channels,
                                        &s.workspace_id,
                                        &binding.scope_hash,
                                        task_id,
                                        req,
                                        channels.now(),
                                    )
                                    .await?
                            }
                        };
                        serde_json::to_string(&out).map_err(|e| format!("{SCOPE_SEND}: {e}"))
                    })
                    .await
            }
            SCOPE_SPAWN_TASK => {
                if matches!(
                    role,
                    steve_store::conversation_scopes::ScopeSessionRole::PromotedResearch { .. }
                ) {
                    metrics::counter!(
                        "steve_security_refusals_total",
                        "boundary" => "scope_tool",
                        "reason" => "promoted_research_spawn_forbidden"
                    )
                    .increment(1);
                    return Err(super::research_mcp::REFUSED.into());
                }
                if scope.tier == steve_types::CommandToolTier::SpaceOnly {
                    metrics::counter!(
                        "steve_security_refusals_total",
                        "boundary" => "scope_tool",
                        "reason" => "space_only_spawn_denied"
                    )
                    .increment(1);
                    return Err(super::research_mcp::REFUSED.into());
                }
                check_args(
                    SCOPE_SPAWN_TASK,
                    &scope_spawn_task_tool().input_schema,
                    &args,
                )?;
                let req: steve_channels::scope_runtime::tasks::ScopeSpawnTaskRequest =
                    serde_json::from_value(args).map_err(|e| format!("{SCOPE_SPAWN_TASK}: {e}"))?;
                let channels = &self.extra.tools.channels;
                let Some(scope_rt) = channels.scope_runtime() else {
                    return Err("Conversation scope runtime is not wired.".into());
                };
                let Some(core) = channels.flow_core() else {
                    return Err("Conversation scope core is not wired.".into());
                };
                // Force approval proposals in external/unknown scopes; only owner-only or
                // verified internal full-read-only scopes launch execution directly.
                let propose = scope.external_or_unknown
                    || !(scope.owner_only
                        || scope.boundary == steve_types::CommandBoundary::Internal);
                let observation =
                    super::diagnostics::ToolObservation::new(&self.mcp.store, &s, name);
                observation
                    .run(async {
                        let out = scope_rt
                            .scope_spawn_task(
                                channels,
                                core,
                                &s.workspace_id,
                                &binding.scope_hash,
                                binding.generation,
                                propose,
                                req,
                                channels.now(),
                            )
                            .await?;
                        serde_json::to_string(&out).map_err(|e| format!("{SCOPE_SPAWN_TASK}: {e}"))
                    })
                    .await
            }
            SEARCH => {
                if scope.tier == steve_types::CommandToolTier::SpaceOnly {
                    return Err(super::research_mcp::REFUSED.into());
                }
                check_args(SEARCH, &tool_registry::search_tool().input_schema, &args)?;
                let observation =
                    super::diagnostics::ToolObservation::new(&self.mcp.store, &s, name);
                observation.run(self.search(s.clone(), args)).await
            }
            CALL => {
                if scope.tier == steve_types::CommandToolTier::SpaceOnly {
                    return Err(super::research_mcp::REFUSED.into());
                }
                check_args(CALL, &tool_registry::call_tool().input_schema, &args)?;
                let inner = args["name"].as_str().unwrap_or_default().trim().to_string();
                if inner.is_empty() {
                    return Err(format!(
                        "{CALL} needs `name`: the tool to run (find it with {SEARCH})."
                    ));
                }
                if inner == CALL
                    || inner == SEARCH
                    || inner == SCOPE_SEND
                    || inner == SCOPE_SPAWN_TASK
                {
                    return Err(format!("Call {inner} directly, not through {CALL}."));
                }
                let inner_args = match &args["arguments"] {
                    Value::Null => json!({}),
                    v => v.clone(),
                };
                let observation =
                    super::diagnostics::ToolObservation::new(&self.mcp.store, &s, &inner);
                observation
                    .run(self.call_scope_read_tool(
                        &s, &binding, &scope, &role, &inner, inner_args, true,
                    ))
                    .await
            }
            _ => {
                let observation =
                    super::diagnostics::ToolObservation::new(&self.mcp.store, &s, name);
                observation
                    .run(self.call_scope_read_tool(&s, &binding, &scope, &role, name, args, false))
                    .await
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn call_scope_read_tool(
        &self,
        s: &steve_store::Session,
        binding: &steve_store::conversation_scopes::ScopeSessionBinding,
        scope: &steve_types::CommandToolScope,
        role: &steve_store::conversation_scopes::ScopeSessionRole,
        name: &str,
        args: Value,
        checked: bool,
    ) -> Result<String, String> {
        let (tool_label, source_tag, output) = if steve_channels::im_conv_mcp::handles(name) {
            if checked
                && let Some(desc) = super::research_mcp::im_descriptors()
                    .into_iter()
                    .find(|d| d.name == name)
            {
                check_args(name, &desc.input_schema, &args)?;
            }
            let im_scope = steve_channels::im_conv_mcp::Scope {
                ws: scope.ws.clone(),
                space_id: scope.space_id.clone(),
                owner_only: scope.owner_only,
                viewer_user: Some(scope.user_id.clone()),
            };
            let text = steve_channels::im_conv_mcp::call(
                &self.extra.tools.channels,
                &im_scope,
                name,
                &args,
            )
            .await
            .map(|answer| answer.text_only())?;
            (name.to_string(), "im_conv", text)
        } else {
            if scope.tier == steve_types::CommandToolTier::SpaceOnly {
                return Err(super::research_mcp::REFUSED.into());
            }
            if super::tool_families::canonical(name) != name
                || SESSION_ONLY_READ_TOOLS.contains(&name)
            {
                return Err(super::research_mcp::REFUSED.into());
            }
            let raw = raw_builtin_catalog();
            let resolved = super::tool_families::resolve(name, &args, &raw)?;
            let (target, forwarded) = resolved
                .as_ref()
                .map(|(n, a)| (*n, a.clone()))
                .unwrap_or((name, args.clone()));
            if let Some(desc) = raw.iter().find(|t| t.name == target) {
                if !READ_ONLY.contains(&target)
                    || SESSION_ONLY_READ_TOOLS.contains(&target)
                    || target == super::diagnostics::TOOL
                {
                    return Err(super::research_mcp::REFUSED.into());
                }
                if target == "steve_secret_list" && !scope.owner_only {
                    return Err(super::research_mcp::REFUSED.into());
                }
                if steve_calendar::tools::handles(target) && !scope.has_cal_read {
                    return Err(super::research_mcp::REFUSED.into());
                }
                check_args(target, &desc.input_schema, &forwarded)?;
                let cx = steve_modules::contacts::mcp::McpCx {
                    ws: scope.ws.clone(),
                    user: scope.user_id.clone(),
                    bot_id: s.bot_id.clone().unwrap_or_else(|| "steve".into()),
                    item_id: None,
                    session_id: None,
                    ..Default::default()
                };
                let (source_tag, text) = match target {
                    t if steve_calendar::tools::handles(t) => {
                        let mut allowed_connections = std::collections::HashSet::new();
                        allowed_connections.insert(scope.connection_id.clone());
                        let cal_scope = steve_calendar::tools::CalendarReadScope {
                            allowed_connections: Some(allowed_connections),
                            allow_other_people: false,
                        };
                        let out = steve_calendar::tools::call_scoped(
                            &self.extra.tools.calendar,
                            &cx,
                            &cal_scope,
                            t,
                            &forwarded,
                        )
                        .await?;
                        ("calendar", out)
                    }
                    steve_channels::im_mcp::READ => {
                        let out = steve_channels::im_mcp::call(
                            &self.extra.tools.channels,
                            &cx,
                            target,
                            &forwarded,
                        )
                        .await
                        .map(|text| bound_result(target, text))?;
                        ("steve", out)
                    }
                    steve_knowledge::tools::SEARCH
                    | steve_knowledge::tools::READ
                    | steve_knowledge::steward::LIST => {
                        let mem_cx = steve_modules::contacts::mcp::McpCx {
                            user: if scope.owner_only {
                                scope.user_id.clone()
                            } else {
                                String::new()
                            },
                            ..cx
                        };
                        let out = steve_knowledge::tools::call(
                            &self.extra.modules,
                            &self.extra.kb,
                            &mem_cx,
                            target,
                            &forwarded,
                        )
                        .await?;
                        ("steve", out)
                    }
                    super::research_mcp::ITEMS_SEARCH => {
                        let store = self.extra.store.clone();
                        let ws = scope.ws.clone();
                        let query = forwarded["query"].as_str().unwrap_or("").to_string();
                        let out = tokio::task::spawn_blocking(move || {
                            super::research_mcp::items_search(
                                &store,
                                &ws,
                                &super::research_mcp::ItemScope::All,
                                &query,
                            )
                        })
                        .await
                        .map_err(|e| e.to_string())??;
                        ("steve", out)
                    }
                    super::research_mcp::ITEM_READ => {
                        let store = self.extra.store.clone();
                        let ws = scope.ws.clone();
                        let id = forwarded["id"].as_str().unwrap_or("").to_string();
                        let out = tokio::task::spawn_blocking(move || {
                            super::research_mcp::item_read(
                                &store,
                                &ws,
                                &super::research_mcp::ItemScope::All,
                                &id,
                            )
                        })
                        .await
                        .map_err(|e| e.to_string())??;
                        ("steve", out)
                    }
                    super::research_mcp::SESSIONS_LIST => {
                        let store = self.extra.store.clone();
                        let ws = scope.ws.clone();
                        let all = forwarded["all"].as_bool().unwrap_or(false);
                        let out = tokio::task::spawn_blocking(move || {
                            super::research_mcp::sessions_list(&store, &ws, all)
                        })
                        .await
                        .map_err(|e| e.to_string())??;
                        ("steve", out)
                    }
                    super::research_mcp::BOTS_LIST => {
                        let store = self.extra.store.clone();
                        let ws = scope.ws.clone();
                        let uid = scope.user_id.clone();
                        let out = tokio::task::spawn_blocking(move || {
                            let joinable_owner = store
                                .read(|r| {
                                    Ok::<_, steve_store::StoreError>(
                                        steve_store::Members::new(r)
                                            .is_owner(&ws, &uid)?
                                            .then_some(uid),
                                    )
                                })
                                .map_err(|e| e.to_string())?;
                            let resp = super::research_mcp::bots_list(
                                &store,
                                &ws,
                                joinable_owner.as_deref(),
                            )?;
                            serde_json::to_string(&resp).map_err(|e| e.to_string())
                        })
                        .await
                        .map_err(|e| e.to_string())??;
                        ("steve", out)
                    }
                    super::research_mcp::NODES_LIST => {
                        let store = self.extra.store.clone();
                        let facts = self.extra.dispatch_facts.clone();
                        let ws = scope.ws.clone();
                        let out = tokio::task::spawn_blocking(move || {
                            let resp =
                                super::research_mcp::nodes_list(&store, facts.as_ref(), &ws)?;
                            serde_json::to_string(&resp).map_err(|e| e.to_string())
                        })
                        .await
                        .map_err(|e| e.to_string())??;
                        ("steve", out)
                    }
                    steve_digest::todo_tools::LIST => {
                        let out = steve_digest::todo_tools::call(
                            &self.extra.modules,
                            &cx,
                            target,
                            &forwarded,
                        )
                        .await?;
                        ("steve", out)
                    }
                    "steve_contacts_find" | "steve_whois" | "steve_person_holdings" => {
                        let out = steve_modules::contacts::mcp::call(
                            &self.extra.modules,
                            &self.extra.ports,
                            &cx,
                            target,
                            &forwarded,
                        )
                        .await?;
                        ("steve", out)
                    }
                    "steve_secret_list" => {
                        let ucx = steve_modules::vault::UseCx::from(&cx);
                        let out = steve_modules::vault::mcp::call(
                            &self.extra.tools.uses,
                            &ucx,
                            target,
                            &forwarded,
                        )
                        .await
                        .map(|o| o.text)?;
                        ("steve", out)
                    }
                    _ => return Err(super::research_mcp::REFUSED.into()),
                };
                (target.to_string(), source_tag, text)
            } else {
                let reg = research_registry(&self.extra, scope).await;
                let Some(entry) = reg.get(name).cloned() else {
                    return Err(super::research_mcp::REFUSED.into());
                };
                if !matches!(entry.source, Source::Connector { .. })
                    || !entry.read_only
                    || entry.as_you
                {
                    return Err(super::research_mcp::REFUSED.into());
                }
                check_args(name, &entry.input_schema, &args)?;
                let caller = steve_modules::Caller {
                    ws: scope.ws.clone(),
                    me: scope.user_id.clone(),
                };
                let key = uuid::Uuid::new_v4().to_string();
                let text = self
                    .extra
                    .tools
                    .channels
                    .connector_call(&caller, name, args, &key)
                    .await
                    .map(|v| v.to_string())?;
                (name.to_string(), "connector", text)
            }
        };

        // Persist N3 cumulative foreground KnowledgeUse before handing the read output back to the
        // model. A stale-generation conflict or store failure strictly withholds the output.
        let ntk =
            super::research_mcp::build_tool_knowledge(scope, &tool_label, source_tag, &output);
        let knowledge = steve_modules::outbound::KnowledgeUse {
            source_type: steve_channels::conversations::TOOL_RESULT_SOURCE_TYPE.to_string(),
            source_id: format!("{}:{}", binding.scope_hash, ntk.tool),
            source_label: ntk.source_label,
            level: if tool_label == "steve_secret_list" {
                steve_types::Level::Never
            } else {
                ntk.level
            },
            visibility: ntk.visibility.code(),
            text: ntk.text,
            seq: None,
        };
        let store = self.extra.store.clone();
        let ws = scope.ws.clone();
        let scope_hash = binding.scope_hash.clone();
        let generation = binding.generation;
        let now_ms = steve_store::now();
        match role {
            steve_store::conversation_scopes::ScopeSessionRole::Foreground => {
                let recorded = tokio::task::spawn_blocking(move || {
                    steve_channels::scope_runtime::disclosure::record_foreground_knowledge_entry(
                        &store,
                        &ws,
                        &scope_hash,
                        generation,
                        &knowledge,
                        now_ms,
                    )
                })
                .await;
                match recorded {
                    Ok(Ok(
                        steve_channels::scope_runtime::disclosure::ForegroundKnowledgeDecision::Continue
                        | steve_channels::scope_runtime::disclosure::ForegroundKnowledgeDecision::Truncated,
                    )) => {
                        self.count(s, vec![tool_label], 0, 1);
                        Ok(output)
                    }
                    Ok(Ok(
                        steve_channels::scope_runtime::disclosure::ForegroundKnowledgeDecision::AbortStaleGeneration,
                    )) => {
                        if let Some(scope_rt) = self.extra.tools.channels.scope_runtime() {
                            scope_rt.abort_stale_generation(
                                &scope.ws,
                                &binding.scope_hash,
                                binding.generation,
                            );
                        }
                        Err("Conversation scope generation changed; tool result withheld.".into())
                    }
                    Ok(Err(err)) => {
                        tracing::warn!(
                            session = %s.id,
                            scope_hash = %binding.scope_hash,
                            tool = %tool_label,
                            "failed to record foreground scope knowledge: {err}"
                        );
                        Err("Failed to record foreground disclosure knowledge; tool result withheld.".into())
                    }
                    Err(err) => {
                        tracing::warn!(
                            session = %s.id,
                            scope_hash = %binding.scope_hash,
                            tool = %tool_label,
                            "foreground scope knowledge task failed: {err}"
                        );
                        Err("Failed to record foreground disclosure knowledge; tool result withheld.".into())
                    }
                }
            }
            steve_store::conversation_scopes::ScopeSessionRole::PromotedResearch {
                task_id,
                ..
            } => {
                let task_id_owned = task_id.clone();
                let recorded = tokio::task::spawn_blocking(move || {
                    steve_channels::scope_runtime::disclosure::record_task_knowledge_entry(
                        &store,
                        &ws,
                        &task_id_owned,
                        &knowledge,
                        now_ms,
                    )
                })
                .await;
                match recorded {
                    Ok(Ok(
                        steve_channels::scope_runtime::disclosure::TaskKnowledgeDecision::Continue
                        | steve_channels::scope_runtime::disclosure::TaskKnowledgeDecision::Truncated,
                    )) => {
                        self.count(s, vec![tool_label], 0, 1);
                        Ok(output)
                    }
                    Ok(Ok(
                        steve_channels::scope_runtime::disclosure::TaskKnowledgeDecision::TaskNotRunning,
                    )) => Err(
                        "Promoted scope research task is no longer running; tool result withheld."
                            .into(),
                    ),
                    Ok(Err(err)) => {
                        tracing::warn!(
                            session = %s.id,
                            scope_hash = %binding.scope_hash,
                            task_id,
                            tool = %tool_label,
                            "failed to record task scope knowledge: {err}"
                        );
                        Err("Failed to record task disclosure knowledge; tool result withheld.".into())
                    }
                    Err(err) => {
                        tracing::warn!(
                            session = %s.id,
                            scope_hash = %binding.scope_hash,
                            task_id,
                            tool = %tool_label,
                            "task scope knowledge task failed: {err}"
                        );
                        Err("Failed to record task disclosure knowledge; tool result withheld.".into())
                    }
                }
            }
        }
    }

    /// Everything session `s` can call ([`tool_registry`]): the built-in tools with
    /// `steve_tools_search` and `steve_tool_call`, the remote agents and library MCP servers its Bot
    /// has switched on (`reach`: whose tools to list now), and what it lists.
    pub async fn registry(&self, s: &steve_store::Session, reach: Reach<'_>) -> Registry {
        match self.scope_session_state(s).await {
            Ok(steve_store::conversation_scopes::LiveScopeSessionState::NotScope) => {}
            Ok(steve_store::conversation_scopes::LiveScopeSessionState::Active {
                effective_tool_scope,
                role,
                ..
            }) => return self.scope_registry(&effective_tool_scope, &role).await,
            Ok(steve_store::conversation_scopes::LiveScopeSessionState::Denied { reason })
            | Err(reason) => {
                tracing::warn!(session = %s.id, reason, "denying scope session tool registry");
                return Registry {
                    entries: vec![],
                    listed: vec![],
                    unreachable: vec![],
                };
            }
        }
        let mut entries = tool_registry::steve_entries(self.catalog());
        entries.extend(tool_registry::steve_entries(vec![
            tool_registry::search_tool(),
            tool_registry::call_tool(),
        ]));
        let (pins, agents, servers, gh_extras) = self.registry_bindings(s).await;
        if let Ok(caller) = self.connector_caller(s).await {
            match self.extra.tools.channels.connector_tools(&caller).await {
                Ok(tools) => entries.extend(tools.into_iter().map(tool_registry::connector_entry)),
                Err(e) => tracing::warn!(session = %s.id, "connector catalog: {e}"),
            }
        }
        for a in &agents {
            entries.push(tool_registry::a2a_entry(
                &a.id,
                &a.name,
                &steve_modules::caps::a2a::tool(a),
            ));
        }
        let who = s.bot_id.clone().unwrap_or_else(|| "agent".into());
        let wanted = registry_servers(&servers, &pins, reach);
        let wait = if reach == Reach::Listed {
            LIST_WAIT
        } else {
            SEARCH_WAIT
        };
        let lists = futures::future::join_all(
            wanted
                .iter()
                .map(|x| self.extra.library.tools_within(x, &who, wait)),
        )
        .await;
        let mut unreachable = vec![];
        for (x, got) in wanted.iter().zip(lists) {
            match got {
                Ok(tools) => entries.extend(
                    tools
                        .iter()
                        .map(|t| tool_registry::mcp_entry(&x.id, &x.name, t)),
                ),
                Err(e) => unreachable.push((x.name.clone(), e)),
            }
        }
        let mut r = Registry {
            entries,
            listed: vec![],
            unreachable,
        };
        r.list_with_extras(&pins, gh_extras);
        r
    }

    /// Read the Bot's session capabilities, retaining the same logged empty fallback on failure.
    async fn registry_bindings(
        &self,
        s: &steve_store::Session,
    ) -> (
        Vec<steve_store::caps::tools::Pin>,
        Vec<steve_store::caps::a2a::Agent>,
        Vec<steve_store::caps::mcp::Server>,
        &'static [&'static str],
    ) {
        let (store, sid, bot, ws, item_id) = (
            self.mcp.store.clone(),
            s.id.clone(),
            s.bot_id.clone().unwrap_or_default(),
            s.workspace_id.clone(),
            s.item_id.clone(),
        );
        let found = tokio::task::spawn_blocking(move || {
            let project_id = match item_id.as_deref() {
                Some(id) => store
                    .items()
                    .get(id)?
                    .filter(|i| i.workspace_id == ws)
                    .and_then(|i| i.project_id),
                None => None,
            };
            store.read(|c| {
                let gh_extras = session_github_tools(c, &ws, project_id.as_deref())?;
                Ok::<_, steve_store::StoreError>((
                    steve_store::caps::tools::ToolRows(c).pins(&bot)?,
                    steve_store::caps::a2a::Agents(c).enabled_for_session(&sid)?,
                    steve_store::caps::mcp::Servers(c).enabled_for_session(&sid)?,
                    gh_extras,
                ))
            })
        })
        .await;
        match found {
            Ok(Ok(x)) => x,
            Ok(Err(e)) => {
                tracing::warn!(session = %s.id, "tool registry: {e}");
                Default::default()
            }
            Err(e) => {
                tracing::warn!(session = %s.id, "tool registry: {e}");
                Default::default()
            }
        }
    }

    /// What session `s`'s harness lists: the core tools and its Bot's pins.
    pub async fn session_catalog(&self, s: &steve_store::Session) -> Vec<ToolDescriptor> {
        self.registry(s, Reach::Listed)
            .await
            .listed_entries()
            .into_iter()
            .map(|e| e.descriptor())
            .collect()
    }

    /// Runs `name` for session `s`: the success text, or the error text the agent reads.
    /// `steve_tools_search` and `steve_tool_call` are answered here; every call is counted for the
    /// session's Bot under the name of the tool that ran.
    pub async fn call(
        &self,
        s: steve_store::Session,
        name: &str,
        args: Value,
    ) -> Result<String, String> {
        let run = async {
            match self.scope_session_state(&s).await {
                Ok(steve_store::conversation_scopes::LiveScopeSessionState::NotScope) => {}
                Ok(steve_store::conversation_scopes::LiveScopeSessionState::Active {
                    binding,
                    effective_tool_scope,
                    role,
                }) => {
                    return self
                        .call_scope_tool(
                            s.clone(),
                            *binding,
                            *effective_tool_scope,
                            role,
                            name,
                            args,
                        )
                        .await;
                }
                Ok(steve_store::conversation_scopes::LiveScopeSessionState::Denied { reason })
                | Err(reason) => {
                    metrics::counter!(
                        "steve_security_refusals_total",
                        "boundary" => "scope_tool",
                        "reason" => reason
                    )
                    .increment(1);
                    tracing::warn!(session = %s.id, tool = name, reason, "refused scope session tool call");
                    return Err(super::research_mcp::REFUSED.into());
                }
            }
            match name {
                SEARCH => {
                    check_args(SEARCH, &tool_registry::search_tool().input_schema, &args)?;
                    let observation =
                        super::diagnostics::ToolObservation::new(&self.mcp.store, &s, name);
                    observation.run(self.search(s.clone(), args)).await
                }
                CALL => {
                    check_args(CALL, &tool_registry::call_tool().input_schema, &args)?;
                    let inner = args["name"].as_str().unwrap_or_default().trim().to_string();
                    if inner.is_empty() {
                        return Err(format!(
                            "{CALL} needs `name`: the tool to run (find it with {SEARCH})."
                        ));
                    }
                    if inner == CALL || inner == SEARCH {
                        return Err(format!("Call {inner} directly, not through {CALL}."));
                    }
                    let inner_args = match &args["arguments"] {
                        Value::Null => json!({}),
                        v => v.clone(),
                    };
                    let observation =
                        super::diagnostics::ToolObservation::new(&self.mcp.store, &s, &inner);
                    observation
                        .run(self.run_tool(s.clone(), &inner, inner_args, true))
                        .await
                }
                _ => {
                    let observation =
                        super::diagnostics::ToolObservation::new(&self.mcp.store, &s, name);
                    observation
                        .run(self.run_tool(s.clone(), name, args, false))
                        .await
                }
            }
        };
        tokio::time::timeout(std::time::Duration::from_secs(115), run).await
            .map_err(|_| format!("Tool {name} did not complete within 115 s (including discovery); its outcome may be unknown. Steve has not retried it."))?
    }

    async fn search(&self, s: steve_store::Session, args: Value) -> Result<String, String> {
        match self.scope_session_state(&s).await {
            Ok(steve_store::conversation_scopes::LiveScopeSessionState::NotScope) => {}
            Ok(steve_store::conversation_scopes::LiveScopeSessionState::Active {
                effective_tool_scope,
                ..
            }) => {
                if effective_tool_scope.tier == steve_types::CommandToolTier::SpaceOnly {
                    return Err(super::research_mcp::REFUSED.into());
                }
            }
            Ok(steve_store::conversation_scopes::LiveScopeSessionState::Denied { .. }) | Err(_) => {
                return Err(super::research_mcp::REFUSED.into());
            }
        }
        let q = tool_registry::Query::from_args(&args);
        if let Some(k) = q.kind.as_deref()
            && k != "read"
            && k != "write"
        {
            return Err(format!("{SEARCH}: kind is read or write, not {k}."));
        }
        let r = self.registry(&s, Reach::All).await;
        let (found, total) = tool_registry::search(&r.entries, &r.listed, &q);
        let names: Vec<String> = found.iter().map(|e| e.name.clone()).collect();
        let text = tool_registry::search_answer(&found, total, &r.unreachable);
        self.count(&s, names, 1, 0);
        Ok(text)
    }

    /// Runs a tool by name: a built-in one as before, a library server's or a remote agent's from the
    /// registry. `checked`: through `steve_tool_call`, so the arguments are checked against the
    /// tool's schema first (the built-in tools also check their own).
    async fn run_tool(
        &self,
        s: steve_store::Session,
        name: &str,
        args: Value,
        checked: bool,
    ) -> Result<String, String> {
        // A family's operation is reached through the family only.
        if super::tool_families::canonical(name) != name {
            return Err(format!(
                "MCP error -32602: Tool {name} not found. Find tools with {SEARCH}."
            ));
        }
        let resolved = super::tool_families::resolve(name, &args, &raw_builtin_catalog())?;
        let (target, forwarded) = resolved
            .as_ref()
            .map(|(n, a)| (*n, a.clone()))
            .unwrap_or((name, args.clone()));
        let builtin = steve_mcp::handles(target)
            || mcp_extra::owner_of(target).is_some_and(|o| !matches!(o, mcp_extra::Owner::A2a));
        let out = if builtin {
            if checked && let Some(t) = raw_builtin_catalog().into_iter().find(|t| t.name == target)
            {
                check_args(target, &t.input_schema, &forwarded)?;
            }
            self.call_inner(s.clone(), target, forwarded).await
        } else {
            let r = self.registry(&s, Reach::Tool(name)).await;
            let Some(e) = r.get(name).cloned() else {
                let why = r
                    .unreachable
                    .iter()
                    .find(|(server, _)| name.starts_with(&format!("{server}__")))
                    .map(|(server, why)| {
                        format!(" MCP server {server} cannot be reached now: {why}")
                    })
                    .unwrap_or_default();
                return Err(format!(
                    "MCP error -32602: Tool {name} not found. Find tools with {SEARCH}.{why}"
                ));
            };
            check_args(name, &e.input_schema, &args)?;
            match &e.source {
                Source::Connector { .. } => {
                    let caller = self.connector_caller(&s).await?;
                    // An opaque request key belongs to this invocation, never to model parameters.
                    // Channels rechecks the live declaration, account access and target bindings.
                    let key = uuid::Uuid::new_v4().to_string();
                    self.extra
                        .tools
                        .channels
                        .connector_call(&caller, name, args, &key)
                        .await
                        .map(|v| v.to_string())
                }
                Source::A2a { .. } => self.extra.caps.a2a_call(&s.id, name, &args).await,
                Source::Mcp { id, .. } => {
                    let (store, id, sid) = (self.mcp.store.clone(), id.clone(), s.id.clone());
                    let server = tokio::task::spawn_blocking(move || {
                        store.read(|c| {
                            Ok::<_, steve_store::StoreError>(
                                steve_store::caps::mcp::Servers(c)
                                    .enabled_for_session(&sid)?
                                    .into_iter()
                                    .find(|server| server.id == id),
                            )
                        })
                    })
                    .await
                    .map_err(|e| e.to_string())?
                    .map_err(|e| e.to_string())?
                    .ok_or_else(|| format!("MCP error -32602: Tool {name} not found"))?;
                    let who = s.bot_id.clone().unwrap_or_else(|| "agent".into());
                    let remote = e.remote.clone().unwrap_or_else(|| name.to_string());
                    self.extra.library.call(&server, &who, &remote, args).await
                }
                _ => Err(format!("MCP error -32602: Tool {name} not found")),
            }
        };
        self.count(&s, vec![name.to_string()], 0, 1);
        out
    }

    /// Counts tools found (`searched`) or run (`called`) for the session's Bot, off the caller's way.
    fn count(&self, s: &steve_store::Session, tools: Vec<String>, searched: i64, called: i64) {
        let Some(bot) = s.bot_id.clone() else {
            return;
        };
        if tools.is_empty() {
            return;
        }
        let store = self.mcp.store.clone();
        tokio::task::spawn_blocking(move || {
            let names: Vec<&str> = tools.iter().map(String::as_str).collect();
            let day = steve_store::caps::tools::day_of(steve_store::now());
            if let Err(e) = store.write(|tx| {
                steve_store::caps::tools::ToolRows(tx).record(&bot, day, &names, searched, called)
            }) {
                tracing::warn!(bot, "tool usage: {e}");
            }
        });
    }

    async fn call_inner(
        &self,
        s: steve_store::Session,
        name: &str,
        args: Value,
    ) -> Result<String, String> {
        if let Some(r) = mcp_extra::call_module(&self.extra, s.clone(), name, args.clone()).await {
            return r;
        }
        if steve_mcp::handles(name) {
            let args = match args {
                Value::Object(m) => m,
                _ => serde_json::Map::new(),
            };
            return steve_mcp::run(&*self.mcp, &s, name, &args).await;
        }
        Err(format!("MCP error -32602: Tool {name} not found"))
    }
}

/// Select the enabled library servers needed by this discovery scope and the Bot's pins.
fn registry_servers<'a>(
    servers: &'a [steve_store::caps::mcp::Server],
    pins: &[steve_store::caps::tools::Pin],
    reach: Reach<'_>,
) -> Vec<&'a steve_store::caps::mcp::Server> {
    servers
        .iter()
        .filter(|x| match reach {
            Reach::All => true,
            Reach::Tool(name) => tool_registry::pin_may_use_server(&x.name, name),
            Reach::Listed => server_is_pinned(x, pins),
        })
        .collect()
}

/// A whole-server pin or one of its tool-name pins makes this server part of the listed scope.
fn server_is_pinned(
    server: &steve_store::caps::mcp::Server,
    pins: &[steve_store::caps::tools::Pin],
) -> bool {
    pins.iter().any(|p| {
        (p.kind == "mcp" && p.target == server.id)
            || (p.kind == "tool" && tool_registry::pin_may_use_server(&server.name, &p.target))
    })
}

/// `args` against `name`'s schema: `Err` is what the agent reads to fix the call.
fn check_args(name: &str, schema: &Value, args: &Value) -> Result<(), String> {
    tool_registry::validate(schema, args).map_err(|issues| {
        format!(
            "MCP error -32602: Invalid arguments for tool {name}: {}. Its inputSchema: {schema}",
            issues.join("; ")
        )
    })
}

/// The catalog summary in a session's brief (`steve_modules::context::PromptContext`): what the tools
/// cover and how to reach the ones not listed. It names the tools of a library server as last listed;
/// one never listed yet is listed now in the background, so a search soon after finds it ready.
pub struct CatalogContext {
    pub library: Arc<super::library_mcp::LibraryMcp>,
}

impl steve_modules::context::PromptContext for CatalogContext {
    fn session(
        &self,
        store: &steve_store::Store,
        _ws: &str,
        item: &steve_store::Item,
    ) -> Option<steve_modules::context::SessionPrompt> {
        store
            .read(|c| Ok::<_, steve_store::StoreError>(self.session_summary(c, item)))
            .ok()
            .flatten()
            .map(|task_context| steve_modules::context::SessionPrompt {
                user_context: String::new(),
                task_context,
            })
    }
}

impl CatalogContext {
    fn session_summary(
        &self,
        c: &mut impl steve_store::Read,
        item: &steve_store::Item,
    ) -> Option<String> {
        let bot = item.bot_id.as_deref().unwrap_or("steve");
        let pins = steve_store::caps::tools::ToolRows(c).pins(bot).ok()?;
        let servers: Vec<steve_store::caps::mcp::Server> = steve_store::caps::mcp::Servers(c)
            .of_bot(bot)
            .ok()?
            .into_iter()
            .filter(|(_, on)| *on)
            .map(|(x, _)| x)
            .collect();
        let agents: Vec<(String, String)> = steve_store::caps::a2a::Agents(c)
            .of_bot(bot)
            .ok()?
            .into_iter()
            .filter(|(_, on)| *on)
            .map(|(a, _)| {
                let t = steve_modules::caps::a2a::tool(&a);
                (
                    t["name"].as_str().unwrap_or_default().to_string(),
                    t["description"].as_str().unwrap_or_default().to_string(),
                )
            })
            .collect();
        let mut listed: Vec<String> = steve_modules::caps::tools::CORE
            .iter()
            .map(|s| s.to_string())
            .collect();
        let mut shown = vec![];
        for x in &servers {
            let names = match // PromptContext is synchronous. Poll the O(1) async read once; under
                // maintenance contention omit the optional summary and warm asynchronously.
                self.library.cached(x).now_or_never().flatten() {
                Some(Ok(t)) => Some(
                    t.iter()
                        .map(|t| tool_registry::mcp_name(&x.name, &t.name))
                        .collect::<Vec<_>>(),
                ),
                _ => {
                    self.library.warm(x, bot);
                    None
                }
            };
            if pins.iter().any(|p| p.kind == "mcp" && p.target == x.id) {
                listed.extend(names.clone().unwrap_or_default());
            }
            shown.push((x.name.clone(), names));
        }
        for p in pins.iter().filter(|p| p.kind == "tool") {
            listed.push(p.target.clone());
        }
        for p in pins.iter().filter(|p| p.kind == "a2a") {
            if let Ok(Some(a)) = steve_store::caps::a2a::Agents(c).get(&p.target) {
                listed.push(format!(
                    "{}{}",
                    steve_modules::caps::a2a::TOOL_PREFIX,
                    a.name
                ));
            }
        }
        match session_github_tools(c, &item.workspace_id, item.project_id.as_deref()) {
            Ok(extras) => {
                for extra in extras {
                    if !listed.iter().any(|n| n == extra) {
                        listed.push((*extra).to_string());
                    }
                }
            }
            Err(e) => {
                tracing::warn!(item = %item.id, error = %e, "session github tools catalog lookup failed");
            }
        }
        listed.dedup();
        Some(tool_registry::summary(&listed, &shown, &agents))
    }
}

/// Session-scoped GitHub tools included automatically when the session's item targets an active
/// Git project whose linked repo (if any) uses a non-revoked connection in a workspace with active
/// GitHub setup. Archived projects and revoked connections never expose GitHub tools.
fn session_github_tools(
    c: &mut impl steve_store::Read,
    ws: &str,
    project_id: Option<&str>,
) -> steve_store::Result<&'static [&'static str]> {
    let Some(pid) = project_id.filter(|id| !id.is_empty()) else {
        return Ok(&[]);
    };
    let Some(project) = steve_store::projects::project(c, ws, pid)? else {
        return Ok(&[]);
    };
    if project.archived || project.kind != "git" {
        return Ok(&[]);
    }
    let active_conn_ids: std::collections::HashSet<String> =
        steve_store::connections::Connections::new(c)
            .sources_in_workspace_for_adapters(
                ws,
                &[
                    steve_github::adapters::github_app::ID,
                    steve_github::adapters::github_pat::ID,
                ],
            )?
            .into_iter()
            .map(|conn| conn.id)
            .collect();
    if active_conn_ids.is_empty() {
        return Ok(&[]);
    }
    if let Some(repo) = steve_store::github::repo_of_project(c, ws, pid)?
        && !active_conn_ids.contains(&repo.connection_id)
    {
        return Ok(&[]);
    }
    Ok(&[
        "steve_github_read",
        steve_github::mcp::OPEN_PR,
        steve_github::mcp::MERGE_PR,
        steve_github::mcp::OPEN_ISSUE,
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn digest_tools_use_existing_dispatch_and_discovery_not_a_larger_core() {
        let entries = tool_registry::steve_entries(
            steve_digest::tools::tools()
                .into_iter()
                .map(|t| steve_node_api::ToolDescriptor {
                    name: t["name"].as_str().unwrap().into(),
                    description: t["description"].as_str().unwrap().into(),
                    input_schema: t["inputSchema"].clone(),
                    read_only: READ_ONLY.contains(&t["name"].as_str().unwrap()),
                    annotations: serde_json::Value::Null,
                })
                .collect(),
        );
        for e in &entries {
            assert!(matches!(
                mcp_extra::owner_of(&e.name),
                Some(mcp_extra::Owner::Digest)
            ));
            assert!(e.resources.iter().any(|r| r == "digest"));
            assert!(!steve_modules::caps::tools::CORE.contains(&e.name.as_str()));
            assert_eq!(
                e.read_only,
                [
                    steve_digest::tools::READ,
                    steve_digest::tools::REPORT,
                    steve_digest::tools::MATTERS,
                    steve_digest::tools::MATTER
                ]
                .contains(&e.name.as_str())
            );
        }
        let (found, _) = tool_registry::search(
            &entries,
            &[],
            &tool_registry::Query {
                text: "digest".into(),
                limit: 20,
                ..Default::default()
            },
        );
        assert_eq!(found.len(), 8);
    }

    #[test]
    fn a_result_over_the_cap_is_cut_and_says_so() {
        assert_eq!(bound_to("steve_x", "short".into(), 100), "short");
        let big = "ab\"\n".repeat(400_000);
        let out = bound_result("steve_event_get", big.clone());
        let json = serde_json::to_string(&out).unwrap();
        assert!(json.len() <= RESULT_CAP, "{} escaped bytes", json.len());
        assert!(big.starts_with(out.split("\n\n[Steve cut").next().unwrap()));
        assert!(
            out.contains(&format!("it was {} bytes", big.len())),
            "{out}"
        );
        assert!(out.contains("call steve_event_get again for less"), "{out}");
        // multi-byte text is cut on a character boundary
        let wide = "事项记录".repeat(200_000);
        let out = bound_result("steve_item_read", wide);
        assert!(serde_json::to_string(&out).unwrap().len() <= RESULT_CAP);
        assert!(out.starts_with("事项记录"));
    }
}
