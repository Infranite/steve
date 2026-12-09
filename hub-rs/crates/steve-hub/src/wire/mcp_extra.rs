//! Session MCP routing and dispatch for the modules' Steve tools. Authenticated session list/call
//! requests go through [`super::tool_service::ToolService`], as does the Node tool bridge: one
//! registry, core plus Bot pins, and search/call for the rest. User access tokens retain the scoped
//! [`super::outside_mcp`] catalog; research tokens retain their separate research catalog. Session
//! tokens stay loopback-only. Module calls keep their existing approval and session context.

use axum::body::{Body, Bytes};
use axum::extract::{Request, State};
use axum::http::{StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};
use steve_modules::Modules;
use steve_modules::contacts::{Ports, mcp};
use steve_store::Store;

#[derive(Clone)]
pub struct Extra {
    pub cfg: std::sync::Arc<crate::config::Config>,
    /// 能力: the remote agents a session's Bot uses, as tools.
    pub caps: steve_modules::caps::Capabilities,
    pub store: Store,
    pub modules: Modules,
    pub ports: Ports,
    pub kb: steve_knowledge::Knowledge,
    pub plugins: crate::plugins::Plugins,
    pub tools: super::modules::Tools,
    /// The Hub's connections to the library's MCP servers.
    pub library: std::sync::Arc<super::library_mcp::LibraryMcp>,
    /// Live Node and harness facts for Steve's read-only dispatch inspection tools.
    pub dispatch_facts: Option<super::research_mcp::DispatchFacts>,
    /// Shared project/workspace coordinator (for binding proposal tools).
    pub workspaces: std::sync::Arc<super::workspaces::Workspaces>,
    /// Owner-only Node-channel operations (direct reads, sandboxed exec, maintenance).
    pub node_ops: Option<std::sync::Arc<crate::nodes::ops::NodeOpsService>>,
}

/// Which module answers a tool name.
#[derive(Clone, Copy)]
pub(crate) enum Owner {
    Devices,
    ProjectBindPropose,
    Diagnostics,
    Items,
    WorkflowRun,
    Upgrade,
    Plugins,
    Contacts,
    Knowledge,
    Digest,
    Todos,
    Remember,
    Vault,
    Github,
    Mail,
    Calendar,
    Flow,
    ReplySource,
    Im,
    Proposals,
    A2a,
}

/// `steve_devices` (B7): the Nodes work can run on, with their tags; `require` sends this item's
/// next sessions to a Node with a tag.
pub const DEVICES: &str = "steve_devices";

fn devices_tool() -> Value {
    json!({
        "name": DEVICES,
        "description": "List the devices (Nodes) Steve can run work on over the Steve Node channel (remote machines always run through the Node channel, never SSH; tailcat SSH is only for initial remote Node installation), with their tags and whether they are online; the Hub's own machine is `local`. With action `require`, `tags` (an array of strings) is required and adds all supplied tags to any tags already required on this item (AND match across continuations and handoffs); pass `tags: []` explicitly to clear required tags.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "action": {"type": "string", "enum": ["list", "require"]},
                "tags": {"type": "array", "items": {"type": "string"}}
            },
            "required": ["action"],
            "additionalProperties": false
        }
    })
}

/// `steve_devices`: list, or require tags for the item of `cx`.
fn devices(store: &Store, cx: &mcp::McpCx, args: &Value) -> Result<String, String> {
    match args["action"].as_str() {
        Some("require") => {
            let item = cx.item_id.as_deref().ok_or("这个会话不属于任何事项")?;
            let raw_tags = crate::api::node_tags::parse_required_tags_value(args)?;
            let merged = store
                .write::<_, steve_store::StoreError>(|w| {
                    let next = if raw_tags.is_empty() {
                        Vec::new()
                    } else {
                        let mut existing = steve_store::nodes::item_tags(w, item)?;
                        for tag in raw_tags {
                            if !existing.contains(&tag) {
                                existing.push(tag);
                            }
                        }
                        if existing.len() > steve_core::gateway::MAX_NODE_TAGS_PER_ITEM {
                            return Ok(None);
                        }
                        existing
                    };
                    if steve_store::nodes::set_item_tags(w, item, &next)? {
                        Ok(Some(next))
                    } else {
                        Ok(None)
                    }
                })
                .map_err(|e| e.to_string())?;
            let Some(tags) = merged else {
                return Err(steve_i18n::t!("hub.node.tag_bad"));
            };
            Ok(if tags.is_empty() {
                format!("{item} 不再要求设备标签")
            } else {
                format!(
                    "{item} 之后的会话会安排到带标签「{}」的设备上",
                    tags.join("、")
                )
            })
        }
        _ => {
            let since = crate::nodes::now() - 3 * 60 * 1000;
            let v = store
                .read(|r| {
                    let tags = steve_store::nodes::all_tags(r)?;
                    let mut out = vec![json!({
                        "node": "local", "name": "Hub", "tags": tags.get("local").cloned().unwrap_or_default(),
                        "online": true
                    })];
                    for device in steve_store::node_directory::device_summaries(r)? {
                        out.push(json!({
                            "node": device.node, "name": device.name,
                            "tags": tags.get(&device.node).cloned().unwrap_or_default(),
                            "online": crate::metrics::latest_node(&device.node, since).is_some(),
                            "paused": device.paused
                        }));
                    }
                    Ok::<_, steve_store::StoreError>(out)
                })
                .map_err(|e| e.to_string())?;
            Ok(serde_json::to_string(&json!({ "devices": v })).unwrap_or_default())
        }
    }
}

/// `steve_reply_source` (channels-personas.md §6): an update back to the chat an item came from.
/// Not auto-allowed: on a bot account it can post outward.
pub const REPLY_SOURCE: &str = "steve_reply_source";

fn reply_source_tool() -> Value {
    json!({
        "name": REPLY_SOURCE,
        "description": "Post a short progress update or result back to the chat thread this item came from. Steve speaks as the persona configured there and checks it does not reveal anything the audience should not see.",
        "inputSchema": {
            "$schema": "http://json-schema.org/draft-07/schema#",
            "type": "object",
            "properties": {
                "text": { "type": "string", "description": "in the language of that chat" },
                "key": { "type": "string", "description": "Stable identity of this update; reuse on retry, change for a new update." },
                "space_id": { "type": "string", "description": "Explicit reachable conversation for a channel switch; omitted means the original channel." },
                "party_id": { "type": "string", "description": "Recipient person; when supplied, their alias must belong to the target conversation." }
            },
            "required": ["text"],
            "additionalProperties": false
        }
    })
}

/// `steve_project_bind_propose`: let Steve propose binding a project to a Node (`status=proposed`)
/// for the workspace owner to confirm and verify before activation.
pub const PROJECT_BIND_PROPOSE: &str = "steve_project_bind_propose";

fn project_bind_propose_tool() -> Value {
    json!({
        "name": PROJECT_BIND_PROPOSE,
        "description": "Propose binding a workspace project to an execution Node (creates a status=proposed binding and an owner confirmation card; never activates directly without owner confirmation and live repository access verification).",
        "inputSchema": {
            "type": "object",
            "properties": {
                "project_id": { "type": "string", "minLength": 1, "description": "Target project ID in this workspace." },
                "node_id": { "type": "string", "minLength": 1, "description": "Target Node ID (`local` or paired remote Node ID)." },
                "mode": { "type": "string", "enum": ["directory", "remote_git"], "description": "How the Node accesses the project repository." },
                "path": { "type": "string", "description": "Absolute directory path on the Node (required for mode=directory; omit for mode=remote_git)." },
                "reason": { "type": "string", "description": "Short rationale shown to the owner on the confirmation card." }
            },
            "required": ["project_id", "node_id", "mode"],
            "additionalProperties": false
        }
    })
}

fn parse_project_bind_propose_args(
    args: &Value,
) -> Result<
    (
        String,
        String,
        steve_types::ProposeProjectNodeBindingRequest,
    ),
    String,
> {
    let mut map = args
        .as_object()
        .cloned()
        .ok_or_else(|| "arguments must be an object".to_string())?;
    let project_id = match map.remove("project_id") {
        Some(Value::String(s)) if !s.trim().is_empty() => s.trim().to_owned(),
        _ => return Err("project_id is required".to_string()),
    };
    let node_id = match map.remove("node_id") {
        Some(Value::String(s)) if !s.trim().is_empty() => s.trim().to_owned(),
        _ => return Err("node_id is required".to_string()),
    };
    let req =
        serde_json::from_value::<steve_types::ProposeProjectNodeBindingRequest>(Value::Object(map))
            .map_err(|e| format!("invalid project binding proposal arguments: {e}"))?;
    Ok((project_id, node_id, req))
}

async fn project_bind_propose(x: &Extra, cx: &mcp::McpCx, args: &Value) -> Result<String, String> {
    let (project_id, node_id, req) = parse_project_bind_propose_args(args)?;
    let proposed_by = format!("bot:{}", cx.bot_id);
    let svc = super::project_access::ProjectAccessService::from_workspaces(x.workspaces.clone());
    let (binding, decision_id) = svc
        .propose_binding(&cx.ws, &cx.user, &proposed_by, &project_id, &node_id, req)
        .await
        .map_err(|e| e.to_string())?;
    Ok(serde_json::to_string(&json!({
        "status": binding.status.as_str(),
        "project_id": binding.project_id,
        "node_id": binding.node_id,
        "mode": binding.mode.as_str(),
        "path": binding.path,
        "decision_id": decision_id,
    }))
    .unwrap_or_default())
}

pub(crate) fn owner_of(name: &str) -> Option<Owner> {
    if name == DEVICES {
        Some(Owner::Devices)
    } else if name == PROJECT_BIND_PROPOSE {
        Some(Owner::ProjectBindPropose)
    } else if name == super::diagnostics::TOOL {
        Some(Owner::Diagnostics)
    } else if super::item_mcp::handles(name) {
        Some(Owner::Items)
    } else if name == "steve_workflow_run" {
        Some(Owner::WorkflowRun)
    } else if name == "steve_upgrade" {
        Some(Owner::Upgrade)
    } else if crate::plugins::mcp::handles(name) {
        Some(Owner::Plugins)
    } else if name == steve_knowledge::candidates::REMEMBER || name == mcp::REMEMBER {
        Some(Owner::Remember)
    } else if mcp::handles(name) {
        Some(Owner::Contacts)
    } else if steve_digest::tools::handles(name) {
        Some(Owner::Digest)
    } else if steve_digest::todo_tools::handles(name) {
        Some(Owner::Todos)
    } else if steve_knowledge::tools::handles(name) {
        Some(Owner::Knowledge)
    } else if steve_modules::vault::mcp::handles(name) {
        Some(Owner::Vault)
    } else if steve_github::mcp::handles(name) {
        Some(Owner::Github)
    } else if steve_mail::mcp::handles(name) {
        Some(Owner::Mail)
    } else if steve_calendar::tools::handles(name) {
        Some(Owner::Calendar)
    } else if steve_flow::mcp::handles(name) {
        Some(Owner::Flow)
    } else if name == REPLY_SOURCE {
        Some(Owner::ReplySource)
    } else if steve_channels::im_mcp::handles(name) {
        Some(Owner::Im)
    } else if matches!(
        name,
        "steve_proposals_search" | "steve_proposal_add" | "steve_proposal_return"
    ) {
        Some(Owner::Proposals)
    } else if name.starts_with(steve_modules::caps::a2a::TOOL_PREFIX) {
        Some(Owner::A2a)
    } else {
        None
    }
}

/// All built-in module definitions, before registry selection.
fn extra_tools() -> Vec<Value> {
    let mut v: Vec<Value> = mcp::tools().to_vec();
    v.push(super::diagnostics::tool());
    v.extend(super::item_mcp::tools());
    v.push(workflow_run_tool());
    v.extend(steve_knowledge::tools::all_tools().iter().cloned());
    v.extend(steve_digest::tools::tools());
    v.extend(steve_digest::todo_tools::tools());
    v.push(steve_knowledge::candidates::remember_tool());
    v.extend(steve_modules::vault::mcp::tools().iter().cloned());
    v.extend(steve_github::mcp::tools().iter().cloned());
    v.extend(steve_mail::mcp::tools().iter().cloned());
    v.extend(steve_calendar::tools::tools());
    v.extend(steve_flow::mcp::tools().iter().cloned());
    v.push(reply_source_tool());
    v.push(devices_tool());
    v.push(project_bind_propose_tool());
    v.extend(steve_channels::im_mcp::tools());
    v.extend(proposal_tools());
    v.extend(crate::plugins::mcp::tools());
    v.push(json!({"name":"steve_upgrade","description":"Check Steve GitHub releases, inspect an upgrade, or request an instance upgrade. A request requires instance owner approval in Settings / Versions before execution. Never grants approval through an agent token.","inputSchema":{"type":"object","properties":{"action":{"type":"string","enum":["check","status","request"]},"version":{"type":"string"},"idempotency_key":{"type":"string"}},"required":["action"]}}));
    v
}

fn workflow_run_tool() -> Value {
    json!({
        "name": "steve_workflow_run",
        "description": "Submit or revise a deterministic JavaScript workflow script for this item, or pause, resume, cancel, retry, or inspect its persisted run. Scripts run in an isolated QuickJS sandbox with host primitives agent(prompt, options?), all(thunks), race(thunks), phase(name, fn), state, and log(msg). Completed calls hydrate across script revisions; independent final review is enforced authoritatively by the Hub. Workflow child items may only call action=get or action=fail with a reason.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "action": {
                    "type": "string",
                    "enum": ["submit", "get", "pause", "resume", "cancel", "retry", "fail"]
                },
                "script": {
                    "type": "string",
                    "minLength": 1,
                    "description": "JavaScript ES module exporting `default async function()` (required for action=submit)."
                },
                "call_id": {
                    "type": "string",
                    "minLength": 1,
                    "description": "Failed workflow call ID to retry (required for action=retry)."
                },
                "reason": {
                    "type": "string",
                    "minLength": 1,
                    "description": "Optional reason for pause/cancel, required for child action=fail."
                }
            },
            "required": ["action"],
            "additionalProperties": false
        }
    })
}

/// A tool result that opened an approval: the session waits for the user.
fn approval(
    x: &Extra,
    cx: &mcp::McpCx,
    out: Result<steve_modules::vault::mcp::ToolOut, String>,
) -> Result<String, String> {
    out.map(|o| {
        if o.awaiting_approval
            && let Some(sid) = &cx.session_id
        {
            super::ports::awaiting_approval(&x.tools.core, sid);
        }
        o.text
    })
}

const LIMIT: usize = 4 * 1024 * 1024;

fn json_rpc(id: &Value, result: Value) -> Response {
    let body = json!({ "jsonrpc": "2.0", "id": id, "result": result });
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "application/json")],
        body.to_string(),
    )
        .into_response()
}

/// All ordinary module tools consume the authenticated session principal, never an owner alias.
/// Revoked members retain only workspace service access, including recorded Node sessions.
fn session_cx(store: &Store, s: &steve_store::Session) -> Result<mcp::McpCx, String> {
    let user = store
        .read(|c| {
            let (ws, principal) = super::principal::of_session(c, &s.id)?
                .filter(|(ws, _)| ws == &s.workspace_id)
                .ok_or_else(|| {
                    steve_store::StoreError::Hook("session principal not found".into())
                })?;
            // Even a recorded personal principal loses personal access when membership is revoked.
            Ok::<_, steve_store::StoreError>(
                super::principal::resolve(c, &ws, principal.user())?.key(),
            )
        })
        .map_err(|e| e.to_string())?;
    Ok(mcp::McpCx {
        ws: s.workspace_id.clone(),
        user,
        bot_id: s.bot_id.clone().unwrap_or_else(|| "agent".into()),
        item_id: s.item_id.clone(),
        session_id: Some(s.id.clone()),
        ..Default::default()
    })
}

/// The workspace owner: whom a research run's tools act for (a run has no session principal).
/// Personal tools must use the authenticated session principal.
pub(crate) fn owner(store: &Store, ws: &str) -> Option<String> {
    store
        .read(|r| steve_store::Members::new(r).owner(ws))
        .ok()
        .flatten()
}

pub async fn layer(
    State(service): State<std::sync::Arc<super::tool_service::ToolService>>,
    req: Request,
    next: Next,
) -> Response {
    let x = &service.extra;
    let (parts, body) = req.into_parts();
    let Ok(bytes) = axum::body::to_bytes(body, LIMIT).await else {
        return StatusCode::PAYLOAD_TOO_LARGE.into_response();
    };
    let msg: Option<Value> = serde_json::from_slice(&bytes).ok();
    let method = msg
        .as_ref()
        .and_then(|m| m.get("method"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let rebuild = |b: Bytes| Request::from_parts(parts.clone(), Body::from(b));

    /* a research run's token: only the read-only research tools, answered here (thread-routing §7.4) */
    let bearer = parts
        .headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(str::to_string);
    /* a user's access token: a client outside Steve, only the tools that need no session */
    if let Some(t) = bearer
        .clone()
        .filter(|t| t.starts_with(steve_store::access::TOKEN_PREFIX))
    {
        return user_token_response(x, &parts, &msg, t).await;
    }
    if let Some(t) = bearer.clone() {
        if let Some(response) = research_token_response(x, &parts, &msg, t).await {
            return response;
        }
    }

    // Session tokens remain loopback-only, exactly as steve-mcp's authentication layer.
    // Do not let intercepting tools/list or tools/call bypass that boundary.
    if method == "tools/list" || method == "tools/call" || method == "initialize" {
        use axum::extract::{ConnectInfo, FromRequestParts};
        let mut auth_parts = parts.clone();
        let peer = ConnectInfo::<std::net::SocketAddr>::from_request_parts(&mut auth_parts, &())
            .await
            .ok()
            .map(|c| c.0);
        if !peer.is_some_and(|p| p.ip().is_loopback()
            || matches!(p.ip(), std::net::IpAddr::V6(v) if v.to_ipv4_mapped().is_some_and(|v| v.is_loopback()))) {
            return StatusCode::FORBIDDEN.into_response();
        }
        let store = x.store.clone();
        let session = match bearer {
            Some(t) => {
                tokio::task::spawn_blocking(move || store.sessions().by_token(&t).ok().flatten())
                    .await
                    .ok()
                    .flatten()
            }
            None => None,
        };
        let Some(s) = session else {
            return StatusCode::UNAUTHORIZED.into_response();
        };
        if parts.method != axum::http::Method::POST {
            return StatusCode::METHOD_NOT_ALLOWED.into_response();
        }
        let m = msg.as_ref().unwrap();
        let id = m.get("id").cloned().unwrap_or(Value::Null);
        if method == "tools/list" {
            let r = service
                .registry(&s, super::tool_service::Reach::Listed)
                .await;
            let tools: Vec<Value> = r.listed_entries().iter().map(|e| e.mcp()).collect();
            return json_rpc(&id, json!({"tools": tools}));
        }
        if method == "initialize" {
            return json_rpc(
                &id,
                json!({
                    "protocolVersion": m.pointer("/params/protocolVersion").cloned().unwrap_or(json!("2025-06-18")),
                    "capabilities": {"tools": {}},
                    "serverInfo": {"name": "steve", "version": env!("CARGO_PKG_VERSION")},
                    "instructions": "Your list contains Steve's core tools and your Bot's pins. Find other enabled tools with steve_tools_search, then run them with steve_tool_call {name, arguments}. The tool catalog in your brief describes the available areas."
                }),
            );
        }
        let name = m
            .pointer("/params/name")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let args = m
            .pointer("/params/arguments")
            .cloned()
            .unwrap_or_else(|| json!({}));
        let (text, failed) = match service.call(s, name, args).await {
            Ok(t) => (t, false),
            Err(t) => (t, true),
        };
        return json_rpc(
            &id,
            json!({
                "content": [{"type": "text", "text": super::tool_service::bound_result(name, text)}],
                "isError": failed,
            }),
        );
    }
    next.run(rebuild(bytes)).await
}

/// Authenticate an outside access token before validating its HTTP request.
async fn user_token_response(
    x: &Extra,
    parts: &axum::http::request::Parts,
    msg: &Option<Value>,
    t: String,
) -> Response {
    let ws = parts
        .headers
        .get("x-steve-ws")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string)
        .or_else(|| {
            parts.uri.query().and_then(|q| {
                q.split('&')
                    .find_map(|kv| kv.strip_prefix("ws="))
                    .map(str::to_string)
            })
        });
    let store = x.store.clone();
    let who = tokio::task::spawn_blocking(move || {
        super::outside_mcp::identify(&store, &t, ws.as_deref())
    })
    .await
    .ok()
    .flatten();
    let Some(who) = who else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    if parts.method != axum::http::Method::POST {
        return StatusCode::METHOD_NOT_ALLOWED.into_response();
    }
    let Some(m) = msg.clone() else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    super::outside_mcp::handle(&x, who, m).await
}

/// A research token selects its read-only catalog; other bearers continue to session routing.
async fn research_token_response(
    x: &Extra,
    parts: &axum::http::request::Parts,
    msg: &Option<Value>,
    t: String,
) -> Option<Response> {
    let store = x.store.clone();
    let run = tokio::task::spawn_blocking(move || {
        store
            .read(|r| steve_store::thread::active_task_by_token(r, &t))
            .ok()
            .flatten()
    })
    .await
    .ok()
    .flatten();
    let run = run?;
    if parts.method != axum::http::Method::POST {
        return Some(StatusCode::METHOD_NOT_ALLOWED.into_response());
    }
    let Some(m) = msg.clone() else {
        return Some(StatusCode::BAD_REQUEST.into_response());
    };
    let (store, ws) = (x.store.clone(), run.workspace_id.clone());
    let owner = tokio::task::spawn_blocking(move || owner(&store, &ws))
        .await
        .ok()
        .flatten()
        .unwrap_or_default();
    Some(super::research_mcp::handle(&x, run, m, owner).await)
}

/// A module's tool (`owner`), run for session `s`: the success text or the error text. Independent of
/// any tool protocol (MCP wraps it below; the Node path's tool service calls it too).
async fn call_owned(
    x: &Extra,
    s: steve_store::Session,
    tool_owner: Owner,
    name: &str,
    args: Value,
) -> Result<String, String> {
    let observation = super::diagnostics::ToolObservation::new(&x.store, &s, name);
    observation
        .run(call_owned_inner(x, s, tool_owner, name, args))
        .await
}

async fn call_owned_inner(
    x: &Extra,
    s: steve_store::Session,
    tool_owner: Owner,
    name: &str,
    args: Value,
) -> Result<String, String> {
    if matches!(tool_owner, Owner::Diagnostics) {
        let (store, core) = (x.store.clone(), x.tools.core.clone());
        return tokio::task::spawn_blocking(steve_i18n::carry(move || {
            super::diagnostics::for_session(&store, &core, &s, args)
        }))
        .await
        .map_err(|_| "Diagnostic query unavailable.".to_string())?;
    }
    if matches!(tool_owner, Owner::Items) {
        let (store, core, name) = (x.store.clone(), x.tools.core.clone(), name.to_owned());
        return tokio::task::spawn_blocking(steve_i18n::carry(move || {
            super::item_mcp::call(&store, &core, &s, &name, args)
        }))
        .await
        .map_err(|e| e.to_string())?;
    }
    if matches!(tool_owner, Owner::WorkflowRun) {
        return x
            .tools
            .core
            .tool_workflow_run(&s, args)
            .await
            .map_err(|e| e.to_string())
            .and_then(|out| {
                let ends_turn = out.ends_turn();
                let body = serde_json::to_string(&out).map_err(|e| e.to_string())?;
                Ok(if ends_turn {
                    format!("{body}\n\n{}", steve_mcp::END)
                } else {
                    body
                })
            });
    }
    if matches!(tool_owner, Owner::A2a) {
        return x.caps.a2a_call(&s.id, name, &args).await;
    }
    let store = x.store.clone();
    let cx = tokio::task::spawn_blocking(move || session_cx(&store, &s))
        .await
        .map_err(|e| e.to_string())??;
    let out: Result<String, String> = match tool_owner {
        Owner::Diagnostics => unreachable!("diagnostics preserve the session above"),
        Owner::Items => unreachable!("item management preserves the session above"),
        Owner::WorkflowRun => unreachable!("workflow_run preserves the session above"),
        Owner::A2a => unreachable!("remote agents are answered above"),
        Owner::Upgrade => call_upgrade(x, &cx, &args).await,
        Owner::Plugins => {
            let out = crate::plugins::mcp::call(&x.plugins, &x.store, &cx, name, &args).await;
            approval(x, &cx, out)
        }
        Owner::Contacts => mcp::call(&x.modules, &x.ports, &cx, name, &args).await,
        Owner::Digest => steve_digest::tools::call(&x.modules, &cx, name, &args).await,
        // the person's own todos: refused for a service session, applied at once and undoable
        Owner::Todos => steve_digest::todo_tools::call(&x.modules, &cx, name, &args).await,
        Owner::Knowledge => steve_knowledge::tools::call(&x.modules, &x.kb, &cx, name, &args).await,
        // synchronous (one write transaction): off the runtime
        Owner::Vault => {
            let ucx = steve_modules::vault::UseCx::from(&cx);
            let out = steve_modules::vault::mcp::call(&x.tools.uses, &ucx, name, &args).await;
            approval(x, &cx, out)
        }
        Owner::Github => {
            let out = steve_github::mcp::call(&x.tools.gh, &cx, name, &args).await;
            approval(x, &cx, out)
        }
        // `steve_mail_draft` marks the session itself (`DraftHooks::awaiting_approval`)
        Owner::Mail => steve_mail::mcp::call(&x.tools.mail, &cx, name, &args).await,
        Owner::Calendar => steve_calendar::tools::call(&x.tools.calendar, &cx, name, &args).await,
        Owner::Flow => steve_flow::mcp::call(&x.tools.flow, &cx, name, &args).await,
        Owner::Im => steve_channels::im_mcp::call(&x.tools.channels, &cx, name, &args).await,
        Owner::Devices => {
            let (store, cx2, args2) = (x.store.clone(), cx.clone(), args.clone());
            tokio::task::spawn_blocking(move || devices(&store, &cx2, &args2))
                .await
                .map_err(|e| e.to_string())?
        }
        Owner::ProjectBindPropose => project_bind_propose(x, &cx, &args).await,
        Owner::ReplySource => reply_source(x, &cx, &args).await,
        Owner::Remember => {
            let m = x.modules.clone();
            let kb = x.kb.clone();
            let tool_name = name.to_string();
            tokio::task::spawn_blocking(move || {
                if tool_name == mcp::REMEMBER {
                    steve_knowledge::ingest::remember_contact_tool(&m, &kb, &cx, &args)
                } else {
                    steve_knowledge::candidates::remember(&m, &kb, &cx, &args)
                }
            })
            .await
            .unwrap_or_else(|e| Err(e.to_string()))
        }
        Owner::Proposals => call_proposals(x, &cx, name, &args).await,
    };
    out
}

/// Instance-owner authority for MCP upgrade operations: the workspace must belong solely to an
/// instance owner (transcripts are workspace-visible), and any user principal must carry `owner`.
fn is_upgrade_owner(r: &mut impl steve_store::Read, cx: &mcp::McpCx) -> bool {
    if !steve_store::Workspaces(r)
        .sole_instance_owner(&cx.ws)
        .unwrap_or(false)
    {
        return false;
    }
    match super::principal::Principal::parse(&cx.user) {
        super::principal::Principal::Svc(ws) => ws == cx.ws,
        super::principal::Principal::User(uid) => {
            crate::api::is_hub_admin_in_db(r, &uid).unwrap_or(false)
        }
    }
}

const PROPOSALS_SEARCH_DEFAULT: usize = 8;
const PROPOSALS_SEARCH_MAX: usize = 25;
const PROPOSALS_SEARCH_QUERY_MAX_CHARS: usize = 200;

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct McpProposalAddArgs {
    title: String,
    #[serde(default)]
    source_kind: Option<steve_types::ProposalSourceKind>,
    #[serde(default)]
    source_quote: String,
    #[serde(default)]
    source_link: String,
    #[serde(default)]
    source_thread_key: Option<String>,
    #[serde(default)]
    source_external_ref: Option<String>,
    #[serde(default)]
    project_id: Option<steve_types::ProjectId>,
    #[serde(default)]
    tags: Vec<String>,
    #[serde(default)]
    proposer_name: String,
    #[serde(default)]
    conclusion: String,
    #[serde(default)]
    known_context: String,
    #[serde(default)]
    recommendation: String,
    #[serde(default)]
    why_parked: String,
    #[serde(default)]
    wake_kind: Option<steve_types::ProposalWakeKind>,
    #[serde(default)]
    wake_at: Option<i64>,
    #[serde(default)]
    wake_condition_label: String,
    #[serde(default)]
    wake_target_ref: Option<String>,
    #[serde(default)]
    is_maintenance: bool,
    #[serde(default)]
    maintenance_reason: String,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct McpProposalReturnArgs {
    proposal_id: String,
    reason: String,
    #[serde(default)]
    parent_item_id: Option<String>,
}

fn proposal_tools() -> [Value; 3] {
    [
        json!({
            "name": "steve_proposals_search",
            "description": "Search the Proposal Pool for historical or parked proposals (classified strictly as records, never knowledge).",
            "inputSchema": {
                "$schema": "http://json-schema.org/draft-07/schema#",
                "type": "object",
                "properties": {
                    "query": { "type": "string", "description": "Keywords or phrase to search." },
                    "limit": { "type": "integer", "minimum": 1, "maximum": PROPOSALS_SEARCH_MAX }
                },
                "required": ["query"]
            }
        }),
        json!({
            "name": "steve_proposal_add",
            "description": "Record a new proposal in the Proposal Pool, or merge a repeated mention into an existing proposal.",
            "inputSchema": {
                "$schema": "http://json-schema.org/draft-07/schema#",
                "type": "object",
                "properties": {
                    "title": { "type": "string" },
                    "source_kind": { "type": "string", "enum": ["chat_offer", "item_delivery", "channel_msg", "mail", "feedback", "review", "flow", "steve_found", "manual", "import"] },
                    "source_quote": { "type": "string" },
                    "source_link": { "type": "string" },
                    "source_thread_key": { "type": "string" },
                    "source_external_ref": { "type": "string" },
                    "project_id": { "type": "string" },
                    "tags": { "type": "array", "items": { "type": "string" } },
                    "proposer_name": { "type": "string" },
                    "conclusion": { "type": "string" },
                    "known_context": { "type": "string" },
                    "recommendation": { "type": "string" },
                    "why_parked": { "type": "string" },
                    "wake_kind": { "type": "string", "enum": ["none", "date", "calendar_day", "person_reply", "doc_change", "item_done", "mention_again"] },
                    "wake_at": { "type": "integer" },
                    "wake_condition_label": { "type": "string" },
                    "wake_target_ref": { "type": "string" },
                    "is_maintenance": { "type": "boolean" },
                    "maintenance_reason": { "type": "string" }
                },
                "additionalProperties": false,
                "required": ["title"]
            }
        }),
        json!({
            "name": "steve_proposal_return",
            "description": "Return a source proposal from a parent synthesis item back to the Proposal Pool with an explicit reason.",
            "inputSchema": {
                "$schema": "http://json-schema.org/draft-07/schema#",
                "type": "object",
                "properties": {
                    "proposal_id": { "type": "string" },
                    "reason": { "type": "string" },
                    "parent_item_id": { "type": "string" }
                },
                "additionalProperties": false,
                "required": ["proposal_id", "reason"]
            }
        }),
    ]
}

async fn call_proposals(
    x: &Extra,
    cx: &mcp::McpCx,
    name: &str,
    args: &Value,
) -> Result<String, String> {
    let store = x.store.clone();
    let ws = cx.ws.clone();
    let actor = cx.user.clone();
    let item_id = cx.item_id.clone();
    let now = x.modules.clock.now();
    let tool_name = name.to_owned();
    let args = args.clone();
    tokio::task::spawn_blocking(move || match tool_name.as_str() {
        "steve_proposals_search" => {
            let query: String = args["query"]
                .as_str()
                .unwrap_or("")
                .trim()
                .chars()
                .take(PROPOSALS_SEARCH_QUERY_MAX_CHARS)
                .collect();
            let limit = args["limit"]
                .as_u64()
                .map(|n| (n as usize).clamp(1, PROPOSALS_SEARCH_MAX))
                .unwrap_or(PROPOSALS_SEARCH_DEFAULT);
            let rows = store
                .read(|r| steve_store::proposals::search_records(r, &ws, &query, limit, now))
                .map_err(|e| e.to_string())?;
            serde_json::to_string(&json!({
                "kind": "records",
                "proposals": rows,
            }))
            .map_err(|e| e.to_string())
        }
        "steve_proposal_add" => {
            let parsed: McpProposalAddArgs =
                serde_json::from_value(args).map_err(|e| format!("invalid arguments: {e}"))?;
            let req = steve_types::CreateProposalRequest {
                title: parsed.title,
                source_kind: parsed
                    .source_kind
                    .unwrap_or(steve_types::ProposalSourceKind::SteveFound),
                source_quote: parsed.source_quote,
                source_link: parsed.source_link,
                source_thread_key: parsed.source_thread_key,
                source_external_ref: parsed.source_external_ref,
                project_id: parsed.project_id,
                project_assign_mode: None,
                tags: parsed.tags,
                suggested_tag: None,
                proposer_party_id: None,
                proposer_name: parsed.proposer_name,
                beneficiary_party_id: None,
                beneficiary_name: String::new(),
                owner_party_id: None,
                owner_name: String::new(),
                conclusion: parsed.conclusion,
                known_context: parsed.known_context,
                options: Vec::new(),
                recommendation: parsed.recommendation,
                why_parked: parsed.why_parked,
                capability_kind: None,
                capability_hint: String::new(),
                capability_connect_target: None,
                wake_kind: parsed.wake_kind,
                wake_at: parsed.wake_at,
                wake_lead_ms: None,
                wake_condition_label: parsed.wake_condition_label,
                wake_target_ref: parsed.wake_target_ref,
                link_reason: String::new(),
                related_item_id: None,
                related_proposal_id: None,
                origin_offer_message_id: None,
                origin_offer_id: None,
                // Agent/MCP ingests are always subject to weekly auto-ingest caps and filter rules.
                is_auto: true,
                is_maintenance: parsed.is_maintenance,
                maintenance_reason: parsed.maintenance_reason,
            };
            if let Err(fields) = crate::api::proposals::validate_create_proposal(&req) {
                return Err(format!("invalid proposal fields: {}", fields.join(", ")));
            }
            let res = store
                .write(|w| steve_store::proposals::ingest_proposal(w, &ws, &actor, &req, now))
                .map_err(|e| e.to_string())?;
            serde_json::to_string(&res).map_err(|e| e.to_string())
        }
        "steve_proposal_return" => {
            let parsed: McpProposalReturnArgs =
                serde_json::from_value(args).map_err(|e| format!("invalid arguments: {e}"))?;
            let proposal_id = parsed.proposal_id.trim();
            if proposal_id.is_empty() {
                return Err("proposal_id is required".to_owned());
            }
            let reason = parsed.reason.trim().to_owned();
            if let Err(msg) = crate::api::proposals::validate_reason_bound(&reason) {
                return Err(msg.to_owned());
            }
            let requested_parent = parsed
                .parent_item_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            let effective_parent = match (item_id.as_deref(), requested_parent.as_deref()) {
                (Some(bound_item), Some(req_parent)) if bound_item != req_parent => {
                    return Err(
                        "parent_item_id must match the active item bound to this session"
                            .to_owned(),
                    );
                }
                (Some(bound_item), _) => bound_item.to_owned(),
                (None, Some(req_parent)) => req_parent.to_owned(),
                (None, None) => {
                    return Err(
                        "parent_item_id is required when session is not bound to an item"
                            .to_owned(),
                    );
                }
            };
            let updated = store
                .write(|w| {
                    steve_store::proposals::return_from_parent(
                        w,
                        &ws,
                        &actor,
                        proposal_id,
                        Some(effective_parent.as_str()),
                        &reason,
                        now,
                    )
                })
                .map_err(|e| e.to_string())?;
            serde_json::to_string(&updated).map_err(|e| e.to_string())
        }
        _ => Err(format!("unknown proposal tool: {tool_name}")),
    })
    .await
    .unwrap_or_else(|e| Err(e.to_string()))
}

/// Enforce the workspace's upgrade authority before consulting the assembled updater.
async fn call_upgrade(x: &Extra, cx: &mcp::McpCx, args: &Value) -> Result<String, String> {
    let check_cx = cx.clone();
    let store = x.store.clone();
    let is_owner = tokio::task::spawn_blocking(move || {
        store
            .read(|r| Ok::<_, steve_store::StoreError>(is_upgrade_owner(r, &check_cx)))
            .unwrap_or(false)
    })
    .await
    .unwrap_or(false);
    if args["action"] == "request" && !is_owner {
        Err(
            "共享工作空间或非实例管理员的工作空间目前只能检查/查看升级；请实例管理员从设置发起升级"
                .into(),
        )
    } else {
        match crate::upgrades::Updates::new(&x.cfg).map_err(|e| e.to_string()) {
            Ok(u) => u
                .agent(
                    cx.session_id.as_deref().unwrap_or_default(),
                    &args,
                    is_owner,
                )
                .await
                .map_err(|e| e.to_string()),
            Err(e) => Err(e),
        }
    }
}

/// Validate and route the item's source update with the original stable intent identity.
async fn reply_source(x: &Extra, cx: &mcp::McpCx, args: &Value) -> Result<String, String> {
    match (
        args.get("text").and_then(Value::as_str),
        cx.item_id.as_deref(),
    ) {
        (None, _) => Err(format!(
            "MCP error -32602: Input validation error: Invalid arguments for tool {REPLY_SOURCE}: Invalid input: expected string, received {} at text",
            if args.get("text").is_none() {
                "undefined"
            } else {
                "other"
            }
        )),
        (Some(_), None) => Ok(steve_channels::outbound::SRC_NO_SOURCE.to_string()),
        (Some(text), Some(item)) => {
            let who = steve_modules::Caller {
                ws: cx.ws.clone(),
                me: cx.user.clone(),
            };
            // Without a key, the same update from this session has the same intent identity
            // after a tool timeout or Hub restart, not a fresh UUID.
            let key = args["key"].as_str().map(str::to_string).unwrap_or_else(|| {
                format!(
                    "source:{}:{}:{}",
                    cx.session_id.as_deref().unwrap_or("none"),
                    item,
                    steve_channels::outbound::text_hash(text),
                )
            });
            x.tools
                .outbox
                .reply_source_as(
                    &x.tools.channels,
                    &who,
                    item,
                    text,
                    &key,
                    args["space_id"].as_str().map(str::to_string),
                    args["party_id"].as_str().map(str::to_string),
                )
                .await
                .map(|d| match d {
                    Some(d) => serde_json::to_string(&d).unwrap_or_default(),
                    None => steve_channels::outbound::SRC_NO_SOURCE.to_string(),
                })
                .map_err(|e| e.to_string())
        }
    }
}

/// A module's tool by name; `None`: no module serves it.
pub(crate) async fn call_module(
    x: &Extra,
    s: steve_store::Session,
    name: &str,
    args: Value,
) -> Option<Result<String, String>> {
    let owner = owner_of(name)?;
    Some(call_owned(x, s, owner, name, args).await)
}

/// The modules' complete definitions for the shared registry.
pub(crate) fn module_tools() -> Vec<Value> {
    extra_tools()
}

#[cfg(test)]
mod session_identity_tests {
    use super::*;
    use steve_modules::testkit::{ME, OTHER, TestEnv, WS};
    use steve_store::testkit::hub::authority as fixtures;
    #[tokio::test]
    async fn digest_and_knowledge_preserve_personal_and_service_session_identity() {
        let e = TestEnv::new(|_| {});
        fixtures::seed_digest_identity_bot(e.store(), WS).unwrap();
        let kb = steve_knowledge::Knowledge::new(|_| {});
        let app = steve_knowledge::routes(kb).with_state(e.modules.clone());
        let mut docs = Vec::new();
        for (user, visibility) in [(ME, "private"), (OTHER, "private"), (ME, "workspace")] {
            let (status, doc) = steve_modules::testkit::call(
                &app, Some(&steve_modules::testkit::caller(WS, user)), "POST", "/kb/notes",
                Some(&json!({"title": "Identity boundary", "body": "source evidence", "visibility": visibility})),
            ).await;
            assert_eq!(status, 200, "{doc}");
            docs.push(doc["id"].as_str().unwrap().to_string());
        }
        for user in [None, Some(ME), Some(OTHER)] {
            let item = e
                .store()
                .items()
                .create(
                    WS,
                    &steve_store::NewItem {
                        tags: vec![
                            e.store()
                                .tags()
                                .kinds(WS)
                                .unwrap()
                                .into_iter()
                                .find(|tag| tag.name == "feat")
                                .unwrap()
                                .id,
                        ],
                        title: "Digest fixture".into(),
                        goal: String::new(),
                        bot_id: "steve".into(),
                        project_id: None,
                        kind: None,
                        phase: None,
                        source: None,
                        parent: None,
                        requested_by: user.map(str::to_string),
                        title_fallback: false,
                        origin: steve_types::ItemOrigin::Requested {
                            by: steve_types::RequestedBy::Member { id: ME.into() },
                        },
                    },
                )
                .unwrap()
                .unwrap();
            let session = e
                .store()
                .sessions()
                .create(&steve_store::NewSession {
                    workspace_id: WS.into(),
                    item_id: Some(item.id),
                    harness: "fixture".into(),
                    ..Default::default()
                })
                .unwrap();
            // Node sessions pin identity; a later requester edit cannot lend a different user's access.
            e.store()
                .write(|w| {
                    fixtures::bind_session(w, &session.id, "node")?;
                    super::super::principal::record_in(w, &session.id, None)
                })
                .unwrap();
            let cx = session_cx(e.store(), &session).unwrap();
            assert_eq!(cx.user, user.unwrap_or("svc:default"));
            assert!(
                mcp::call_sync(
                    &e.modules,
                    &Ports::default(),
                    &cx,
                    mcp::FIND,
                    &json!({"query": "nobody"})
                )
                .is_ok()
            );
            if user.is_none() {
                assert_eq!(fixtures::party_records(e.store(), WS, &cx.user).unwrap(), 0);
            }
            assert_eq!(
                e.store()
                    .read(|c| steve_store::ItemEvidence(c)
                        .requester(WS, cx.item_id.as_deref().unwrap()))
                    .unwrap()
                    .as_deref(),
                user
            );
            // Personal reads are unconditional; service audiences stay workspace-only.
            // Session identity and the owner-only digest tool remain pinned.
            for (index, doc) in docs.iter().enumerate() {
                assert_eq!(
                    steve_knowledge::tools::read(&e.modules, &cx, doc, 0.0).is_ok(),
                    user.is_some() || index == 2,
                    "caller {user:?}, doc {doc}"
                );
            }
            assert_eq!(
                steve_digest::tools::call_sync(
                    &e.modules,
                    &cx,
                    steve_digest::tools::BATCH,
                    &json!({})
                )
                .is_ok(),
                user == Some(ME)
            );
            if user == Some(OTHER) {
                fixtures::remove_member(e.store(), WS, OTHER).unwrap();
                let cx = session_cx(e.store(), &session).unwrap();
                assert_eq!(cx.user, "svc:default");
                assert!(steve_knowledge::tools::read(&e.modules, &cx, &docs[1], 0.0).is_err());
                assert!(steve_knowledge::tools::read(&e.modules, &cx, &docs[2], 0.0).is_ok());
                assert!(
                    e.store()
                        .read(|c| steve_store::ItemEvidence(c)
                            .requester(WS, cx.item_id.as_deref().unwrap()))
                        .unwrap()
                        .is_none()
                );
            }
        }
    }
}

#[cfg(test)]
mod devices_tests {
    use super::*;
    use steve_modules::testkit::{ME, TestEnv, WS};

    #[test]
    fn steve_devices_require_merges_tags_additively_rejects_bad_and_clears_when_empty() {
        let e = TestEnv::new(|_| {});
        steve_store::testkit::hub::authority::seed_digest_identity_bot(e.store(), WS).unwrap();
        let feat_tag = e
            .store()
            .tags()
            .kinds(WS)
            .unwrap()
            .into_iter()
            .find(|tag| tag.name == "feat")
            .unwrap()
            .id;
        let item = e
            .store()
            .items()
            .create(
                WS,
                &steve_store::NewItem {
                    tags: vec![feat_tag],
                    title: "Device tag test".into(),
                    goal: String::new(),
                    bot_id: "steve".into(),
                    project_id: None,
                    kind: None,
                    phase: None,
                    source: None,
                    parent: None,
                    requested_by: None,
                    title_fallback: false,
                    origin: steve_types::ItemOrigin::Requested {
                        by: steve_types::RequestedBy::Member { id: ME.into() },
                    },
                },
            )
            .unwrap()
            .unwrap();
        let cx = mcp::McpCx {
            ws: WS.into(),
            user: ME.into(),
            bot_id: "steve".into(),
            item_id: Some(item.id.clone()),
            session_id: None,
            ..Default::default()
        };
        let schema = devices_tool();
        assert_eq!(schema["inputSchema"]["properties"]["tags"]["type"], "array");
        assert!(schema["inputSchema"]["properties"]["tag"].is_null());

        // 1. Add first batch of tags (normalizes casing and deduplicates).
        let res1 = devices(
            e.store(),
            &cx,
            &json!({"action": "require", "tags": ["GPU", "linux", "gpu"]}),
        )
        .unwrap();
        assert!(res1.contains("gpu") && res1.contains("linux"), "{res1}");
        let stored1 = e
            .store()
            .read(|r| steve_store::nodes::item_tags(r, &item.id))
            .unwrap();
        assert_eq!(stored1, vec!["gpu".to_string(), "linux".to_string()]);

        // 2. Subsequent `require` appends additively without dropping existing tags.
        let res2 = devices(
            e.store(),
            &cx,
            &json!({"action": "require", "tags": ["fast", "linux"]}),
        )
        .unwrap();
        assert!(res2.contains("fast"), "{res2}");
        let stored2 = e
            .store()
            .read(|r| steve_store::nodes::item_tags(r, &item.id))
            .unwrap();
        assert_eq!(
            stored2,
            vec!["fast".to_string(), "gpu".to_string(), "linux".to_string()]
        );

        // 3. Invalid or overflowing tags fail cleanly without mutating stored tags.
        assert!(
            devices(
                e.store(),
                &cx,
                &json!({"action": "require", "tags": ["not ok!"]})
            )
            .is_err()
        );
        let too_many: Vec<String> = (0..=steve_core::gateway::MAX_NODE_TAGS_PER_ITEM)
            .map(|i| format!("t{i}"))
            .collect();
        assert!(
            devices(
                e.store(),
                &cx,
                &json!({"action": "require", "tags": too_many})
            )
            .is_err()
        );
        let after_err = e
            .store()
            .read(|r| steve_store::nodes::item_tags(r, &item.id))
            .unwrap();
        assert_eq!(after_err, stored2);

        // 3b. Legacy `tag`, missing `tags`, and `tags: null` must be rejected without clearing existing tags.
        for bad_args in [
            json!({"action": "require", "tag": "extra"}),
            json!({"action": "require"}),
            json!({"action": "require", "tags": null}),
        ] {
            let err = devices(e.store(), &cx, &bad_args).unwrap_err();
            assert!(
                err.contains("tags"),
                "error should mention `tags` for {bad_args}: {err}"
            );
        }
        let after_legacy = e
            .store()
            .read(|r| steve_store::nodes::item_tags(r, &item.id))
            .unwrap();
        assert_eq!(after_legacy, stored2);

        // 4. Explicit empty `tags` clears required tags.
        devices(e.store(), &cx, &json!({"action": "require", "tags": []})).unwrap();
        let cleared = e
            .store()
            .read(|r| steve_store::nodes::item_tags(r, &item.id))
            .unwrap();
        assert!(cleared.is_empty());
    }
}

#[cfg(test)]
mod upgrade_tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn upgrade_uses_the_assembled_home_without_process_steve_home() {
        const CHILD: &str = "STEVE_TEST_UPGRADE_HOME_CHILD";
        if std::env::var_os(CHILD).is_none() {
            // Exercise a missing process variable without mutating a parallel test's environment.
            let process_home = tempfile::tempdir().unwrap();
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "wire::mcp_extra::upgrade_tests::upgrade_uses_the_assembled_home_without_process_steve_home",
                    "--nocapture",
                ])
                .env(CHILD, "1")
                .env_remove("STEVE_HOME")
                .env("HOME", process_home.path())
                .env("STEVE_MANAGED", "1")
                .env("STEVE_VAULT_KEYSTORE", "file")
                .status()
                .unwrap();
            assert!(status.success(), "isolated upgrade test: {status}");
            assert!(
                !process_home.path().join(".steve").exists(),
                "the process HOME must not receive Hub data or upgrade files"
            );
            return;
        }
        assert!(std::env::var_os("STEVE_HOME").is_none());
        tokio::runtime::Runtime::new().unwrap().block_on(async {
            steve_modules::net::forbid_in_this_process();
            let dir = tempfile::tempdir().unwrap();
            let home = dir.path().join("hub");
            let vars: std::collections::HashMap<&str, String> = [
                ("HOME", dir.path().display().to_string()),
                ("STEVE_HOME", home.display().to_string()),
                ("STEVE_PORT", "18990".into()),
                ("STEVE_NO_RESUME", "1".into()),
                ("STEVE_VAULT_KEYSTORE", "file".into()),
                ("STEVE_BACKUP", "off".into()),
                ("STEVE_REPO", dir.path().join("no-repo").display().to_string()),
                ("STEVE_WEB_DIR", dir.path().join("no-web").display().to_string()),
                ("CODEX_HOME", dir.path().join("codex").display().to_string()),
            ]
            .into_iter()
            .collect();
            let get = move |k: &str| {
                vars.get(k).cloned().or_else(|| {
                    k.starts_with("STEVE_ADAPTER_")
                        .then(|| "/usr/bin/false".into())
                })
            };
            let cfg = Arc::new(crate::config::Config::from_vars(&get).unwrap());
            for path in [&cfg.data_dir, &cfg.worktrees, &cfg.scratch] {
                std::fs::create_dir_all(path).unwrap();
            }
            let wired = super::super::wire_with(&cfg, &crate::bus::Bus::new(Arc::new(steve_runtime::cache::Caches::new(cfg.cache))), Arc::new(get))
                .unwrap();
            let store = &wired.tool_service.extra.store;
            store.ensure_workspace().unwrap();
            store.users().create("owner", "Owner", None, "owner").unwrap();
            let session = store.sessions().create(&steve_store::NewSession {
                workspace_id: steve_store::WS.into(),
                harness: "fixture".into(),
                ..Default::default()
            }).unwrap();
            let text = wired.tool_service.call(
                session.clone(),
                "steve_upgrade",
                json!({"action": "request", "version": "99.0.0", "idempotency_key": "assembled-home"}),
            ).await.unwrap();
            let op: crate::upgrades::Operation = serde_json::from_str(&text).unwrap();
            assert_eq!(op.phase, "awaiting_approval");
            assert_eq!(op.requested_by, format!("agent:{}", session.id));
            let journal = crate::upgrades::Updates::journal(&home);
            assert_eq!(journal.active().unwrap().unwrap().id, op.id);
            let saved: crate::upgrades::Operation = crate::upgrades::read(
                &home.join("updates/operations").join(format!("{}.json", op.id)),
            ).unwrap();
            assert_eq!(saved.idempotency_key, "assembled-home");
            wired.domain.shutdown().await;
        });
    }

    #[tokio::test]
    async fn mcp_upgrade_status_redacts_drain_and_error_outside_sole_owner_workspace() {
        use crate::upgrades::{Operation, OperationSource, Updates, runner};

        steve_modules::net::forbid_in_this_process();
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("hub");
        let vars: std::collections::HashMap<&str, String> = [
            ("HOME", dir.path().display().to_string()),
            ("STEVE_HOME", home.display().to_string()),
            ("STEVE_PORT", "0".into()),
            ("STEVE_VERSION", "0.24.0".into()),
            ("STEVE_FORBID_REAL_HOSTS", "1".into()),
            ("STEVE_NO_RESUME", "1".into()),
            ("STEVE_VAULT_KEYSTORE", "file".into()),
            ("STEVE_BACKUP", "off".into()),
            (
                "STEVE_REPO",
                dir.path().join("no-repo").display().to_string(),
            ),
            (
                "STEVE_WEB_DIR",
                dir.path().join("no-web").display().to_string(),
            ),
            ("CODEX_HOME", dir.path().join("codex").display().to_string()),
        ]
        .into_iter()
        .collect();
        let get = move |k: &str| {
            vars.get(k).cloned().or_else(|| {
                k.starts_with("STEVE_ADAPTER_")
                    .then(|| "/usr/bin/false".into())
            })
        };
        let cfg = Arc::new(crate::config::Config::from_vars(&get).unwrap());
        for path in [&cfg.data_dir, &cfg.worktrees, &cfg.scratch] {
            std::fs::create_dir_all(path).unwrap();
        }
        let wired = super::super::wire_with(
            &cfg,
            &crate::bus::Bus::new(Arc::new(steve_runtime::cache::Caches::new(cfg.cache))),
            Arc::new(get),
        )
        .unwrap();
        let store = &wired.tool_service.extra.store;
        store.ensure_workspace().unwrap();
        let owner_id = store
            .users()
            .create("owner", "Owner", None, "owner")
            .unwrap();
        let member_id = store
            .users()
            .create("member", "Member", None, "member")
            .unwrap();
        let ws_owner = store
            .workspaces()
            .create(
                &steve_store::NewWorkspace {
                    name: "Owner only".into(),
                    ..Default::default()
                },
                &owner_id,
            )
            .unwrap()
            .id;
        let ws_member = store
            .workspaces()
            .create(
                &steve_store::NewWorkspace {
                    name: "Member only".into(),
                    ..Default::default()
                },
                &member_id,
            )
            .unwrap()
            .id;

        let cur_id = "11111111-1111-4111-8111-111111111111";
        let hist_id = "22222222-2222-4222-8222-222222222222";
        let snap: crate::backup::SnapshotId =
            serde_json::from_value(json!("a".repeat(64))).unwrap();
        let updates = Updates::new(&cfg).unwrap();
        let home_str = home.display().to_string();
        updates
            .save(&Operation {
                id: cur_id.into(),
                idempotency_key: "web-upgrade:Infranite/steve:0.24.2".into(),
                version: "0.24.2".into(),
                phase: "failed".into(),
                created_at: 2_000,
                updated_at: 2_500,
                requested_by: "owner".into(),
                approved_by: Some("owner".into()),
                approved_at: Some(2_100),
                error: Some(
                    "drain failed (120s); blocking: POST /api/test/hang/{id} (x2, oldest 2m), node:ST-23"
                        .into(),
                ),
                error_code: None,
                failed_phase: Some("drain".into()),
                previous: Some(format!("{home_str}/releases/0.24.0")),
                previous_version: Some("0.24.0".into()),
                target: Some(format!("{home_str}/releases/0.24.2")),
                source: OperationSource::InApp,
                runner: Some(runner::Spec {
                    kind: "release_bundle".into(),
                    source: "https://github.com/Infranite/steve.git".into(),
                    commit: Some("deadbeef".into()),
                    log: Some(format!("{home_str}/logs/upgrade-current.log")),
                    launched_at: Some(2_200),
                }),
                backup_snapshot: Some(snap.clone()),
                progress: None,
                drain: Some(json!({
                    "maintenance": true,
                    "ready": false,
                    "blockers": [
                        {
                            "kind": "activity",
                            "state": "http_mutation",
                            "count": 2,
                            "requests": [{"method": "POST", "route": "/api/test/hang/{id}", "started_at": 1000, "age_ms": 120_000}]
                        },
                        {
                            "kind": "node_turn",
                            "item_id": "ST-23",
                            "state": "running"
                        }
                    ]
                })),
            })
            .unwrap();
        updates
            .save(&Operation {
                id: hist_id.into(),
                idempotency_key: "web-upgrade:Infranite/steve:0.24.1".into(),
                version: "0.24.1".into(),
                phase: "failed".into(),
                created_at: 1_000,
                updated_at: 1_500,
                requested_by: "owner".into(),
                approved_by: Some("owner".into()),
                approved_at: Some(1_100),
                error: Some(
                    "drain failed (120s); blocking: POST /api/old/route (1m), node:ST-11".into(),
                ),
                error_code: None,
                failed_phase: Some("drain".into()),
                previous: Some(format!("{home_str}/releases/0.23.9")),
                previous_version: Some("0.23.9".into()),
                target: Some(format!("{home_str}/releases/0.24.1")),
                source: OperationSource::InApp,
                runner: Some(runner::Spec {
                    kind: "release_bundle".into(),
                    source: "https://github.com/Infranite/steve.git".into(),
                    commit: Some("cafebabe".into()),
                    log: Some(format!("{home_str}/logs/upgrade-hist.log")),
                    launched_at: Some(1_200),
                }),
                backup_snapshot: Some(snap),
                progress: None,
                drain: Some(json!({
                    "maintenance": true,
                    "ready": false,
                    "blockers": [{"kind": "node_turn", "item_id": "ST-11", "state": "running"}]
                })),
            })
            .unwrap();

        let owner_expected = serde_json::to_value(updates.status_for(true).unwrap()).unwrap();
        let member_expected = serde_json::to_value(updates.status_for(false).unwrap()).unwrap();

        // 1. Sole instance owner (both user principal and workspace service principal) keeps full details.
        let owner_session = store
            .sessions()
            .create(&steve_store::NewSession {
                workspace_id: ws_owner.clone(),
                harness: "fixture".into(),
                ..Default::default()
            })
            .unwrap();
        let via_service = wired
            .tool_service
            .call(owner_session, "steve_upgrade", json!({"action": "status"}))
            .await
            .unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&via_service).unwrap(),
            owner_expected
        );

        let owner_personal = call_upgrade(
            &wired.tool_service.extra,
            &mcp::McpCx {
                ws: ws_owner.clone(),
                user: owner_id.clone(),
                bot_id: "steve".into(),
                item_id: None,
                session_id: Some("sess-owner".into()),
                ..Default::default()
            },
            &json!({"action": "status"}),
        )
        .await
        .unwrap();
        let owner_val: Value = serde_json::from_str(&owner_personal).unwrap();
        assert_eq!(owner_val, owner_expected);
        assert_eq!(owner_val["capability"]["owner"], true);
        assert!(owner_val["operation"]["drain"].is_object());
        assert!(
            owner_val["operation"]["error"]
                .as_str()
                .unwrap()
                .contains("POST /api/test/hang/{id}")
        );
        assert!(
            owner_val["operation"]["error"]
                .as_str()
                .unwrap()
                .contains("node:ST-23")
        );

        // 2. Non-owner workspace (including via real ToolService dispatch) gets the redacted member view.
        let member_session = store
            .sessions()
            .create(&steve_store::NewSession {
                workspace_id: ws_member.clone(),
                harness: "fixture".into(),
                ..Default::default()
            })
            .unwrap();
        let member_via_service = wired
            .tool_service
            .call(member_session, "steve_upgrade", json!({"action": "status"}))
            .await
            .unwrap();
        let assert_redacted = |raw: &str, label: &str| {
            let v: Value = serde_json::from_str(raw).unwrap();
            assert_eq!(
                v, member_expected,
                "{label} must match HTTP member redaction"
            );
            assert_eq!(v["capability"]["owner"], false, "{label}: owner flag");
            assert_eq!(
                v["capability"]["can_execute"], false,
                "{label}: can_execute"
            );
            assert!(v["backup"].is_null(), "{label}: backup");
            assert!(v["install"]["home"].is_null(), "{label}: install.home");
            assert_eq!(v["operation"]["phase"], "failed", "{label}: phase");
            assert_eq!(v["operation"]["version"], "0.24.2", "{label}: version");
            assert!(
                v["operation"]["drain"].is_null(),
                "{label}: operation.drain"
            );
            assert!(
                v["operation"]["error"].is_null(),
                "{label}: operation.error"
            );
            assert!(v["history"][0]["drain"].is_null(), "{label}: history.drain");
            assert!(v["history"][0]["error"].is_null(), "{label}: history.error");
            for leaked in [
                "/api/test/hang",
                "/api/old/route",
                "ST-23",
                "ST-11",
                "upgrade-current.log",
                "upgrade-hist.log",
            ] {
                assert!(!raw.contains(leaked), "{label} leaked `{leaked}`: {raw}");
            }
        };
        assert_redacted(&member_via_service, "member workspace session");

        let member_personal = call_upgrade(
            &wired.tool_service.extra,
            &mcp::McpCx {
                ws: ws_member,
                user: member_id.clone(),
                bot_id: "steve".into(),
                item_id: None,
                session_id: Some("sess-member".into()),
                ..Default::default()
            },
            &json!({"action": "status"}),
        )
        .await
        .unwrap();
        assert_redacted(&member_personal, "member workspace personal");

        // 3. Shared workspace (`default` holds both `owner` and `member`) redacts for everyone.
        for (label, user) in [
            ("shared workspace owner", owner_id),
            (
                "shared workspace service",
                format!("svc:{}", steve_store::WS),
            ),
        ] {
            let raw = call_upgrade(
                &wired.tool_service.extra,
                &mcp::McpCx {
                    ws: steve_store::WS.into(),
                    user,
                    bot_id: "steve".into(),
                    item_id: None,
                    session_id: Some("sess-shared".into()),
                    ..Default::default()
                },
                &json!({"action": "status"}),
            )
            .await
            .unwrap();
            assert_redacted(&raw, label);
        }

        // 4. Spoofed non-owner or foreign service principal inside `ws_owner` still gets redacted.
        for (label, user) in [
            ("spoofed member in owner ws", member_id),
            ("spoofed foreign svc in owner ws", "svc:other".into()),
        ] {
            let raw = call_upgrade(
                &wired.tool_service.extra,
                &mcp::McpCx {
                    ws: ws_owner.clone(),
                    user,
                    bot_id: "steve".into(),
                    item_id: None,
                    session_id: Some("sess-spoof".into()),
                    ..Default::default()
                },
                &json!({"action": "status"}),
            )
            .await
            .unwrap();
            assert_redacted(&raw, label);
        }

        wired.domain.shutdown().await;
    }

    #[test]
    fn parse_project_bind_propose_args_enforces_typed_request_contract() {
        let (pid, nid, req) = parse_project_bind_propose_args(&json!({
            "project_id": " prj_1 ",
            "node_id": " local ",
            "mode": "directory",
            "path": "/srv/work/repo",
            "reason": "move checkout",
        }))
        .unwrap();
        assert_eq!(pid, "prj_1");
        assert_eq!(nid, "local");
        assert_eq!(req.mode, steve_types::ProjectNodeBindingMode::Directory);
        assert_eq!(req.path.as_deref(), Some("/srv/work/repo"));
        assert_eq!(req.reason.as_deref(), Some("move checkout"));

        for bad in [
            json!("not an object"),
            json!({ "node_id": "local", "mode": "directory" }),
            json!({ "project_id": "   ", "node_id": "local", "mode": "directory" }),
            json!({ "project_id": "prj_1", "mode": "directory" }),
            json!({ "project_id": "prj_1", "node_id": "local", "mode": "invalid" }),
            json!({ "project_id": "prj_1", "node_id": "local", "mode": "directory", "path": 123 }),
            json!({ "project_id": "prj_1", "node_id": "local", "mode": "directory", "extra": true }),
        ] {
            assert!(
                parse_project_bind_propose_args(&bad).is_err(),
                "{bad} must fail typed arg parsing"
            );
        }
    }
}
