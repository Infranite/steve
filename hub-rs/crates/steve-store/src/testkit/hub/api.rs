//! Database setup and fault injection for Hub HTTP tests.

use std::path::Path;

use crate::Result;

pub(super) fn writable(path: &Path) -> Result<rusqlite::Connection> {
    let c = rusqlite::Connection::open(path)?;
    c.busy_timeout(std::time::Duration::from_secs(5))?;
    Ok(c)
}

pub fn fail_client_mint(path: &Path) -> Result<()> {
    writable(path)?.execute_batch(
        "CREATE TRIGGER test_fail_client_mint
             BEFORE INSERT ON clients
             BEGIN
                 SELECT RAISE(ABORT, 'simulated mint failure');
             END;",
    )?;
    Ok(())
}

pub fn allow_client_mint(path: &Path) -> Result<()> {
    writable(path)?.execute_batch("DROP TRIGGER test_fail_client_mint;")?;
    Ok(())
}

pub fn demote_users(path: &Path) -> Result<()> {
    writable(path)?.execute_batch("UPDATE users SET role = 'member'")?;
    Ok(())
}

pub fn seed_thread_history(path: &Path, ws: &str) -> Result<()> {
    let c = writable(path)?;
    for i in 0..260i64 {
        let (text, item, meta) = match i {
            5 => ("讨论对话页的历史定位", None, None),
            6 => (
                "这条被收进事项卡片了",
                None,
                Some(serde_json::json!({ "hidden": true }).to_string()),
            ),
            7 => ("交给 ST-9 去做", Some("ST-9"), None),
            8 => ("百分号 100% 完成", None, None),
            _ => ("普通消息", None, None),
        };
        c.execute(
                "INSERT INTO messages (id, workspace_id, space, author, text, item_id, meta, created) VALUES (?, ?, 'steve', ?, ?, ?, ?, ?)",
                rusqlite::params![format!("m{i:03}"), ws, if i % 2 == 0 { "me" } else { "steve" }, text, item, meta, 1_000 + i],
            )
            ?;
    }
    Ok(())
}

pub fn seed_midturn_approval(path: &Path, session: &str) -> Result<()> {
    writable(path)?.execute("INSERT INTO decisions (id, workspace_id, kind, subject_type, subject_id, item_id, session_id, question, status, requested_by, created)
             SELECT 'dec_midturn', workspace_id, 'approve', 'action', item_id, item_id, id, '可以推送吗？', 'open', 'steve', 1 FROM sessions WHERE id = ?1", [session])?;
    Ok(())
}

pub fn seed_annotations(path: &Path, item: &str) -> Result<()> {
    let c = writable(path)?;
    c.execute("INSERT INTO artifacts (id, item_id, kind, title, location, created) VALUES
               ('art_a', ?1, 'file', '截图', '/tmp/shots', 1), ('art_b', ?1, 'file', '截图', '/tmp/shots', 2)", [item])?;
    c.execute(
        "             INSERT INTO artifact_roles (artifact_id, role) VALUES ('art_a', 'record')",
        [],
    )?;
    Ok(())
}

/// Holds the writer lock while an HTTP request reads the old committed owner.
pub struct PendingOwnerRevocation(rusqlite::Connection);

impl PendingOwnerRevocation {
    pub fn begin(path: &Path, owner: &str) -> Result<Self> {
        let c = writable(path)?;
        c.execute_batch("BEGIN IMMEDIATE")?;
        c.execute("UPDATE users SET role='member' WHERE id=?", [owner])?;
        Ok(Self(c))
    }

    pub fn commit(self) -> Result<()> {
        self.0.execute_batch("COMMIT")?;
        Ok(())
    }
}

pub fn restore_owner(path: &Path, owner: &str) -> Result<()> {
    writable(path)?.execute("UPDATE users SET role='owner' WHERE id=?", [owner])?;
    Ok(())
}

pub fn seed_output_item(path: &Path, project: &str) -> Result<()> {
    writable(path)?.execute(
        "INSERT INTO items(id, workspace_id, no, title, phase, branch, project_id, created, updated) VALUES ('i1','default',1,'x','active','steve/st-1',?,1,1)",
        [project],
    )?;
    Ok(())
}

pub fn seed_output_artifact(
    path: &Path,
    id: &str,
    kind: &str,
    title: &str,
    location: &str,
) -> Result<()> {
    writable(path)?.execute("INSERT INTO artifacts(id,item_id,kind,title,location,created) VALUES(?,?,?,?,NULLIF(?,''),1)", [id, "i1", kind, title, location])?;
    Ok(())
}

pub fn seed_durable_report(path: &Path, report: &str) -> Result<()> {
    let c = writable(path)?;
    c.execute(
        "INSERT INTO items(id, workspace_id, no, title, phase, created, updated, outcome) VALUES ('i1','default',1,'报告','closed',1,1, 'completed')",
        [],
    )?;
    c.execute(
        "INSERT INTO artifacts(id,item_id,kind,title,location,created)
        VALUES('report','i1','report','交付正文',?,1)",
        [report],
    )?;
    Ok(())
}

pub fn put_project_on_offline_node(path: &Path) -> Result<()> {
    writable(path)?.execute_batch(
        "UPDATE projects SET device_id='n_gone', path='work/repo';
         DELETE FROM project_node_bindings;
         INSERT INTO project_node_bindings(project_id,workspace_id,node_id,status,mode,path,access_status,created,updated)
           SELECT id,workspace_id,'n_gone','active','directory','work/repo','unknown',created,updated FROM projects;",
    )?;
    Ok(())
}

pub fn seed_attribute_decision(path: &Path) -> Result<()> {
    writable(path)?.execute_batch("INSERT INTO attr_defs (id, workspace_id, applies, key, label, type, options, default_level, source, status, created)
           VALUES ('ad_undo', 'default', 'contact', 'x_undo', '撤销测试', 'text', '[]', 'fact', 'agent', 'proposed', 1);
         INSERT INTO decisions (id, workspace_id, kind, subject_type, subject_id, question, options, status, requested_by, created)
           VALUES ('dec_undo', 'default', 'confirm', 'attr_def', 'ad_undo', '加这个属性吗？', '[\"yes\",\"no\"]', 'open', 'steve', 1);")?;
    Ok(())
}

pub fn fixture_attribute_status(path: &Path) -> Result<String> {
    Ok(super::inspect_database(path)?.query_row(
        "SELECT status FROM attr_defs WHERE id = 'ad_undo'",
        [],
        |r| r.get(0),
    )?)
}

pub fn seed_mcp_fixture_session(path: &Path, item: &str, hash: &str) -> Result<()> {
    writable(path)?.execute(
        "INSERT INTO sessions(id,workspace_id,item_id,bot_id,harness,cwd,status,token_hash,created,updated)
         VALUES ('s_tools','default',?1,'steve','claude-code','','idle',?2,1,1)",
        [item, hash],
    )?;
    Ok(())
}

pub fn seed_conversation_preferences(path: &Path) -> Result<()> {
    writable(path)?.execute_batch("INSERT INTO spaces (id, workspace_id, system_id, kind, external_id, name, created, updated) VALUES ('spc_pref', 'default', 'feishu', 'group', 'pref', 'Conversation preference test', 1, 1);
        INSERT INTO messages (id, workspace_id, space, author, text, created) VALUES ('msg_pref', 'default', 'chan:spc_pref', 'me', 'keep this history', 1);")?;
    Ok(())
}

pub fn extension_systems(
    store: &crate::Store,
    id: &str,
) -> Result<Vec<(String, String, String, String)>> {
    store.sqlite_read(|db| {
        let mut s =
            db.prepare("SELECT workspace_id, name, family, plugin FROM systems WHERE id = ?")?;
        Ok(
            s.query_map([id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
                .collect::<rusqlite::Result<_>>()?,
        )
    })
}

pub fn seed_attention_reply(
    store: &crate::Store,
    ws: &str,
    user: &str,
    suffix: &str,
    status: &str,
    space: &str,
) -> Result<String> {
    let msg = format!("question_{suffix}");
    let reply = format!("reply_{suffix}");
    let run = format!("run_{suffix}");
    let terminal_outcome = match status {
        "done" | "answered" => Some("answered"),
        "handed_off" => Some("handed_off"),
        "stopped" => Some("stopped"),
        "budget" | "violated" | "failed" => Some("failed"),
        "unknown" => Some("unknown"),
        _ => None,
    };
    let task_status = if terminal_outcome.is_some() {
        "settled"
    } else {
        "queued"
    };
    store.write(|tx| -> Result<()> {
        tx.conn.execute(
            "INSERT INTO messages(id,workspace_id,space,author,text,created) VALUES(?,?,?,'me','question',10)",
            rusqlite::params![msg, ws, space],
        )?;
        tx.conn.execute(
            "INSERT INTO thread_reply_tasks(id,workspace_id,space,origin_message_id,reply_revision,origin_version,input_seq,status,generation,user_id,created,updated) VALUES(?,?,?,?,0,1,0,?,1,?,10,20)",
            rusqlite::params![run, ws, space, msg, task_status, user],
        )?;
        tx.conn.execute(
            "INSERT INTO messages(id,workspace_id,space,author,text,meta,created) VALUES(?,?,?,'steve','final',?,20)",
            rusqlite::params![
                reply,
                ws,
                space,
                serde_json::json!({"run": run, "origin": msg, "run_receipt": true}).to_string()
            ],
        )?;
        if let Some(outcome) = terminal_outcome {
            tx.conn.execute(
                "INSERT INTO thread_reply_receipts(id,task_id,workspace_id,space,origin_message_id,reply_revision,outcome,reply_message_id,route_kind,model_kind,route_ms,user_id,committed_at) VALUES(?,?,?,?,?,0,?,?,'research','research',0,?,20)",
                rusqlite::params![run, run, ws, space, msg, outcome, reply, user],
            )?;
            tx.conn.execute(
                "UPDATE thread_reply_tasks SET receipt_id=? WHERE id=?",
                rusqlite::params![run, run],
            )?;
            if space == "steve" {
                tx.conn.execute(
                    "INSERT OR IGNORE INTO thread_reply_commits(message_id,receipt_id,workspace_id,user_id) VALUES(?,?,?,?)",
                    rusqlite::params![reply, run, ws, user],
                )?;
            }
        }
        Ok(())
    })?;
    Ok(reply)
}

pub fn seed_feed_report(store: &crate::Store, ws: &str, user: &str) -> Result<()> {
    store.write(|tx|->Result<()> {
            tx.scope(|w| w.publish_report(&crate::feed::RunReport { ws: ws, flow: "flow", run: "run", node: "n", content: &crate::feed::Content{title:"Report".into(),markdown:"Markdown".into(),..Default::default()}, result: &serde_json::json!({"text":"Markdown","digest":0}), now: 10 }))?;
            tx.conn.execute("INSERT INTO personal_notifications(id,workspace_id,user_id,event_id,delivery_key,mode,body,state,created) VALUES('private',?1,?2,'event','key','log','Private title\nPrivate body','held',10)",rusqlite::params![ws, user])?;
            Ok(())
        })
}

pub fn seed_channel_record(path: &Path, at: i64) -> Result<()> {
    writable(path)?.execute(
        "INSERT INTO chan_messages (id, workspace_id, space_id, direction, text, status, created)
         VALUES ('cm_pref', 'default', 'spc_pref', 'in', 'hello from the chat', 'received', ?)",
        [at],
    )?;
    Ok(())
}

/// Seeds a non-owner member user belonging to exactly `workspaces` with an active browser session.
pub fn seed_member_session(
    store: &crate::Store,
    sub: &str,
    name: &str,
    workspaces: &[&str],
    token: &str,
) -> Result<String> {
    let user_id = store.users().create(sub, name, None, "member")?;
    store.auth_sessions().create(&user_id, token, 3_600_000)?;
    store.write(|tx| -> Result<()> {
        tx.conn.execute(
            "DELETE FROM workspace_members WHERE user_id = ?1",
            [&user_id],
        )?;
        for ws in workspaces {
            tx.conn.execute(
                "INSERT INTO workspace_members (workspace_id, user_id, role, created) VALUES (?1, ?2, 'member', 1)",
                rusqlite::params![ws, &user_id],
            )?;
        }
        Ok(())
    })?;
    Ok(user_id)
}

/// Seeds a user row with an explicit `id`, `users.role`, `workspace_members.role`, and session
/// cookie token (used to test service principals `svc:*` and workspace-only owners).
#[allow(clippy::too_many_arguments)]
pub fn seed_principal_session(
    store: &crate::Store,
    user_id: &str,
    sub: &str,
    name: &str,
    user_role: &str,
    ws: &str,
    ws_role: &str,
    token: &str,
) -> Result<()> {
    store.write(|tx| -> Result<()> {
        tx.conn.execute(
            "INSERT INTO users (id, workspace_id, subject, name, role, created) VALUES (?1, ?2, ?3, ?4, ?5, 1)",
            rusqlite::params![user_id, ws, sub, name, user_role],
        )?;
        tx.conn.execute(
            "INSERT INTO workspace_members (workspace_id, user_id, role, created) VALUES (?1, ?2, ?3, 1)",
            rusqlite::params![ws, user_id, ws_role],
        )?;
        Ok(())
    })?;
    store.auth_sessions().create(user_id, token, 3_600_000)?;
    Ok(())
}

/// Seeds a paused (non-closed) item assigned to `bot_id` in `ws` for bot-deletion boundary tests.
pub fn seed_bot_item(store: &crate::Store, ws: &str, id: &str, bot_id: &str) -> Result<()> {
    store.write(|tx| -> Result<()> {
        tx.conn.execute(
            "INSERT INTO items (id, workspace_id, no, title, phase, bot_id, created, updated) VALUES (?1, ?2, 99, 'secret work', 'paused', ?3, 1, 1)",
            rusqlite::params![id, ws, bot_id],
        )?;
        Ok(())
    })
}

pub fn has_adapter_exited_diagnostic(path: &Path, session: &str) -> Result<bool> {
    Ok(writable(path)?.query_row(
        "SELECT EXISTS(SELECT 1 FROM diagnostic_events WHERE session_id=?1 AND kind='adapter.exited')",
        [session],
        |r| r.get(0),
    )?)
}

pub fn has_finished_cancel_command(path: &Path, session: &str) -> Result<bool> {
    Ok(writable(path)?.query_row(
        "SELECT EXISTS(
            SELECT 1 FROM node_commands c
            JOIN runtime_attempts a ON a.attempt_id=c.target_attempt
            JOIN runtime_turns t ON t.turn_id=a.turn_id
            WHERE t.session_id=?1 AND c.method='cancel' AND c.state='finished'
        )",
        [session],
        |r| r.get(0),
    )?)
}
