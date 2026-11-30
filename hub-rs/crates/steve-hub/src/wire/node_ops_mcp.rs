//! Coordinator MCP tools for direct Node-channel operations (read files/dirs, sandboxed exec,
//! Device Flow harness sign-in / CLI fallback, harness install/upgrade, and maintenance logs).
//! Exposed exclusively to owner-originated coordinator turns via `research_mcp::{listed, catalog}`.

use serde_json::{Value, json};
use steve_store::ThreadTask;

use super::mcp_extra::Extra;

pub const NODE_READ: &str = "steve_node_read";
pub const NODE_EXEC: &str = "steve_node_exec";
pub const NODE_HARNESS_LOGIN: &str = "steve_node_harness_login";
pub const NODE_HARNESS_MAINTAIN: &str = "steve_node_harness_maintain";
pub const NODE_MAINTENANCE_LOG: &str = "steve_node_maintenance_log";

pub fn is(name: &str) -> bool {
    matches!(
        name,
        NODE_READ | NODE_EXEC | NODE_HARNESS_LOGIN | NODE_HARNESS_MAINTAIN | NODE_MAINTENANCE_LOG
    )
}

pub fn tools() -> Vec<Value> {
    vec![
        json!({
            "name": NODE_READ,
            "description": "Read-only inspection over the Steve Node channel (never SSH): list_roots, list_dir, or read_file under an online Node's allowed roots.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "action": {"type": "string", "enum": ["list_roots", "list_dir", "read_file"]},
                    "node": {"type": "string"},
                    "root": {"type": "string"},
                    "path": {"type": "string"},
                    "offset": {"type": "integer", "minimum": 0},
                    "limit": {"type": "integer", "minimum": 1}
                },
                "required": ["action", "node"],
                "additionalProperties": false
            },
            "annotations": {"readOnlyHint": true, "destructiveHint": false, "openWorldHint": false}
        }),
        json!({
            "name": NODE_EXEC,
            "description": "Execute a shell command on an online Node over the Steve Node channel (never SSH). Enforces the Node's PolicyCeiling (`exec_allowed`). `readonly=true` (default) uses fail-closed OS read-only confinement (`fs-readonly`); `readonly=false` obeys the workspace approval tier and opens a confirmation card in `ask` mode. Every call writes to node_audit.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "node": {"type": "string"},
                    "command": {"type": "string"},
                    "root_or_dir": {"type": "string"},
                    "readonly": {"type": "boolean"},
                    "timeout_secs": {"type": "integer", "minimum": 1, "maximum": 300}
                },
                "required": ["node", "command"],
                "additionalProperties": false
            },
            "annotations": {"readOnlyHint": false, "destructiveHint": false, "openWorldHint": false}
        }),
        json!({
            "name": NODE_HARNESS_LOGIN,
            "description": "Initiate, poll, or cancel harness sign-in on a Node over the Node channel (never SSH). Starts headless Device Flow (returning verification_url and user_code) when online, exec_allowed=true, and supported by the harness; otherwise returns OS-specific CLI login command fallback.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "action": {"type": "string", "enum": ["start", "status", "cancel"]},
                    "node": {"type": "string"},
                    "harness": {"type": "string"},
                    "operation": {"type": "string"}
                },
                "required": ["action", "node", "harness"],
                "additionalProperties": false
            },
            "annotations": {"readOnlyHint": false, "destructiveHint": false, "openWorldHint": false}
        }),
        json!({
            "name": NODE_HARNESS_MAINTAIN,
            "description": "Install or upgrade a built-in harness adapter on a Node over the Steve Node channel (never SSH). Obeys Node `exec_allowed` and workspace approval tier (`ask` opens an approval card). Audited to node_audit.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "action": {"type": "string", "enum": ["install", "upgrade"]},
                    "node": {"type": "string"},
                    "harness": {"type": "string"}
                },
                "required": ["action", "node", "harness"],
                "additionalProperties": false
            },
            "annotations": {"readOnlyHint": false, "destructiveHint": false, "openWorldHint": false}
        }),
        json!({
            "name": NODE_MAINTENANCE_LOG,
            "description": "Query sanitized maintenance and Node-operation audit entries (`node_audit`) for a Node.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "node": {"type": "string"},
                    "before_id": {"type": "integer", "minimum": 1},
                    "limit": {"type": "integer", "minimum": 1, "maximum": 200}
                },
                "required": ["node"],
                "additionalProperties": false
            },
            "annotations": {"readOnlyHint": true, "destructiveHint": false, "openWorldHint": false}
        }),
    ]
}

pub fn descriptors() -> Vec<steve_node_api::ToolDescriptor> {
    tools()
        .into_iter()
        .map(|t| {
            let name = t["name"].as_str().unwrap_or_default().to_string();
            let read_only = matches!(name.as_str(), NODE_READ | NODE_MAINTENANCE_LOG);
            steve_node_api::ToolDescriptor {
                name,
                description: t["description"].as_str().unwrap_or_default().to_string(),
                input_schema: t["inputSchema"].clone(),
                read_only,
                annotations: t["annotations"].clone(),
            }
        })
        .collect()
}

pub async fn call(
    x: &Extra,
    run: &ThreadTask,
    name: &str,
    args: &Value,
    owner: &str,
) -> Result<String, String> {
    let (store, origin) = (x.store.clone(), run.origin_message_id.clone());
    let own = tokio::task::spawn_blocking(move || super::research_mcp::own_reader(&store, &origin))
        .await
        .map_err(|e| e.to_string())??;
    if !own {
        return Err(super::research_mcp::REFUSED.to_string());
    }
    let Some(ops) = x.node_ops.as_ref() else {
        return Err("node operations service unavailable".into());
    };
    let actor = if !owner.trim().is_empty() {
        owner
    } else {
        run.user_id.as_deref().unwrap_or("")
    };
    if actor.trim().is_empty() {
        return Err("owner identity unavailable".into());
    }
    let ws = &run.workspace_id;
    let node_id = args["node"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or("missing required parameter: node")?;

    match name {
        NODE_READ => match args["action"].as_str().unwrap_or("") {
            "list_roots" => {
                let roots = ops
                    .list_roots(actor, node_id)
                    .await
                    .map_err(|e| e.to_string())?;
                serde_json::to_string(&roots).map_err(|e| e.to_string())
            }
            "list_dir" => {
                let limit = args["limit"].as_u64().and_then(|v| u32::try_from(v).ok());
                let listed = ops
                    .list_dir(
                        actor,
                        node_id,
                        args["root"].as_str(),
                        args["path"].as_str(),
                        limit,
                    )
                    .await
                    .map_err(|e| e.to_string())?;
                serde_json::to_string(&listed).map_err(|e| e.to_string())
            }
            "read_file" => {
                let path = args["path"]
                    .as_str()
                    .filter(|s| !s.trim().is_empty())
                    .ok_or("missing required parameter: path")?;
                let offset = args["offset"].as_u64();
                let limit = args["limit"].as_u64().and_then(|v| u32::try_from(v).ok());
                let file = ops
                    .read_file(actor, node_id, args["root"].as_str(), path, offset, limit)
                    .await
                    .map_err(|e| e.to_string())?;
                serde_json::to_string(&file).map_err(|e| e.to_string())
            }
            other => Err(format!("invalid action '{other}' for {NODE_READ}")),
        },
        NODE_EXEC => {
            let command = args["command"]
                .as_str()
                .filter(|s| !s.trim().is_empty())
                .ok_or("missing required parameter: command")?;
            let readonly = args["readonly"].as_bool().unwrap_or(true);
            let timeout_secs = args["timeout_secs"].as_u64();
            let outcome = ops
                .exec(
                    actor,
                    ws,
                    node_id,
                    args["root_or_dir"].as_str(),
                    command,
                    readonly,
                    timeout_secs,
                    false,
                )
                .await
                .map_err(|e| e.to_string())?;
            serde_json::to_string(&outcome).map_err(|e| e.to_string())
        }
        NODE_HARNESS_LOGIN => {
            let harness = args["harness"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or("missing required parameter: harness")?;
            let view = match args["action"].as_str().unwrap_or("") {
                "start" => ops
                    .start_harness_login(actor, ws, node_id, harness)
                    .await
                    .map_err(|e| e.to_string())?,
                "status" => {
                    let op = args["operation"]
                        .as_str()
                        .filter(|s| !s.trim().is_empty())
                        .ok_or("missing required parameter: operation")?;
                    ops.harness_login_status(actor, node_id, harness, op)
                        .await
                        .map_err(|e| e.to_string())?
                }
                "cancel" => {
                    let op = args["operation"]
                        .as_str()
                        .filter(|s| !s.trim().is_empty())
                        .ok_or("missing required parameter: operation")?;
                    ops.cancel_harness_login(actor, node_id, harness, op)
                        .await
                        .map_err(|e| e.to_string())?
                }
                other => return Err(format!("invalid action '{other}' for {NODE_HARNESS_LOGIN}")),
            };
            serde_json::to_string(&view).map_err(|e| e.to_string())
        }
        NODE_HARNESS_MAINTAIN => {
            let harness = args["harness"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or("missing required parameter: harness")?;
            let out = match args["action"].as_str().unwrap_or("") {
                "install" => ops
                    .install_harness(actor, ws, node_id, harness, false)
                    .await
                    .map_err(|e| e.to_string())?,
                "upgrade" => ops
                    .upgrade_harness(actor, ws, node_id, harness, false)
                    .await
                    .map_err(|e| e.to_string())?,
                other => {
                    return Err(format!(
                        "invalid action '{other}' for {NODE_HARNESS_MAINTAIN}"
                    ));
                }
            };
            serde_json::to_string(&out).map_err(|e| e.to_string())
        }
        NODE_MAINTENANCE_LOG => {
            let before_id = args["before_id"].as_i64();
            let limit = args["limit"].as_u64().and_then(|v| u32::try_from(v).ok());
            let resp = ops
                .maintenance_log(actor, node_id, before_id, limit)
                .await
                .map_err(|e| e.to_string())?;
            serde_json::to_string(&resp).map_err(|e| e.to_string())
        }
        _ => Err(super::research_mcp::REFUSED.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::sync::Arc;
    use steve_node_api::testkit::FakeNode;
    use steve_node_api::{
        Capacity, FEATURE_EXEC_READONLY_SANDBOX, FEATURE_HARNESS_LOGIN, Node, RootAccess, RootId,
        RootInfo,
    };

    #[tokio::test]
    async fn node_ops_mcp_only_exposes_and_runs_for_owner_and_wires_node_action_handler() {
        steve_modules::net::forbid_in_this_process();
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("hub");
        let vars: HashMap<&str, String> = [
            ("HOME", dir.path().display().to_string()),
            ("STEVE_HOME", home.display().to_string()),
            ("STEVE_PORT", "18992".into()),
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
        for p in [&cfg.data_dir, &cfg.worktrees, &cfg.scratch] {
            std::fs::create_dir_all(p).unwrap();
        }
        let bus = crate::bus::Bus::new(Arc::new(steve_runtime::cache::Caches::new(cfg.cache)));
        let wired = crate::wire::wire_with(&cfg, &bus, Arc::new(get)).unwrap();
        let modules = wired.modules.as_ref().unwrap();
        assert!(steve_modules::decisions::has_handler(
            modules,
            crate::nodes::ops::NODE_ACTION_SUBJECT
        ));

        // Base research descriptors remain unchanged (permission_port safety).
        let base_names: Vec<_> = super::super::research_mcp::descriptors()
            .into_iter()
            .map(|d| d.name)
            .collect();
        assert!(!base_names.iter().any(|n| is(n)));

        let store = wired.tool_service.extra.store.clone();
        store.ensure_workspace().unwrap();
        let owner_id = store
            .users()
            .create("owner", "Owner", None, "owner")
            .unwrap();
        let owner_msg = store
            .messages()
            .add(
                steve_store::WS,
                "me",
                "inspect remote node",
                None,
                &json!({}),
                steve_core::thread::MAIN,
            )
            .unwrap();
        let guest_msg = store
            .messages()
            .add(
                steve_store::WS,
                "guest",
                "inspect remote node",
                None,
                &json!({}),
                "chan:guest_chat",
            )
            .unwrap();

        let thread_task =
            |id: &str, space: &str, origin_message_id: String, user_id: &str| ThreadTask {
                id: id.into(),
                workspace_id: steve_store::WS.into(),
                space: space.into(),
                origin_message_id,
                reply_revision: 0,
                origin_version: 0,
                input_seq: 0,
                status: "claimed".into(),
                generation: 0,
                lease_token: None,
                token_hash: None,
                cancel_requested_at: None,
                cancel_reason: None,
                user_id: Some(user_id.into()),
                project_id: None,
                conv_json: None,
                to_item: None,
                to_reply_to: None,
                files_json: None,
                mentions_json: None,
                reply_to_message_id: None,
                forced_kind: None,
                route_json: None,
                offer_json: None,
                prev_receipt_id: None,
                read_task_intent_key: None,
                receipt_id: None,
                created: 0,
                claimed_at: None,
                updated: 0,
            };
        let owner_run = thread_task("task_owner", steve_core::thread::MAIN, owner_msg, &owner_id);
        let guest_run = thread_task("task_guest", "chan:guest_chat", guest_msg, "guest");

        let fake = FakeNode::new("local");
        fake.set_roots(vec![RootInfo {
            id: RootId::new("work").unwrap(),
            display: "~/work".into(),
            access: RootAccess::ReadWrite,
        }]);
        fake.put_file("work", "src/lib.rs", b"pub fn hi() {}\n");
        fake.set_capacity(Capacity {
            sessions: 4,
            jobs: 0,
            execs: 1,
        });
        fake.set_features(vec![
            FEATURE_EXEC_READONLY_SANDBOX.into(),
            FEATURE_HARNESS_LOGIN.into(),
        ]);

        let (ops, worker) = crate::nodes::ops::NodeOpsService::new(
            store.clone(),
            None,
            Some(fake.clone() as Arc<dyn Node>),
            bus,
        );
        let worker_task = worker.spawn();
        let mut extra = wired.tool_service.extra.clone();
        extra.node_ops = Some(ops);

        // Listed & catalog expose steve_node_* only for owner run.
        let owner_listed = super::super::research_mcp::listed(&extra, &owner_run).await;
        assert!(owner_listed.iter().any(|t| t["name"] == NODE_READ));
        let owner_catalog = super::super::research_mcp::catalog(&extra, &owner_run).await;
        assert!(owner_catalog.iter().any(|d| d.name == NODE_EXEC));

        let guest_listed = super::super::research_mcp::listed(&extra, &guest_run).await;
        assert!(
            !guest_listed
                .iter()
                .any(|t| is(t["name"].as_str().unwrap_or("")))
        );
        let guest_catalog = super::super::research_mcp::catalog(&extra, &guest_run).await;
        assert!(!guest_catalog.iter().any(|d| is(&d.name)));

        let guest_err = super::super::research_mcp::call(
            &extra,
            &guest_run,
            NODE_READ,
            &json!({"action": "list_roots", "node": "local"}),
            &owner_id,
        )
        .await
        .unwrap_err();
        assert_eq!(guest_err, super::super::research_mcp::REFUSED);

        // Owner calls read, exec (readonly), login, and maintenance log.
        let read_out = super::super::research_mcp::call(
            &extra,
            &owner_run,
            NODE_READ,
            &json!({"action": "read_file", "node": "local", "root": "work", "path": "src/lib.rs"}),
            &owner_id,
        )
        .await
        .unwrap();
        assert!(read_out.contains("pub fn hi()"));

        fake.answer_exec(steve_node_api::ExecResult {
            exit_code: Some(0),
            stdout: "branch-main\n".into(),
            stderr: String::new(),
            truncated: false,
        });
        let exec_out = super::super::research_mcp::call(
            &extra,
            &owner_run,
            NODE_EXEC,
            &json!({"node": "local", "command": "git status"}),
            &owner_id,
        )
        .await
        .unwrap();
        assert!(exec_out.contains("branch-main"));

        let login_out = super::super::research_mcp::call(
            &extra,
            &owner_run,
            NODE_HARNESS_LOGIN,
            &json!({"action": "start", "node": "local", "harness": "codex"}),
            &owner_id,
        )
        .await
        .unwrap();
        assert!(login_out.contains("ABCD-1234"));

        let maint_out = super::super::research_mcp::call(
            &extra,
            &owner_run,
            NODE_MAINTENANCE_LOG,
            &json!({"node": "local"}),
            &owner_id,
        )
        .await
        .unwrap();
        assert!(maint_out.contains("node.read_file"));
        assert!(maint_out.contains("node.exec_readonly"));

        worker_task.stop();
        wired.domain.shutdown().await;
    }
}
