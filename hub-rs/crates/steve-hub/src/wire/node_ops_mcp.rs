//! Coordinator MCP tools for direct Node-channel operations (read files/dirs, sandboxed exec,
//! harness install/upgrade, and maintenance logs).
//! Exposed exclusively to owner-originated coordinator turns via `research_mcp::{listed, catalog}`.

use serde_json::{Value, json};
use steve_store::{Members, Store, ThreadTask, UserRows};

use super::mcp_extra::Extra;

pub const NODE_READ: &str = "steve_node_read";
pub const NODE_EXEC: &str = "steve_node_exec";
pub const NODE_HARNESS_MAINTAIN: &str = "steve_node_harness_maintain";
pub const NODE_MAINTENANCE_LOG: &str = "steve_node_maintenance_log";

pub fn is(name: &str) -> bool {
    matches!(
        name,
        NODE_READ | NODE_EXEC | NODE_HARNESS_MAINTAIN | NODE_MAINTENANCE_LOG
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
            "description": "Query unified Node maintenance and Node-operation audit entries (`node_maintenance_log` and `node_audit`), optionally filtered to one Node.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "node": {"type": "string"},
                    "limit": {"type": "integer", "minimum": 1, "maximum": 200}
                },
                "required": [],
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

/// Authorize direct Node-channel MCP tools for `run` and resolve the caller's real actor ID.
///
/// Shared by `listed`/`catalog`/`authorize_cached_tool` and `call`:
/// 1. Strictly requires `run.space == MAIN` and `origin_message_id` in the same workspace's `MAIN`
///    conversation (all `chan:*` external channel spaces, including `owner_only` DMs, are refused).
/// 2. Always uses `run.user_id` when present (never replaces a non-owner `run.user_id` with the
///    workspace owner). Only single-user instances (`users.count() <= 1`) allow `None` fallback to
///    the sole owner.
/// 3. Verifies `Members::is_owner(&run.workspace_id, actor)`.
pub(super) fn node_ops_actor(store: &Store, run: &ThreadTask) -> Result<Option<String>, String> {
    if run.space != steve_core::thread::MAIN {
        return Ok(None);
    }
    let Some(m) = store
        .messages()
        .get(&run.origin_message_id)
        .map_err(|e| e.to_string())?
    else {
        return Ok(None);
    };
    if m.workspace_id != run.workspace_id || m.space != steve_core::thread::MAIN {
        return Ok(None);
    }
    let run_user = run
        .user_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let single_user = if run_user.is_none() {
        store.users().count().map_err(|e| e.to_string())? <= 1
    } else {
        false
    };
    store
        .read(|r| -> steve_store::Result<Option<String>> {
            let actor = match run_user {
                Some(uid) => uid.to_string(),
                None if single_user => {
                    let Some(owner) = Members::new(r)
                        .owner(&run.workspace_id)?
                        .or(UserRows(r).first_owner()?)
                    else {
                        return Ok(None);
                    };
                    owner
                }
                None => return Ok(None),
            };
            if Members::new(r).is_owner(&run.workspace_id, &actor)? {
                Ok(Some(actor))
            } else {
                Ok(None)
            }
        })
        .map_err(|e| e.to_string())
}

pub async fn call(x: &Extra, run: &ThreadTask, name: &str, args: &Value) -> Result<String, String> {
    let (store, run_owned) = (x.store.clone(), run.clone());
    let actor = tokio::task::spawn_blocking(move || node_ops_actor(&store, &run_owned))
        .await
        .map_err(|e| e.to_string())??;
    let Some(actor) = actor else {
        return Err(super::research_mcp::REFUSED.to_string());
    };
    let actor = actor.as_str();
    let Some(ops) = x.node_ops.as_ref() else {
        return Err("node operations service unavailable".into());
    };
    let ws = &run.workspace_id;

    if name == NODE_MAINTENANCE_LOG {
        let node_id = args["node"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let limit = args["limit"].as_u64().and_then(|v| u32::try_from(v).ok());
        let resp = ops
            .maintenance_log(actor, ws, node_id, limit)
            .await
            .map_err(|e| e.to_string())?;
        return serde_json::to_string(&resp).map_err(|e| e.to_string());
    }

    let node_id = args["node"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or("missing required parameter: node")?;

    match name {
        NODE_READ => match args["action"].as_str().unwrap_or("") {
            "list_roots" => {
                let roots = ops
                    .list_roots(actor, ws, node_id)
                    .await
                    .map_err(|e| e.to_string())?;
                serde_json::to_string(&roots).map_err(|e| e.to_string())
            }
            "list_dir" => {
                let limit = args["limit"].as_u64().and_then(|v| u32::try_from(v).ok());
                let listed = ops
                    .list_dir(
                        actor,
                        ws,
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
                    .read_file(
                        actor,
                        ws,
                        node_id,
                        args["root"].as_str(),
                        path,
                        offset,
                        limit,
                    )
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
        Capacity, FEATURE_EXEC_READONLY_SANDBOX, Node, RootAccess, RootId, RootInfo,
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
                refs_json: None,
                reply_to_message_id: None,
                forced_kind: None,
                route_json: None,
                offer_json: None,
                prev_receipt_id: None,
                read_task_intent_key: None,
                turn_cause: "user_message".into(),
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
        fake.set_features(vec![FEATURE_EXEC_READONLY_SANDBOX.into()]);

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
        assert_eq!(
            owner_listed
                .iter()
                .filter(|t| is(t["name"].as_str().unwrap_or("")))
                .count(),
            4
        );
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

        // Owner calls read, exec (readonly), and maintenance log.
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

        // Single-user mode (`users.count() <= 1`) allows `user_id: None` fallback to the sole owner.
        let mut anon_single = owner_run.clone();
        anon_single.user_id = None;
        assert_eq!(
            node_ops_actor(&store, &anon_single).unwrap().as_deref(),
            Some(owner_id.as_str())
        );

        // `chan:*` DM marked `owner_only: true` MUST STILL be refused for direct node ops (P0-1).
        let owner_dm_msg = store
            .messages()
            .add(
                steve_store::WS,
                "me",
                "run command from dm",
                None,
                &json!({"chan": {"owner_only": true, "connection": "conn_1"}}),
                "chan:owner_dm",
            )
            .unwrap();
        let owner_dm_run = thread_task("task_dm", "chan:owner_dm", owner_dm_msg, &owner_id);
        assert!(
            !super::super::research_mcp::listed(&extra, &owner_dm_run)
                .await
                .iter()
                .any(|t| is(t["name"].as_str().unwrap_or("")))
        );
        assert_eq!(
            super::super::research_mcp::call(
                &extra,
                &owner_dm_run,
                NODE_READ,
                &json!({"action": "list_roots", "node": "local"}),
                &owner_id,
            )
            .await
            .unwrap_err(),
            super::super::research_mcp::REFUSED
        );

        // Add a non-owner member -> workspace is now shared & multi-user.
        let member_id = store
            .users()
            .create("member", "Member", None, "member")
            .unwrap();

        // Multi-user mode refuses `user_id: None` fallback.
        assert_eq!(node_ops_actor(&store, &anon_single).unwrap(), None);

        // Shared workspace non-owner member in MAIN must neither see nor invoke `steve_node_*`,
        // even when `owner` parameter carries the workspace owner ID (no owner impersonation).
        let member_msg = store
            .messages()
            .add(
                steve_store::WS,
                "me",
                "member tries node exec",
                None,
                &json!({}),
                steve_core::thread::MAIN,
            )
            .unwrap();
        let member_run = thread_task(
            "task_member",
            steve_core::thread::MAIN,
            member_msg,
            &member_id,
        );
        assert!(
            !super::super::research_mcp::listed(&extra, &member_run)
                .await
                .iter()
                .any(|t| is(t["name"].as_str().unwrap_or("")))
        );
        assert!(
            !super::super::research_mcp::catalog(&extra, &member_run)
                .await
                .iter()
                .any(|d| is(&d.name))
        );
        assert_eq!(
            super::super::research_mcp::call(
                &extra,
                &member_run,
                NODE_READ,
                &json!({"action": "list_roots", "node": "local"}),
                &owner_id,
            )
            .await
            .unwrap_err(),
            super::super::research_mcp::REFUSED
        );

        // Owner in a shared workspace cannot access a private remote Node via MCP (H1 isolation).
        store
            .write::<_, steve_store::StoreError>(|tx| {
                steve_store::nodes::create_pairing_as(
                    tx,
                    "code_mcp_h1",
                    &owner_id,
                    1,
                    9_999_999,
                    true,
                )?;
                steve_store::nodes::claim_pairing(
                    tx,
                    "code_mcp_h1",
                    &steve_store::nodes::NewNode {
                        node_id: "n_mcp_priv",
                        name: "priv-remote",
                        pubkey: &[9u8; 32],
                        fingerprint: "fp_mcp_h1",
                    },
                    2,
                )?;
                Ok(())
            })
            .unwrap();
        let h1_err = super::super::research_mcp::call(
            &extra,
            &owner_run,
            NODE_READ,
            &json!({"action": "list_roots", "node": "n_mcp_priv"}),
            &owner_id,
        )
        .await
        .unwrap_err();
        assert!(
            h1_err.contains("shared workspace"),
            "expected shared-workspace H1 refusal, got: {h1_err}"
        );

        // Origin message from another workspace is refused.
        let other_ws = store
            .workspaces()
            .create(
                &steve_store::NewWorkspace {
                    name: "Other".into(),
                    description: None,
                    item_prefix: Some("OT".into()),
                },
                &owner_id,
            )
            .unwrap()
            .id;
        let other_msg = store
            .messages()
            .add(
                &other_ws,
                "me",
                "other ws message",
                None,
                &json!({}),
                steve_core::thread::MAIN,
            )
            .unwrap();
        let cross_ws_run = thread_task("task_xws", steve_core::thread::MAIN, other_msg, &owner_id);
        assert_eq!(node_ops_actor(&store, &cross_ws_run).unwrap(), None);

        worker_task.stop();
        wired.domain.shutdown().await;
    }
}
