//! Steve's `/mcp` for a research run's token (thread-routing §7.4): only read-only tools exist — the
//! knowledge base (`steve_knowledge_search`, `steve_knowledge_read`), this workspace's items
//! (`steve_items_search`, `steve_item_read`) and its agent sessions (`steve_sessions_list`); for a run
//! answering a channel conversation also that chat's thread and media
//! ([`steve_channels::im_conv_mcp`], scoped to its space). Anything else is refused. The token is the run's own
//! (`thread_runs.token_hash`), valid while the run is `running`.

use std::sync::Arc;

use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde::Serialize;
use serde_json::{Value, json};
use steve_node_api::{AdapterStatus, Discovery, HarnessCapability, NodeId, SetupState};
use steve_store::{Store, ThreadTask};

use super::mcp_extra::Extra;

pub const ITEMS_SEARCH: &str = "steve_items_search";
pub const ITEM_READ: &str = "steve_item_read";
pub const SESSIONS_LIST: &str = "steve_sessions_list";
pub const BOTS_LIST: &str = "steve_bots_list";
pub const NODES_LIST: &str = "steve_nodes_list";
pub const TOOLS_SEARCH: &str = steve_modules::caps::tools::SEARCH;
pub const TOOLS_CALL: &str = steve_modules::caps::tools::CALL;
pub const IM_READ: &str = steve_channels::im_mcp::READ;
/// The answer to any other tool.
pub const REFUSED: &str = "This tool is not available in a read-only research run.";
/// Maximum recent completed or failed items reported per Bot by `steve_bots_list`.
const MAX_RECENT_ITEMS_PER_BOT: usize = 5;
/// Maximum age for Node vitals snapshots reported by `steve_nodes_list`.
pub(crate) const NODE_VITALS_MAX_AGE_MS: i64 = 5 * 60 * 1000;

/// Live Hub facts read by `steve_nodes_list` (no extra store queries or network probes).
#[derive(Clone)]
pub struct DispatchFacts {
    pub harnesses: Arc<crate::harnesses::HubHarnesses>,
    pub nodes: Option<Arc<crate::nodes::NodeService>>,
    pub local_node: Option<Arc<dyn Discovery>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct NamedRef {
    pub id: String,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BotLoadInfo {
    pub active_items: usize,
    pub running_sessions: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BotRecentItemInfo {
    pub id: String,
    pub title: String,
    pub outcome: String,
    pub updated_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BotTeamInfo {
    pub id: String,
    pub name: String,
    /// When `Some`, this Team restricts the Bot to these workspace-visible Nodes;
    /// when `None`, all of the Bot's `bound_nodes` apply.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub allowed_nodes: Option<Vec<String>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BotInfo {
    pub id: String,
    pub name: String,
    pub role: String,
    pub specialties: Vec<String>,
    pub enabled: bool,
    pub main: bool,
    pub harness: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    pub effort: String,
    pub perm_mode: String,
    pub teams: Vec<BotTeamInfo>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_project: Option<NamedRef>,
    pub bound_nodes: Vec<String>,
    pub load: BotLoadInfo,
    pub recent_items: Vec<BotRecentItemInfo>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct JoinableBotInfo {
    pub id: String,
    pub name: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub role: String,
    pub harness: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    pub perm_mode: String,
    pub workspaces: Vec<String>,
    pub bound_nodes: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BotsListResponse {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workspace_default_team: Option<NamedRef>,
    pub bots: Vec<BotInfo>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub joinable_bots: Vec<JoinableBotInfo>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct NodeHarnessInfo {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    pub permission_modes: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_model: Option<String>,
    pub models: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct NodeUnavailableHarnessInfo {
    pub name: String,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct NodeLoadInfo {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cpus: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub load_avg: Option<[f64; 3]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mem_available_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mem_total_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub running_sessions: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct NodeCapacityInfo {
    pub sessions: u32,
    pub jobs: u32,
    pub execs: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct NodeDiskInfo {
    pub root: String,
    pub free_bytes: u64,
    pub total_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct NodeInfo {
    pub id: String,
    pub name: String,
    pub online: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub paused: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub link_mode: Option<steve_types::devices::NodeLinkMode>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub transport: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rtt_ms: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub offline_reason: Option<steve_types::devices::NodeOfflineReason>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exec_allowed: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub confinement: Option<steve_node_api::ConfinementStatus>,
    pub tags: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub bound_projects: Vec<NamedRef>,
    pub harnesses: Vec<NodeHarnessInfo>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unavailable_harnesses: Vec<NodeUnavailableHarnessInfo>,
    pub load: NodeLoadInfo,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub capacity: Option<NodeCapacityInfo>,
    pub disk: Vec<NodeDiskInfo>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct NodesListResponse {
    pub nodes: Vec<NodeInfo>,
}

fn schema(props: Value, required: &[&str]) -> Value {
    json!({"$schema": "http://json-schema.org/draft-07/schema#", "type": "object", "properties": props, "required": required})
}

fn dispatch_tool_defs() -> Vec<Value> {
    vec![
        json!({
            "name": BOTS_LIST,
            "description": "List this workspace's Bots (id, name, role, specialties, harness, model, reasoning effort, permission mode, Teams with per-Team allowed_nodes, default project, bound execution Nodes, load, and recent items), plus `joinable_bots` owned by the workspace owner in other workspaces (a Bot can belong to multiple workspaces). Remote machines run via the Steve Node channel, never SSH. Call this with steve_nodes_list before choosing or explaining Bot dispatch.",
            "inputSchema": schema(json!({}), &[]),
        }),
        json!({
            "name": NODES_LIST,
            "description": "List execution Nodes visible in this workspace with online status, paused state, link_mode (`normal` or `upgrade_only`), transport (`local`, `tailcat`, `direct`, `proxy`), rtt_ms, offline_reason, exec_allowed (from Node execution policy), OS confinement (`bubblewrap` / `seatbelt` / `unconfined`), tags, actively bound projects, ready harnesses (version, supported permission modes, default model, models), unavailable_harnesses with reasons, load, capacity limits, and disk space. Remote machines are operated through the Steve Node channel (Bot sessions / Node operations), NEVER SSH (tailcat SSH is only for initial remote Node installation). Use this with steve_bots_list to inspect Node readiness and verify Bot Nodes ∩ Project Nodes before dispatching work.",
            "inputSchema": schema(json!({}), &[]),
        }),
    ]
}

/// The tools a research run sees.
pub fn tools() -> Vec<Value> {
    let mut v: Vec<Value> = steve_knowledge::tools::tools()
        .iter()
        .filter(|t| {
            matches!(
                t["name"].as_str(),
                Some(steve_knowledge::tools::SEARCH | steve_knowledge::tools::READ)
            )
        })
        .cloned()
        .collect();
    v.push(super::diagnostics::tool());
    v.push(json!({
        "name": ITEMS_SEARCH,
        "description": "Search this workspace's tracked work by ST item ID or words in title, goal or current status. Use this for task progress, not knowledge search. Returns id, title, status and what is happening now.",
        "inputSchema": schema(json!({"query": {"type": "string"}}), &["query"]),
    }));
    v.push(json!({
        "name": ITEM_READ,
        "description": "Read one workspace item by its ST number (for example ST-23). For the owner: current goal with its version, original goal with its version when different, status, plan, the last 20 timeline entries and the latest delivery summary. Shared conversations only receive their item's title, status and current goal. Use this when the user mentions an ST number, especially to compare progress against the original goal.",
        "inputSchema": schema(json!({"id": {"type": "string", "description": "e.g. ST-20"}}), &["id"]),
    }));
    v.push(json!({
        "name": SESSIONS_LIST,
        "description": "List this workspace's agent sessions (Claude Code, Codex …) Steve runs or imported: how many are running, idle or failed, and for each its harness, model, bot, item and title. Use this for questions like how many sessions are running or what the agents are doing now. `all: true` also lists ended ones.",
        "inputSchema": schema(json!({"all": {"type": "boolean"}}), &[]),
    }));
    v.extend(dispatch_tool_defs());
    // These tools only retrieve information. Advertise that fact to MCP clients;
    // authorization still comes from the live run token and the server allowlist.
    for tool in &mut v {
        tool["annotations"] = json!({
            "readOnlyHint": true,
            "destructiveHint": false,
            "openWorldHint": false
        });
    }
    v
}

/// The two read-only inspection tools exposed to an async dispatch Think job.
pub fn dispatch_descriptors() -> Vec<steve_node_api::ToolDescriptor> {
    dispatch_tool_defs()
        .into_iter()
        .map(|t| steve_node_api::ToolDescriptor {
            name: t["name"].as_str().unwrap_or_default().to_string(),
            description: t["description"].as_str().unwrap_or_default().to_string(),
            input_schema: t["inputSchema"].clone(),
            read_only: true,
            annotations: serde_json::Value::Null,
        })
        .collect()
}

/// Which items a run's item tools see. Only the owner reads the answer: the workspace's items, all of
/// them. Anyone else reads it too: only the items this conversation itself produced (its `thread_items`),
/// and of those only what came from it (title, status, goal); no plan, timeline, delivery or “now”.
/// Until the conversation card knows each listener's rights (phase 2), nothing wider is safe to say.
pub enum ItemScope {
    All,
    Conversation(std::collections::HashSet<String>),
}

impl ItemScope {
    /// For the run answering message `origin`, decided again on every call (members change).
    pub fn of(store: &Store, origin: &str) -> Result<Self, String> {
        if own_reader(store, origin)? {
            return Ok(Self::All);
        }
        let Some(m) = store.messages().get(origin).map_err(|e| e.to_string())? else {
            return Ok(Self::Conversation(Default::default()));
        };
        let ids = store
            .read(|r| steve_store::item_repo::in_conversation(r, &m.workspace_id, &m.space))
            .map_err(|e| e.to_string())?;
        Ok(Self::Conversation(ids.into_iter().collect()))
    }

    /// Run-aware scope: `GoalTick` runs have a synthetic `origin_message_id` and authorize
    /// directly via `run.user_id` (`fail-closed`).
    pub fn of_run(store: &Store, run: &ThreadTask) -> Result<Self, String> {
        if run.turn_cause == steve_types::TurnCause::GoalTick.as_str() {
            return Ok(if own_reader_for_run(store, run)? {
                Self::All
            } else {
                Self::Conversation(Default::default())
            });
        }
        Self::of(store, &run.origin_message_id)
    }

    pub(super) fn sees(&self, item: &str) -> bool {
        match self {
            Self::All => true,
            Self::Conversation(ids) => ids.contains(item),
        }
    }
}

/// `steve_items_search`: up to 20 items whose title or goal contain every word of the query
/// (in a conversation scope: title and goal, among its own items).
pub fn items_search(
    store: &Store,
    ws: &str,
    scope: &ItemScope,
    query: &str,
) -> Result<String, String> {
    let words: Vec<String> = query.split_whitespace().map(str::to_lowercase).collect();
    let items = store.items().all(ws).map_err(|e| e.to_string())?;
    let mut out = vec![];
    for i in items.into_iter().filter(|i| scope.sees(&i.id)) {
        let goal = store.items().goal(&i.id).unwrap_or_default();
        let hay = format!("{} {} {}", i.id, i.title, goal).to_lowercase();
        if words.iter().all(|w| hay.contains(w)) {
            out.push(format!(
                "{} · {} · {}",
                i.id,
                i.title,
                i.outcome.as_deref().unwrap_or_else(|| i.phase.as_str())
            ));
        }
        if out.len() >= 20 {
            break;
        }
    }
    Ok(if out.is_empty() {
        "No items match.".into()
    } else {
        out.join("\n")
    })
}

fn session_label(s: &str) -> &str {
    match s {
        "running" => "运行中",
        "starting" => "启动中",
        "idle" => "空闲",
        "error" => "出错",
        "ended" => "已结束",
        o => o,
    }
}

/// `steve_sessions_list`: the workspace's sessions by status, then up to 40 of them, newest first
/// (ended ones only with `all`).
pub fn sessions_list(store: &Store, ws: &str, all: bool) -> Result<String, String> {
    let list = store.sessions().list(Some(ws)).map_err(|e| e.to_string())?;
    let mut counts: Vec<(String, usize)> = vec![];
    for s in &list {
        match counts.iter_mut().find(|(k, _)| *k == s.status) {
            Some((_, n)) => *n += 1,
            None => counts.push((s.status.clone(), 1)),
        }
    }
    let busy = list
        .iter()
        .filter(|s| matches!(s.status.as_str(), "running" | "starting"))
        .count();
    let mut out = format!(
        "共 {} 个会话，正在运行 {busy} 个（{}）。\n",
        list.len(),
        counts
            .iter()
            .map(|(k, n)| format!("{} {n}", session_label(k)))
            .collect::<Vec<_>>()
            .join("，")
    );
    let shown: Vec<_> = list
        .iter()
        .filter(|s| all || s.status != "ended")
        .take(40)
        .collect();
    if shown.is_empty() {
        out.push_str("没有未结束的会话。\n");
    }
    for s in shown {
        out.push_str(&format!(
            "{} · {} · {} · {} · bot {} · 事项 {} · {}{}\n",
            s.id,
            s.harness,
            s.model.as_deref().unwrap_or("默认模型"),
            session_label(&s.status),
            s.bot_id.as_deref().unwrap_or("-"),
            s.item_id.as_deref().unwrap_or("-"),
            s.title,
            if s.source.is_empty() || s.source == "steve" {
                String::new()
            } else {
                format!(" · 来源 {}", s.source)
            }
        ));
    }
    Ok(out)
}

/// `steve_bots_list`: strongly-typed workspace Bot facts for Steve's dispatch judgment.
/// `joinable_owner` must only be supplied for a verified workspace owner so non-owner members
/// never learn names/Bots from the owner's other private workspaces.
pub fn bots_list(
    store: &Store,
    ws: &str,
    joinable_owner: Option<&str>,
) -> Result<BotsListResponse, String> {
    let (mut facts, joinable_rows) = store
        .read(|r| {
            let facts =
                steve_store::bot_dispatch::workspace_bot_facts(r, ws, MAX_RECENT_ITEMS_PER_BOT)?;
            let joinable = match joinable_owner {
                Some(owner_id) if steve_store::Members::new(r).is_owner(ws, owner_id)? => {
                    steve_store::bot_dispatch::joinable_bots_for_workspace(r, ws, owner_id)?
                }
                _ => Vec::new(),
            };
            Ok::<_, steve_store::StoreError>((facts, joinable))
        })
        .map_err(|e| e.to_string())?;
    let bots = facts
        .bots
        .into_iter()
        .map(|bot| {
            let bot_teams = facts
                .teams
                .iter()
                .filter_map(|t| {
                    let member = t.member(&bot.id)?;
                    let allowed_nodes = member.nodes.as_ref().map(|ns| {
                        ns.iter()
                            .filter(|n| facts.visible_nodes.contains(*n))
                            .cloned()
                            .collect::<Vec<_>>()
                    });
                    Some(BotTeamInfo {
                        id: t.id.clone(),
                        name: t.name.clone(),
                        allowed_nodes,
                    })
                })
                .collect();
            let default_project = facts.default_projects_by_bot.get(&bot.id).and_then(|pid| {
                facts.projects.get(pid).map(|name| NamedRef {
                    id: pid.clone(),
                    name: name.clone(),
                })
            });
            let recent_items = facts
                .recent_items_by_bot
                .remove(&bot.id)
                .unwrap_or_default()
                .into_iter()
                .map(|it| BotRecentItemInfo {
                    id: it.id,
                    title: it.title,
                    outcome: it.outcome,
                    updated_at: it.updated,
                })
                .collect();
            let bound_nodes = facts.bindings_by_bot.remove(&bot.id).unwrap_or_default();
            let active_items = facts.active_items_by_bot.get(&bot.id).copied().unwrap_or(0);
            let running_sessions = facts
                .running_sessions_by_bot
                .get(&bot.id)
                .copied()
                .unwrap_or(0);
            BotInfo {
                id: bot.id,
                name: bot.name,
                role: bot.role,
                specialties: bot.specialties,
                enabled: bot.enabled,
                main: bot.main,
                harness: bot.harness,
                model: bot.model,
                effort: bot.reasoning_effort.as_str().to_owned(),
                perm_mode: bot.perm_mode,
                teams: bot_teams,
                default_project,
                bound_nodes,
                load: BotLoadInfo {
                    active_items,
                    running_sessions,
                },
                recent_items,
            }
        })
        .collect();
    let joinable_bots = joinable_rows
        .into_iter()
        .map(|row| JoinableBotInfo {
            id: row.bot.id,
            name: row.bot.name,
            role: row.bot.role,
            harness: row.bot.harness,
            model: row.bot.model,
            perm_mode: row.bot.perm_mode,
            workspaces: row
                .workspaces
                .into_iter()
                .map(|(id, name)| if name.is_empty() { id } else { name })
                .collect(),
            bound_nodes: row.bound_nodes,
        })
        .collect();
    Ok(BotsListResponse {
        workspace_default_team: facts.default_team.map(|t| NamedRef {
            id: t.id,
            name: t.name,
        }),
        bots,
        joinable_bots,
    })
}

fn ready_harness_info(cap: &HarnessCapability) -> Option<NodeHarnessInfo> {
    if cap
        .setup
        .as_ref()
        .is_some_and(|s| s.state != SetupState::Ready)
    {
        return None;
    }
    let adapter = cap.adapter.as_ref()?;
    if adapter.status != AdapterStatus::Ready || adapter.session_auth_required == Some(true) {
        return None;
    }
    let offer = adapter.session.as_ref()?;
    let permission_modes = adapter
        .execution_modes
        .as_ref()
        .map(|exec| {
            exec.iter()
                .filter(|mode| offer.modes.contains(mode))
                .map(|mode| mode.as_str().to_owned())
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let version = (!cap.version.trim().is_empty())
        .then(|| cap.version.clone())
        .or_else(|| adapter.version.clone().filter(|v| !v.trim().is_empty()));
    let default_model = offer.default_model.clone().filter(|m| !m.trim().is_empty());
    let mut models = Vec::new();
    let source_models = if !offer.models.is_empty() {
        offer
            .models
            .iter()
            .map(|m| m.id.as_str())
            .collect::<Vec<_>>()
    } else {
        cap.models.iter().map(String::as_str).collect::<Vec<_>>()
    };
    for raw in source_models {
        let trimmed = raw.trim();
        if !trimmed.is_empty() && !models.iter().any(|seen| seen == trimmed) {
            models.push(trimmed.to_owned());
        }
    }
    Some(NodeHarnessInfo {
        name: cap.name.clone(),
        version,
        permission_modes,
        default_model,
        models,
    })
}

fn unavailable_harness_reason(cap: &HarnessCapability) -> Option<String> {
    if let Some(setup) = cap.setup.as_ref() {
        match setup.state {
            SetupState::NotInstalled => return Some("not_installed".into()),
            SetupState::Installing => return Some("installing".into()),
            SetupState::Unavailable | SetupState::Unknown => return Some("unavailable".into()),
            SetupState::Ready => {}
        }
    }
    let Some(adapter) = cap.adapter.as_ref() else {
        return Some("unavailable".into());
    };
    if adapter.session_auth_required == Some(true) {
        return Some("signin".into());
    }
    match adapter.status {
        AdapterStatus::AdapterMissing => return Some("not_installed".into()),
        AdapterStatus::InitializeFailed => return Some("initialize_failed".into()),
        AdapterStatus::Ready => {}
    }
    if adapter.session.is_none() {
        return Some(if adapter.session_error.is_some() {
            "session_probe".into()
        } else {
            "unavailable".into()
        });
    }
    None
}

fn parse_transport(raw_link: Option<&str>) -> Option<String> {
    let raw = raw_link?.trim();
    if raw.is_empty() {
        return None;
    }
    let val: Value = serde_json::from_str(raw).ok()?;
    val.get("via")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn parse_confinement(raw_host: Option<&str>) -> Option<steve_node_api::ConfinementStatus> {
    let raw = raw_host?.trim();
    if raw.is_empty() {
        return None;
    }
    let host: steve_node_api::HostInfo = serde_json::from_str(raw).ok()?;
    host.confinement
}

fn classify_offline_reason(
    state: &str,
    failure: Option<&str>,
    last_seen: Option<i64>,
) -> steve_types::devices::NodeOfflineReason {
    use steve_types::devices::NodeOfflineReason::*;
    match (state, failure, last_seen) {
        ("pending", _, _) => AwaitingConfirmation,
        ("revoked", _, _) => Revoked,
        (_, Some(why), _) if why.starts_with("incompatible:") => ProtocolMismatch,
        (_, Some(_), _) => HandshakeFailed,
        (_, None, None) => NeverConnected,
        _ => Unreachable,
    }
}

struct RemoteFacts {
    online: bool,
    paused: bool,
    upgrade_only: bool,
    offline_reason: Option<steve_types::devices::NodeOfflineReason>,
    transport: Option<String>,
    rtt_ms: Option<i64>,
    exec_allowed: Option<bool>,
    confinement: Option<steve_node_api::ConfinementStatus>,
    harnesses: Vec<NodeHarnessInfo>,
    unavailable_harnesses: Vec<NodeUnavailableHarnessInfo>,
    capacity: Option<NodeCapacityInfo>,
}

fn extract_node_harnesses(
    raw_caps: &[HarnessCapability],
) -> (Vec<NodeHarnessInfo>, Vec<NodeUnavailableHarnessInfo>) {
    let mut ready = Vec::new();
    let mut unavailable = Vec::new();
    for cap in raw_caps {
        if let Some(info) = ready_harness_info(cap) {
            ready.push(info);
        } else if let Some(reason) = unavailable_harness_reason(cap) {
            unavailable.push(NodeUnavailableHarnessInfo {
                name: cap.name.clone(),
                reason,
            });
        }
    }
    ready.sort_by(|a, b| a.name.cmp(&b.name));
    unavailable.sort_by(|a, b| a.name.cmp(&b.name));
    (ready, unavailable)
}

#[allow(clippy::too_many_arguments)]
fn inspect_remote_node_facts(
    id: &str,
    state: &str,
    host: Option<&str>,
    link: Option<&str>,
    last_seen: Option<i64>,
    fleet: Option<&crate::nodes::NodeFleet>,
    raw_rtt_ms: Option<i64>,
    harnesses_svc: Option<&crate::harnesses::HubHarnesses>,
) -> RemoteFacts {
    let paused = state == "paused";
    let (online, upgrade_only, generation, cached_caps, link_failure) =
        match (fleet, NodeId::new(id.to_owned()).ok()) {
            (Some(fleet), Some(nid)) => {
                let remote = fleet.remote(&nid);
                let upgrade = remote.is_upgrade();
                let link_gen = (!upgrade).then(|| remote.ready_generation()).flatten();
                let cached = remote.cached_capabilities();
                let online = link_gen.is_some();
                let fail = fleet.link_snapshot(id).link_failure.map(|f| f.reason);
                (online, upgrade, link_gen, cached, fail)
            }
            _ => (false, false, None, None, None),
        };
    let rtt_ms = raw_rtt_ms.filter(|_| online);
    let transport = parse_transport(link);
    let offline_reason = (!online && !upgrade_only)
        .then(|| classify_offline_reason(state, link_failure.as_deref(), last_seen));
    let (harnesses, unavailable_harnesses) = if online {
        let raw_caps = harnesses_svc
            .and_then(|h| h.node_report(id, generation))
            .or_else(|| cached_caps.as_ref().map(|c| c.harnesses.clone()))
            .unwrap_or_default();
        extract_node_harnesses(&raw_caps)
    } else {
        (vec![], vec![])
    };
    let (exec_allowed, capacity) = if online {
        let exec_allowed = cached_caps.as_ref().map(|c| c.capacity.execs > 0);
        let capacity = cached_caps.map(|c| NodeCapacityInfo {
            sessions: c.capacity.sessions,
            jobs: c.capacity.jobs,
            execs: c.capacity.execs,
        });
        (exec_allowed, capacity)
    } else {
        (None, None)
    };
    let confinement = parse_confinement(host);
    RemoteFacts {
        online,
        paused,
        upgrade_only,
        offline_reason,
        transport,
        rtt_ms,
        exec_allowed,
        confinement,
        harnesses,
        unavailable_harnesses,
        capacity,
    }
}

/// Snapshot non-local remote Nodes visible in `ws` over the Node channel.
pub(crate) fn inspect_remote_nodes(
    store: &Store,
    fleet: Option<&crate::nodes::NodeFleet>,
    harnesses: Option<&crate::harnesses::HubHarnesses>,
    ws: &str,
) -> steve_store::Result<Vec<steve_core::runtime::RemoteNodeSnapshot>> {
    let entries =
        store.read(|r| steve_store::node_directory::workspace_nodes_for_inspection(r, ws))?;
    Ok(entries
        .into_iter()
        .map(|entry| {
            let facts = inspect_remote_node_facts(
                &entry.id,
                &entry.state,
                entry.host.as_deref(),
                entry.link.as_deref(),
                entry.last_seen,
                fleet,
                None,
                harnesses,
            );
            steve_core::runtime::RemoteNodeSnapshot {
                id: entry.id,
                name: entry.name,
                online: facts.online,
                paused: facts.paused,
                upgrade_only: facts.upgrade_only,
                offline_reason: facts.offline_reason,
                transport: facts.transport,
                rtt_ms: facts.rtt_ms,
                exec_allowed: facts.exec_allowed,
                confinement: facts.confinement,
                ready_harnesses: facts.harnesses.into_iter().map(|h| h.name).collect(),
                unavailable_harnesses: facts
                    .unavailable_harnesses
                    .into_iter()
                    .map(|u| format!("{} ({})", u.name, u.reason))
                    .collect(),
            }
        })
        .collect())
}

/// `steve_nodes_list`: strongly-typed workspace-visible Node facts for Steve's dispatch judgment.
pub fn nodes_list(
    store: &Store,
    facts: Option<&DispatchFacts>,
    ws: &str,
) -> Result<NodesListResponse, String> {
    struct VisibleNodeEntry {
        id: String,
        name: String,
        local: bool,
        state: String,
        host: Option<String>,
        link: Option<String>,
        last_seen: Option<i64>,
    }

    let (visible, tags_by_node, projects_by_node, project_remotes) = store
        .read(|r| {
            let local_name =
                steve_store::node_directory::name(r, "local")?.unwrap_or_else(|| "Hub".to_string());
            let local_host = steve_store::node_directory::host(r, "local")?;
            let mut list = vec![VisibleNodeEntry {
                id: "local".to_string(),
                name: local_name,
                local: true,
                state: "active".to_string(),
                host: local_host,
                link: None,
                last_seen: None,
            }];
            for n in steve_store::node_directory::workspace_nodes_for_inspection(r, ws)? {
                list.push(VisibleNodeEntry {
                    id: n.id,
                    name: n.name,
                    local: false,
                    state: n.state,
                    host: n.host,
                    link: n.link,
                    last_seen: n.last_seen,
                });
            }
            let tags = steve_store::nodes::all_tags(r)?;
            let projects = steve_store::projects::active_projects_by_node(r, ws)?;
            let mut project_remotes = std::collections::HashMap::new();
            for items in projects.values() {
                for (pid, _) in items {
                    if !project_remotes.contains_key(pid) {
                        let remote_url =
                            steve_store::projects::project(r, ws, pid)?.and_then(|p| p.remote_url);
                        project_remotes.insert(pid.clone(), remote_url);
                    }
                }
            }
            Ok::<_, steve_store::StoreError>((list, tags, projects, project_remotes))
        })
        .map_err(|e| e.to_string())?;
    let since = crate::nodes::now() - NODE_VITALS_MAX_AGE_MS;
    let nodes = visible
        .into_iter()
        .map(|entry| {
            let id = entry.id;
            let name = entry.name;
            let vitals = crate::metrics::latest_node(&id, since);
            let (load, disk) = match vitals {
                Some(v) => (
                    NodeLoadInfo {
                        cpus: v.cpus,
                        load_avg: v.load,
                        mem_available_bytes: v.mem_available,
                        mem_total_bytes: v.mem_total,
                        running_sessions: Some(v.sessions),
                    },
                    v.roots
                        .into_iter()
                        .map(|r| NodeDiskInfo {
                            root: r.root,
                            free_bytes: r.free,
                            total_bytes: r.total,
                        })
                        .collect(),
                ),
                None => (
                    NodeLoadInfo {
                        cpus: None,
                        load_avg: None,
                        mem_available_bytes: None,
                        mem_total_bytes: None,
                        running_sessions: None,
                    },
                    vec![],
                ),
            };
            let (remote, cached_caps) = if entry.local {
                let (online, upgrade_only, generation, cached_caps, rtt_ms, link_failure) =
                    match facts {
                        Some(f) => {
                            let ln = f.local_node.as_ref();
                            let upgrade = ln.is_some_and(|n| n.is_upgrade_only());
                            let cached = ln.and_then(|n| n.cached_capabilities());
                            match (ln, &f.nodes) {
                                (None, _) => (false, false, None, None, None, None),
                                (Some(_), Some(svc)) => {
                                    let link_gen = NodeId::new("local")
                                        .ok()
                                        .and_then(|nid| svc.fleet.remote(&nid).ready_generation());
                                    let online = !upgrade
                                        && (link_gen.is_some()
                                            || f.harnesses.node_report("local", None).is_some());
                                    let rtt =
                                        svc.registry.rtt("local").filter(|_| online).map(|r| r.0);
                                    let fail = svc
                                        .fleet
                                        .link_snapshot("local")
                                        .link_failure
                                        .map(|f| f.reason);
                                    (online, upgrade, link_gen, cached, rtt, fail)
                                }
                                (Some(_), None) => (!upgrade, upgrade, None, cached, None, None),
                            }
                        }
                        None => (false, false, None, None, None, None),
                    };
                let (harnesses, unavailable_harnesses) = if online {
                    let raw_caps = facts
                        .and_then(|f| f.harnesses.node_report(&id, generation))
                        .or_else(|| cached_caps.as_ref().map(|c| c.harnesses.clone()))
                        .unwrap_or_default();
                    extract_node_harnesses(&raw_caps)
                } else {
                    (vec![], vec![])
                };
                let (exec_allowed, capacity) = if online {
                    let exec_allowed = cached_caps.as_ref().map(|c| c.capacity.execs > 0);
                    let capacity = cached_caps.as_ref().map(|c| NodeCapacityInfo {
                        sessions: c.capacity.sessions,
                        jobs: c.capacity.jobs,
                        execs: c.capacity.execs,
                    });
                    (exec_allowed, capacity)
                } else {
                    (None, None)
                };
                let remote = RemoteFacts {
                    online,
                    paused: false,
                    upgrade_only,
                    offline_reason: (!online && !upgrade_only).then(|| {
                        classify_offline_reason(
                            &entry.state,
                            link_failure.as_deref(),
                            entry.last_seen,
                        )
                    }),
                    transport: Some("local".to_string()),
                    rtt_ms,
                    exec_allowed,
                    confinement: parse_confinement(entry.host.as_deref()),
                    harnesses,
                    unavailable_harnesses,
                    capacity,
                };
                (remote, cached_caps)
            } else {
                let fleet = facts.and_then(|f| f.nodes.as_ref().map(|svc| svc.fleet.as_ref()));
                let cached_caps = match (fleet, NodeId::new(id.clone()).ok()) {
                    (Some(fleet), Some(nid)) => fleet.remote(&nid).cached_capabilities(),
                    _ => None,
                };
                let rtt = facts
                    .and_then(|f| f.nodes.as_ref())
                    .and_then(|svc| svc.registry.rtt(&id).map(|r| r.0));
                let harnesses_svc = facts.map(|f| f.harnesses.as_ref());
                let remote = inspect_remote_node_facts(
                    &id,
                    &entry.state,
                    entry.host.as_deref(),
                    entry.link.as_deref(),
                    entry.last_seen,
                    fleet,
                    rtt,
                    harnesses_svc,
                );
                (remote, cached_caps)
            };
            let bound_projects = projects_by_node
                .get(&id)
                .map(|items| {
                    let check_caps = facts.is_some();
                    store
                        .read::<_, steve_store::StoreError>(|r| {
                            let mut out = Vec::with_capacity(items.len());
                            for (pid, pname) in items {
                                let remote_url =
                                    project_remotes.get(pid).and_then(|u| u.as_deref());
                                if crate::wire::bot_dispatch::can_execute_project_binding(
                                    r,
                                    ws,
                                    pid,
                                    false,
                                    ws,
                                    remote_url,
                                    &id,
                                    cached_caps.as_ref(),
                                    check_caps,
                                )? {
                                    out.push(NamedRef {
                                        id: pid.clone(),
                                        name: pname.clone(),
                                    });
                                }
                            }
                            Ok(out)
                        })
                        .unwrap_or_default()
                })
                .unwrap_or_default();
            let link_mode = if remote.upgrade_only {
                Some(steve_types::devices::NodeLinkMode::UpgradeOnly)
            } else if remote.online {
                Some(steve_types::devices::NodeLinkMode::Normal)
            } else {
                None
            };
            NodeInfo {
                tags: tags_by_node.get(&id).cloned().unwrap_or_default(),
                bound_projects,
                id,
                name,
                online: remote.online,
                paused: remote.paused,
                link_mode,
                transport: remote.transport,
                rtt_ms: remote.rtt_ms,
                offline_reason: remote.offline_reason,
                exec_allowed: remote.exec_allowed,
                confinement: remote.confinement,
                harnesses: remote.harnesses,
                unavailable_harnesses: remote.unavailable_harnesses,
                load,
                capacity: remote.capacity,
                disk,
            }
        })
        .collect();
    Ok(NodesListResponse { nodes })
}

/// Dispatch-job tool execution: only the two read-only Bot/Node inspection tools are allowed.
pub async fn dispatch_call(
    x: &Extra,
    ws: &str,
    name: &str,
    _args: &Value,
) -> Result<String, String> {
    let store = x.store.clone();
    let facts = x.dispatch_facts.clone();
    let ws = ws.to_owned();
    match name {
        BOTS_LIST => tokio::task::spawn_blocking(move || {
            let resp = bots_list(&store, &ws, None)?;
            serde_json::to_string(&resp).map_err(|e| e.to_string())
        })
        .await
        .unwrap_or_else(|e| Err(e.to_string())),
        NODES_LIST => tokio::task::spawn_blocking(move || {
            let resp = nodes_list(&store, facts.as_ref(), &ws)?;
            serde_json::to_string(&resp).map_err(|e| e.to_string())
        })
        .await
        .unwrap_or_else(|e| Err(e.to_string())),
        _ => Err(REFUSED.into()),
    }
}

const AUDIT_PERSIST_ERR: &str =
    "Disclosure audit recording failed; refusing to return unaudited tool output.";

/// Only the owner reads the answer to message `origin`: returns `(origin_marked_owner_only, live_owner_only)`.
fn live_own_reader_state(store: &Store, origin: &str) -> Result<(bool, bool), String> {
    let Some(m) = store.messages().get(origin).map_err(|e| e.to_string())? else {
        return Ok((true, false));
    };
    if m.space == steve_core::thread::MAIN {
        return Ok((true, true));
    }
    let Some(space_id) = m.space.strip_prefix("chan:") else {
        return Ok((false, false));
    };
    let marked_owner_only = m.meta["chan"]["owner_only"] == json!(true);
    if !marked_owner_only {
        return Ok((false, false));
    }
    let conn = m.meta["chan"]["connection"].as_str().unwrap_or_default();
    let live_own = store
        .read(|r| -> steve_channels::ChannelResult<bool> {
            match steve_store::channel_spaces::rows::get_in_workspace(r, &m.workspace_id, space_id)?
            {
                Some(space) => steve_channels::conversations::owner_only(
                    r,
                    &m.workspace_id,
                    &space,
                    conn,
                    steve_store::now(),
                ),
                None => Ok(false),
            }
        })
        .map_err(|e| e.to_string())?;
    Ok((marked_owner_only, live_own))
}

/// Only the owner reads the answer to message `origin`: Steve's own conversation, or a chat the channel
/// marked `owner_only` that still is one now (its members are read again, not taken from the mark).
pub(super) fn own_reader(store: &Store, origin: &str) -> Result<bool, String> {
    live_own_reader_state(store, origin).map(|(_, live)| live)
}

fn goal_tick_actor(run: &ThreadTask) -> Result<&str, String> {
    run.user_id
        .as_deref()
        .map(str::trim)
        .filter(|u| !u.is_empty())
        .ok_or_else(|| REFUSED.to_string())
}

fn live_own_reader_state_for_run(store: &Store, run: &ThreadTask) -> Result<(bool, bool), String> {
    if run.turn_cause == steve_types::TurnCause::GoalTick.as_str() {
        if run.space != steve_core::thread::MAIN {
            return Ok((true, false));
        }
        let Ok(actor) = goal_tick_actor(run) else {
            return Ok((true, false));
        };
        let is_owner = store
            .read(|r| steve_store::approval::owner(r, &run.workspace_id, actor))
            .map_err(|e| e.to_string())?;
        return Ok((true, is_owner));
    }
    live_own_reader_state(store, &run.origin_message_id)
}

fn own_reader_for_run(store: &Store, run: &ThreadTask) -> Result<bool, String> {
    live_own_reader_state_for_run(store, run).map(|(_, live)| live)
}

/// `steve_item_read`: one item of this workspace (in a conversation scope: one of its own items, title,
/// status and goal only; any other reads as missing).
pub fn item_read(store: &Store, ws: &str, scope: &ItemScope, id: &str) -> Result<String, String> {
    let Some(i) = store
        .items()
        .get(id.trim())
        .map_err(|e| e.to_string())?
        .filter(|i| i.workspace_id == ws && scope.sees(&i.id))
    else {
        return Err(format!("No item {id} in this workspace."));
    };
    if !matches!(scope, ItemScope::All) {
        let goal = store.items().goal(&i.id).unwrap_or_default();
        return Ok(format!(
            "{} {}\n状态：{}\n目标：{goal}\n",
            i.id,
            i.title,
            i.outcome.as_deref().unwrap_or_else(|| i.phase.as_str())
        ));
    }
    // Read both ends of the history in one query so a concurrent goal edit cannot
    // pair a version with another version's text. Only the owner sees the history.
    let goals = store.items().goals(&i.id).map_err(|e| e.to_string())?;
    let mut s = format!(
        "{} {}\n状态：{}\n",
        i.id,
        i.title,
        i.outcome.as_deref().unwrap_or_else(|| i.phase.as_str()),
    );
    let tl = store.timeline().list(&i.id).map_err(|e| e.to_string())?;
    if let Some(progress) = tl.iter().rev().find(|entry| entry.kind == "progress") {
        s.push_str(&format!("进展：{}\n", progress.text));
    }
    if let Some(current) = goals.last() {
        s.push_str(&format!(
            "目标：{}\n当前目标版本：{}\n",
            current.text, current.version
        ));
        if let Some(original) = goals.first().filter(|g| g.text != current.text) {
            s.push_str(&format!(
                "原始目标（版本 {}）：{}\n",
                original.version, original.text
            ));
        }
    } else {
        s.push_str("目标：未记录\n");
    }
    if !i.plan.is_empty() {
        s.push_str("计划：\n");
        for p in &i.plan {
            s.push_str(&format!(
                "  [{}] {}\n",
                if p.done { "x" } else { " " },
                p.step
            ));
        }
    }
    if !tl.is_empty() {
        s.push_str("时间线（最近 20 条）：\n");
        for t in tl.iter().rev().take(20).rev() {
            s.push_str(&format!("  {} {}\n", t.actor, t.text));
        }
    }
    let delivered = store
        .decisions()
        .of_item(&i.id)
        .map_err(|e| e.to_string())?
        .into_iter()
        .filter(|d| d.kind == "accept" && !d.draft.trim().is_empty())
        .max_by_key(|d| d.created);
    if let Some(d) = delivered {
        s.push_str(&format!("最近一次交付摘要：\n{}\n", d.draft));
    }
    Ok(s)
}

fn rpc(id: &Value, result: Value) -> Response {
    (
        StatusCode::OK,
        [(axum::http::header::CONTENT_TYPE, "application/json")],
        json!({"jsonrpc": "2.0", "id": id, "result": result}).to_string(),
    )
        .into_response()
}

fn text_result(id: &Value, tool: &str, out: Result<String, String>) -> Response {
    match out {
        Ok(t) => rpc(
            id,
            json!({"content": [{"type": "text", "text": super::tool_service::bound_result(tool, t)}]}),
        ),
        Err(t) => rpc(
            id,
            json!({"content": [{"type": "text", "text": t}], "isError": true}),
        ),
    }
}

enum CallOutcomeKind {
    Ok,
    Refused,
    Error,
}

impl CallOutcomeKind {
    fn as_str(&self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Refused => "refused",
            Self::Error => "error",
        }
    }
}

struct CallAuditMeta {
    tool: String,
    metric_tool: String,
    source: &'static str,
    via_registry: bool,
    records_knowledge: bool,
    refused: bool,
}

fn known_metric_tool(name: &str) -> &'static str {
    match name {
        super::diagnostics::TOOL => super::diagnostics::TOOL,
        steve_knowledge::tools::SEARCH => steve_knowledge::tools::SEARCH,
        steve_knowledge::tools::READ => steve_knowledge::tools::READ,
        ITEMS_SEARCH => ITEMS_SEARCH,
        ITEM_READ => ITEM_READ,
        SESSIONS_LIST => SESSIONS_LIST,
        BOTS_LIST => BOTS_LIST,
        NODES_LIST => NODES_LIST,
        TOOLS_SEARCH => TOOLS_SEARCH,
        TOOLS_CALL => TOOLS_CALL,
        IM_READ => IM_READ,
        steve_channels::im_conv_mcp::HISTORY => steve_channels::im_conv_mcp::HISTORY,
        steve_channels::im_conv_mcp::THREAD => steve_channels::im_conv_mcp::THREAD,
        steve_channels::im_conv_mcp::MEDIA => steve_channels::im_conv_mcp::MEDIA,
        steve_calendar::tools::AGENDA => steve_calendar::tools::AGENDA,
        steve_calendar::tools::SEARCH => steve_calendar::tools::SEARCH,
        steve_calendar::tools::GET => steve_calendar::tools::GET,
        steve_calendar::tools::FIND_TIME => steve_calendar::tools::FIND_TIME,
        steve_digest::todo_tools::LIST => steve_digest::todo_tools::LIST,
        steve_digest::todo_tools::ADD => steve_digest::todo_tools::ADD,
        steve_digest::todo_tools::UPDATE => steve_digest::todo_tools::UPDATE,
        steve_digest::todo_tools::COMPLETE => steve_digest::todo_tools::COMPLETE,
        super::outside_mcp::ITEM_CREATE => super::outside_mcp::ITEM_CREATE,
        n if super::onboard_mcp::is(n) => "steve_onboard",
        super::node_ops_mcp::NODE_READ => super::node_ops_mcp::NODE_READ,
        super::node_ops_mcp::NODE_EXEC => super::node_ops_mcp::NODE_EXEC,
        super::node_ops_mcp::NODE_HARNESS_MAINTAIN => super::node_ops_mcp::NODE_HARNESS_MAINTAIN,
        super::node_ops_mcp::NODE_MAINTENANCE_LOG => super::node_ops_mcp::NODE_MAINTENANCE_LOG,
        _ => "unknown",
    }
}

fn refused_source_of(name: &str) -> &'static str {
    if steve_calendar::tools::handles(name) {
        "calendar"
    } else if matches!(name, TOOLS_SEARCH | TOOLS_CALL | IM_READ) {
        "registry"
    } else {
        "other"
    }
}

pub(super) fn build_tool_knowledge(
    scope: &steve_channels::conversations::CommandToolScope,
    tool: &str,
    source: &str,
    text: &str,
) -> steve_channels::conversations::NewToolKnowledge {
    if steve_channels::im_conv_mcp::handles(tool) {
        steve_channels::conversations::NewToolKnowledge {
            tool: tool.to_string(),
            source: "im_conv".into(),
            source_label: format!("本会话工具 {tool}"),
            level: scope.space_disclosure,
            visibility: steve_store::base::Visibility::Space(scope.space_id.clone()),
            text: text.to_string(),
        }
    } else {
        let source_label = if steve_calendar::tools::handles(tool) {
            format!("日程工具 {tool}")
        } else if source == "connector" {
            format!("连接器工具 {tool}")
        } else if tool == IM_READ {
            "跨会话工具 steve_im_read".to_string()
        } else if matches!(
            tool,
            steve_knowledge::tools::SEARCH | steve_knowledge::tools::READ
        ) {
            format!("知识检索 {tool}")
        } else {
            format!("工具 {tool}")
        };
        steve_channels::conversations::NewToolKnowledge {
            tool: tool.to_string(),
            source: source.to_string(),
            source_label,
            level: steve_store::base::Level::Reasoning,
            visibility: steve_store::base::Visibility::Private,
            text: text.to_string(),
        }
    }
}

async fn record_command_audit(
    x: &Extra,
    run: &ThreadTask,
    scope: &steve_channels::conversations::CommandToolScope,
    meta: CallAuditMeta,
    res: &Result<String, String>,
    ms: i64,
) -> Result<(), String> {
    record_command_audit_with_channels(x.tools.channels.clone(), run, scope, meta, res, ms).await
}

async fn record_command_audit_with_channels(
    ch: steve_channels::Channels,
    run: &ThreadTask,
    scope: &steve_channels::conversations::CommandToolScope,
    meta: CallAuditMeta,
    res: &Result<String, String>,
    ms: i64,
) -> Result<(), String> {
    metrics::counter!(
        "steve_channel_command_tool_calls_total",
        "tool" => meta.metric_tool,
        "boundary" => scope.boundary.code(),
    )
    .increment(1);
    let outcome = match res {
        Ok(_) => CallOutcomeKind::Ok,
        Err(_) if meta.refused => CallOutcomeKind::Refused,
        Err(_) => CallOutcomeKind::Error,
    };
    let knowledge = res
        .as_ref()
        .ok()
        .filter(|_| meta.records_knowledge)
        .map(|text| build_tool_knowledge(scope, &meta.tool, meta.source, text));
    let requires_private_audit = knowledge.as_ref().is_some_and(|k| {
        !matches!(k.visibility, steve_store::base::Visibility::Space(_))
            && !k.text.trim().is_empty()
    });
    let ws = run.workspace_id.clone();
    let origin = run.origin_message_id.clone();
    let run_id = run.id.clone();
    let audit = steve_channels::conversations::CommandToolAudit {
        tool: meta.tool,
        source: meta.source.to_string(),
        boundary: scope.boundary.code().to_string(),
        outcome: outcome.as_str().to_string(),
        ms: ms.max(0),
        via_registry: meta.via_registry,
    };
    match tokio::task::spawn_blocking(move || {
        ch.record_command_tool_use(&ws, &origin, &run_id, audit, knowledge)
    })
    .await
    {
        Ok(Ok(())) => Ok(()),
        Ok(Err(e)) => {
            tracing::warn!(
                boundary = scope.boundary.code(),
                "command tool audit record failed: {e}"
            );
            if requires_private_audit {
                Err(AUDIT_PERSIST_ERR.into())
            } else {
                Ok(())
            }
        }
        Err(e) => {
            tracing::warn!(
                boundary = scope.boundary.code(),
                "command tool audit join failed: {e}"
            );
            if requires_private_audit {
                Err(AUDIT_PERSIST_ERR.into())
            } else {
                Ok(())
            }
        }
    }
}

/// Runs one directly-listed research built-in tool for `run`, enforcing audience gates.
pub(super) async fn call_builtin_direct(
    x: &Extra,
    run: &ThreadTask,
    cmd_scope: &steve_channels::conversations::CommandToolScope,
    name: &str,
    args: &Value,
    owner: &str,
) -> Result<String, String> {
    if name == IM_READ {
        let cx = steve_modules::contacts::mcp::McpCx {
            ws: cmd_scope.ws.clone(),
            user: cmd_scope.user_id.clone(),
            bot_id: "steve".into(),
            item_id: None,
            session_id: None,
            ..Default::default()
        };
        return steve_channels::im_mcp::call(&x.tools.channels, &cx, name, args).await;
    }
    Box::pin(call_builtin_without_command_scope(
        x,
        run,
        Some(cmd_scope),
        name,
        args,
        owner,
    ))
    .await
}

async fn call_builtin_without_command_scope(
    x: &Extra,
    run: &ThreadTask,
    cmd_scope: Option<&steve_channels::conversations::CommandToolScope>,
    name: &str,
    args: &Value,
    owner: &str,
) -> Result<String, String> {
    let ws = run.workspace_id.clone();
    if run.turn_cause == steve_types::TurnCause::GoalTick.as_str() {
        if run.space != steve_core::thread::MAIN {
            return Err(REFUSED.into());
        }
        let user = goal_tick_actor(run)?.to_owned();
        let store = x.store.clone();
        let ws_check = ws.clone();
        let user_check = user.clone();
        let is_member = tokio::task::spawn_blocking(move || {
            store.read(|r| {
                Ok::<_, steve_store::StoreError>(
                    r.members().role(&ws_check, &user_check)?.is_some(),
                )
            })
        })
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())?;
        if !is_member {
            return Err(REFUSED.into());
        }
        if steve_digest::todo_tools::handles(name) {
            let cx = steve_modules::contacts::mcp::McpCx {
                ws,
                user,
                bot_id: "steve".into(),
                item_id: None,
                session_id: None,
                turn_cause: steve_types::TurnCause::GoalTick,
            };
            return steve_digest::todo_tools::call(&x.modules, &cx, name, args).await;
        }
        if name == super::outside_mcp::ITEM_CREATE {
            return super::outside_mcp::create_item_for(x, &ws, &user, "goal_tick", args).await;
        }
    }
    match name {
        n if super::node_ops_mcp::is(n) => super::node_ops_mcp::call(x, run, n, args).await,
        n if super::onboard_mcp::is(n) => super::onboard_mcp::call(x, run, n, args, owner).await,
        super::diagnostics::TOOL => {
            let (store, core, run, args) = (
                x.store.clone(),
                x.tools.core.clone(),
                run.clone(),
                args.clone(),
            );
            tokio::task::spawn_blocking(steve_i18n::carry(move || {
                super::diagnostics::for_research(&store, &core, &run, args)
            }))
            .await
            .map_err(|_| "Diagnostic query unavailable.".to_string())?
        }
        steve_knowledge::tools::SEARCH | steve_knowledge::tools::READ => {
            let (store, run_copy) = (x.store.clone(), run.clone());
            let own = tokio::task::spawn_blocking(move || own_reader_for_run(&store, &run_copy))
                .await
                .map_err(|e| e.to_string())??;
            let user = if run.turn_cause == steve_types::TurnCause::GoalTick.as_str() {
                if own {
                    goal_tick_actor(run)?.to_owned()
                } else {
                    String::new()
                }
            } else if own || cmd_scope.is_some_and(|s| s.owner_only) {
                run.user_id.clone().unwrap_or_else(|| owner.into())
            } else {
                String::new()
            };
            let cx = steve_modules::contacts::mcp::McpCx {
                ws,
                user,
                bot_id: "steve".into(),
                item_id: None,
                session_id: None,
                ..Default::default()
            };
            steve_knowledge::tools::call(&x.modules, &x.kb, &cx, name, args).await
        }
        ITEMS_SEARCH => {
            let (store, q) = (
                x.store.clone(),
                args["query"].as_str().unwrap_or("").to_string(),
            );
            let run_copy = run.clone();
            tokio::task::spawn_blocking(move || {
                items_search(&store, &ws, &ItemScope::of_run(&store, &run_copy)?, &q)
            })
            .await
            .unwrap_or_else(|e| Err(e.to_string()))
        }
        ITEM_READ => {
            let (store, i) = (
                x.store.clone(),
                args["id"].as_str().unwrap_or("").to_string(),
            );
            let run_copy = run.clone();
            tokio::task::spawn_blocking(move || {
                item_read(&store, &ws, &ItemScope::of_run(&store, &run_copy)?, &i)
            })
            .await
            .unwrap_or_else(|e| Err(e.to_string()))
        }
        SESSIONS_LIST => {
            let (store, all) = (x.store.clone(), args["all"].as_bool().unwrap_or(false));
            let run_copy = run.clone();
            tokio::task::spawn_blocking(move || {
                if !own_reader_for_run(&store, &run_copy)? {
                    return Err(REFUSED.to_string());
                }
                sessions_list(&store, &ws, all)
            })
            .await
            .unwrap_or_else(|e| Err(e.to_string()))
        }
        BOTS_LIST => {
            let store = x.store.clone();
            let run_copy = run.clone();
            tokio::task::spawn_blocking(move || {
                if !own_reader_for_run(&store, &run_copy)? {
                    return Err(REFUSED.to_string());
                }
                let joinable_owner = match run_copy.user_id.as_deref() {
                    Some(uid) => store
                        .read(|r| {
                            Ok::<_, steve_store::StoreError>(
                                steve_store::Members::new(r)
                                    .is_owner(&ws, uid)?
                                    .then(|| uid.to_owned()),
                            )
                        })
                        .map_err(|e| e.to_string())?,
                    None if store.users().count().map_err(|e| e.to_string())? <= 1 => store
                        .read(|r| steve_store::Members::new(r).owner(&ws))
                        .map_err(|e| e.to_string())?,
                    None => None,
                };
                let resp = bots_list(&store, &ws, joinable_owner.as_deref())?;
                serde_json::to_string(&resp).map_err(|e| e.to_string())
            })
            .await
            .unwrap_or_else(|e| Err(e.to_string()))
        }
        NODES_LIST => {
            let store = x.store.clone();
            let facts = x.dispatch_facts.clone();
            let run_copy = run.clone();
            tokio::task::spawn_blocking(move || {
                if !own_reader_for_run(&store, &run_copy)? {
                    return Err(REFUSED.to_string());
                }
                let resp = nodes_list(&store, facts.as_ref(), &ws)?;
                serde_json::to_string(&resp).map_err(|e| e.to_string())
            })
            .await
            .unwrap_or_else(|e| Err(e.to_string()))
        }
        _ => Err(REFUSED.into()),
    }
}

fn record_registry_metric(tier: &'static str, source: &'static str, outcome: &'static str) {
    metrics::counter!(
        "steve_research_registry_calls_total",
        "tier" => tier,
        "source" => source,
        "outcome" => outcome,
    )
    .increment(1);
}

fn registry_error(
    tool: impl Into<String>,
    metric_tool: impl Into<String>,
    source: &'static str,
    via_registry: bool,
    outcome: &'static str,
    err: String,
) -> (CallAuditMeta, Result<String, String>) {
    record_registry_metric("full_read_only", source, outcome);
    (
        CallAuditMeta {
            tool: tool.into(),
            metric_tool: metric_tool.into(),
            source,
            via_registry,
            records_knowledge: false,
            refused: outcome == "refused",
        },
        Err(err),
    )
}

async fn call_calendar(
    x: &Extra,
    run: &ThreadTask,
    name: &str,
    args: &Value,
) -> (CallAuditMeta, Result<String, String>) {
    let Some(grant) = calendar_grant(x, run).await else {
        metrics::counter!(
            "steve_research_calendar_calls_total",
            "outcome" => "refused"
        )
        .increment(1);
        return (
            CallAuditMeta {
                tool: name.to_string(),
                metric_tool: known_metric_tool(name).to_string(),
                source: "calendar",
                via_registry: false,
                records_knowledge: false,
                refused: true,
            },
            Err(REFUSED.into()),
        );
    };
    let cx = steve_modules::contacts::mcp::McpCx {
        ws: run.workspace_id.clone(),
        user: grant.user_id,
        bot_id: "steve".into(),
        item_id: None,
        session_id: None,
        ..Default::default()
    };
    let scope = steve_calendar::tools::CalendarReadScope {
        allowed_connections: Some(grant.allowed_connections),
        allow_other_people: false,
    };
    let r = steve_calendar::tools::call_scoped(&x.tools.calendar, &cx, &scope, name, args).await;
    let outcome = if r.is_ok() { "ok" } else { "error" };
    metrics::counter!(
        "steve_research_calendar_calls_total",
        "outcome" => outcome
    )
    .increment(1);
    (
        CallAuditMeta {
            tool: name.to_string(),
            metric_tool: known_metric_tool(name).to_string(),
            source: "calendar",
            via_registry: false,
            records_knowledge: true,
            refused: false,
        },
        r,
    )
}

async fn call_tools_search(
    x: &Extra,
    scope: &steve_channels::conversations::CommandToolScope,
    args: &Value,
) -> (CallAuditMeta, Result<String, String>) {
    let schema = registry_search_tool_json()["inputSchema"].clone();
    if let Err(issues) = super::tool_registry::validate(&schema, args) {
        return registry_error(
            TOOLS_SEARCH,
            TOOLS_SEARCH,
            "search",
            false,
            "error",
            format!(
                "MCP error -32602: Invalid arguments for tool {TOOLS_SEARCH}: {}. Its inputSchema: {schema}",
                issues.join("; ")
            ),
        );
    }
    let q = super::tool_registry::Query::from_args(args);
    if let Some(k) = q.kind.as_deref()
        && k != "read"
    {
        return registry_error(
            TOOLS_SEARCH,
            TOOLS_SEARCH,
            "search",
            false,
            "refused",
            format!("{TOOLS_SEARCH}: only read tools are available in research mode."),
        );
    }
    let reg = super::tool_service::research_registry(x, scope).await;
    let (found, total) = super::tool_registry::search(&reg.entries, &[], &q);
    let out = super::tool_registry::search_answer(&found, total, &reg.unreachable);
    record_registry_metric("full_read_only", "search", "ok");
    (
        CallAuditMeta {
            tool: TOOLS_SEARCH.into(),
            metric_tool: TOOLS_SEARCH.into(),
            source: "search",
            via_registry: false,
            records_knowledge: false,
            refused: false,
        },
        Ok(out),
    )
}

async fn call_tools_call(
    x: &Extra,
    run: &ThreadTask,
    scope: &steve_channels::conversations::CommandToolScope,
    args: &Value,
    owner: &str,
) -> (CallAuditMeta, Result<String, String>) {
    let call_schema = registry_call_tool_json()["inputSchema"].clone();
    if let Err(issues) = super::tool_registry::validate(&call_schema, args) {
        return registry_error(
            TOOLS_CALL,
            TOOLS_CALL,
            "registry",
            true,
            "error",
            format!(
                "MCP error -32602: Invalid arguments for tool {TOOLS_CALL}: {}. Its inputSchema: {call_schema}",
                issues.join("; ")
            ),
        );
    }
    let inner = args["name"].as_str().unwrap_or_default().trim().to_string();
    if inner.is_empty() {
        return registry_error(
            TOOLS_CALL,
            TOOLS_CALL,
            "registry",
            true,
            "error",
            format!(
                "{TOOLS_CALL} needs `name`: the read-only tool to run (find it with {TOOLS_SEARCH})."
            ),
        );
    }
    if inner == TOOLS_CALL || inner == TOOLS_SEARCH {
        let msg = format!("Call {inner} directly, not through {TOOLS_CALL}.");
        return registry_error(
            inner.clone(),
            known_metric_tool(&inner),
            "registry",
            true,
            "refused",
            msg,
        );
    }
    if steve_calendar::tools::handles(&inner) {
        let msg = if scope.has_cal_read {
            format!("Call {inner} directly instead of through {TOOLS_CALL}.")
        } else {
            REFUSED.into()
        };
        return registry_error(
            inner.clone(),
            known_metric_tool(&inner),
            "calendar",
            true,
            "refused",
            msg,
        );
    }
    if inner == super::diagnostics::TOOL || steve_channels::im_conv_mcp::handles(&inner) {
        let msg = format!("Call {inner} directly instead of through {TOOLS_CALL}.");
        return registry_error(
            inner.clone(),
            known_metric_tool(&inner),
            "steve",
            true,
            "refused",
            msg,
        );
    }
    let inner_args = match &args["arguments"] {
        Value::Null => json!({}),
        v => v.clone(),
    };
    let reg = super::tool_service::research_registry(x, scope).await;
    let Some(entry) = reg.get(&inner).cloned() else {
        return registry_error(
            "unknown",
            "unknown",
            "registry",
            true,
            "refused",
            REFUSED.into(),
        );
    };
    if !entry.read_only || entry.as_you {
        return registry_error(
            inner,
            "unknown",
            "registry",
            true,
            "refused",
            REFUSED.into(),
        );
    }
    let src = match entry.source {
        super::tool_registry::Source::Connector { .. } => "connector",
        super::tool_registry::Source::Steve => "steve",
        _ => "registry",
    };
    let metric_tool = registry_metric_tool(&entry.source, &inner);
    if let Err(issues) = super::tool_registry::validate(&entry.input_schema, &inner_args) {
        return registry_error(
            inner.clone(),
            metric_tool,
            src,
            true,
            "error",
            format!(
                "MCP error -32602: Invalid arguments for tool {inner}: {}. Its inputSchema: {}",
                issues.join("; "),
                entry.input_schema
            ),
        );
    }
    match &entry.source {
        super::tool_registry::Source::Connector { .. } => {
            let caller = steve_modules::Caller {
                ws: scope.ws.clone(),
                me: scope.user_id.clone(),
            };
            // Live authorization re-check right before dispatch.
            let allowed_live = x
                .tools
                .channels
                .connector_tools(&caller)
                .await
                .ok()
                .is_some_and(|list| {
                    list.iter().any(|t| {
                        t.name == inner && t.operation.read_only() && !t.operation.as_you()
                    })
                });
            if !allowed_live {
                return registry_error(
                    inner.clone(),
                    metric_tool,
                    "connector",
                    true,
                    "refused",
                    REFUSED.into(),
                );
            }
            let req_key = uuid::Uuid::new_v4().to_string();
            let r = x
                .tools
                .channels
                .connector_call(&caller, &inner, inner_args, &req_key)
                .await
                .map(|v| super::tool_service::bound_result(&inner, v.to_string()));
            record_registry_metric(
                "full_read_only",
                "connector",
                if r.is_ok() { "ok" } else { "error" },
            );
            (
                CallAuditMeta {
                    tool: inner.clone(),
                    metric_tool,
                    source: "connector",
                    via_registry: true,
                    records_knowledge: true,
                    refused: false,
                },
                r,
            )
        }
        super::tool_registry::Source::Steve => {
            let r = super::tool_service::call_research_builtin(
                x, run, scope, &inner, inner_args, owner,
            )
            .await
            .map(|text| super::tool_service::bound_result(&inner, text));
            let is_refused = r.as_ref().is_err_and(|e| e == REFUSED);
            let outcome = match &r {
                Ok(_) => "ok",
                Err(_) if is_refused => "refused",
                Err(_) => "error",
            };
            record_registry_metric("full_read_only", "steve", outcome);
            (
                CallAuditMeta {
                    tool: inner.clone(),
                    metric_tool,
                    source: "steve",
                    via_registry: true,
                    records_knowledge: true,
                    refused: is_refused,
                },
                r,
            )
        }
        _ => registry_error(
            inner,
            "unknown",
            "registry",
            true,
            "refused",
            REFUSED.into(),
        ),
    }
}

/// Normalizes registry inner tool labels to bounded metric cardinality (never emit per-connection
/// connector instance hashes into `steve_channel_command_tool_calls_total{tool}`).
fn registry_metric_tool(source: &super::tool_registry::Source, inner: &str) -> String {
    match source {
        super::tool_registry::Source::Connector { .. } => TOOLS_CALL.to_string(),
        super::tool_registry::Source::Steve => {
            let known = known_metric_tool(inner);
            if known == "unknown" {
                TOOLS_CALL.to_string()
            } else {
                known.to_string()
            }
        }
        _ => "unknown".to_string(),
    }
}

/// The same read-only allowlist for HTTP MCP and authenticated Node research jobs.
/// Callers establish the live run identity; audience checks are repeated inside every tool.
pub async fn call(
    x: &Extra,
    run: &ThreadTask,
    name: &str,
    args: &Value,
    owner: &str,
) -> Result<String, String> {
    let t0 = std::time::Instant::now();
    let auth = research_tool_auth(x, run).await;
    let cmd_scope = auth.cmd_scope;
    let is_space_only = auth.space_only;

    let (meta, res) = if is_space_only && !steve_channels::im_conv_mcp::handles(name) {
        let src = refused_source_of(name);
        record_registry_metric("space_only", src, "refused");
        (
            CallAuditMeta {
                tool: name.to_string(),
                metric_tool: known_metric_tool(name).to_string(),
                source: src,
                via_registry: false,
                records_knowledge: false,
                refused: true,
            },
            Err(REFUSED.into()),
        )
    } else {
        match name {
            n if steve_channels::im_conv_mcp::handles(n) => {
                let r = im_conv(x, run, n, args).await.map(|a| a.text_only());
                (
                    CallAuditMeta {
                        tool: n.to_string(),
                        metric_tool: known_metric_tool(n).to_string(),
                        source: "im_conv",
                        via_registry: false,
                        records_knowledge: true,
                        refused: r.as_ref().is_err_and(|e| e == REFUSED),
                    },
                    r,
                )
            }
            steve_calendar::tools::AGENDA
            | steve_calendar::tools::SEARCH
            | steve_calendar::tools::GET
            | steve_calendar::tools::FIND_TIME => call_calendar(x, run, name, args).await,
            TOOLS_SEARCH => match cmd_scope
                .as_ref()
                .filter(|s| s.tier == steve_channels::conversations::CommandToolTier::FullReadOnly)
            {
                Some(scope) => call_tools_search(x, scope, args).await,
                None => registry_error(
                    TOOLS_SEARCH,
                    TOOLS_SEARCH,
                    "search",
                    false,
                    "refused",
                    REFUSED.into(),
                ),
            },
            TOOLS_CALL => match cmd_scope
                .as_ref()
                .filter(|s| s.tier == steve_channels::conversations::CommandToolTier::FullReadOnly)
            {
                Some(scope) => call_tools_call(x, run, scope, args, owner).await,
                None => registry_error(
                    TOOLS_CALL,
                    TOOLS_CALL,
                    "registry",
                    true,
                    "refused",
                    REFUSED.into(),
                ),
            },
            IM_READ => match cmd_scope
                .as_ref()
                .filter(|s| s.tier == steve_channels::conversations::CommandToolTier::FullReadOnly)
            {
                Some(scope) => {
                    let cx = steve_modules::contacts::mcp::McpCx {
                        ws: scope.ws.clone(),
                        user: scope.user_id.clone(),
                        bot_id: "steve".into(),
                        item_id: None,
                        session_id: None,
                        ..Default::default()
                    };
                    let r = steve_channels::im_mcp::call(&x.tools.channels, &cx, IM_READ, args)
                        .await
                        .map(|text| super::tool_service::bound_result(IM_READ, text));
                    record_registry_metric(
                        "full_read_only",
                        "steve",
                        if r.is_ok() { "ok" } else { "error" },
                    );
                    (
                        CallAuditMeta {
                            tool: IM_READ.into(),
                            metric_tool: IM_READ.into(),
                            source: "steve",
                            via_registry: false,
                            records_knowledge: true,
                            refused: false,
                        },
                        r,
                    )
                }
                None => registry_error(IM_READ, IM_READ, "steve", false, "refused", REFUSED.into()),
            },
            _ => {
                let r = call_builtin_without_command_scope(
                    x,
                    run,
                    cmd_scope.as_ref(),
                    name,
                    args,
                    owner,
                )
                .await;
                let is_refused = r.as_ref().is_err_and(|e| e == REFUSED);
                let mtool = known_metric_tool(name).to_string();
                let tool_name = if mtool == "unknown" {
                    "unknown".to_string()
                } else {
                    name.to_string()
                };
                (
                    CallAuditMeta {
                        tool: tool_name,
                        metric_tool: mtool,
                        source: "steve",
                        via_registry: false,
                        records_knowledge: true,
                        refused: is_refused,
                    },
                    r,
                )
            }
        }
    };

    if let Some(ref scope) = cmd_scope
        && let Err(e) =
            record_command_audit(x, run, scope, meta, &res, t0.elapsed().as_millis() as i64).await
    {
        return Err(e);
    }
    res
}

/// The chat read scope of `run`: `Some` only for a run answering a channel conversation's turn.
async fn im_scope(x: &Extra, run: &ThreadTask) -> Option<steve_channels::im_conv_mcp::Scope> {
    let (ch, ws, origin) = (
        x.tools.channels.clone(),
        run.workspace_id.clone(),
        run.origin_message_id.clone(),
    );
    tokio::task::spawn_blocking(move || ch.conv_read_scope(&ws, &origin))
        .await
        .ok()?
        .map_err(|e| tracing::warn!("research chat scope not read: {e}"))
        .ok()
        .flatten()
}

/// A chat read tool for `run`, refused outside a channel conversation.
async fn im_conv(
    x: &Extra,
    run: &ThreadTask,
    name: &str,
    args: &Value,
) -> Result<steve_channels::im_conv_mcp::Answer, String> {
    let Some(scope) = im_scope(x, run).await else {
        return Err(REFUSED.into());
    };
    steve_channels::im_conv_mcp::call(&x.tools.channels, &scope, name, args).await
}

pub(super) fn im_descriptors() -> Vec<steve_node_api::ToolDescriptor> {
    steve_channels::im_conv_mcp::tools()
        .into_iter()
        .map(|t| steve_node_api::ToolDescriptor {
            name: t["name"].as_str().unwrap_or_default().to_string(),
            description: t["description"].as_str().unwrap_or_default().to_string(),
            input_schema: t["inputSchema"].clone(),
            read_only: true,
            annotations: serde_json::Value::Null,
        })
        .collect()
}

/// Atomic fail-closed authorization snapshot `(cmd_scope, space_only)` for `run`.
pub(super) async fn research_tool_auth(
    x: &Extra,
    run: &ThreadTask,
) -> steve_channels::conversations::ResearchToolAuth {
    let (ch, ws, space, origin, user_id) = (
        x.tools.channels.clone(),
        run.workspace_id.clone(),
        run.space.clone(),
        run.origin_message_id.clone(),
        run.user_id.clone(),
    );
    tokio::task::spawn_blocking(move || {
        ch.conv_research_tool_auth(&ws, &space, &origin, user_id.as_deref())
    })
    .await
    .ok()
    .and_then(|r| {
        r.map_err(|e| tracing::warn!("research tool auth check failed: {e}"))
            .ok()
    })
    .unwrap_or(steve_channels::conversations::ResearchToolAuth {
        cmd_scope: None,
        space_only: true,
    })
}

/// Live read-only calendar authorization of `run`: `Some` only for the workspace owner's `/a`
/// command turn (`run.user_id == Some(scope.user_id)`) in Tier B/C (`FullReadOnly`) whose owning
/// connection has `cal.read`.
pub(super) async fn calendar_grant(
    x: &Extra,
    run: &ThreadTask,
) -> Option<steve_channels::conversations::CalendarCommandScope> {
    let (ch, ws, origin) = (
        x.tools.channels.clone(),
        run.workspace_id.clone(),
        run.origin_message_id.clone(),
    );
    let scope = tokio::task::spawn_blocking(move || ch.conv_calendar_scope(&ws, &origin))
        .await
        .ok()?
        .map_err(|e| tracing::warn!("research calendar scope not read: {e}"))
        .ok()
        .flatten()?;
    if run.user_id.as_deref() != Some(scope.user_id.as_str()) {
        return None;
    }
    Some(scope)
}

fn descriptor_of(t: Value) -> steve_node_api::ToolDescriptor {
    let read_only = t
        .pointer("/annotations/readOnlyHint")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    steve_node_api::ToolDescriptor {
        name: t["name"].as_str().unwrap_or_default().to_string(),
        description: t["description"].as_str().unwrap_or_default().to_string(),
        input_schema: t["inputSchema"].clone(),
        read_only,
        annotations: serde_json::Value::Null,
    }
}

fn registry_search_tool_json() -> Value {
    let d = super::tool_registry::search_tool();
    let mut schema = d.input_schema;
    if let Some(props) = schema.get_mut("properties").and_then(Value::as_object_mut)
        && let Some(kind) = props.get_mut("kind").and_then(Value::as_object_mut)
    {
        kind.insert("enum".into(), json!(["read"]));
    }
    json!({
        "name": TOOLS_SEARCH,
        "description": "Find read-only tools available in this research run (read-only Steve tools and authorized read-only connector operations). Give keywords or optional filters (`source`, `resource`, `limit`), then call matching read-only tools via `steve_tool_call`.",
        "inputSchema": schema,
        "annotations": {
            "readOnlyHint": true,
            "destructiveHint": false,
            "openWorldHint": false
        }
    })
}

fn registry_call_tool_json() -> Value {
    let d = super::tool_registry::call_tool();
    json!({
        "name": TOOLS_CALL,
        "description": "Run a read-only Steve tool or authorized read-only plugin connector operation found with `steve_tools_search`. The Hub enforces strictly read-only, non-`as_you` execution and validates `arguments` against the tool's `inputSchema`.",
        "inputSchema": d.input_schema,
        "annotations": {
            "readOnlyHint": true,
            "destructiveHint": false,
            "openWorldHint": true
        }
    })
}

fn registry_tools() -> Vec<Value> {
    let mut out = vec![registry_search_tool_json(), registry_call_tool_json()];
    out.extend(steve_channels::im_mcp::tools());
    out
}

/// Read-only registry/cross-chat tools unlocked for Tier B / Tier C (`FullReadOnly`) `/a` runs.
pub fn registry_descriptors() -> Vec<steve_node_api::ToolDescriptor> {
    registry_tools().into_iter().map(descriptor_of).collect()
}

async fn live_own_reader(x: &Extra, run: &ThreadTask) -> (bool, bool) {
    let (store, run_copy) = (x.store.clone(), run.clone());
    tokio::task::spawn_blocking(move || live_own_reader_state_for_run(&store, &run_copy))
        .await
        .ok()
        .and_then(|r| {
            r.map_err(|e| tracing::warn!("research cached own-reader check failed: {e}"))
                .ok()
        })
        .unwrap_or((true, false))
}

/// Re-authorizes a cached Node ledger entry (`saved` / `cancel_call`) for a research run.
pub(super) async fn authorize_cached_tool(
    x: &Extra,
    run: &ThreadTask,
    name: &str,
    args: Option<&Value>,
) -> bool {
    if steve_channels::im_conv_mcp::handles(name) {
        return im_scope(x, run).await.is_some();
    }
    let auth = research_tool_auth(x, run).await;
    if auth.space_only {
        return false;
    }
    if steve_calendar::tools::handles(name) {
        return calendar_grant(x, run).await.is_some();
    }
    if matches!(name, TOOLS_SEARCH | IM_READ) {
        return auth.cmd_scope.as_ref().is_some_and(|s| {
            s.tier == steve_channels::conversations::CommandToolTier::FullReadOnly
        });
    }
    let is_main = run.space == steve_core::thread::MAIN;
    if name == TOOLS_CALL {
        let Some(scope) = auth
            .cmd_scope
            .as_ref()
            .filter(|s| s.tier == steve_channels::conversations::CommandToolTier::FullReadOnly)
        else {
            return false;
        };
        if let Some(v) = args {
            let Some(inner) = v["name"].as_str().map(str::trim).filter(|s| !s.is_empty()) else {
                return false;
            };
            let inner_args = match &v["arguments"] {
                Value::Null => json!({}),
                other => other.clone(),
            };
            let reg = super::tool_service::research_registry(x, scope).await;
            let Some(entry) = reg.get(inner) else {
                return false;
            };
            if !entry.read_only || entry.as_you {
                return false;
            }
            return match &entry.source {
                super::tool_registry::Source::Connector { .. } => true,
                super::tool_registry::Source::Steve => {
                    let (was_owner, is_own) = live_own_reader(x, run).await;
                    super::tool_service::authorize_cached_research_builtin(
                        inner,
                        &inner_args,
                        scope,
                        is_main,
                        was_owner,
                        is_own,
                    )
                }
                _ => false,
            };
        }
        // `call_status` / `cancel_call` have no args on the ledger row: fail closed if owner_only
        // dropped (e.g. a DM expanded with an external member) or if any audited connector call is
        // no longer allowed live.
        if !scope.owner_only {
            return false;
        }
        let (ch, ws, origin, run_id) = (
            x.tools.channels.clone(),
            run.workspace_id.clone(),
            run.origin_message_id.clone(),
            run.id.clone(),
        );
        let Ok(Ok(audit)) =
            tokio::task::spawn_blocking(move || ch.conv_command_tool_audit(&ws, &origin, &run_id))
                .await
        else {
            return false;
        };
        let audited_connectors: Vec<String> = audit
            .into_iter()
            .filter(|a| a.via_registry && a.source == "connector")
            .map(|a| a.tool)
            .collect();
        if !audited_connectors.is_empty() {
            let caller = steve_modules::Caller {
                ws: scope.ws.clone(),
                me: scope.user_id.clone(),
            };
            let Ok(live_tools) = x.tools.channels.connector_tools(&caller).await else {
                return false;
            };
            if !audited_connectors.iter().all(|name| {
                live_tools
                    .iter()
                    .any(|t| t.name == *name && t.operation.read_only() && !t.operation.as_you())
            }) {
                return false;
            }
        }
        return true;
    }
    if matches!(name, SESSIONS_LIST | BOTS_LIST | NODES_LIST) {
        return live_own_reader(x, run).await.1;
    }
    if matches!(
        name,
        steve_knowledge::tools::SEARCH | steve_knowledge::tools::READ
    ) {
        if is_main {
            return true;
        }
        return live_own_reader(x, run).await.1
            && auth.cmd_scope.as_ref().is_none_or(|s| s.owner_only);
    }
    if matches!(name, ITEMS_SEARCH | ITEM_READ) {
        if is_main {
            return true;
        }
        let (was_owner, is_own) = live_own_reader(x, run).await;
        return !was_owner || is_own;
    }
    if super::onboard_mcp::is(name) {
        return meeting(x, run).await;
    }
    if super::node_ops_mcp::is(name) {
        return node_ops_allowed(x, run).await;
    }
    true
}

/// Owner-initiated coordinator runs in the workspace's `MAIN` conversation may directly
/// inspect/operate connected Nodes via Node channel (shared with `node_ops_mcp::call`).
async fn node_ops_allowed(x: &Extra, run: &ThreadTask) -> bool {
    if x.node_ops.is_none() {
        return false;
    }
    let (store, run) = (x.store.clone(), run.clone());
    tokio::task::spawn_blocking(move || super::node_ops_mcp::node_ops_actor(&store, &run))
        .await
        .ok()
        .and_then(Result::ok)
        .flatten()
        .is_some()
}

fn calendar_tools() -> Vec<Value> {
    steve_calendar::tools::tools()
        .into_iter()
        .map(|mut tool| {
            tool["annotations"] = json!({
                "readOnlyHint": true,
                "destructiveHint": false,
                "openWorldHint": false
            });
            tool
        })
        .collect()
}

fn calendar_descriptors() -> Vec<steve_node_api::ToolDescriptor> {
    steve_calendar::tools::tools()
        .into_iter()
        .map(|t| steve_node_api::ToolDescriptor {
            name: t["name"].as_str().unwrap_or_default().to_string(),
            description: t["description"].as_str().unwrap_or_default().to_string(),
            input_schema: t["inputSchema"].clone(),
            read_only: true,
            annotations: serde_json::Value::Null,
        })
        .collect()
}

/// The first meeting is on for `run` (`onboard_mcp::open`), asked off the async workers.
async fn meeting(x: &Extra, run: &ThreadTask) -> bool {
    let (core, run) = (x.tools.core.clone(), run.clone());
    tokio::task::spawn_blocking(move || super::onboard_mcp::open(&core, &run))
        .await
        .unwrap_or(false)
}

/// What `/mcp` lists for `run`: the research tools, the chat read tools in a channel conversation,
/// the owner's read-only calendar tools on a qualifying `/a` command turn, the first meeting's
/// while it is on for it, and owner-only direct Node-channel tools.
pub(super) async fn listed(x: &Extra, run: &ThreadTask) -> Vec<Value> {
    let auth = research_tool_auth(x, run).await;
    if auth.space_only {
        return if im_scope(x, run).await.is_some() {
            steve_channels::im_conv_mcp::tools()
        } else {
            vec![]
        };
    }
    let mut list = tools();
    if im_scope(x, run).await.is_some() {
        list.extend(steve_channels::im_conv_mcp::tools());
    }
    if let Some(scope) = auth.cmd_scope
        && scope.tier == steve_channels::conversations::CommandToolTier::FullReadOnly
    {
        if scope.has_cal_read {
            list.extend(calendar_tools());
        }
        list.extend(registry_tools());
    }
    if meeting(x, run).await {
        list.extend(super::onboard_mcp::tools());
    }
    if node_ops_allowed(x, run).await {
        list.extend(super::node_ops_mcp::tools());
    }
    if run.turn_cause == steve_types::TurnCause::GoalTick.as_str()
        && run.space == steve_core::thread::MAIN
        && goal_tick_actor(run).is_ok()
    {
        list.extend(steve_digest::todo_tools::tools());
        list.push(super::outside_mcp::item_create_tool());
    }
    list
}

/// The research tools as a Node's catalog (a research job's grant): the very set `/mcp` lists for
/// an in-process run's token.
pub fn descriptors() -> Vec<steve_node_api::ToolDescriptor> {
    tools().into_iter().map(descriptor_of).collect()
}

/// The catalog of the research job of `run`.
pub async fn catalog(x: &Extra, run: &ThreadTask) -> Vec<steve_node_api::ToolDescriptor> {
    let auth = research_tool_auth(x, run).await;
    if auth.space_only {
        return if im_scope(x, run).await.is_some() {
            im_descriptors()
        } else {
            vec![]
        };
    }
    let mut list = descriptors();
    if im_scope(x, run).await.is_some() {
        list.extend(im_descriptors());
    }
    if let Some(scope) = auth.cmd_scope
        && scope.tier == steve_channels::conversations::CommandToolTier::FullReadOnly
    {
        if scope.has_cal_read {
            list.extend(calendar_descriptors());
        }
        list.extend(registry_descriptors());
    }
    if meeting(x, run).await {
        list.extend(super::onboard_mcp::descriptors());
    }
    if node_ops_allowed(x, run).await {
        list.extend(super::node_ops_mcp::descriptors());
    }
    if run.turn_cause == steve_types::TurnCause::GoalTick.as_str()
        && run.space == steve_core::thread::MAIN
        && goal_tick_actor(run).is_ok()
    {
        list.extend(
            steve_digest::todo_tools::tools()
                .into_iter()
                .map(descriptor_of),
        );
        list.push(descriptor_of(super::outside_mcp::item_create_tool()));
    }
    list
}

/// A research job's tool call through its Node, answered as `/mcp` answers an in-process run.
pub async fn call_tool(
    x: &Extra,
    run: ThreadTask,
    name: &str,
    args: Value,
) -> Result<String, String> {
    let (store, ws) = (x.store.clone(), run.workspace_id.clone());
    let owner = tokio::task::spawn_blocking(move || super::mcp_extra::owner(&store, &ws))
        .await
        .ok()
        .flatten()
        .unwrap_or_default();
    call(x, &run, name, &args, &owner).await
}

/// One JSON-RPC message from a research run.
pub async fn handle(x: &Extra, run: ThreadTask, msg: Value, owner: String) -> Response {
    let id = msg.get("id").cloned().unwrap_or(Value::Null);
    let method = msg["method"].as_str().unwrap_or_default();
    match method {
        "initialize" => rpc(
            &id,
            json!({
                "protocolVersion": msg.pointer("/params/protocolVersion").cloned().unwrap_or(json!("2025-06-18")),
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "steve", "version": "1.0.0"},
            }),
        ),
        m if m.starts_with("notifications/") || msg.get("id").is_none() => {
            StatusCode::ACCEPTED.into_response()
        }
        "ping" => rpc(&id, json!({})),
        "tools/list" => rpc(&id, json!({"tools": listed(x, &run).await})),
        "tools/call" => {
            let name = msg
                .pointer("/params/name")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let args = msg
                .pointer("/params/arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));
            // a chat image goes along as MCP image content; anything else is text
            if name == steve_channels::im_conv_mcp::MEDIA {
                let t0 = std::time::Instant::now();
                let auth = research_tool_auth(x, &run).await;
                let res = im_conv(x, &run, &name, &args).await;
                let bounded_text_res = res
                    .as_ref()
                    .map(|a| super::tool_service::bound_result(&name, a.text.clone()))
                    .map_err(|e| e.clone());
                if let Some(ref scope) = auth.cmd_scope {
                    let is_refused = res.as_ref().is_err_and(|e| e == REFUSED);
                    if let Err(audit_err) = record_command_audit(
                        x,
                        &run,
                        scope,
                        CallAuditMeta {
                            tool: name.clone(),
                            metric_tool: name.clone(),
                            source: "im_conv",
                            via_registry: false,
                            records_knowledge: true,
                            refused: is_refused,
                        },
                        &bounded_text_res,
                        t0.elapsed().as_millis() as i64,
                    )
                    .await
                    {
                        return text_result(&id, &name, Err(audit_err));
                    }
                }
                return match res {
                    Ok(a) => {
                        let bounded = bounded_text_res.unwrap_or_default();
                        let mut content = vec![json!({"type": "text", "text": bounded})];
                        content.extend(a.mcp_images());
                        rpc(&id, json!({"content": content}))
                    }
                    Err(t) => text_result(&id, &name, Err(t)),
                };
            }
            let out = call(x, &run, &name, &args, &owner).await;
            text_result(&id, &name, out)
        }
        _ => (
            StatusCode::OK,
            [(axum::http::header::CONTENT_TYPE, "application/json")],
            json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32601, "message": format!("Method not found: {method}")}}).to_string(),
        )
            .into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The chat read tools are never in the fixed research set (outside clients, the capability
    /// page): only a channel conversation's run lists them, read-only.
    #[test]
    fn the_chat_read_tools_are_listed_only_per_run() {
        let fixed: Vec<String> = tools()
            .iter()
            .filter_map(|t| t["name"].as_str().map(String::from))
            .chain(descriptors().into_iter().map(|d| d.name))
            .collect();
        for name in [
            steve_channels::im_conv_mcp::HISTORY,
            steve_channels::im_conv_mcp::THREAD,
            steve_channels::im_conv_mcp::MEDIA,
            TOOLS_SEARCH,
            TOOLS_CALL,
            IM_READ,
        ] {
            assert!(!fixed.iter().any(|n| n == name), "{name}");
        }
        let im = im_descriptors();
        assert_eq!(
            im.iter().map(|d| d.name.as_str()).collect::<Vec<_>>(),
            [
                steve_channels::im_conv_mcp::HISTORY,
                steve_channels::im_conv_mcp::THREAD,
                steve_channels::im_conv_mcp::MEDIA
            ]
        );
        assert!(im.iter().all(|d| d.read_only));
        let reg = registry_descriptors();
        assert_eq!(
            reg.iter().map(|d| d.name.as_str()).collect::<Vec<_>>(),
            [TOOLS_SEARCH, TOOLS_CALL, IM_READ]
        );
        assert!(reg.iter().all(|d| d.read_only));
        assert!(fixed.iter().any(|n| n == BOTS_LIST));
        assert!(fixed.iter().any(|n| n == NODES_LIST));
        let dispatch = dispatch_descriptors();
        assert_eq!(
            dispatch.iter().map(|d| d.name.as_str()).collect::<Vec<_>>(),
            [BOTS_LIST, NODES_LIST]
        );
        assert!(dispatch.iter().all(|d| d.read_only));
    }

    #[tokio::test]
    async fn bots_and_nodes_list_return_typed_facts_and_respect_workspace_visibility() {
        use steve_node_api::{
            AdapterInfo, AdapterOffer, Capabilities, Capacity, Command, Discovery, HistoryEntry,
            HistoryImport, HistoryLocation, HistoryRef, ImportedPage, NodeId, OperationId, Page,
            PageRequest, PermissionMode, Receipt, RootAccess, RootInfo,
        };

        let dir = tempfile::tempdir().unwrap();
        let store =
            Store::open(dir.path().join("steve.sqlite3"), steve_store::NoPublisher).unwrap();
        store.ensure_workspace().unwrap();
        let owner_id = store
            .users()
            .create("sub_owner", "Owner", None, "owner")
            .unwrap();
        let other_id = store
            .users()
            .create("sub_other", "Other", None, "member")
            .unwrap();
        let personal_ws = store
            .workspaces()
            .create(
                &steve_store::NewWorkspace {
                    name: "Personal".into(),
                    description: None,
                    item_prefix: None,
                },
                &owner_id,
            )
            .unwrap();
        let ws = personal_ws.id.as_str();
        let shared_ws = store
            .workspaces()
            .create(
                &steve_store::NewWorkspace {
                    name: "Shared".into(),
                    description: None,
                    item_prefix: None,
                },
                &owner_id,
            )
            .unwrap();
        let stranger_ws = store
            .workspaces()
            .create(
                &steve_store::NewWorkspace {
                    name: "Stranger".into(),
                    description: None,
                    item_prefix: None,
                },
                &other_id,
            )
            .unwrap();
        store
            .write(|w| {
                steve_store::Members::new(w).add(&shared_ws.id, &other_id, "member", 0)?;
                steve_store::nodes::create_pairing_as(w, "hash_remote", &owner_id, 1, 9999, true)?;
                steve_store::nodes::claim_pairing(
                    w,
                    "hash_remote",
                    &steve_store::nodes::NewNode {
                        node_id: "node_remote",
                        name: "Build Box",
                        pubkey: &[7u8; 32],
                        fingerprint: "fp_remote",
                    },
                    2,
                )?;
                steve_store::nodes::set_tags(w, "local", &["gpu".into()])?;
                steve_store::nodes::set_tags(w, "node_remote", &["linux".into()])?;
                Ok::<_, steve_store::StoreError>(())
            })
            .unwrap();
        let proj = store
            .projects()
            .create(
                ws,
                &steve_store::NewProject {
                    name: "Core Repo".into(),
                    description: "main repo".into(),
                    device_id: "hub".into(),
                    path: "/tmp/repo".into(),
                    kind: "git".into(),
                    worktree: true,
                    default_bot: None,
                    release: None,
                    ..Default::default()
                },
            )
            .unwrap();
        store
            .bots()
            .seed(
                "dev",
                false,
                &steve_store::NewBot {
                    name: "Dev".into(),
                    role: Some("Rust & frontend".into()),
                    harness: "codex".into(),
                    model: Some("gpt-5".into()),
                    reasoning_effort: steve_types::ReasoningEffort::High,
                    perm_mode: Some("auto".into()),
                    specialties: Some(vec!["rust".into(), "ui".into()]),
                    default_project: Some(proj.id.clone()),
                    ..Default::default()
                },
                ws,
            )
            .unwrap();
        store
            .bots()
            .seed(
                "other_bot",
                false,
                &steve_store::NewBot {
                    name: "Other".into(),
                    harness: "codex".into(),
                    ..Default::default()
                },
                &shared_ws.id,
            )
            .unwrap();
        store
            .bots()
            .seed(
                "stranger_bot",
                false,
                &steve_store::NewBot {
                    name: "Stranger".into(),
                    harness: "codex".into(),
                    ..Default::default()
                },
                &stranger_ws.id,
            )
            .unwrap();
        let team_id = store
            .write(|w| {
                let id = steve_store::bot_admin::save(
                    w,
                    ws,
                    None,
                    "Core Team",
                    &[steve_store::bot_dispatch::Member {
                        bot: "dev".into(),
                        nodes: Some(vec!["local".into(), "hidden_node".into()]),
                    }],
                )?;
                steve_store::bot_admin::set_default(w, ws, Some(&id))?;
                steve_store::bot_admin::set_bindings(
                    w,
                    ws,
                    "dev",
                    &["local".into(), "node_remote".into()],
                )?;
                Ok::<_, steve_store::StoreError>(id)
            })
            .unwrap();
        let kind_tag = store.tags().kinds(ws).unwrap().remove(0).id;
        // Active item + 6 closed items (only 5 most recent completed/failed should be returned).
        let _active = store
            .items()
            .create(
                ws,
                &steve_store::NewItem {
                    title: "Active task".into(),
                    goal: String::new(),
                    bot_id: "dev".into(),
                    project_id: None,
                    kind: None,
                    phase: None,
                    source: None,
                    parent: None,
                    tags: vec![kind_tag.clone()],
                    requested_by: None,
                    title_fallback: false,
                    origin: steve_types::ItemOrigin::Requested {
                        by: steve_types::RequestedBy::Member { id: "me".into() },
                    },
                },
            )
            .unwrap()
            .unwrap();
        for i in 0..6 {
            let item = store
                .items()
                .create(
                    ws,
                    &steve_store::NewItem {
                        title: format!("Closed #{i}"),
                        goal: String::new(),
                        bot_id: "dev".into(),
                        project_id: None,
                        kind: None,
                        phase: None,
                        source: None,
                        parent: None,
                        tags: vec![kind_tag.clone()],
                        requested_by: None,
                        title_fallback: false,
                        origin: steve_types::ItemOrigin::Requested {
                            by: steve_types::RequestedBy::Member { id: "me".into() },
                        },
                    },
                )
                .unwrap()
                .unwrap();
            let outcome = if i % 2 == 0 { "completed" } else { "failed" };
            store
                .write(|w| {
                    steve_store::lifecycle_write_in(
                        w,
                        &item.id,
                        &steve_store::LifecycleWrite {
                            phase: steve_types::ItemPhase::Closed,
                            cycle: item.cycle,
                            delivery_revision: item.delivery_revision,
                            outcome: Some(outcome.into()),
                            acceptance: None,
                            closing: None,
                            closed_at: Some(1000 + i as i64),
                            closed_reason: None,
                        },
                    )?;
                    Ok::<_, steve_store::StoreError>(())
                })
                .unwrap();
        }
        let s = store
            .sessions()
            .create(&steve_store::NewSession {
                workspace_id: ws.into(),
                bot_id: Some("dev".into()),
                harness: "codex".into(),
                ..Default::default()
            })
            .unwrap();
        store
            .sessions()
            .patch(
                &s.id,
                &steve_store::SessionPatch {
                    status: Some("running".into()),
                    ..Default::default()
                },
            )
            .unwrap();

        let ws_owner = store
            .read(|r| steve_store::Members::new(r).owner(ws))
            .unwrap()
            .expect("workspace owner");
        let regular_member = store
            .users()
            .create("member_bots_list", "Regular Member", None, "member")
            .unwrap();
        let member_bots = bots_list(&store, ws, Some(&regular_member)).unwrap();
        assert!(
            member_bots.joinable_bots.is_empty(),
            "non-owner member must not see owner's joinable_bots across workspaces"
        );
        let anon_bots = bots_list(&store, ws, None).unwrap();
        assert!(anon_bots.joinable_bots.is_empty());

        let bots = bots_list(&store, ws, Some(&ws_owner)).unwrap();
        assert_eq!(
            bots.workspace_default_team,
            Some(NamedRef {
                id: team_id.clone(),
                name: "Core Team".into()
            })
        );
        assert!(bots.bots.iter().all(|b| b.id != "other_bot"));
        assert_eq!(
            bots.joinable_bots
                .iter()
                .map(|b| b.id.as_str())
                .collect::<Vec<_>>(),
            vec!["other_bot"]
        );
        assert!(bots.joinable_bots.iter().all(|b| b.id != "stranger_bot"));
        let dev = bots.bots.iter().find(|b| b.id == "dev").expect("dev bot");
        assert_eq!(dev.role, "Rust & frontend");
        assert_eq!(dev.specialties, vec!["rust", "ui"]);
        assert_eq!(dev.harness, "codex");
        assert_eq!(dev.model.as_deref(), Some("gpt-5"));
        assert_eq!(dev.effort, "high");
        assert_eq!(dev.perm_mode, "auto");
        assert_eq!(
            dev.teams,
            vec![BotTeamInfo {
                id: team_id,
                name: "Core Team".into(),
                allowed_nodes: Some(vec!["local".into()]),
            }]
        );
        assert_eq!(
            dev.default_project,
            Some(NamedRef {
                id: proj.id.clone(),
                name: "Core Repo".into()
            })
        );
        assert_eq!(dev.bound_nodes, vec!["local", "node_remote"]);
        assert_eq!(dev.load.active_items, 1);
        assert_eq!(dev.load.running_sessions, 1);
        assert_eq!(dev.recent_items.len(), MAX_RECENT_ITEMS_PER_BOT);
        assert!(dev.recent_items.iter().all(|r| r.title != "Active task"));
        assert!(
            dev.recent_items
                .iter()
                .all(|r| matches!(r.outcome.as_str(), "completed" | "failed"))
        );

        // Shared workspace must not expose private remote Node in either tool.
        let shared_nodes = nodes_list(&store, None, &shared_ws.id).unwrap();
        assert_eq!(
            shared_nodes
                .nodes
                .iter()
                .map(|n| n.id.as_str())
                .collect::<Vec<_>>(),
            ["local"]
        );

        // Local node with ready & non-ready harnesses reports only ready harnesses and capacity.
        let ready_cap = HarnessCapability {
            name: "codex".into(),
            version: "1.2.3".into(),
            sessions: true,
            jobs: true,
            models: vec!["gpt-5".into()],
            resume: true,
            cancel: true,
            permissions: true,
            images: false,
            read_attached: false,
            enforcement: vec![],
            adapter: Some(AdapterInfo {
                title: "Codex".into(),
                builtin: true,
                status: AdapterStatus::Ready,
                error: None,
                version: Some("1.2.3".into()),
                load_session: true,
                list_sessions: false,
                mcp_http: true,
                embedded_context: false,
                auth: vec![],
                install_hint: None,
                system_prompt: true,
                session: Some(AdapterOffer {
                    modes: vec![
                        PermissionMode::Plan,
                        PermissionMode::Ask,
                        PermissionMode::Auto,
                    ],
                    models: vec![],
                    default_model: Some("gpt-5".into()),
                    efforts: vec![],
                    variant_models: vec![],
                }),
                session_error: None,
                session_auth_required: Some(false),
                execution_modes: Some(vec![PermissionMode::Plan, PermissionMode::Ask]),
                resume_command: None,
                fork_command: None,
                capabilities: None,
                missing_command: None,
                minimum_cli_version: None,
                cli_requirement_met: None,
            }),
            setup: None,
        };
        let unready_cap = HarnessCapability {
            name: "claude-code".into(),
            adapter: Some(AdapterInfo {
                status: AdapterStatus::AdapterMissing,
                ..ready_cap.adapter.clone().unwrap()
            }),
            ..ready_cap.clone()
        };
        struct FakeLocalDiscovery(Capabilities);
        #[async_trait::async_trait]
        impl Discovery for FakeLocalDiscovery {
            fn cached_capabilities(&self) -> Option<Capabilities> {
                Some(self.0.clone())
            }
            async fn set_session_capacity(&self, _: u32) -> steve_node_api::ApiResult<()> {
                Ok(())
            }
            async fn probe(&self, _fresh: bool) -> steve_node_api::ApiResult<Capabilities> {
                Ok(self.0.clone())
            }
            async fn history(
                &self,
                _: PageRequest,
            ) -> steve_node_api::ApiResult<Page<HistoryEntry>> {
                unreachable!()
            }
            async fn import_history(
                &self,
                _: Command<HistoryImport>,
            ) -> steve_node_api::ApiResult<Receipt> {
                unreachable!()
            }
            async fn import_page(
                &self,
                _: OperationId,
                _: PageRequest,
            ) -> steve_node_api::ApiResult<ImportedPage> {
                unreachable!()
            }
            async fn locate(&self, _: HistoryRef) -> steve_node_api::ApiResult<HistoryLocation> {
                unreachable!()
            }
        }
        let home_str = dir.path().display().to_string();
        let cfg = crate::config::Config::from_vars(|k| match k {
            "STEVE_HOME" => Some(home_str.clone()),
            _ => None,
        })
        .unwrap();
        let reports = crate::system::RuntimeReports::new(Arc::new(
            steve_runtime::cache::Caches::new(Default::default()),
        ));
        let harnesses = crate::harnesses::HubHarnesses::of(&cfg, reports);
        harnesses
            .update(vec![ready_cap.clone(), unready_cap.clone()])
            .await;
        let fake_local = Arc::new(FakeLocalDiscovery(Capabilities {
            node: NodeId::new("local").unwrap(),
            os: "test".into(),
            version: "0.1.0".into(),
            harnesses: vec![ready_cap, unready_cap],
            roots: vec![RootInfo {
                id: steve_node_api::RootId::new("worktrees").unwrap(),
                display: "~/worktrees".into(),
                access: RootAccess::ReadWrite,
            }],
            capacity: Capacity {
                sessions: 16,
                jobs: 8,
                execs: 4,
            },
            features: vec![],
        }));
        let facts = DispatchFacts {
            harnesses,
            nodes: None,
            local_node: Some(fake_local),
        };
        let resp = nodes_list(&store, Some(&facts), ws).unwrap();
        assert_eq!(
            resp.nodes.iter().map(|n| n.id.as_str()).collect::<Vec<_>>(),
            ["local", "node_remote"]
        );
        let local = &resp.nodes[0];
        assert!(local.online);
        assert!(!local.paused);
        assert_eq!(
            local.link_mode,
            Some(steve_types::devices::NodeLinkMode::Normal)
        );
        assert_eq!(local.transport.as_deref(), Some("local"));
        assert_eq!(local.exec_allowed, Some(true));
        assert_eq!(local.tags, vec!["gpu"]);
        assert_eq!(
            local.bound_projects,
            vec![NamedRef {
                id: proj.id,
                name: "Core Repo".into()
            }]
        );
        assert_eq!(local.harnesses.len(), 1);
        assert_eq!(
            local.unavailable_harnesses,
            vec![NodeUnavailableHarnessInfo {
                name: "claude-code".into(),
                reason: "not_installed".into(),
            }]
        );
        assert_eq!(local.harnesses[0].name, "codex");
        assert_eq!(local.harnesses[0].version.as_deref(), Some("1.2.3"));
        assert_eq!(local.harnesses[0].permission_modes, vec!["plan", "ask"]);
        assert_eq!(local.harnesses[0].default_model.as_deref(), Some("gpt-5"));
        assert_eq!(local.harnesses[0].models, vec!["gpt-5"]);
        assert_eq!(local.load.running_sessions, None);
        assert_eq!(
            local.capacity,
            Some(NodeCapacityInfo {
                sessions: 16,
                jobs: 8,
                execs: 4
            })
        );
        let remote = &resp.nodes[1];
        assert!(!remote.online);
        assert!(!remote.paused);
        assert_eq!(remote.link_mode, None);
        assert_eq!(
            remote.offline_reason,
            Some(steve_types::devices::NodeOfflineReason::NeverConnected)
        );
        assert!(remote.harnesses.is_empty());
        assert_eq!(remote.capacity, None);
        assert_eq!(remote.load.running_sessions, None);
        assert_eq!(remote.tags, vec!["linux"]);

        // Paused remote Node explicitly reports `paused = true`.
        let transitioned = store
            .write(|w| {
                steve_store::nodes::set_state(w, "node_remote", &owner_id, "active", "paused")
            })
            .unwrap();
        assert!(transitioned);
        let paused_resp = nodes_list(&store, Some(&facts), ws).unwrap();
        let paused_remote = paused_resp
            .nodes
            .iter()
            .find(|n| n.id == "node_remote")
            .unwrap();
        assert!(paused_remote.paused);
    }

    #[test]
    fn the_calendar_read_tools_are_listed_only_per_run() {
        let fixed: Vec<String> = tools()
            .iter()
            .filter_map(|t| t["name"].as_str().map(String::from))
            .chain(descriptors().into_iter().map(|d| d.name))
            .collect();
        for name in steve_calendar::tools::READ_ONLY {
            assert!(!fixed.iter().any(|n| n == name), "{name}");
        }
        let cal_tools = calendar_tools();
        assert_eq!(
            cal_tools
                .iter()
                .filter_map(|t| t["name"].as_str())
                .collect::<Vec<_>>(),
            steve_calendar::tools::READ_ONLY
        );
        for t in &cal_tools {
            assert_eq!(t["annotations"]["readOnlyHint"], true, "{t}");
            assert_eq!(t["annotations"]["destructiveHint"], false, "{t}");
            assert_eq!(t["annotations"]["openWorldHint"], false, "{t}");
        }
        let cal_descs = calendar_descriptors();
        assert_eq!(
            cal_descs
                .iter()
                .map(|d| d.name.as_str())
                .collect::<Vec<_>>(),
            steve_calendar::tools::READ_ONLY
        );
        assert!(cal_descs.iter().all(|d| d.read_only));
    }

    #[test]
    fn command_tool_calls_metric_records_tool_and_boundary_without_payload_text() {
        use steve_channels::conversations::{CommandBoundary, CommandToolScope, CommandToolTier};
        use steve_store::base::Level;

        steve_modules::net::forbid_in_this_process();
        let dir = tempfile::tempdir().unwrap();
        let h = dir.path().to_path_buf();
        let vars: std::collections::HashMap<&str, String> = [
            ("HOME", h.display().to_string()),
            ("STEVE_HOME", h.join("steve").display().to_string()),
            ("STEVE_HOST", "127.0.0.1".into()),
            ("STEVE_PUBLIC_URL", "http://127.0.0.1:9".into()),
            ("STEVE_DEV_LOGIN", "1".into()),
            ("STEVE_REPO", "/nonexistent".into()),
            ("STEVE_VAULT_KEYSTORE", "file".into()),
            ("STEVE_FORBID_REAL_HOSTS", "1".into()),
            ("CLAUDE_CODE_EXECUTABLE", "/usr/bin/false".into()),
            ("STEVE_ADAPTER_CLAUDE", "/usr/bin/false".into()),
            ("STEVE_ADAPTER_CODEX", "/usr/bin/false".into()),
            ("STEVE_WEB_DIR", h.join("no-web").display().to_string()),
            ("STEVE_NO_RESUME", "1".into()),
        ]
        .into_iter()
        .collect();
        let get = move |k: &str| vars.get(k).cloned();
        let cfg = Arc::new(crate::config::Config::from_vars(&get).unwrap());
        for d in [&cfg.data_dir, &cfg.worktrees, &cfg.scratch] {
            std::fs::create_dir_all(d).unwrap();
        }
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let recorder = crate::metrics::test_recorder();
        let handle = recorder.handle();

        metrics::with_local_recorder(&recorder, || {
            rt.block_on(async {
                let w = super::super::wire_with(
                    &cfg,
                    &crate::bus::Bus::new(Arc::new(steve_runtime::cache::Caches::new(
                        Default::default(),
                    ))),
                    Arc::new(get),
                )
                .unwrap();
                let run = steve_store::ThreadTask {
                    id: "tt_metric".into(),
                    workspace_id: "default".into(),
                    space: "chan:spc_ext".into(),
                    origin_message_id: "missing_origin".into(),
                    reply_revision: 0,
                    origin_version: 0,
                    input_seq: 0,
                    status: "running".into(),
                    generation: 1,
                    lease_token: None,
                    token_hash: None,
                    cancel_requested_at: None,
                    cancel_reason: None,
                    user_id: Some("usr_owner".into()),
                    project_id: None,
                    conv_json: None,
                    to_item: None,
                    to_reply_to: None,
                    refs_json: None,
                    files_json: None,
                    mentions_json: None,
                    reply_to_message_id: None,
                    forced_kind: None,
                    route_json: None,
                    offer_json: None,
                    prev_receipt_id: None,
                    read_task_intent_key: None,
                    receipt_id: None,
                    created: 1,
                    claimed_at: None,
                    turn_cause: "user_message".into(),
                    updated: 1,
                };
                let scope = CommandToolScope {
                    tier: CommandToolTier::FullReadOnly,
                    boundary: CommandBoundary::External,
                    space_disclosure: Level::Public,
                    ws: "default".into(),
                    space_id: "spc_ext".into(),
                    connection_id: "con_1".into(),
                    user_id: "usr_owner".into(),
                    owner_only: false,
                    has_cal_read: false,
                    external_or_unknown: true,
                };
                record_registry_metric("full_read_only", "connector", "ok");
                let audit_res = record_command_audit_with_channels(
                    w.tools.channels.clone(),
                    &run,
                    &scope,
                    CallAuditMeta {
                        tool: "connector:fixture/con_1/search".into(),
                        metric_tool: registry_metric_tool(
                            &crate::wire::tool_registry::Source::Connector {
                                connector: "fixture".into(),
                                account: "con_1".into(),
                            },
                            "connector:fixture/con_1/search",
                        ),
                        source: "connector",
                        via_registry: true,
                        records_knowledge: true,
                        refused: false,
                    },
                    &Ok("SECRET_PAYLOAD_MUST_NOT_APPEAR_IN_METRICS".into()),
                    12,
                )
                .await;
                assert!(
                    audit_res.is_err(),
                    "MUST-3: missing origin during private external audit must fail closed"
                );

                let dm_scope = CommandToolScope {
                    tier: CommandToolTier::FullReadOnly,
                    boundary: CommandBoundary::Internal,
                    space_disclosure: Level::Public,
                    ws: "default".into(),
                    space_id: "spc_dm".into(),
                    connection_id: "con_1".into(),
                    user_id: "usr_owner".into(),
                    owner_only: true,
                    has_cal_read: false,
                    external_or_unknown: false,
                };
                let dm_audit_res = record_command_audit_with_channels(
                    w.tools.channels.clone(),
                    &run,
                    &dm_scope,
                    CallAuditMeta {
                        tool: "connector:fixture/con_1/search".into(),
                        metric_tool: TOOLS_CALL.into(),
                        source: "connector",
                        via_registry: true,
                        records_knowledge: true,
                        refused: false,
                    },
                    &Ok("PRIVATE_DM_PAYLOAD_MUST_AUDIT".into()),
                    10,
                )
                .await;
                assert!(
                    dm_audit_res.is_err(),
                    "OBS-3: missing origin during owner_only private audit must also fail closed"
                );
                w.domain.shutdown().await;
            });
        });

        assert_eq!(
            registry_metric_tool(
                &crate::wire::tool_registry::Source::Connector {
                    connector: "fixture".into(),
                    account: "con_hash_xyz".into(),
                },
                "connector:fixture/con_hash_xyz/search",
            ),
            TOOLS_CALL
        );
        assert_eq!(
            registry_metric_tool(&crate::wire::tool_registry::Source::Steve, SESSIONS_LIST),
            SESSIONS_LIST
        );
        assert_eq!(
            registry_metric_tool(
                &crate::wire::tool_registry::Source::Steve,
                "steve_contacts_find",
            ),
            TOOLS_CALL
        );

        let text = handle.render();
        assert!(
            text.lines().any(|line| {
                line.starts_with("steve_channel_command_tool_calls_total{")
                    && line.contains("tool=\"steve_tool_call\"")
                    && line.contains("boundary=\"external\"")
                    && line.ends_with(" 1")
            }),
            "missing steve_channel_command_tool_calls_total:\n{text}"
        );
        assert!(
            text.lines().any(|line| {
                line.starts_with("steve_research_registry_calls_total{")
                    && line.contains("tier=\"full_read_only\"")
                    && line.contains("source=\"connector\"")
                    && line.contains("outcome=\"ok\"")
                    && line.ends_with(" 1")
            }),
            "missing steve_research_registry_calls_total:\n{text}"
        );
        assert!(
            !text.contains("SECRET_PAYLOAD_MUST_NOT_APPEAR_IN_METRICS"),
            "metric series must never contain payload text:\n{text}"
        );
    }

    #[test]
    fn goal_tick_read_auth_and_todo_tool_descriptors_fail_closed_when_missing_actor() {
        steve_modules::net::forbid_in_this_process();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let mut vars: std::collections::HashMap<String, String> = std::collections::HashMap::new();
        for (k, v) in [
            ("HOME", dir.path().display().to_string()),
            ("STEVE_HOME", dir.path().join("steve").display().to_string()),
            ("STEVE_PORT", "1".into()),
            ("STEVE_HOST", "127.0.0.1".into()),
            ("STEVE_PUBLIC_URL", "http://127.0.0.1:1".into()),
            ("STEVE_DEV_LOGIN", "1".into()),
            ("STEVE_REPO", "/nonexistent".into()),
            ("STEVE_VAULT_KEYSTORE", "file".into()),
            ("STEVE_FORBID_REAL_HOSTS", "1".into()),
            ("STEVE_LOCAL_NODE_PORT", "0".into()),
            ("CLAUDE_CODE_EXECUTABLE", "/usr/bin/false".into()),
            ("STEVE_ADAPTER_CLAUDE", "/usr/bin/false".into()),
            ("STEVE_ADAPTER_CODEX", "/usr/bin/false".into()),
            (
                "STEVE_WEB_DIR",
                dir.path().join("no-web").display().to_string(),
            ),
        ] {
            vars.insert(k.into(), v);
        }
        let vars = Arc::new(vars);
        let get: crate::wire::Vars = Arc::new(move |k: &str| vars.get(k).cloned());
        let cfg = Arc::new(crate::config::Config::from_vars(&*get).expect("config"));
        for d in [&cfg.data_dir, &cfg.worktrees, &cfg.scratch] {
            std::fs::create_dir_all(d).expect("dirs");
        }
        let bus = crate::bus::Bus::new(Arc::new(steve_runtime::cache::Caches::new(
            Default::default(),
        )));

        rt.block_on(async {
            let w = crate::wire::wire_with(&cfg, &bus, get).expect("wire");
            let x = &w.tool_service.extra;
            x.store.ensure_workspace().unwrap();
            x.store
                .write(|tx| {
                    steve_store::UserRows(tx).insert(
                        "usr_owner",
                        "default",
                        "sub_o",
                        "Owner",
                        "owner",
                        1,
                    )?;
                    steve_store::UserRows(tx).insert(
                        "usr_member",
                        "default",
                        "sub_m",
                        "Member",
                        "member",
                        2,
                    )?;
                    tx.members().add("default", "usr_owner", "owner", 1)?;
                    tx.members().add("default", "usr_member", "member", 2)?;
                    Ok::<_, steve_store::StoreError>(())
                })
                .unwrap();
            let item = x
                .store
                .items()
                .create(
                    "default",
                    &steve_store::NewItem {
                        title: "Verify release checklist".into(),
                        goal: "Verify release checklist".into(),
                        bot_id: String::new(),
                        project_id: None,
                        kind: None,
                        phase: None,
                        source: None,
                        parent: None,
                        tags: vec![],
                        requested_by: None,
                        title_fallback: false,
                        origin: steve_types::ItemOrigin::Requested {
                            by: steve_types::RequestedBy::Member {
                                id: "usr_owner".into(),
                            },
                        },
                    },
                )
                .unwrap()
                .unwrap();

            let owner_tick = x
                .store
                .write(|w| {
                    steve_store::thread::enqueue_goal_tick_task(
                        w,
                        "default",
                        "usr_owner",
                        "td_g1",
                        "{}",
                        100,
                    )
                })
                .unwrap();
            for (tool, args) in [
                (ITEMS_SEARCH, json!({"query": "release"})),
                (ITEM_READ, json!({"id": item.id})),
                (BOTS_LIST, json!({})),
                (NODES_LIST, json!({})),
                (SESSIONS_LIST, json!({})),
            ] {
                let res = call(x, &owner_tick, tool, &args, "usr_owner").await;
                assert!(
                    res.is_ok(),
                    "owner GoalTick tool {tool} with synthetic origin must succeed: {res:?}"
                );
            }
            let search_out = call(
                x,
                &owner_tick,
                ITEMS_SEARCH,
                &json!({"query": "release"}),
                "usr_owner",
            )
            .await
            .unwrap();
            assert!(
                search_out.contains(&item.id) && search_out.contains("Verify release checklist"),
                "expected matching item in owner GoalTick search output, got: {search_out}"
            );

            let cat = catalog(x, &owner_tick).await;
            let find_ro = |name: &str| cat.iter().find(|d| d.name == name).map(|d| d.read_only);
            assert_eq!(find_ro(steve_digest::todo_tools::LIST), Some(true));
            assert_eq!(find_ro(steve_digest::todo_tools::ADD), Some(false));
            assert_eq!(find_ro(steve_digest::todo_tools::UPDATE), Some(false));
            assert_eq!(find_ro(steve_digest::todo_tools::COMPLETE), Some(false));

            // Non-owner GoalTick cannot read owner-only workspace items/bots/nodes/sessions.
            let member_tick = ThreadTask {
                user_id: Some("usr_member".into()),
                ..owner_tick.clone()
            };
            for tool in [BOTS_LIST, NODES_LIST, SESSIONS_LIST] {
                let res = call(x, &member_tick, tool, &json!({}), "usr_owner").await;
                assert!(res.is_err(), "non-owner GoalTick {tool} must refuse");
            }
            let member_search = call(
                x,
                &member_tick,
                ITEMS_SEARCH,
                &json!({"query": "release"}),
                "usr_owner",
            )
            .await
            .unwrap();
            assert_eq!(member_search, "No items match.");
            assert!(
                !member_search.contains(&item.id),
                "non-owner GoalTick search must not leak owner item: {member_search}"
            );

            // Missing or empty user_id must fail closed and never impersonate owner.
            let missing_user_tick = ThreadTask {
                user_id: None,
                ..owner_tick
            };
            assert!(
                catalog(x, &missing_user_tick)
                    .await
                    .iter()
                    .all(|d| !steve_digest::todo_tools::handles(&d.name))
            );
            for (tool, args) in [
                (steve_digest::todo_tools::LIST, json!({})),
                (steve_digest::todo_tools::ADD, json!({"text": "hijack"})),
                (
                    crate::wire::outside_mcp::ITEM_CREATE,
                    json!({"goal": "hijack"}),
                ),
                (BOTS_LIST, json!({})),
                (NODES_LIST, json!({})),
                (SESSIONS_LIST, json!({})),
            ] {
                let res = call(x, &missing_user_tick, tool, &args, "usr_owner").await;
                assert!(
                    res.is_err(),
                    "GoalTick with missing user_id calling {tool} must fail closed"
                );
            }
            w.domain.shutdown().await;
        });
    }
}
