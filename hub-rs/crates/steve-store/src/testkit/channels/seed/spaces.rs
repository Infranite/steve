use super::*;

pub fn set_space_name(store: &Store, w_space_id: &str) -> Result<()> {
    project_write(store, |c| {
        c.execute(
            r#"UPDATE spaces SET name = '私聊' WHERE id = ?1"#,
            params![w_space_id],
        )?;
        Ok(())
    })
}

pub fn set_space_identity_left_at_value_2(store: &Store, plan_space_id: &str) -> Result<()> {
    project_write(store, |c| {
        c.execute(
            r#"UPDATE space_identities SET left_at=2 WHERE space_id=?1"#,
            params![plan_space_id],
        )?;
        Ok(())
    })
}

pub fn remove_space_member(store: &Store, two_space_id: &str) -> Result<()> {
    project_write(store, |c| {
        c.execute(r#"DELETE FROM space_members WHERE space_id=?1 AND account_id IN (SELECT id FROM accounts WHERE party_id='output-person')"#, params![two_space_id])?;
        Ok(())
    })
}

pub fn seed_space_member(store: &Store, pinned: &str, ws: &str) -> Result<()> {
    project_write(store, |c| {
        c.execute(r#"INSERT INTO space_members(space_id,workspace_id,account_id,role,joined) SELECT ?1,?2,id,'member',1 FROM accounts WHERE handle='uhan' LIMIT 1"#, params![pinned, ws])?;
        Ok(())
    })
}

pub fn seed_notification_targets_are_explicit_sorted_unique_and_read_only(
    store: &Store,
    ws: &str,
    second_space_id: &str,
    pm: &str,
) -> Result<()> {
    project_write(store, |c| {
        c.execute(
            r#"INSERT OR IGNORE INTO space_members(workspace_id,space_id,account_id,joined)
         SELECT ?1,?2,id,1 FROM accounts WHERE handle='upx';"#,
            params![ws, second_space_id],
        )?;
        c.execute(
            r#"INSERT OR IGNORE INTO space_members(workspace_id,space_id,account_id,role,joined)
         SELECT ?1,?2,account_id,'bot',1 FROM connections WHERE id=?3;"#,
            params![ws, second_space_id, pm],
        )?;
        c.execute_batch(r#"UPDATE spaces SET member_count=999 WHERE kind='dm';"#)?;
        Ok(())
    })
}

pub fn set_space_has_external_value_1(store: &Store) -> Result<()> {
    project_write(store, |c| {
        c.execute_batch(r#"UPDATE spaces SET has_external=1 WHERE external_id='C_OPS'"#)?;
        Ok(())
    })
}

pub fn set_space_identity_left_at_value_1(store: &Store, space_id: &str) -> Result<()> {
    project_write(store, |c| {
        c.execute(
            r#"UPDATE space_identities SET left_at = 1 WHERE space_id = ?1"#,
            params![space_id],
        )?;
        Ok(())
    })
}

pub fn clear_space_connection_id(store: &Store, id: &str) -> Result<()> {
    project_write(store, |c| {
        c.execute(
            r#"UPDATE spaces SET connection_id = NULL, status = 'left' WHERE id = ?1"#,
            params![id],
        )?;
        Ok(())
    })
}

pub fn set_space_member_count_value_0(store: &Store) -> Result<()> {
    project_write(store, |c| {
        c.execute_batch(r#"UPDATE spaces SET member_count = 0 WHERE external_id = 'D_ME'"#)?;
        Ok(())
    })
}

pub fn set_space_member_count(store: &Store) -> Result<()> {
    project_write(store, |c| {
        c.execute_batch(
            r#"UPDATE spaces SET member_count = member_count + 3 WHERE external_id = 'G_C'"#,
        )?;
        Ok(())
    })
}

pub fn set_space_member_count_for_an_incomplete_member_list_widens_no(store: &Store) -> Result<()> {
    project_write(store, |c| {
        c.execute_batch(
            r#"UPDATE spaces SET member_count = member_count + 2 WHERE external_id = 'G_I'"#,
        )?;
        Ok(())
    })
}

pub fn set_space_member_count_value_0_for_a_group_without_a_member_count_gets(
    store: &Store,
) -> Result<()> {
    project_write(store, |c| {
        c.execute_batch(r#"UPDATE spaces SET member_count = 0 WHERE external_id = 'G_S'"#)?;
        Ok(())
    })
}

pub fn remove_space_member_for_a_group_without_a_member_count_gets(
    store: &Store,
    id: &str,
) -> Result<()> {
    project_write(store, |c| {
        c.execute(r#"DELETE FROM space_members WHERE space_id = (SELECT id FROM spaces WHERE external_id = 'G_S') AND account_id <> (SELECT account_id FROM connections WHERE id = ?1)"#, params![id])?;
        Ok(())
    })
}

pub fn set_space_settings_disclosure_never(store: &Store, space_id: &str) -> Result<()> {
    project_write(store, |c| {
        c.execute(
            r#"UPDATE space_settings SET disclosure = 'never' WHERE space_id = ?1"#,
            params![space_id],
        )?;
        Ok(())
    })
}

pub fn set_space_settings_disclosure_never_for_steve_im_read_reads_through_the_ada(
    store: &Store,
    space_id: &str,
) -> Result<()> {
    fixture_write(store, |c| {
        c.execute(
            r#"UPDATE space_settings SET disclosure = 'never' WHERE space_id = ?1"#,
            params![space_id],
        )?;
        Ok(())
    })
}

pub fn set_space_status_archived(store: &Store, con: &str) -> Result<()> {
    project_write(store, |c| {
        c.execute(r#"UPDATE spaces SET status = 'archived' WHERE id = (SELECT min(id) FROM spaces WHERE connection_id = ?1)"#, params![con])?;
        Ok(())
    })
}

pub fn set_space_name_for_new_group_decision_quiet_block_and(
    store: &Store,
    c_space_id: &str,
) -> Result<()> {
    project_write(store, |c| {
        c.execute(
            r#"UPDATE spaces SET name = '线上告警通知' WHERE id = ?1"#,
            params![c_space_id],
        )?;
        Ok(())
    })
}

pub fn seed_space_participation_record(store: &Store, space: &str) -> Result<()> {
    project_write(store, |c| {
        c.execute(
            r#"INSERT INTO space_settings (space_id, workspace_id, disclosure, participation_mode, updated)
               VALUES (?1, 'default', 'conclusion', 'record', 1)
               ON CONFLICT (space_id) DO UPDATE SET participation_mode = 'record'"#,
            params![space],
        )?;
        Ok(())
    })
}

pub fn set_space_participation_off(store: &Store, space_id: &str) -> Result<()> {
    project_write(store, |c| {
        c.execute(
            r#"INSERT INTO space_settings (space_id, workspace_id, disclosure, participation_mode, updated)
               VALUES (?1, 'default', 'conclusion', 'off', 1)
               ON CONFLICT (space_id) DO UPDATE SET participation_mode = 'off'"#,
            params![space_id],
        )?;
        Ok(())
    })
}

pub fn set_space_participation_active(store: &Store, space_id: &str) -> Result<()> {
    project_write(store, |c| {
        c.execute(
            r#"INSERT INTO space_settings (space_id, workspace_id, disclosure, participation_mode, updated)
               VALUES (?1, 'default', 'conclusion', 'active', 1)
               ON CONFLICT (space_id) DO UPDATE SET participation_mode = 'active'"#,
            params![space_id],
        )?;
        Ok(())
    })
}

pub fn set_space_preference_attention_quiet(store: &Store, space_id: &str) -> Result<()> {
    project_write(store, |c| {
        c.execute(
            r#"INSERT INTO space_prefs (space_id, workspace_id, attention, updated)
               VALUES (?1, 'default', 'quiet', 1)
               ON CONFLICT (space_id) DO UPDATE SET attention = 'quiet'"#,
            params![space_id],
        )?;
        Ok(())
    })
}

pub fn set_space_preference_bot_notices_item(store: &Store, space_id: &str) -> Result<()> {
    project_write(store, |c| {
        c.execute(
            r#"INSERT INTO space_prefs (space_id, workspace_id, bot_notices, updated)
               VALUES (?1, 'default', 'item', 1)
               ON CONFLICT (space_id) DO UPDATE SET bot_notices = 'item'"#,
            params![space_id],
        )?;
        Ok(())
    })
}

pub fn seed_read_views_are_bound_to_one_connection(store: &Store, ws: &str) -> Result<()> {
    unchecked_relations(store, |c| {
        c.execute(r#"INSERT INTO spaces (id, workspace_id, system_id, connection_id, kind, external_id, name, status, created, updated) VALUES
           ('sp_all', ?1, 'test', 'con_bot', 'group', 'oc_all', '全收', 'active', 1, 1),
           ('sp_at', ?1, 'test', 'con_bot2', 'group', 'oc_at', '只收提到', 'active', 1, 1),
           ('sp_mine', ?1, 'test', 'con_me', 'group', 'oc_mine', '我的', 'active', 1, 1);"#, params![ws])?;
        c.execute(r#"INSERT INTO space_identities (space_id, connection_id, workspace_id, joined) VALUES
           ('sp_all', 'con_bot', ?1, 1), ('sp_at', 'con_bot2', ?1, 1), ('sp_mine', 'con_me', ?1, 1);"#, params![ws])?;
        c.execute(r#"INSERT INTO chan_messages (id, workspace_id, space_id, external_id, thread_key, direction, sender_account_id, text, status, created)
           VALUES ('cm_1', ?1, 'sp_all', 'om_1', 'om_1', 'in', 'acc_con_bot2', '你好', 'received', 1700000000123)"#, params![ws])?;
        Ok(())
    })
}
pub fn seed_cleanup_spaces(
    store: &Store,
    prefix: &str,
    connection: Option<&str>,
    account: &str,
) -> Result<()> {
    let p = prefix.replace('\'', "''");
    let acc = account.replace('\'', "''");
    let conn = connection
        .map(|id| format!("'{}'", id.replace('\'', "''")))
        .unwrap_or_else(|| "NULL".into());
    project_write(store, |c| {
        c.execute_batch(&format!(
            "INSERT INTO parties (id, workspace_id, type, name, contact_kind, source, created_by, created, updated) VALUES
               ('{p}ann', 'default', 'contact', 'Ann', 'unconfirmed', 'identify', 'usr_dev', 1, 1),
               ('{p}bob', 'default', 'contact', 'Bob', NULL, 'manual', 'usr_dev', 1, 1),
               ('{p}cat', 'default', 'contact', 'Cat', 'unconfirmed', 'identify', 'usr_dev', 1, 1);
             INSERT INTO accounts (id, workspace_id, system_id, family, party_id, kind, handle, handle_display, source, created, updated) VALUES
               ('{p}a_ann', 'default', 'feishu', 'feishu', '{p}ann', 'personal', '{p}on_ann', 'Ann', 'identify', 1, 1),
               ('{p}a_bob', 'default', 'feishu', 'feishu', '{p}bob', 'personal', '{p}on_bob', 'Bob', 'identify', 1, 1),
               ('{p}a_cat', 'default', 'feishu', 'feishu', '{p}cat', 'personal', '{p}on_cat', 'Cat', 'identify', 1, 1);
             INSERT INTO account_handles (workspace_id, family, handle, account_id, created) VALUES
               ('default', 'feishu', '{p}on_ann', '{p}a_ann', 1);
             INSERT INTO links (workspace_id, subject_type, subject_id, predicate, object_type, object_id, source, created) VALUES
               ('default', 'party', '{p}ann', 'works_at', 'party', '{p}bob', 'infer', 1);
             INSERT INTO spaces (id, workspace_id, system_id, connection_id, kind, external_id, name, status, created, updated, account_id) VALUES
               ('{p}sp_a', 'default', 'feishu', {conn}, 'group', '{p}oc_a', '客户群', 'active', 1, 1, '{acc}'),
               ('{p}sp_b', 'default', 'feishu', {conn}, 'group', '{p}oc_b', '项目群', 'active', 1, 1, '{acc}'),
               ('{p}sp_c', 'default', 'feishu', {conn}, 'group', '{p}oc_c', '空群', 'active', 1, 1, '{acc}');
             INSERT INTO space_identities (space_id, connection_id, workspace_id, joined, ordinal)
               SELECT id, connection_id, workspace_id, created, 0 FROM spaces
               WHERE id IN ('{p}sp_a', '{p}sp_b', '{p}sp_c') AND connection_id IS NOT NULL;
             INSERT INTO space_members (workspace_id, space_id, account_id, joined) VALUES
               ('default', '{p}sp_a', '{p}a_ann', 1), ('default', '{p}sp_a', '{p}a_bob', 1), ('default', '{p}sp_a', '{p}a_cat', 1),
               ('default', '{p}sp_b', '{p}a_cat', 1);
             INSERT INTO chan_messages (id, workspace_id, space_id, direction, sender_account_id, sender_party_id, text, attachments, work_item_id, created) VALUES
               ('{p}m1', 'default', '{p}sp_a', 'in', '{p}a_ann', '{p}ann', '合同下周签', '[{{\"file\":\"fil_1\"}}]', NULL, 1),
               ('{p}m2', 'default', '{p}sp_a', 'in', '{p}a_bob', '{p}bob', '好的', '[]', NULL, 2),
               ('{p}m3', 'default', '{p}sp_b', 'in', '{p}a_cat', '{p}cat', '帮我跟进报价', '[]', 'it_1', 3),
               ('{p}m4', 'default', '{p}sp_b', 'in', '{p}a_cat', '{p}cat', '顺便问下', '[]', NULL, 4);
             INSERT INTO ext_events (id, workspace_id, connection_id, source, type, dedupe_key, space_id, message_id, occurred, received, summary, payload) VALUES
               ('{p}ev1', 'default', {conn}, 'im', 'im.message', '{p}d1', '{p}sp_a', '{p}m1', 1, 1, 'Ann：合同下周签', '{{\"text\":\"合同下周签\"}}');"
        ))?;
        Ok(())
    })
}

pub fn attention_accounts(store: &Store) -> Result<()> {
    store.write_locked(|c| {
        c.execute_batch("INSERT INTO parties(id,workspace_id,type,name,created_by,created,updated) VALUES('org','default','organization','Org','usr_dev',1,1);
        INSERT INTO parties(id,workspace_id,type,name,user_id,created_by,created,updated) VALUES('mine','default','person','Me','usr_dev','usr_dev',1,1);
        INSERT INTO accounts(id,workspace_id,system_id,family,party_id,kind,handle,handle_display,source,created,updated) VALUES
          ('shared','default','feishu','feishu_app','org','app_bot','shared','shared','connect',1,1),
          ('private','default','feishu','feishu_user','mine','personal','me','me','connect',1,1);
        INSERT INTO connections(id,workspace_id,account_id,adapter,auth,caps,created_by,created,updated) VALUES
          ('bot','default','shared','feishu_app','none','[\"msg.receive\"]','usr_dev',1,1),
          ('own','default','private','feishu_user','none','[\"msg.receive\"]','usr_dev',1,1);
        INSERT INTO channel_settings(connection_id,workspace_id,mode,rules,updated) VALUES('bot','default','bot','{}',1),('own','default','self','{}',1);")?;
        Ok(())
    })
}

pub fn attention_preferences(store: &Store) -> Result<()> {
    store.write_locked(|c| {
        c.execute_batch("INSERT INTO space_prefs(space_id,workspace_id,attention,updated) VALUES('dm','default','quiet',1),('blocked','default','blocked',1);
          INSERT INTO space_settings(space_id,workspace_id,participation_mode,disclosure,updated) VALUES('dm','default','record','{}',1);
          INSERT INTO conversation_preferences(workspace_id,user_id,space_id,closed) VALUES('default','usr_dev','closed',1);
          UPDATE spaces SET status='left' WHERE id='left';
          UPDATE space_identities SET left_at=1 WHERE space_id='left';")?;
        Ok(())
    })
}

pub fn keep_raw_for_30_days(store: &Store) -> Result<()> {
    store.write_locked(|c| {
            c.execute("INSERT INTO settings (workspace_id, key, value, updated) VALUES ('default', 'keepRaw', '\"30\"', 1)", [])?;
            Ok(())
        })
}

pub fn detach_fixture_space(store: &Store, space: &str) -> Result<()> {
    store.write_locked(|c| {
            c.execute(
                "UPDATE spaces SET status = 'left', account_id = (SELECT account_id FROM connections WHERE id = connection_id), connection_id = NULL WHERE id = ?",
                [space],
            )?;
            // what ChannelUsage does to the identities
            c.execute(
                "UPDATE space_identities SET left_at = 1 WHERE space_id = ?",
                [space],
            )?;
            Ok(())
        })
}

pub fn assign_missing_fixture_account(store: &Store, space: &str) -> Result<()> {
    store.write_locked(|c| {
        c.execute(
            "UPDATE spaces SET account_id = 'acc_gone' WHERE id = ?",
            [space],
        )?;
        Ok(())
    })
}

pub fn revoke_connection_during_send(store: &Store, id: &str, connection: &str) -> Result<()> {
    store.write(|tx| {
            tx.conn.execute(
                "UPDATE spaces SET status = 'left', connection_id = NULL WHERE id = (SELECT space_id FROM chan_messages WHERE id = ?)",
                [id],
            )?;
            tx.conn.execute("UPDATE connections SET status = 'revoked' WHERE id = ?", [connection])?;
            Ok(())
        })
}

pub fn detach_connection_spaces(store: &Store, connection: &str) -> Result<()> {
    store.write_locked(|c| {
            c.execute(
                "UPDATE spaces SET status = 'left', account_id = (SELECT account_id FROM connections WHERE id = ?1), connection_id = NULL WHERE connection_id = ?1",
                [connection],
            )?;
            // what ChannelUsage does to the identities
            c.execute(
                "UPDATE space_identities SET left_at = 1 WHERE connection_id = ?1",
                [connection],
            )?;
            Ok(())
        })
}

pub fn clear_space_settings(store: &Store, space: &str) -> Result<()> {
    store.write_locked(|c| {
        c.execute("DELETE FROM space_settings WHERE space_id = ?", [space])?;
        Ok(())
    })
}

pub fn conversation_accounts(store: &Store) -> Result<()> {
    store.write_locked(|c| {
        c.execute_batch("INSERT INTO parties (id, workspace_id, type, name, created_by, created, updated) VALUES ('org', 'default', 'organization', 'Org', 'usr_dev', 1, 1);
        INSERT INTO parties (id, workspace_id, type, name, user_id, created_by, created, updated) VALUES ('mine', 'default', 'person', 'Me', 'usr_dev', 'usr_dev', 1, 1);
        INSERT INTO accounts (id, workspace_id, system_id, family, party_id, kind, handle, handle_display, source, created, updated) VALUES ('shared', 'default', 'feishu', 'feishu_app', 'org', 'app_bot', 'shared', 'shared', 'connect', 1, 1), ('private', 'default', 'feishu', 'feishu_user', 'mine', 'personal', 'me', 'me', 'connect', 1, 1);")?;
        Ok(())
    })
}

pub fn conversation_with_turn(
    store: &Store,
    id: &str,
    ws: &str,
    account: Option<&str>,
    created: i64,
) -> Result<()> {
    store.write_locked(|c| {
        c.execute("INSERT INTO spaces (id, workspace_id, system_id, kind, external_id, name, account_id, created, updated) VALUES (?1, ?2, 'feishu', 'group', ?1, ?1, ?3, 1, 1)", params![id, ws, account])?;
        c.execute("INSERT INTO messages (id, workspace_id, space, author, text, created) VALUES (?1, ?2, ?3, 'me', 'preserved message', ?4)", params![format!("msg_{id}"), ws, format!("chan:{id}"), created])?;
        Ok(())
    })
}

pub fn connect_reply_fixtures(store: &Store, ws: &str, user: &str) -> Result<()> {
    store.write_locked(|c| {
            c.execute("INSERT INTO connections (id, workspace_id, account_id, adapter, auth, created_by, created, updated)
                VALUES ('test-channel', ?1, 'shared', 'feishu_app', 'none', ?2, 1, 1)", params![ws, user])?;
            c.execute(
                "INSERT INTO space_identities (space_id, connection_id, workspace_id, joined, ordinal)
                 SELECT id, 'test-channel', workspace_id, created, 0 FROM spaces
                 WHERE workspace_id = ?1",
                [ws],
            )?;
            Ok(())
        })
}

pub fn leave_space_identity(store: &Store, space: &str, connection: &str) -> Result<()> {
    store.write(|tx| {
        tx.conn.execute(
            "UPDATE space_identities SET left_at=1 WHERE space_id=? AND connection_id=?",
            rusqlite::params![space, connection],
        )?;
        Ok::<_, crate::StoreError>(())
    })
}

pub fn leave_external_chat(store: &Store, chat: &str) -> Result<()> {
    store.write(|tx| {
        tx.conn.execute(
            "UPDATE spaces SET status = 'left' WHERE external_id = ?",
            [chat],
        )?;
        Ok(())
    })
}

pub fn enable_fixture_collaboration(store: &Store, space: &str) -> Result<()> {
    store.write_locked(|c| {
        c.execute(
            "UPDATE space_settings SET collab=1 WHERE space_id=?",
            [space],
        )?;
        Ok(())
    })
}

pub fn seed_attention_space(store: &Store, id: &str, kind: &str, connection: &str) -> Result<()> {
    project_write(store, |c| {
        c.execute("INSERT INTO spaces(id,workspace_id,system_id,connection_id,kind,external_id,name,created,updated) VALUES(?1,'default','feishu',?2,?3,?1,?1,1,1)",params![id,connection,kind])?;
        c.execute("INSERT INTO space_identities(space_id,connection_id,workspace_id,joined,ordinal,owner_user)
          SELECT ?1,cn.id,cn.workspace_id,1,0,p.user_id FROM connections cn
          JOIN accounts a ON a.id=cn.account_id JOIN parties p ON p.id=a.party_id WHERE cn.id=?2",params![id,connection])?;
        c.execute("INSERT INTO chan_messages(id,workspace_id,space_id,direction,text,created,seen_by) VALUES(?1,'default',?2,'in','Private body',100,1)",params![format!("message_{id}"),id])?;
        Ok(())
    })
}

pub fn set_private_receive_identity(store: &Store, ws: &str, owner: &str) -> Result<()> {
    project_write(store, |c| {
        // The groups are visible, but these two messages only reached owner's personal identity.
        c.execute("INSERT INTO space_identities (space_id, connection_id, workspace_id, ordinal, owner_user, joined)
            VALUES ('hidden-sent', 'mine', ?2, 0, ?1, 1), ('hidden-draft', 'mine', ?2, 0, ?1, 1),
                ('hidden-sent', 'shared', ?2, 1, NULL, 1), ('hidden-draft', 'shared', ?2, 1, NULL, 1)", params![owner, ws])?;
        c.execute(
            "UPDATE chan_messages SET seen_by = 1 WHERE id IN ('private-out', 'private-draft')",
            [],
        )?;
        Ok(())
    })
}

pub fn drop_detached_account(store: &Store, space: &str) -> Result<()> {
    store.write_locked(|c| {
        c.pragma_update(None, "foreign_keys", false)?;
        let result = c.execute("DELETE FROM account_handles WHERE account_id IN (SELECT account_id FROM spaces WHERE id = ?)", [space])
            .and_then(|_| c.execute("DELETE FROM accounts WHERE id IN (SELECT account_id FROM spaces WHERE id = ?)", [space]));
        c.pragma_update(None, "foreign_keys", true)?;
        result?;
        Ok(())
    })
}

pub fn quiet_named_space(store: &Store, name: &str) -> Result<()> {
    fixture_write(store, |c| {
        c.execute(
            "INSERT INTO space_prefs (space_id, workspace_id, attention, updated)
            SELECT id, workspace_id, 'quiet', 0 FROM spaces WHERE name = ?",
            [name],
        )?;
        Ok(())
    })
}

pub fn set_fixture_space_system(store: &Store, space: &str, system: &str) -> Result<()> {
    fixture_write(store, |c| {
        c.execute(
            "UPDATE spaces SET system_id = ?2 WHERE id = ?1",
            [space, system],
        )?;
        c.execute(
            "UPDATE space_identities SET platform = NULL WHERE space_id = ?1",
            [space],
        )?;
        Ok(())
    })
}

pub fn drop_space_settings_on_touch(store: &Store, external_id: &str) -> Result<()> {
    let escaped = external_id.replace('\'', "''");
    store.write_locked(|c| {
        c.execute_batch(&format!(
            "CREATE TRIGGER drop_space_settings_on_touch
             AFTER UPDATE ON spaces
             WHEN NEW.external_id = '{escaped}'
             BEGIN
                 DELETE FROM space_settings WHERE space_id = NEW.id;
             END;"
        ))?;
        Ok(())
    })
}

pub fn clear_drop_space_settings_on_touch(store: &Store) -> Result<()> {
    store.write_locked(|c| {
        c.execute_batch("DROP TRIGGER IF EXISTS drop_space_settings_on_touch;")?;
        Ok(())
    })
}

pub fn set_space_member_count_and_external(
    store: &Store,
    space: &str,
    member_count: i64,
    has_external: bool,
) -> Result<()> {
    project_write(store, |c| {
        c.execute(
            "UPDATE spaces SET member_count = ?2, has_external = ?3 WHERE id = ?1",
            params![space, member_count, has_external as i64],
        )?;
        Ok(())
    })
}

pub fn set_space_bot_count(store: &Store, space: &str, bot_count: Option<i64>) -> Result<()> {
    project_write(store, |c| {
        c.execute(
            "UPDATE spaces SET bot_count = ?2 WHERE id = ?1",
            params![space, bot_count],
        )?;
        Ok(())
    })
}

pub fn set_space_membership_verified_conn(
    store: &Store,
    space: &str,
    conn: Option<&str>,
) -> Result<()> {
    project_write(store, |c| {
        c.execute(
            "UPDATE spaces SET membership_verified_conn = ?2, \
             membership_verified_at = CASE WHEN ?2 IS NULL THEN NULL ELSE updated END \
             WHERE id = ?1",
            params![space, conn],
        )?;
        Ok(())
    })
}

pub fn set_space_membership_verified_at(
    store: &Store,
    space: &str,
    verified_at: Option<i64>,
) -> Result<()> {
    project_write(store, |c| {
        c.execute(
            "UPDATE spaces SET membership_verified_at = ?2 WHERE id = ?1",
            params![space, verified_at],
        )?;
        Ok(())
    })
}

pub fn set_party_contact_kind(store: &Store, party: &str, contact_kind: &str) -> Result<()> {
    project_write(store, |c| {
        c.execute(
            "UPDATE parties SET contact_kind = ?2 WHERE id = ?1",
            params![party, contact_kind],
        )?;
        Ok(())
    })
}

pub fn seed_secondary_account_for_party_in_space(
    store: &Store,
    ws: &str,
    space: &str,
    party: &str,
    handle: &str,
) -> Result<String> {
    store.write(|w| {
        let acc = crate::Accounts(w).insert(
            ws,
            &crate::account_rows::NewAccount {
                system_id: "slack".into(),
                family: "slack_user".into(),
                party_id: party.into(),
                kind: "personal".into(),
                handle: handle.into(),
                handle_display: handle.into(),
                display_name: handle.into(),
                verified: true,
                confidence: 1.0,
                source: "connect".into(),
                source_label: String::new(),
            },
        )?;
        crate::channel_spaces::members::add(w, ws, space, &acc.id, "member", 2)?;
        Ok(acc.id)
    })
}

/// Seeds a production-shaped workspace layout under live connection `con` (`account_id = acc`):
/// an `oc_` group (`sp_oc_group`), a numeric-ID 1:1 DM (`sp_dm_num`), cleanable numeric-ID
/// duplicate groups (`sp_dup_1`, `sp_dup_2`), referenced/conversation-backed duplicate groups
/// (`sp_dup_thread`, `sp_dup_item`), a second connection's exclusive/shared spaces (`sp_other_conn`,
/// `sp_shared_conn`), a disconnected leftover account with two spaces (`xsp_a`, `xsp_keep`),
/// and a foreign-workspace space (`sp_foreign`).
pub fn seed_targeted_cleanup_prod_shape(store: &Store, con: &str, acc: &str) -> Result<()> {
    let con = con.replace('\'', "''");
    let acc = acc.replace('\'', "''");
    project_write(store, |c| {
        c.execute_batch(&format!(
            r#"
            INSERT INTO parties (id, workspace_id, type, name, contact_kind, source, created_by, created, updated) VALUES
              ('p_dup_only', 'default', 'contact', 'DupOnly', 'unconfirmed', 'identify', 'usr_dev', 1, 1),
              ('p_shared', 'default', 'contact', 'SharedPerson', 'unconfirmed', 'identify', 'usr_dev', 1, 1),
              ('p_lin', 'default', 'contact', 'Lin', 'unconfirmed', 'identify', 'usr_dev', 1, 1),
              ('p_other', 'default', 'contact', 'OtherOwner', NULL, 'manual', 'usr_dev', 1, 1);
            INSERT INTO accounts (id, workspace_id, system_id, family, party_id, kind, handle, handle_display, display_name, source, created, updated) VALUES
              ('a_dup_only', 'default', 'feishu', 'feishu', 'p_dup_only', 'personal', 'on_dup_only', 'DupOnly', 'DupOnly', 'identify', 1, 1),
              ('a_shared', 'default', 'feishu', 'feishu', 'p_shared', 'personal', 'on_shared', 'SharedPerson', 'SharedPerson', 'identify', 1, 1),
              ('a_lin', 'default', 'feishu', 'feishu', 'p_lin', 'personal', 'on_lin', 'Lin', 'Lin', 'identify', 1, 1),
              ('a_other', 'default', 'feishu', 'feishu', 'p_other', 'personal', 'on_other', 'OtherOwner', 'OtherOwner', 'connect', 1, 1),
              ('acc_old_targeted', 'default', 'feishu', 'feishu', 'p_other', 'app_bot', 'cli_old_t', 'OldTargeted', 'OldTargeted', 'connect', 1, 1);
            INSERT INTO connections (id, workspace_id, account_id, adapter, auth, config, created_by, created, updated) VALUES
              ('con_other', 'default', 'a_other', 'feishu_user', 'oauth', '{{}}', 'usr_dev', 1, 1);
            INSERT INTO spaces (id, workspace_id, system_id, connection_id, kind, external_id, name, status, created, updated, account_id) VALUES
              ('sp_oc_group', 'default', 'feishu', '{con}', 'group', 'oc_team_alpha', 'Alpha Group', 'active', 10, 10, '{acc}'),
              ('sp_dm_num', 'default', 'feishu', '{con}', 'dm', '7311000000000000001', 'Lin', 'active', 11, 11, '{acc}'),
              ('sp_dup_1', 'default', 'feishu', '{con}', 'group', '7312000000000000001', '', 'active', 12, 12, '{acc}'),
              ('sp_dup_2', 'default', 'feishu', '{con}', 'group', '7312000000000000002', '', 'active', 13, 13, '{acc}'),
              ('sp_dup_thread', 'default', 'feishu', '{con}', 'group', '7312000000000000003', '', 'active', 14, 14, '{acc}'),
              ('sp_dup_item', 'default', 'feishu', '{con}', 'group', '7312000000000000004', '', 'active', 15, 15, '{acc}'),
              ('sp_other_conn', 'default', 'feishu', 'con_other', 'group', '7312000000000000005', 'Other Conn Group', 'active', 16, 16, 'a_other'),
              ('sp_shared_conn', 'default', 'feishu', '{con}', 'group', 'oc_shared_conn', 'Shared Group', 'active', 17, 17, '{acc}'),
              ('xsp_a', 'default', 'feishu', NULL, 'group', '7312000000000000006', '', 'left', 18, 18, 'acc_old_targeted'),
              ('xsp_keep', 'default', 'feishu', NULL, 'group', 'oc_old_keep', 'Old Keep Group', 'left', 19, 19, 'acc_old_targeted'),
              ('sp_foreign', 'ws_other', 'feishu', NULL, 'group', 'oc_foreign', 'Foreign', 'left', 20, 20, NULL);
            INSERT INTO space_identities (space_id, connection_id, workspace_id, joined, ordinal, left_at) VALUES
              ('sp_oc_group', '{con}', 'default', 10, 0, NULL),
              ('sp_dm_num', '{con}', 'default', 11, 0, NULL),
              ('sp_dup_1', '{con}', 'default', 12, 0, NULL),
              ('sp_dup_2', '{con}', 'default', 13, 0, NULL),
              ('sp_dup_thread', '{con}', 'default', 14, 0, NULL),
              ('sp_dup_item', '{con}', 'default', 15, 0, NULL),
              ('sp_shared_conn', '{con}', 'default', 17, 0, NULL),
              ('sp_shared_conn', 'con_other', 'default', 17, 1, NULL),
              ('sp_other_conn', 'con_other', 'default', 16, 0, NULL);
            INSERT INTO space_members (workspace_id, space_id, account_id, joined) VALUES
              ('default', 'sp_oc_group', 'a_shared', 10),
              ('default', 'sp_dm_num', 'a_lin', 11),
              ('default', 'sp_dup_1', 'a_dup_only', 12),
              ('default', 'sp_dup_1', 'a_shared', 12);
            INSERT INTO chan_messages (id, workspace_id, space_id, direction, sender_account_id, sender_party_id, text, attachments, work_item_id, created) VALUES
              ('m_oc_1', 'default', 'sp_oc_group', 'in', 'a_shared', 'p_shared', 'oc msg 1', '[]', NULL, 10),
              ('m_oc_2', 'default', 'sp_oc_group', 'in', 'a_shared', 'p_shared', 'oc msg 2', '[]', NULL, 11),
              ('m_dm_1', 'default', 'sp_dm_num', 'in', 'a_lin', 'p_lin', 'dm msg 1', '[]', NULL, 12),
              ('m_dup_1a', 'default', 'sp_dup_1', 'in', 'a_dup_only', 'p_dup_only', 'dup 1a', '[]', NULL, 13),
              ('m_dup_1b', 'default', 'sp_dup_1', 'in', 'a_shared', 'p_shared', 'dup 1b', '[]', NULL, 14),
              ('m_dup_2a', 'default', 'sp_dup_2', 'in', 'a_shared', 'p_shared', 'dup 2a', '[]', NULL, 15),
              ('m_dup_thread_1', 'default', 'sp_dup_thread', 'in', 'a_shared', 'p_shared', 'keep my body', '[]', NULL, 16),
              ('m_dup_item_ref', 'default', 'sp_dup_item', 'in', 'a_shared', 'p_shared', 'item msg', '[]', 'itm_dup_1', 17),
              ('m_dup_item_free', 'default', 'sp_dup_item', 'in', 'a_shared', 'p_shared', 'free msg in kept space', '[{{"file":"fil_kept"}}]', NULL, 18),
              ('xm_a', 'default', 'xsp_a', 'in', 'a_other', 'p_other', 'old dup', '[]', NULL, 19),
              ('xm_keep', 'default', 'xsp_keep', 'in', 'a_other', 'p_other', 'old keep', '[]', NULL, 20);
            INSERT INTO messages (id, workspace_id, space, author, text, created) VALUES
              ('msg_dup_thread_1', 'default', 'chan:sp_dup_thread', 'usr_dev', 'summarize this thread', 21);
            INSERT INTO digest_cursors (workspace_id, conv, at, msg_id, since, windows, day, spent, updated) VALUES
              ('default', 'space:sp_oc_group', 10, 'm_oc_1', 1, 1, '2026-12-04', 0, 10),
              ('default', 'space:sp_dup_1', 13, 'm_dup_1a', 1, 1, '2026-12-04', 0, 13);
            "#
        ))?;
        Ok(())
    })
}

pub fn seed_other_live_identity(
    store: &Store,
    ws: &str,
    space: &str,
    other_conn: &str,
    ordinal: i64,
) -> Result<()> {
    project_write(store, |c| {
        c.execute(
            "INSERT INTO space_identities (space_id, connection_id, workspace_id, joined, ordinal, left_at)
             VALUES (?1, ?2, ?3, 1, ?4, NULL)",
            params![space, other_conn, ws, ordinal],
        )?;
        Ok(())
    })
}
