//! Large-scale persona/account/space seed helpers for performance contract tests.
use std::fmt::Write;

use super::people::{Bot, OPS, bots};
use super::{Result, Store, fixture_write};

const NOW: i64 = 1_765_000_000_000;

#[derive(Debug, Clone, Copy)]
pub struct ScaledWorkspaceOpts {
    pub account_count: usize,
    pub active_spaces: usize,
    pub inactive_spaces: usize,
    pub extra_personas: usize,
    pub with_bots: bool,
}

pub fn seed_scaled_workspace(store: &Store, opts: ScaledWorkspaceOpts) -> Result<()> {
    fixture_write(store, |c| {
        c.execute_batch(
            "INSERT OR IGNORE INTO workspaces (id, name, created) VALUES ('default', 'Default', 1);
             INSERT OR IGNORE INTO users (id, workspace_id, subject, name, role, created, timezone)
             VALUES ('usr_owner_default', 'default', 'sub_owner_default', 'Owner', 'owner', 1, 'Asia/Shanghai');
             INSERT OR IGNORE INTO workspace_members (workspace_id, user_id, role, created)
             VALUES ('default', 'usr_owner_default', 'owner', 1);",
        )?;
        Ok(())
    })?;
    if opts.with_bots {
        bots(store, &[Bot::default(), OPS])?;
    } else {
        bots(store, &[Bot::default()])?;
    }

    fixture_write(store, |c| {
        c.execute_batch(
            "INSERT OR IGNORE INTO personas (id, workspace_id, name, avatar, bot_id, intro, soul, reveal, signature, is_default, deleted, revision, created, updated) VALUES
               ('per_default', 'default', 'Steve', '{\"seed\":\"Steve\"}', 'steve', '我是 Steve，负责接收和分派事情。', '沉稳简洁', '{\"name\":true,\"role\":true,\"ai\":true,\"steve\":true,\"owner\":true}', '', 1, 0, 1, 1, 1);",
        )?;
        if opts.with_bots {
            c.execute_batch(
                "INSERT OR IGNORE INTO personas (id, workspace_id, name, avatar, bot_id, intro, soul, reveal, signature, is_default, deleted, revision, created, updated) VALUES
                   ('per_oncall', 'default', '值班小运', '{\"seed\":\"值班小运\"}', 'ops', '我是值班小运，负责运维群的告警排查。', '', '{\"name\":true,\"role\":true,\"ai\":true,\"steve\":false,\"owner\":true}', '', 0, 0, 1, 2, 2),
                   ('per_pm', 'default', '需求官', '{\"seed\":\"需求官\"}', 'steve', '我是需求官，负责整理需求。', '', '{\"name\":true,\"role\":true,\"ai\":true,\"steve\":true,\"owner\":true}', '', 0, 0, 1, 3, 3);",
            )?;
        }
        for p_idx in 0..opts.extra_personas {
            let mut sql = String::new();
            let bot = if opts.with_bots { "ops" } else { "steve" };
            let _ = write!(
                sql,
                "INSERT INTO personas (id, workspace_id, name, avatar, bot_id, intro, soul, reveal, signature, is_default, deleted, revision, created, updated)
                 VALUES ('per_extra_{p_idx}', 'default', 'Extra {p_idx}', '{{}}', '{bot}', '我是 Extra {p_idx}，负责专项。', '', '{{\"name\":true,\"role\":true,\"ai\":true,\"steve\":false,\"owner\":true}}', '', 0, 0, 1, {}, {});",
                10 + p_idx as i64,
                10 + p_idx as i64
            );
            c.execute_batch(&sql)?;
        }

        let chunk = 500;
        let mut start = 0;
        let min_accounts = opts.account_count.max(4);
        while start < min_accounts {
            let end = (start + chunk).min(min_accounts);
            let mut sql = String::with_capacity(48 * 1024);
            sql.push_str("INSERT INTO parties (id, workspace_id, type, name, aliases, avatar, rels, important, note, user_id, visibility, status, source, revision, created_by, created, updated) VALUES ");
            for i in start..end {
                if i > start {
                    sql.push(',');
                }
                let (ptype, uid) = if opts.with_bots && i < 2 {
                    ("bot", "NULL".to_string())
                } else if i == 2 {
                    ("contact", "'usr_owner_default'".to_string())
                } else {
                    ("contact", "NULL".to_string())
                };
                let _ = write!(
                    sql,
                    "('pty_{i}','default','{ptype}','Member {i}','[]','{{}}','[]',0,'',{uid},'workspace','active','sync',1,'usr_owner_default',{},{})",
                    NOW - (min_accounts - i) as i64 * 1000,
                    NOW
                );
            }
            sql.push(';');
            sql.push_str("INSERT INTO accounts (id, workspace_id, system_id, family, party_id, kind, handle, handle_display, display_name, verified, confidence, source, source_label, status, revision, created, updated) VALUES ");
            for i in start..end {
                if i > start {
                    sql.push(',');
                }
                let kind = if opts.with_bots && i < 2 {
                    "app_bot"
                } else {
                    "personal"
                };
                let name = match (opts.with_bots, i) {
                    (true, 0) => "Alpha Bot".to_string(),
                    (true, 1) => "Beta Bot".to_string(),
                    _ => format!("Member {i}"),
                };
                let _ = write!(
                    sql,
                    "('acc_{i}','default','feishu','feishu','pty_{i}','{kind}','h_{i}','h_{i}','{name}',1,1.0,'sync','feishu','active',1,{},{})",
                    NOW - (min_accounts - i) as i64 * 1000,
                    NOW
                );
            }
            sql.push(';');
            c.execute_batch(&sql)?;
            start = end;
        }

        if opts.with_bots {
            c.execute_batch(
                "INSERT INTO connections (id, workspace_id, account_id, adapter, auth, status, health, created_by, created, updated) VALUES
                  ('conn_bot_0', 'default', 'acc_0', 'feishu_app', 'credential', 'ok', '{}', 'usr_owner_default', 1, 1),
                  ('conn_bot_1', 'default', 'acc_1', 'feishu_app', 'credential', 'ok', '{}', 'usr_owner_default', 2, 2),
                  ('conn_self_0', 'default', 'acc_2', 'feishu_user', 'oauth', 'ok', '{}', 'usr_owner_default', 3, 3),
                  ('conn_rev_0', 'default', 'acc_3', 'feishu_app', 'credential', 'revoked', '{}', 'usr_owner_default', 4, 4);
                 INSERT INTO channel_settings (connection_id, workspace_id, mode, duty, rules, updated) VALUES
                  ('conn_bot_0', 'default', 'bot', '', '[]', 1),
                  ('conn_bot_1', 'default', 'bot', '', '[]', 2),
                  ('conn_self_0', 'default', 'self', '', '[]', 3),
                  ('conn_rev_0', 'default', 'bot', '', '[]', 4);
                 INSERT INTO persona_bindings (workspace_id, account_id, space_id, persona_id, created) VALUES
                  ('default', 'acc_1', '', 'per_oncall', 1);",
            )?;
        } else {
            c.execute_batch(
                "INSERT INTO connections (id, workspace_id, account_id, adapter, auth, status, health, created_by, created, updated) VALUES
                  ('conn_self_0', 'default', 'acc_2', 'ext_ws', 'credential', 'ok', '{}', 'usr_owner_default', 3, 3),
                  ('conn_rev_0', 'default', 'acc_3', 'feishu_app', 'credential', 'revoked', '{}', 'usr_owner_default', 4, 4);
                 INSERT INTO channel_settings (connection_id, workspace_id, mode, duty, rules, updated) VALUES
                  ('conn_self_0', 'default', 'self', '', '[]', 3),
                  ('conn_rev_0', 'default', 'bot', '', '[]', 4);",
            )?;
        }

        let total_spaces = opts.active_spaces + opts.inactive_spaces;
        let mut s_start = 0;
        while s_start < total_spaces {
            let s_end = (s_start + chunk).min(total_spaces);
            let mut sql = String::with_capacity(48 * 1024);
            sql.push_str("INSERT INTO spaces (id, workspace_id, system_id, connection_id, kind, external_id, name, member_count, has_external, status, last_message, created, updated) VALUES ");
            for i in s_start..s_end {
                if i > s_start {
                    sql.push(',');
                }
                let conn = if !opts.with_bots {
                    "conn_self_0"
                } else if i % 2 == 0 {
                    "conn_bot_0"
                } else {
                    "conn_bot_1"
                };
                let status = if i < opts.active_spaces {
                    "active"
                } else if i % 2 == 0 {
                    "left"
                } else {
                    "archived"
                };
                let _ = write!(
                    sql,
                    "('sp_{i}','default','feishu','{conn}','group','oc_{i}','Group {i}',25,0,'{status}',{},{},{})",
                    NOW - i as i64 * 100,
                    NOW - i as i64 * 200,
                    NOW
                );
            }
            sql.push(';');
            sql.push_str("INSERT INTO space_identities (space_id, connection_id, workspace_id, joined, left_at) VALUES ");
            let mut first = true;
            for i in s_start..s_end {
                let conn = if !opts.with_bots {
                    "conn_self_0"
                } else if i % 2 == 0 {
                    "conn_bot_0"
                } else {
                    "conn_bot_1"
                };
                let left_at = if i < opts.active_spaces {
                    "NULL"
                } else {
                    "100"
                };
                if !first {
                    sql.push(',');
                }
                first = false;
                let _ = write!(sql, "('sp_{i}','{conn}','default',1,{left_at})");
            }
            sql.push(';');
            sql.push_str("INSERT INTO space_prefs (space_id, workspace_id, attention, voice, updated) VALUES ");
            for i in s_start..s_end {
                if i > s_start {
                    sql.push(',');
                }
                let voice = if opts.with_bots && i % 4 == 0 {
                    if i % 2 == 0 {
                        "'conn_bot_0'"
                    } else {
                        "'conn_bot_1'"
                    }
                } else {
                    "NULL"
                };
                let _ = write!(sql, "('sp_{i}','default','realtime',{voice},{NOW})");
            }
            sql.push(';');
            c.execute_batch(&sql)?;
            s_start = s_end;
        }
        Ok(())
    })
}

pub fn seed_parity_workspace(store: &Store) -> Result<()> {
    fixture_write(store, |c| {
        c.execute_batch(
            "INSERT OR IGNORE INTO workspaces (id, name, created) VALUES ('default', 'Default', 1);
             INSERT OR IGNORE INTO users (id, workspace_id, subject, name, role, created, timezone)
             VALUES ('usr_owner_default', 'default', 'sub_owner_default', 'Owner', 'owner', 1, 'Asia/Shanghai');
             INSERT OR IGNORE INTO workspace_members (workspace_id, user_id, role, created)
             VALUES ('default', 'usr_owner_default', 'owner', 1);",
        )?;
        Ok(())
    })?;
    bots(store, &[Bot::default(), OPS])?;
    fixture_write(store, |c| {
        c.execute_batch(
            "INSERT INTO personas (id, workspace_id, name, avatar, bot_id, intro, soul, reveal, signature, is_default, deleted, revision, created, updated) VALUES
               ('p_def', 'default', 'Steve', '{}', 'steve', '我是 Steve。', '', '{}', '', 1, 0, 1, 1, 1),
               ('p_ops', 'default', 'Ops', '{}', 'ops', '我是 Ops。', '', '{}', '', 0, 0, 1, 2, 2),
               ('p_del', 'default', 'Deleted', '{}', 'ops', '', '', '{}', '', 0, 1, 1, 3, 3);
             INSERT INTO parties (id, workspace_id, type, name, user_id, visibility, status, created_by, created, updated) VALUES
               ('pty_b1', 'default', 'bot', 'Bot 1', NULL, 'workspace', 'active', 'usr_owner_default', 1, 1),
               ('pty_b2', 'default', 'bot', 'Bot 2', NULL, 'private', 'active', 'usr_owner_default', 2, 2),
               ('pty_rev', 'default', 'bot', 'Revoked Bot', NULL, 'workspace', 'active', 'usr_owner_default', 3, 3),
               ('pty_del', 'default', 'bot', 'Deleted Party', NULL, 'workspace', 'deleted', 'usr_owner_default', 4, 4),
               ('pty_me', 'default', 'contact', 'Owner', 'usr_owner_default', 'workspace', 'active', 'usr_owner_default', 5, 5);
             INSERT INTO accounts (id, workspace_id, system_id, family, party_id, kind, handle, handle_display, display_name, source, created, updated) VALUES
               ('acc_shared', 'default', 'feishu', 'feishu', 'pty_b1', 'app_bot', 'b1', 'b1', 'Shared Bot', 'connect', 1, 1),
               ('acc_shared_2', 'default', 'feishu', 'feishu', 'pty_b1', 'app_bot', 'b1_2', 'b1_2', 'Shared Bot 2', 'connect', 1, 1),
               ('acc_b2', 'default', 'feishu', 'feishu', 'pty_b2', 'app_bot', 'b2', 'b2', '', 'connect', 2, 2),
               ('acc_rev', 'default', 'feishu', 'feishu', 'pty_rev', 'app_bot', 'rev', 'rev', 'Revoked', 'connect', 3, 3),
               ('acc_pdel', 'default', 'feishu', 'feishu', 'pty_del', 'app_bot', 'pdel', 'pdel', 'Gone Party', 'connect', 4, 4),
               ('acc_me', 'default', 'feishu', 'feishu', 'pty_me', 'personal', 'me', 'me', 'Me', 'connect', 5, 5);
             INSERT INTO connections (id, workspace_id, account_id, adapter, auth, status, created_by, created, updated) VALUES
               ('c_shared_1', 'default', 'acc_shared', 'feishu_app', 'credential', 'ok', 'usr_owner_default', 1, 1),
               ('c_shared_2', 'default', 'acc_shared_2', 'feishu_app', 'credential', 'error', 'usr_owner_default', 2, 2),
               ('c_b2', 'default', 'acc_b2', 'feishu_app', 'credential', 'ok', 'usr_owner_default', 3, 3),
               ('c_rev', 'default', 'acc_rev', 'feishu_app', 'credential', 'revoked', 'usr_owner_default', 4, 4),
               ('c_pdel', 'default', 'acc_pdel', 'feishu_app', 'credential', 'ok', 'usr_owner_default', 5, 5),
               ('c_me', 'default', 'acc_me', 'feishu_user', 'oauth', 'ok', 'usr_owner_default', 6, 6);
             INSERT INTO channel_settings (connection_id, workspace_id, mode, duty, rules, updated) VALUES
               ('c_shared_1', 'default', 'bot', '', '[]', 1),
               ('c_shared_2', 'default', 'bot', '', '[]', 2),
               ('c_b2', 'default', 'bot', '', '[]', 3),
               ('c_rev', 'default', 'bot', '', '[]', 4),
               ('c_pdel', 'default', 'bot', '', '[]', 5),
               ('c_me', 'default', 'self', '', '[]', 6);
             INSERT INTO persona_bindings (workspace_id, account_id, space_id, persona_id, created) VALUES
               ('default', 'acc_b2', '', 'p_ops', 1),
               ('default', 'acc_shared', 'sp_stale_del', 'p_del', 1),
               ('default', 'acc_shared', 'sp_override', 'p_ops', 1);
             INSERT INTO spaces (id, workspace_id, system_id, connection_id, kind, external_id, name, status, last_message, created, updated) VALUES
               ('sp_manual', 'default', 'feishu', 'c_shared_1', 'group', 'oc_1', 'Manual Voice', 'active', 300, 10, 10),
               ('sp_auto_bot', 'default', 'feishu', 'c_me', 'group', 'oc_2', 'Auto Bot Wins', 'active', NULL, 250, 10),
               ('sp_stale_del', 'default', 'feishu', 'c_shared_1', 'group', 'oc_3', 'Fallback To Def', 'active', 200, 10, 10),
               ('sp_override', 'default', 'feishu', 'c_shared_1', 'group', 'oc_4', 'Own Override', 'active', 100, 10, 10),
               ('sp_self_only', 'default', 'feishu', 'c_me', 'group', 'oc_5', 'Self Only', 'active', 400, 10, 10),
               ('sp_left', 'default', 'feishu', 'c_shared_1', 'group', 'oc_6', 'Left Space', 'left', 500, 10, 10);
             INSERT INTO space_identities (space_id, connection_id, workspace_id, joined, left_at) VALUES
               ('sp_manual', 'c_shared_1', 'default', 1, NULL),
               ('sp_manual', 'c_b2', 'default', 2, NULL),
               ('sp_auto_bot', 'c_me', 'default', 1, NULL),
               ('sp_auto_bot', 'c_b2', 'default', 5, NULL),
               ('sp_stale_del', 'c_shared_1', 'default', 1, NULL),
               ('sp_override', 'c_shared_1', 'default', 1, NULL),
               ('sp_self_only', 'c_me', 'default', 1, NULL),
               ('sp_left', 'c_shared_1', 'default', 1, NULL);
             INSERT INTO space_prefs (space_id, workspace_id, attention, voice, updated) VALUES
               ('sp_manual', 'default', 'realtime', 'c_b2', 1),
               ('sp_stale_del', 'default', 'realtime', 'c_rev', 1);",
        )?;
        Ok(())
    })
}

pub fn checkpoint_wal(store: &Store) -> Result<()> {
    store.sqlite_read(|c| {
        c.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")?;
        Ok(())
    })
}

#[derive(Debug, Clone, Copy)]
pub enum BotEdgeCase {
    RevokedBotWithActiveSpace,
    UnsetNonPersonalBotWithActiveSpace,
    PersonalOnlyWithUnrelatedNonChannelApp { active_spaces: usize },
}

pub fn seed_bot_edge_workspace(store: &Store, case: BotEdgeCase) -> Result<()> {
    fixture_write(store, |c| {
        c.execute_batch(
            "INSERT OR IGNORE INTO workspaces (id, name, created) VALUES ('default', 'Default', 1);
             INSERT OR IGNORE INTO users (id, workspace_id, subject, name, role, created, timezone)
             VALUES ('usr_owner_default', 'default', 'sub_owner_default', 'Owner', 'owner', 1, 'Asia/Shanghai');
             INSERT OR IGNORE INTO workspace_members (workspace_id, user_id, role, created)
             VALUES ('default', 'usr_owner_default', 'owner', 1);",
        )?;
        Ok(())
    })?;
    bots(store, &[Bot::default()])?;
    fixture_write(store, |c| {
        c.execute_batch(
            "INSERT INTO personas (id, workspace_id, name, avatar, bot_id, intro, soul, reveal, signature, is_default, deleted, revision, created, updated) VALUES
               ('p_def', 'default', 'Steve', '{}', 'steve', '我是 Steve。', '', '{}', '', 1, 0, 1, 1, 1);
             INSERT INTO parties (id, workspace_id, type, name, user_id, visibility, status, created_by, created, updated) VALUES
               ('pty_bot', 'default', 'bot', 'Edge Bot', NULL, 'workspace', 'active', 'usr_owner_default', 1, 1),
               ('pty_me', 'default', 'contact', 'Owner', 'usr_owner_default', 'workspace', 'active', 'usr_owner_default', 2, 2);
             INSERT INTO accounts (id, workspace_id, system_id, family, party_id, kind, handle, handle_display, display_name, source, created, updated) VALUES
               ('acc_bot', 'default', 'feishu', 'feishu', 'pty_bot', 'app_bot', 'bot1', 'bot1', 'Edge Bot', 'connect', 1, 1),
               ('acc_me', 'default', 'feishu', 'feishu', 'pty_me', 'personal', 'me1', 'me1', 'Owner', 'connect', 2, 2);",
        )?;
        match case {
            BotEdgeCase::RevokedBotWithActiveSpace => {
                c.execute_batch(
                    "INSERT INTO connections (id, workspace_id, account_id, adapter, auth, status, created_by, created, updated) VALUES
                       ('conn_edge', 'default', 'acc_bot', 'feishu_app', 'credential', 'revoked', 'usr_owner_default', 1, 1);
                     INSERT INTO channel_settings (connection_id, workspace_id, mode, duty, rules, updated) VALUES
                       ('conn_edge', 'default', 'bot', '', '[]', 1);
                     INSERT INTO spaces (id, workspace_id, system_id, connection_id, kind, external_id, name, status, created, updated) VALUES
                       ('sp_edge', 'default', 'feishu', 'conn_edge', 'group', 'oc_edge', 'Edge Space', 'active', 10, 10);
                     INSERT INTO space_identities (space_id, connection_id, workspace_id, joined, left_at) VALUES
                       ('sp_edge', 'conn_edge', 'default', 1, NULL);",
                )?;
            }
            BotEdgeCase::UnsetNonPersonalBotWithActiveSpace => {
                c.execute_batch(
                    "INSERT INTO connections (id, workspace_id, account_id, adapter, auth, status, created_by, created, updated) VALUES
                       ('conn_edge', 'default', 'acc_bot', 'feishu_app', 'credential', 'ok', 'usr_owner_default', 1, 1);
                     INSERT INTO spaces (id, workspace_id, system_id, connection_id, kind, external_id, name, status, created, updated) VALUES
                       ('sp_edge', 'default', 'feishu', 'conn_edge', 'group', 'oc_edge', 'Edge Space', 'active', 10, 10);
                     INSERT INTO space_identities (space_id, connection_id, workspace_id, joined, left_at) VALUES
                       ('sp_edge', 'conn_edge', 'default', 1, NULL);",
                )?;
            }
            BotEdgeCase::PersonalOnlyWithUnrelatedNonChannelApp { active_spaces } => {
                c.execute_batch(
                    "INSERT INTO connections (id, workspace_id, account_id, adapter, auth, status, created_by, created, updated) VALUES
                       ('conn_me', 'default', 'acc_me', 'feishu_user', 'oauth', 'ok', 'usr_owner_default', 1, 1),
                       ('conn_gh', 'default', 'acc_bot', 'github_app', 'oauth', 'ok', 'usr_owner_default', 2, 2);
                     INSERT INTO channel_settings (connection_id, workspace_id, mode, duty, rules, updated) VALUES
                       ('conn_me', 'default', 'self', '', '[]', 1);",
                )?;
                if active_spaces > 0 {
                    let mut sql = String::with_capacity(16 * 1024);
                    sql.push_str("INSERT INTO spaces (id, workspace_id, system_id, connection_id, kind, external_id, name, status, created, updated) VALUES ");
                    for i in 0..active_spaces {
                        if i > 0 {
                            sql.push(',');
                        }
                        let _ = write!(
                            sql,
                            "('sp_{i}','default','feishu','conn_me','group','oc_{i}','Self {i}','active',{},{})",
                            10 + i as i64,
                            10 + i as i64
                        );
                    }
                    sql.push(';');
                    sql.push_str("INSERT INTO space_identities (space_id, connection_id, workspace_id, joined, left_at) VALUES ");
                    for i in 0..active_spaces {
                        if i > 0 {
                            sql.push(',');
                        }
                        let _ = write!(sql, "('sp_{i}','conn_me','default',1,NULL)");
                    }
                    sql.push(';');
                    c.execute_batch(&sql)?;
                }
            }
        }
        Ok(())
    })
}

/// Seeds `call_external` and per-persona `call_ext_scope` attributes on the owner's `me` party (`pty_2`).
pub fn seed_owner_call_attrs(store: &Store) -> Result<()> {
    fixture_write(store, |c| {
        c.execute_batch(
            "INSERT INTO attr_values (id, workspace_id, party_id, key, label, value, source, status, level, updated, created) VALUES
              ('av_ext', 'default', 'pty_2', 'call_external', '对外称呼', 'Base Owner', 'me', 'confirmed', 'public', 10, 10),
              ('av_scope', 'default', 'pty_2', 'call_ext_scope', '范围称呼', '{\"kind\":\"persona\",\"id\":\"per_oncall\",\"name\":\"Oncall Boss\"}', 'me', 'confirmed', 'public', 20, 20);",
        )?;
        Ok(())
    })
}

/// Bumps `parties.updated` on `rows` rows inside a single write tx so WAL frames hold hot pages
/// (caller can hold a concurrent `store.read` snapshot to keep WAL frames uncheckpointed).
pub fn dirty_parties_wal(store: &Store, rows: usize) -> Result<()> {
    fixture_write(store, |c| {
        c.execute(
            "UPDATE parties SET updated = updated + 1 WHERE workspace_id = 'default' AND id IN (SELECT id FROM parties WHERE workspace_id = 'default' LIMIT ?1)",
            [rows as i64],
        )?;
        Ok(())
    })
}

pub fn explain_personas_queries(store: &Store) -> Result<Vec<String>> {
    store.sqlite_read(|c| {
        let queries = [
            (
                "has_any_bot_connection",
                "SELECT c.id FROM channel_settings cs
                 INNER JOIN connections c ON c.id = cs.connection_id AND c.workspace_id = 'default' AND c.status <> 'revoked'
                 INNER JOIN accounts a ON a.id = c.account_id AND a.workspace_id = 'default'
                 WHERE cs.workspace_id = 'default' AND cs.mode = 'bot'
                 LIMIT 1",
            ),
            (
                "visible_bot_accounts",
                "SELECT cs.connection_id, a.id, a.display_name, a.handle_display
                 FROM channel_settings cs
                 INNER JOIN connections c ON c.id = cs.connection_id AND c.workspace_id = 'default' AND c.status <> 'revoked'
                 INNER JOIN accounts a ON a.id = c.account_id AND a.workspace_id = 'default'
                 INNER JOIN parties p ON p.id = a.party_id AND p.workspace_id = 'default' AND p.status <> 'deleted'
                 WHERE cs.workspace_id = 'default' AND cs.mode = 'bot'
                 ORDER BY a.display_name ASC, a.id ASC, cs.connection_id ASC",
            ),
        ];
        let mut out = Vec::new();
        for (name, sql) in queries {
            let mut stmt = c.prepare(&format!("EXPLAIN QUERY PLAN {sql}"))?;
            let rows = stmt.query_map([], |r| r.get::<_, String>(3))?;
            for detail in rows {
                out.push(format!("{name}: {}", detail?));
            }
        }
        Ok(out)
    })
}
