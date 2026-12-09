//! Contract, N2 red/green regression, FK cascade, bounds, and EXPLAIN QUERY PLAN verification
//! for the conversation scope schema and `steve_store::conversation_scopes` repository.

use std::path::Path;

use rusqlite::{Connection, params};
use steve_store::channel_message_repo::ingress::{self, NewInbound};
use steve_store::conversation_scopes::{
    self, NewScopeTask, NewScopeTurn, OpenScope, RecordKnowledgeOutcome, RecordMutationOutcome,
    ResetGeneration, ResetGenerationOutcome, ScopeState, ScopeTaskKind, ScopeTaskOrigin,
    ScopeTaskStatus, TurnRouteKind, TurnStatus, format_generation_suffix, new_ref_code,
};
use steve_store::testkit::explain::{CapturedQueryPlan, explain_read, explain_write_rollback};
use steve_store::{NoPublisher, Store, StoreError, db};
use steve_types::{
    CommandBoundary, CommandToolScope, CommandToolTier, ConversationScopeRef, Level,
    MAX_KNOWLEDGE_RECORDS_PER_GENERATION, MAX_SCOPE_MERGE_HOPS, MAX_SCOPE_MUTATION_HASHES,
    ScopeKind, ScopeKnowledgeRecord, ScopeSurface, WEB_MAIN_CONTAINER_ID, format_workspace_key,
    mutation_hash, scope_hash,
};

fn scope_migration_index() -> usize {
    db::MIGRATIONS
        .iter()
        .position(|sql| sql.contains("CREATE TABLE IF NOT EXISTS conversation_scopes"))
        .expect("conversation_scopes SQL registered")
}

fn open_fk_conn(path: &Path) -> Connection {
    let conn = Connection::open(path).expect("open sqlite");
    conn.execute_batch("PRAGMA foreign_keys = ON;")
        .expect("enable foreign_keys");
    conn
}

fn setup_at_target_version() -> (tempfile::TempDir, std::path::PathBuf, Connection) {
    let idx = scope_migration_index();
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("steve_scope_test.sqlite3");
    db::testkit::migrate_to(&path, idx).expect("migrate prior versions");
    let conn = open_fk_conn(&path);
    conn.execute_batch(db::MIGRATIONS[idx])
        .expect("apply conversation scopes SQL");
    (dir, path, conn)
}

fn seed_core_entities(conn: &Connection) {
    conn.execute_batch(
        "INSERT INTO workspaces(id, name, created) VALUES
            ('default', 'Default WS', 1),
            ('ws_2', 'Second WS', 1);
         INSERT INTO parties(id, workspace_id, type, name, created_by, created, updated) VALUES
            ('p_1', 'default', 'person', 'Ada', 'owner', 1, 1),
            ('p_2', 'ws_2', 'person', 'Bob', 'owner', 1, 1);
         INSERT INTO accounts(id, workspace_id, system_id, family, party_id, kind, handle, handle_display, display_name, source, created, updated) VALUES
            ('acc_1', 'default', 'chat', 'other', 'p_1', 'personal', 'u1', 'u1', 'Ada', 'connect', 1, 1),
            ('acc_2', 'ws_2', 'chat', 'other', 'p_2', 'personal', 'u2', 'u2', 'Bob', 'connect', 1, 1);
         INSERT INTO connections(id, workspace_id, account_id, adapter, auth, status, caps, created_by, created, updated) VALUES
            ('conn_1', 'default', 'acc_1', 'ext_ws', 'credential', 'ok', '[]', 'owner', 1, 1),
            ('conn_2', 'ws_2', 'acc_2', 'ext_ws', 'credential', 'ok', '[]', 'owner', 1, 1);
         INSERT INTO spaces(id, workspace_id, system_id, connection_id, kind, external_id, name, member_count, has_external, created, updated) VALUES
            ('spc_1', 'default', 'chat', 'conn_1', 'group', 'ext_spc_1', 'Space 1', 3, 0, 1, 1),
            ('spc_2', 'default', 'chat', 'conn_1', 'group', 'ext_spc_2', 'Space 2', 3, 0, 1, 1);
         INSERT INTO items(id, workspace_id, no, kind, title, phase, created, updated) VALUES
            ('it_1', 'default', 1, 'task', 'Item 1', 'active', 1, 1),
            ('it_2', 'default', 2, 'task', 'Item 2', 'active', 1, 1);
         INSERT INTO sessions(id, workspace_id, item_id, no, harness, cwd, status, created, updated) VALUES
            ('sess_1', 'default', NULL, 1, 'claude', '/tmp/a', 'idle', 1, 1),
            ('sess_2', 'default', NULL, 2, 'claude', '/tmp/b', 'idle', 1, 1);",
    )
    .expect("seed core entities");
}

fn seed_raw_scope(
    conn: &Connection,
    ws: &str,
    surface: &str,
    container_id: &str,
    kind: &str,
    key: &str,
    connection_id: Option<&str>,
) -> String {
    let ref_obj = ConversationScopeRef {
        workspace_id: ws.into(),
        surface: ScopeSurface::parse(surface).expect("valid surface"),
        container_id: container_id.to_owned(),
        kind: ScopeKind::parse(kind).expect("valid kind"),
        key: key.to_owned(),
    };
    let hash = scope_hash(&ref_obj).expect("scope_hash");
    conn.execute(
        "INSERT INTO conversation_scopes(
            scope_hash, workspace_id, surface, container_id, scope_kind, scope_key,
            connection_id, owner_user_id, last_activity_at, created_at, updated_at
        ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 'u_owner', 1000, 1000, 1000)",
        params![hash, ws, surface, container_id, kind, key, connection_id],
    )
    .expect("insert raw scope");
    hash
}

fn mk_knowledge(
    idx: usize,
    level: Level,
    visibility: &str,
    seq: Option<i64>,
) -> ScopeKnowledgeRecord {
    ScopeKnowledgeRecord {
        source_type: "kb_chunk".to_owned(),
        source_id: format!("kb_{idx}"),
        source_label: format!("Title {idx}"),
        level,
        visibility: visibility.to_owned(),
        text: format!("sensitive text payload #{idx}"),
        seq,
    }
}

fn sample_tool_scope(space_id: &str) -> CommandToolScope {
    CommandToolScope {
        tier: CommandToolTier::FullReadOnly,
        boundary: CommandBoundary::Internal,
        space_disclosure: Level::Reasoning,
        ws: "default".to_owned(),
        space_id: space_id.to_owned(),
        connection_id: "conn_1".to_owned(),
        user_id: "u_owner".to_owned(),
        owner_only: false,
        has_cal_read: true,
        external_or_unknown: false,
    }
}

fn setup_store_with_seed() -> (tempfile::TempDir, std::path::PathBuf, Store) {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("store_latest.sqlite3");
    let store = Store::open(&path, NoPublisher).expect("open store");
    {
        let conn = open_fk_conn(&path);
        seed_core_entities(&conn);
    }
    (dir, path, store)
}

fn assert_foreign_key_check_clean(conn: &Connection) {
    let mut stmt = conn
        .prepare("PRAGMA foreign_key_check;")
        .expect("prepare fk check");
    let violations: Vec<String> = stmt
        .query_map([], |row| {
            Ok(format!(
                "table={} rowid={} parent={} fkid={}",
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, i64>(3)?,
            ))
        })
        .expect("query fk check")
        .collect::<std::result::Result<Vec<_>, _>>()
        .expect("collect fk violations");
    assert!(
        violations.is_empty(),
        "unexpected foreign_key_check violations: {violations:?}"
    );
}

#[test]
fn migration_198_upgrades_existing_db_and_reopens_cleanly() {
    let idx = scope_migration_index();
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("upgrade.sqlite3");
    db::testkit::migrate_to(&path, idx).expect("migrate prior revisions");

    {
        let conn = open_fk_conn(&path);
        seed_core_entities(&conn);
        conn.execute(
            "INSERT INTO chan_messages(id, workspace_id, space_id, external_id, direction, text, status, created)
             VALUES('cm_legacy', 'default', 'spc_1', 'om_legacy_1', 'in', 'pre-existing message', 'received', 100)",
            [],
        )
        .expect("insert legacy chan_message");
    }

    let store = Store::open(&path, NoPublisher).expect("upgrade store cleanly");
    assert_eq!(
        store.schema_compat().expect("compat").schema,
        db::SCHEMA_VERSION
    );

    let root = store
        .read(|r| ingress::root_id_of(r, "spc_1", "cm_legacy"))
        .expect("read root_id_of");
    assert_eq!(
        root, None,
        "existing chan_messages rows default root_id to NULL"
    );

    drop(store);
    let reopened = Store::open(&path, NoPublisher).expect("idempotent reopen");
    assert_eq!(
        reopened.schema_compat().expect("compat").schema,
        db::SCHEMA_VERSION
    );

    let conn = open_fk_conn(&path);
    assert_foreign_key_check_clean(&conn);
}

// ── N2.1 – N2.4 raw-DDL regression gates (red on unfixed v2 DDL, green on fixed DDL) ─

#[test]
fn n2_1_deleting_session_with_running_research_task_succeeds() {
    let (_dir, _path, conn) = setup_at_target_version();
    seed_core_entities(&conn);
    let sh = seed_raw_scope(
        &conn,
        "default",
        "channel",
        "spc_1",
        "reply_tree",
        "om_root",
        Some("conn_1"),
    );

    conn.execute(
        "INSERT INTO conversation_scope_tasks(
            id, scope_hash, generation, task_kind, item_id, session_id, ref_code,
            origin, title, workspace_key, trigger_message_id, status, created_at, updated_at
        ) VALUES ('csk_r1', ?1, 0, 'research', NULL, 'sess_1', 'refcode00001',
                  'auto', 'Inspect CI', NULL, 'cm_trig_1', 'running', 1000, 1000)",
        params![sh],
    )
    .expect("insert running research task");

    conn.execute("DELETE FROM sessions WHERE id = 'sess_1'", [])
        .expect("N2.1: deleting session referenced by running research task must succeed via ON DELETE SET NULL");

    let cleared_session: Option<String> = conn
        .query_row(
            "SELECT session_id FROM conversation_scope_tasks WHERE id = 'csk_r1'",
            [],
            |r| r.get(0),
        )
        .expect("query task");
    assert_eq!(cleared_session, None);
    assert_foreign_key_check_clean(&conn);
}

#[test]
fn n2_2_generation_suffix_rejects_empty_tail_after_hyphen() {
    let (_dir, _path, conn) = setup_at_target_version();
    seed_core_entities(&conn);

    for bad_suffix in ["1-", "1-   ", "1-\t\n"] {
        let key = format!("bad_{bad_suffix:?}");
        let hash = scope_hash(&ConversationScopeRef::im_reply_tree(
            "default", "spc_1", &key,
        ))
        .unwrap_or_else(|_| "a".repeat(64));
        let res = conn.execute(
            "INSERT INTO conversation_scopes(
                scope_hash, workspace_id, surface, container_id, scope_kind, scope_key,
                connection_id, owner_user_id, generation, suffix, last_activity_at, created_at, updated_at
            ) VALUES (?1, 'default', 'channel', 'spc_1', 'reply_tree', ?2,
                      'conn_1', 'u_owner', 1, ?3, 1000, 1000, 1000)",
            params![hash, key, bad_suffix],
        );
        assert!(
            res.is_err(),
            "N2.2: generation=1 with suffix {bad_suffix:?} must fail CHECK constraint"
        );
    }
}

#[test]
fn n2_3_research_task_rejects_non_null_item_id() {
    let (_dir, _path, conn) = setup_at_target_version();
    seed_core_entities(&conn);
    let sh = seed_raw_scope(
        &conn,
        "default",
        "channel",
        "spc_1",
        "topic",
        "t_n23",
        Some("conn_1"),
    );

    let with_item = conn.execute(
        "INSERT INTO conversation_scope_tasks(
            id, scope_hash, generation, task_kind, item_id, session_id, ref_code,
            origin, title, workspace_key, trigger_message_id, status, created_at, updated_at
        ) VALUES ('csk_bad_item', ?1, 0, 'research', 'it_1', 'sess_1', 'refcode00002',
                  'auto', 'Research with stray item_id', NULL, 'cm_1', 'running', 1000, 1000)",
        params![sh],
    );
    assert!(
        with_item.is_err(),
        "N2.3: task_kind='research' with non-NULL item_id must fail CHECK constraint"
    );

    let with_ws_key = conn.execute(
        "INSERT INTO conversation_scope_tasks(
            id, scope_hash, generation, task_kind, item_id, session_id, ref_code,
            origin, title, workspace_key, trigger_message_id, status, created_at, updated_at
        ) VALUES ('csk_bad_ws', ?1, 0, 'research', NULL, 'sess_1', 'refcode00003',
                  'auto', 'Research with stray workspace_key', 'node-1:/srv/app', 'cm_2', 'running', 1000, 1000)",
        params![sh],
    );
    assert!(
        with_ws_key.is_err(),
        "N2.3: task_kind='research' with non-NULL workspace_key must fail CHECK constraint"
    );
}

#[test]
fn n2_4_workspace_busy_unique_index_blocks_concurrent_cross_scope_items() {
    let (_dir, _path, conn) = setup_at_target_version();
    seed_core_entities(&conn);
    let s1 = seed_raw_scope(
        &conn,
        "default",
        "channel",
        "spc_1",
        "topic",
        "t_ws_a",
        Some("conn_1"),
    );
    let s2 = seed_raw_scope(
        &conn,
        "default",
        "channel",
        "spc_2",
        "topic",
        "t_ws_b",
        Some("conn_1"),
    );
    let ws_key = format_workspace_key("node-1", "/srv/shared-repo").expect("workspace key");

    conn.execute(
        "INSERT INTO conversation_scope_tasks(
            id, scope_hash, generation, task_kind, item_id, session_id, ref_code,
            origin, title, workspace_key, trigger_message_id, status, created_at, updated_at
        ) VALUES ('csk_ws_1', ?1, 0, 'item', 'it_1', NULL, 'refcode00004',
                  'explicit', 'Scope A task', ?2, 'cm_a', 'running', 1000, 1000)",
        params![s1, ws_key],
    )
    .expect("first running item task acquires workspace_key");

    let second = conn.execute(
        "INSERT INTO conversation_scope_tasks(
            id, scope_hash, generation, task_kind, item_id, session_id, ref_code,
            origin, title, workspace_key, trigger_message_id, status, created_at, updated_at
        ) VALUES ('csk_ws_2', ?1, 0, 'item', 'it_2', NULL, 'refcode00005',
                  'explicit', 'Scope B competing task', ?2, 'cm_b', 'running', 1001, 1001)",
        params![s2, ws_key],
    );
    assert!(
        second.is_err(),
        "N2.4: second running task across another scope sharing workspace_key must fail UNIQUE index"
    );

    conn.execute(
        "UPDATE conversation_scope_tasks SET status = 'completed', updated_at = 1002 WHERE id = 'csk_ws_1'",
        [],
    )
    .expect("complete first task");

    conn.execute(
        "INSERT INTO conversation_scope_tasks(
            id, scope_hash, generation, task_kind, item_id, session_id, ref_code,
            origin, title, workspace_key, trigger_message_id, status, created_at, updated_at
        ) VALUES ('csk_ws_2', ?1, 0, 'item', 'it_2', NULL, 'refcode00005',
                  'explicit', 'Scope B after completion', ?2, 'cm_b', 'running', 1003, 1003)",
        params![s2, ws_key],
    )
    .expect("after completion, partial UNIQUE index releases workspace_key");
}

// ── N2.5 polish + full contract & verification gates ────────────────────────────

#[test]
fn n2_5_polish_mutation_seq_unique_and_reclassified_turn_reentry() {
    let (_dir, path, store) = setup_store_with_seed();
    let sref = ConversationScopeRef::web_topic("default", "matter_reclass");
    let sh = scope_hash(&sref).expect("hash");

    store
        .write(|w| {
            conversation_scopes::open_or_get(
                w,
                &OpenScope {
                    scope_ref: &sref,
                    title: Some("Topic A"),
                    connection_id: None,
                    owner_user_id: "u_owner",
                    parent_scope_hash: None,
                    tool_scope: None,
                    now_ms: 100,
                },
            )
        })
        .expect("open web scope");

    let mh1 = mutation_hash(&sh, "m_1").expect("mh1");
    let mh2 = mutation_hash(&sh, "m_2").expect("mh2");
    store
        .write(|w| conversation_scopes::record_mutation(w, "default", &sh, &mh1, 101))
        .expect("record mh1");

    {
        let conn = open_fk_conn(&path);
        let dup_seq = conn.execute(
            "INSERT INTO conversation_scope_mutations(scope_hash, seq, mutation_hash, created_at)
             VALUES (?1, 1, ?2, 102)",
            params![sh, mh2],
        );
        assert!(
            dup_seq.is_err(),
            "N2.5a: UNIQUE(scope_hash, seq) must reject duplicate seq"
        );
    }

    let first_turn = store
        .write(|w| {
            conversation_scopes::enqueue_turn(
                w,
                "default",
                &NewScopeTurn {
                    scope_hash: &sh,
                    generation: 0,
                    turn_seq: None,
                    trigger_message_id: "msg_reclass_1",
                    trigger_external_id: None,
                    route_kind: TurnRouteKind::Answer,
                    target_item_id: None,
                    reaction_emoji: Some("👀"),
                    now_ms: 110,
                },
            )
        })
        .expect("enqueue first turn");

    let active_dup = store.write(|w| {
        conversation_scopes::enqueue_turn(
            w,
            "default",
            &NewScopeTurn {
                scope_hash: &sh,
                generation: 0,
                turn_seq: None,
                trigger_message_id: "msg_reclass_1",
                trigger_external_id: None,
                route_kind: TurnRouteKind::Answer,
                target_item_id: None,
                reaction_emoji: None,
                now_ms: 111,
            },
        )
    });
    assert!(
        matches!(active_dup, Err(StoreError::Conflict(_))),
        "active turn must return Conflict on duplicate (scope_hash, trigger_message_id), got {active_dup:?}"
    );

    store
        .write(|w| {
            conversation_scopes::update_turn_status(
                w,
                "default",
                &first_turn.id,
                TurnStatus::Reclassified,
                None,
                None,
            )
        })
        .expect("mark reclassified");

    assert!(
        store
            .read(|r| conversation_scopes::get_active_turn_by_trigger(
                r,
                "default",
                &sh,
                "msg_reclass_1"
            ))
            .expect("read")
            .is_none()
    );

    let reentry = store
        .write(|w| {
            conversation_scopes::enqueue_turn(
                w,
                "default",
                &NewScopeTurn {
                    scope_hash: &sh,
                    generation: 0,
                    turn_seq: None,
                    trigger_message_id: "msg_reclass_1",
                    trigger_external_id: None,
                    route_kind: TurnRouteKind::Research,
                    target_item_id: None,
                    reaction_emoji: Some("🤔"),
                    now_ms: 120,
                },
            )
        })
        .expect("N2.5b: reclassifying back to original topic must succeed");
    assert_eq!(reentry.turn_seq, 2);
    assert_eq!(reentry.status, TurnStatus::Queued);
}

#[test]
fn fk_x_check_cascade_deletes_stay_clean() {
    let (_dir, path, store) = setup_store_with_seed();
    let src_ref = ConversationScopeRef::im_reply_tree("default", "spc_1", "om_fk_src");
    let tgt_ref = ConversationScopeRef::im_topic("default", "spc_1", "omt_fk_tgt");
    let tool = sample_tool_scope("spc_1");

    let src = store
        .write(|w| {
            conversation_scopes::open_or_get(
                w,
                &OpenScope {
                    scope_ref: &src_ref,
                    title: Some("Reply tree"),
                    connection_id: Some("conn_1"),
                    owner_user_id: "u_owner",
                    parent_scope_hash: None,
                    tool_scope: Some(&tool),
                    now_ms: 100,
                },
            )
        })
        .expect("open src")
        .scope;

    let tgt = store
        .write(|w| {
            conversation_scopes::open_or_get(
                w,
                &OpenScope {
                    scope_ref: &tgt_ref,
                    title: Some("Merge target"),
                    connection_id: Some("conn_1"),
                    owner_user_id: "u_owner",
                    parent_scope_hash: Some(&src.scope_hash),
                    tool_scope: None,
                    now_ms: 101,
                },
            )
        })
        .expect("open tgt")
        .scope;

    let ws_key = format_workspace_key("node-fk", "/tmp/work").expect("ws key");
    let (turn, research_task, item_task) = store
        .write(|w| {
            conversation_scopes::set_active_session(
                w,
                "default",
                &src.scope_hash,
                Some("sess_1"),
                102,
            )?;
            conversation_scopes::set_active_item(w, "default", &src.scope_hash, Some("it_1"), 103)?;
            let mh = mutation_hash(&src.scope_hash, "mk_fk")
                .map_err(|e| StoreError::Rejected(e.to_string()))?;
            conversation_scopes::record_mutation(w, "default", &src.scope_hash, &mh, 104)?;
            let turn = conversation_scopes::enqueue_turn(
                w,
                "default",
                &NewScopeTurn {
                    scope_hash: &src.scope_hash,
                    generation: 0,
                    turn_seq: None,
                    trigger_message_id: "cm_fk_turn",
                    trigger_external_id: None,
                    route_kind: TurnRouteKind::Item,
                    target_item_id: Some("it_1"),
                    reaction_emoji: Some("👌"),
                    now_ms: 105,
                },
            )?;
            let research_task = conversation_scopes::create_task(
                w,
                "default",
                &NewScopeTask {
                    scope_hash: &src.scope_hash,
                    generation: 0,
                    task_kind: ScopeTaskKind::Research,
                    item_id: None,
                    session_id: Some("sess_1"),
                    ref_code: "fkresearch01",
                    origin: ScopeTaskOrigin::Promoted,
                    title: "Research FK",
                    workspace_key: None,
                    trigger_message_id: "cm_fk_turn",
                    trigger_external_id: None,
                    now_ms: 106,
                },
            )?;
            let item_task = conversation_scopes::create_task(
                w,
                "default",
                &NewScopeTask {
                    scope_hash: &src.scope_hash,
                    generation: 0,
                    task_kind: ScopeTaskKind::Item,
                    item_id: Some("it_1"),
                    session_id: Some("sess_2"),
                    ref_code: "fkitemtask01",
                    origin: ScopeTaskOrigin::Explicit,
                    title: "Item FK",
                    workspace_key: Some(&ws_key),
                    trigger_message_id: "cm_fk_turn_2",
                    trigger_external_id: None,
                    now_ms: 107,
                },
            )?;
            conversation_scopes::record_task_knowledge(
                w,
                "default",
                &item_task.id,
                &mk_knowledge(1, Level::Conclusion, "private", None),
                108,
            )?;
            Ok::<_, StoreError>((turn, research_task, item_task))
        })
        .expect("seed dependent rows");

    {
        let conn = open_fk_conn(&path);
        // 1) Delete connection -> connection_id becomes NULL without violating channel CHECK.
        conn.execute("DELETE FROM spaces WHERE connection_id = 'conn_1'", [])
            .expect("remove referencing spaces before connection delete");
        conn.execute("DELETE FROM connections WHERE id = 'conn_1'", [])
            .expect("delete connection -> ON DELETE SET NULL");
        // 2) Delete sess_1 -> active_session_id & research task session_id become NULL cleanly.
        conn.execute("DELETE FROM sessions WHERE id = 'sess_1'", [])
            .expect("delete sess_1 -> ON DELETE SET NULL");
        // 3) Delete it_1 -> active_item_id & target_item_id become NULL, item_task & its knowledge CASCADE.
        conn.execute("DELETE FROM items WHERE id = 'it_1'", [])
            .expect("delete it_1 -> SET NULL + CASCADE item_task");
        assert_foreign_key_check_clean(&conn);
    }

    let after_item_del = store
        .read(|r| {
            let s = conversation_scopes::get(r, "default", &src.scope_hash)?.expect("src");
            let t = conversation_scopes::get_turn(r, "default", &turn.id)?.expect("turn");
            let rt = conversation_scopes::get_task(r, "default", &research_task.id)?
                .expect("research_task");
            let it_gone = conversation_scopes::get_task(r, "default", &item_task.id)?;
            Ok::<_, StoreError>((s, t, rt, it_gone))
        })
        .expect("read post item delete");
    assert_eq!(after_item_del.0.connection_id, None);
    assert_eq!(after_item_del.0.active_session_id, None);
    assert_eq!(after_item_del.0.active_item_id, None);
    assert_eq!(after_item_del.1.target_item_id, None);
    assert_eq!(after_item_del.2.session_id, None);
    assert_eq!(after_item_del.3, None);

    // 4) Merge tgt -> src, then delete src -> merged_into_scope_hash becomes NULL and effective_state == Closed.
    store
        .write(|w| {
            conversation_scopes::merge_into(w, "default", &tgt.scope_hash, &src.scope_hash, 200)
        })
        .expect("merge tgt into src");
    store
        .write(|w| conversation_scopes::delete(w, "default", &src.scope_hash))
        .expect("delete src scope cascades children and sets merged_into NULL");

    let tgt_after = store
        .read(|r| conversation_scopes::get(r, "default", &tgt.scope_hash))
        .expect("read tgt")
        .expect("tgt still present");
    assert_eq!(tgt_after.parent_scope_hash, None);
    assert_eq!(tgt_after.merged_into_scope_hash, None);
    assert_eq!(tgt_after.state, ScopeState::Merged);
    assert_eq!(tgt_after.effective_state(), ScopeState::Closed);

    // 5) Delete workspace 'default' (after clearing leftover non-cascading tables referencing workspaces) -> cascade clean!
    {
        let conn = open_fk_conn(&path);
        conn.execute("DELETE FROM accounts WHERE workspace_id = 'default'", [])
            .expect("delete leftover accounts");
        conn.execute("DELETE FROM parties WHERE workspace_id = 'default'", [])
            .expect("delete leftover parties");
        conn.execute("DELETE FROM sessions WHERE workspace_id = 'default'", [])
            .expect("delete leftover sessions");
        conn.execute("DELETE FROM items WHERE workspace_id = 'default'", [])
            .expect("delete leftover items");
        conn.execute("DELETE FROM workspaces WHERE id = 'default'", [])
            .expect("delete workspace -> cascades remaining conversation_scopes");
        assert_foreign_key_check_clean(&conn);
    }

    assert_eq!(
        store
            .read(|r| conversation_scopes::get(r, "default", &tgt.scope_hash))
            .expect("read"),
        None
    );
}

#[test]
fn generation_and_suffix_check_matrix() {
    let (_dir, _path, conn) = setup_at_target_version();
    seed_core_entities(&conn);

    // Valid gen=0 / suffix=NULL and gen=1 / suffix='1-<tail>'
    let h0 = scope_hash(&ConversationScopeRef::im_dm("default", "spc_1")).unwrap();
    conn.execute(
        "INSERT INTO conversation_scopes(
            scope_hash, workspace_id, surface, container_id, scope_kind, scope_key,
            connection_id, owner_user_id, generation, suffix, last_activity_at, created_at, updated_at
        ) VALUES (?1, 'default', 'channel', 'spc_1', 'container', 'dm', 'conn_1', 'u1', 0, NULL, 1, 1, 1)",
        params![h0],
    )
    .expect("gen=0 & NULL suffix accepted");

    let h1 = scope_hash(&ConversationScopeRef::im_topic("default", "spc_1", "t_ok")).unwrap();
    let ok_suffix =
        format_generation_suffix(1, "550e8400-e29b-41d4-a716-446655440000").expect("format suffix");
    conn.execute(
        "INSERT INTO conversation_scopes(
            scope_hash, workspace_id, surface, container_id, scope_kind, scope_key,
            connection_id, owner_user_id, generation, suffix, last_activity_at, created_at, updated_at
        ) VALUES (?1, 'default', 'channel', 'spc_1', 'topic', 't_ok', 'conn_1', 'u1', 1, ?2, 1, 1, 1)",
        params![h1, ok_suffix],
    )
    .expect("gen=1 & '1-<uuid>' accepted");

    let bad_cases: Vec<(i64, Option<&str>)> = vec![
        (0, Some("0-abc")),
        (1, None),
        (1, Some("2-abc")),
        (1, Some("nohyphen")),
        (1, Some("-abc")),
        (1, Some("1-")),
        (1, Some("1-   ")),
    ];
    for (idx, (generation, suffix)) in bad_cases.into_iter().enumerate() {
        let key = format!("bad_case_{idx}");
        let h = scope_hash(&ConversationScopeRef::im_topic("default", "spc_1", &key)).unwrap();
        let res = conn.execute(
            "INSERT INTO conversation_scopes(
                scope_hash, workspace_id, surface, container_id, scope_kind, scope_key,
                connection_id, owner_user_id, generation, suffix, last_activity_at, created_at, updated_at
            ) VALUES (?1, 'default', 'channel', 'spc_1', 'topic', ?2, 'conn_1', 'u1', ?3, ?4, 1, 1, 1)",
            params![h, key, generation, suffix],
        );
        assert!(
            res.is_err(),
            "case #{idx} (generation={generation}, suffix={suffix:?}) must fail CHECK"
        );
    }

    assert!(format_generation_suffix(0, "abc").is_err());
    assert!(format_generation_suffix(1, "").is_err());
    assert!(format_generation_suffix(1, "   ").is_err());
    assert!(format_generation_suffix(1, " abc").is_err());
}

#[test]
fn mutation_fifo_trims_at_1024_and_reset_generation_is_atomic() {
    let (_dir, _path, store) = setup_store_with_seed();
    let sref = ConversationScopeRef::im_dm("default", "spc_1");
    let sh = scope_hash(&sref).unwrap();

    store
        .write(|w| {
            conversation_scopes::open_or_get(
                w,
                &OpenScope {
                    scope_ref: &sref,
                    title: Some("DM"),
                    connection_id: Some("conn_1"),
                    owner_user_id: "u_owner",
                    parent_scope_hash: None,
                    tool_scope: None,
                    now_ms: 100,
                },
            )
        })
        .expect("open dm");

    let mut hashes = Vec::with_capacity(1030);
    for i in 1..=1030 {
        let mh = mutation_hash(&sh, &format!("msg_mut_{i}")).unwrap();
        hashes.push(mh);
    }

    store
        .write(|w| {
            for (i, mh) in hashes.iter().enumerate() {
                let out =
                    conversation_scopes::record_mutation(w, "default", &sh, mh, 1_000 + i as i64)?;
                assert_eq!(
                    out,
                    RecordMutationOutcome::Inserted {
                        seq: (i + 1) as i64
                    }
                );
            }
            Ok::<_, StoreError>(())
        })
        .expect("record 1030 mutations");

    let (count, list, scope_after_trim) = store
        .read(|r| {
            Ok::<_, StoreError>((
                conversation_scopes::count_mutations(r, "default", &sh)?,
                conversation_scopes::list_mutations(r, "default", &sh)?,
                conversation_scopes::get(r, "default", &sh)?.expect("scope"),
            ))
        })
        .expect("inspect ring");

    assert_eq!(count, MAX_SCOPE_MUTATION_HASHES as i64);
    assert_eq!(list.len(), MAX_SCOPE_MUTATION_HASHES);
    assert_eq!(list.first().unwrap().seq, 7);
    assert_eq!(list.last().unwrap().seq, 1030);
    assert_eq!(scope_after_trim.mutation_seq, 1030);

    // Oldest 6 were evicted; newest 1024 remain -> replay of #1030 returns Duplicate cleanly.
    let replay_newest = store
        .write(|w| conversation_scopes::record_mutation(w, "default", &sh, &hashes[1029], 3000))
        .expect("replay check");
    assert_eq!(replay_newest, RecordMutationOutcome::Duplicate);
    assert_eq!(
        store
            .read(|r| conversation_scopes::get(r, "default", &sh))
            .unwrap()
            .unwrap()
            .mutation_seq,
        1030
    );

    // Prepare active_session_id, knowledge_truncated=1, and a running background task before /new.
    let task = store
        .write(|w| {
            conversation_scopes::set_active_session(w, "default", &sh, Some("sess_1"), 3100)?;
            let task = conversation_scopes::create_task(
                w,
                "default",
                &NewScopeTask {
                    scope_hash: &sh,
                    generation: 0,
                    task_kind: ScopeTaskKind::Research,
                    item_id: None,
                    session_id: Some("sess_2"),
                    ref_code: &new_ref_code(),
                    origin: ScopeTaskOrigin::Auto,
                    title: "Keep running across /new",
                    workspace_key: None,
                    trigger_message_id: "cm_bg_keep",
                    trigger_external_id: None,
                    now_ms: 3100,
                },
            )?;
            for k in 0..=MAX_KNOWLEDGE_RECORDS_PER_GENERATION {
                conversation_scopes::record_foreground_knowledge(
                    w,
                    "default",
                    &sh,
                    0,
                    &mk_knowledge(k, Level::Never, "private", None),
                    3101 + k as i64,
                )?;
            }
            Ok::<_, StoreError>(task)
        })
        .expect("seed active session + knowledge overflow + running task");

    let m_new_1 = mutation_hash(&sh, "cmd_new_1").unwrap();
    let r1 = store
        .write(|w| {
            conversation_scopes::reset_generation(
                w,
                "default",
                &ResetGeneration {
                    scope_hash: &sh,
                    mutation_hash: &m_new_1,
                    suffix_tail: "550e8400-e29b-41d4-a716-446655440001",
                    now_ms: 4000,
                },
            )
        })
        .expect("first /new");
    match r1 {
        ResetGenerationOutcome::Reset {
            scope,
            previous_generation,
            previous_session_id,
        } => {
            assert_eq!(previous_generation, 0);
            assert_eq!(previous_session_id.as_deref(), Some("sess_1"));
            assert_eq!(scope.generation, 1);
            assert_eq!(
                scope.suffix.as_deref(),
                Some("1-550e8400-e29b-41d4-a716-446655440001")
            );
            assert_eq!(scope.active_session_id, None);
            assert!(!scope.knowledge_truncated);
        }
        other => panic!("expected Reset, got {other:?}"),
    }

    // Replaying exact same /new msg_key returns Duplicate (generation stays 1).
    let replay_r1 = store
        .write(|w| {
            conversation_scopes::reset_generation(
                w,
                "default",
                &ResetGeneration {
                    scope_hash: &sh,
                    mutation_hash: &m_new_1,
                    suffix_tail: "550e8400-e29b-41d4-a716-446655440002",
                    now_ms: 4001,
                },
            )
        })
        .expect("replay /new");
    assert!(matches!(
        replay_r1,
        ResetGenerationOutcome::Duplicate { scope } if scope.generation == 1
    ));

    // A distinct /new msg_key increments again (1 -> 2), while background task stays running!
    let m_new_2 = mutation_hash(&sh, "cmd_new_2").unwrap();
    let r2 = store
        .write(|w| {
            conversation_scopes::reset_generation(
                w,
                "default",
                &ResetGeneration {
                    scope_hash: &sh,
                    mutation_hash: &m_new_2,
                    suffix_tail: "550e8400-e29b-41d4-a716-446655440003",
                    now_ms: 4002,
                },
            )
        })
        .expect("second /new");
    assert!(matches!(
        r2,
        ResetGenerationOutcome::Reset { scope, previous_generation: 1, .. } if scope.generation == 2 && scope.suffix.as_deref() == Some("2-550e8400-e29b-41d4-a716-446655440003")
    ));

    let running_after_resets = store
        .read(|r| conversation_scopes::get_task(r, "default", &task.id))
        .unwrap()
        .unwrap();
    assert_eq!(running_after_resets.status, ScopeTaskStatus::Running);
    assert_eq!(running_after_resets.generation, 0);
}

#[test]
fn knowledge_split_unique_indexes_cap_and_cross_generation_task_union() {
    let (_dir, _path, store) = setup_store_with_seed();
    let sref = ConversationScopeRef::im_topic("default", "spc_1", "omt_k_split");
    let sh = scope_hash(&sref).unwrap();

    store
        .write(|w| {
            conversation_scopes::open_or_get(
                w,
                &OpenScope {
                    scope_ref: &sref,
                    title: Some("Knowledge scope"),
                    connection_id: Some("conn_1"),
                    owner_user_id: "u_owner",
                    parent_scope_hash: None,
                    tool_scope: None,
                    now_ms: 100,
                },
            )
        })
        .unwrap();

    let shared = mk_knowledge(999, Level::Never, "private", Some(3));
    let (task_overflow, task_exact_clean) = store
        .write(|w| {
            // Exact 256 records in gen=0 keep knowledge_truncated == false.
            for idx in 0..MAX_KNOWLEDGE_RECORDS_PER_GENERATION {
                let rec = if idx == 0 {
                    shared.clone()
                } else {
                    mk_knowledge(idx, Level::Reasoning, "team:t1", Some(idx as i64))
                };
                let out = conversation_scopes::record_foreground_knowledge(
                    w, "default", &sh, 0, &rec, 200,
                )?;
                assert!(matches!(out, RecordKnowledgeOutcome::Inserted { .. }));
            }
            // Same shared entry in gen=0 dedups cleanly even at count == 256!
            let dup = conversation_scopes::record_foreground_knowledge(
                w, "default", &sh, 0, &shared, 201,
            )?;
            assert_eq!(
                dup,
                RecordKnowledgeOutcome::Duplicate {
                    entry_hash: shared.entry_hash()
                }
            );
            assert!(
                !conversation_scopes::get(w, "default", &sh)?
                    .unwrap()
                    .knowledge_truncated,
                "exact 256 entries must not flip knowledge_truncated"
            );

            // Spawn task_exact_clean while gen=0 has 256 non-truncated records.
            let t_clean = conversation_scopes::create_task(
                w,
                "default",
                &NewScopeTask {
                    scope_hash: &sh,
                    generation: 0,
                    task_kind: ScopeTaskKind::Research,
                    item_id: None,
                    session_id: Some("sess_1"),
                    ref_code: "clean256task",
                    origin: ScopeTaskOrigin::Explicit,
                    title: "Clean 256",
                    workspace_key: None,
                    trigger_message_id: "cm_k_1",
                    trigger_external_id: None,
                    now_ms: 205,
                },
            )?;
            // Inserting same `shared` entry into task must succeed (split partial unique index!).
            assert!(matches!(
                conversation_scopes::record_task_knowledge(
                    w,
                    "default",
                    &t_clean.id,
                    &shared,
                    206
                )?,
                RecordKnowledgeOutcome::Inserted { .. }
            ));

            // Spawn a second task at gen=0 (`task_overflow`), then overflow gen=0 foreground on 257th record.
            let t_over = conversation_scopes::create_task(
                w,
                "default",
                &NewScopeTask {
                    scope_hash: &sh,
                    generation: 0,
                    task_kind: ScopeTaskKind::Research,
                    item_id: None,
                    session_id: Some("sess_2"),
                    ref_code: "over257task1",
                    origin: ScopeTaskOrigin::Auto,
                    title: "Overflow propagation",
                    workspace_key: None,
                    trigger_message_id: "cm_k_2",
                    trigger_external_id: None,
                    now_ms: 207,
                },
            )?;
            // Same `shared` allowed independently in t_over vs t_clean.
            assert!(matches!(
                conversation_scopes::record_task_knowledge(w, "default", &t_over.id, &shared, 208)?,
                RecordKnowledgeOutcome::Inserted { .. }
            ));
            let dup_task =
                conversation_scopes::record_task_knowledge(w, "default", &t_over.id, &shared, 209)?;
            assert_eq!(
                dup_task,
                RecordKnowledgeOutcome::Duplicate {
                    entry_hash: shared.entry_hash()
                }
            );

            // Now overflow foreground gen=0 on 257th unique record!
            let overflow_res = conversation_scopes::record_foreground_knowledge(
                w,
                "default",
                &sh,
                0,
                &mk_knowledge(7777, Level::Never, "private", None),
                210,
            )?;
            assert_eq!(overflow_res, RecordKnowledgeOutcome::Truncated);
            assert!(
                conversation_scopes::get(w, "default", &sh)?
                    .unwrap()
                    .knowledge_truncated
            );

            // Reset scope generation 0 -> 1 (clears scope.knowledge_truncated to false), record gen=1 entry.
            let mh = mutation_hash(&sh, "cmd_new_k").unwrap();
            conversation_scopes::reset_generation(
                w,
                "default",
                &ResetGeneration {
                    scope_hash: &sh,
                    mutation_hash: &mh,
                    suffix_tail: "550e8400-e29b-41d4-a716-446655440004",
                    now_ms: 300,
                },
            )?;
            let gen1_only = mk_knowledge(8888, Level::Conclusion, "private", None);
            assert!(matches!(
                conversation_scopes::record_foreground_knowledge(
                    w, "default", &sh, 1, &gen1_only, 301
                )?,
                RecordKnowledgeOutcome::Inserted { .. }
            ));
            Ok::<_, StoreError>((t_over, t_clean))
        })
        .expect("run knowledge split/cap flow");

    // N4.2: after `/new` bumped scope.generation to 1 (and cleared scope.knowledge_truncated),
    // tasks spawned in generation 0 MUST still union gen=0 foreground knowledge, keep truncated=true,
    // and NOT accidentally read gen=1 foreground knowledge!
    let bundle = store
        .read(|r| {
            conversation_scopes::list_effective_task_knowledge(r, "default", &task_overflow.id)
        })
        .expect("effective bundle");
    assert_eq!(bundle.records.len(), MAX_KNOWLEDGE_RECORDS_PER_GENERATION);
    assert!(
        bundle.truncated,
        "N4.2: task spawned during overflowed generation 0 must retain truncated=true after /new"
    );
    let gen1_hash = mk_knowledge(8888, Level::Conclusion, "private", None).entry_hash();
    assert!(
        bundle.records.iter().all(|e| e.entry_hash != gen1_hash),
        "N4.2: task from generation 0 must not pull generation 1 foreground records"
    );

    // Verify task-own 256 cap marks task.knowledge_truncated on 257th task-unique entry (1 + 255 + 1).
    store
        .write(|w| {
            for idx in 1..MAX_KNOWLEDGE_RECORDS_PER_GENERATION {
                let res = conversation_scopes::record_task_knowledge(
                    w,
                    "default",
                    &task_exact_clean.id,
                    &mk_knowledge(10_000 + idx, Level::Public, "workspace", None),
                    400 + idx as i64,
                )?;
                assert!(matches!(res, RecordKnowledgeOutcome::Inserted { .. }));
            }
            let over = conversation_scopes::record_task_knowledge(
                w,
                "default",
                &task_exact_clean.id,
                &mk_knowledge(20_000, Level::Public, "workspace", None),
                700,
            )?;
            assert_eq!(over, RecordKnowledgeOutcome::Truncated);
            Ok::<_, StoreError>(())
        })
        .expect("task own cap");
    assert!(
        store
            .read(|r| conversation_scopes::get_task(r, "default", &task_exact_clean.id))
            .unwrap()
            .unwrap()
            .knowledge_truncated
    );

    // Also verify clean (non-overflowed) task across /new still unions task.generation=0 fg records
    // without pulling generation=1 fg records or false-positively flagging truncated.
    let sref_clean = ConversationScopeRef::im_topic("default", "spc_2", "omt_k_clean_n42");
    let sh_clean = scope_hash(&sref_clean).unwrap();
    let fg0_rec = mk_knowledge(30_001, Level::Reasoning, "private", None);
    let fg1_rec = mk_knowledge(30_002, Level::Never, "private", None);
    let t_own_rec = mk_knowledge(30_003, Level::Conclusion, "private", None);
    let clean_task = store
        .write(|w| {
            conversation_scopes::open_or_get(
                w,
                &OpenScope {
                    scope_ref: &sref_clean,
                    title: None,
                    connection_id: Some("conn_1"),
                    owner_user_id: "u_owner",
                    parent_scope_hash: None,
                    tool_scope: None,
                    now_ms: 800,
                },
            )?;
            conversation_scopes::record_foreground_knowledge(
                w, "default", &sh_clean, 0, &fg0_rec, 801,
            )?;
            let task = conversation_scopes::create_task(
                w,
                "default",
                &NewScopeTask {
                    scope_hash: &sh_clean,
                    generation: 0,
                    task_kind: ScopeTaskKind::Research,
                    item_id: None,
                    session_id: Some("sess_1"),
                    ref_code: "cleann42gen0",
                    origin: ScopeTaskOrigin::Auto,
                    title: "Clean cross-gen",
                    workspace_key: None,
                    trigger_message_id: "cm_clean_n42",
                    trigger_external_id: None,
                    now_ms: 802,
                },
            )?;
            conversation_scopes::record_task_knowledge(w, "default", &task.id, &t_own_rec, 803)?;
            let mh = mutation_hash(&sh_clean, "cmd_new_clean").unwrap();
            conversation_scopes::reset_generation(
                w,
                "default",
                &ResetGeneration {
                    scope_hash: &sh_clean,
                    mutation_hash: &mh,
                    suffix_tail: "550e8400-e29b-41d4-a716-446655440005",
                    now_ms: 804,
                },
            )?;
            conversation_scopes::record_foreground_knowledge(
                w, "default", &sh_clean, 1, &fg1_rec, 805,
            )?;
            Ok::<_, StoreError>(task)
        })
        .expect("seed clean cross-gen scenario");
    let clean_bundle = store
        .read(|r| conversation_scopes::list_effective_task_knowledge(r, "default", &clean_task.id))
        .expect("read clean cross-gen bundle");
    assert!(!clean_bundle.truncated);
    assert_eq!(clean_bundle.records.len(), 2);
    assert!(
        clean_bundle
            .records
            .iter()
            .any(|e| e.entry_hash == fg0_rec.entry_hash())
    );
    assert!(
        clean_bundle
            .records
            .iter()
            .any(|e| e.entry_hash == t_own_rec.entry_hash())
    );
    assert!(
        clean_bundle
            .records
            .iter()
            .all(|e| e.entry_hash != fg1_rec.entry_hash())
    );
}

#[test]
fn web_dual_topic_isolation_with_null_connection_id_and_merge_hops() {
    let (_dir, path, store) = setup_store_with_seed();
    let topic_a = ConversationScopeRef::web_topic("default", "matter_a");
    let topic_b = ConversationScopeRef::web_topic("default", "matter_b");
    let unclass = ConversationScopeRef::web_unclassified("default");
    assert_eq!(topic_a.container_id, WEB_MAIN_CONTAINER_ID);

    // Web scope rejects Some(connection_id); Channel scope rejects None on open_or_get.
    let bad_web = store.write(|w| {
        conversation_scopes::open_or_get(
            w,
            &OpenScope {
                scope_ref: &topic_a,
                title: None,
                connection_id: Some("conn_1"),
                owner_user_id: "u_owner",
                parent_scope_hash: None,
                tool_scope: None,
                now_ms: 100,
            },
        )
    });
    assert!(matches!(bad_web, Err(StoreError::Rejected(_))));

    let bad_chan = store.write(|w| {
        conversation_scopes::open_or_get(
            w,
            &OpenScope {
                scope_ref: &ConversationScopeRef::im_dm("default", "spc_1"),
                title: None,
                connection_id: None,
                owner_user_id: "u_owner",
                parent_scope_hash: None,
                tool_scope: None,
                now_ms: 100,
            },
        )
    });
    assert!(matches!(bad_chan, Err(StoreError::Rejected(_))));

    let (sa, sb, su) = store
        .write(|w| {
            let sa = conversation_scopes::open_or_get(
                w,
                &OpenScope {
                    scope_ref: &topic_a,
                    title: Some("Alpha"),
                    connection_id: None,
                    owner_user_id: "u_owner",
                    parent_scope_hash: None,
                    tool_scope: None,
                    now_ms: 100,
                },
            )?;
            let sb = conversation_scopes::open_or_get(
                w,
                &OpenScope {
                    scope_ref: &topic_b,
                    title: Some("Beta"),
                    connection_id: None,
                    owner_user_id: "u_owner",
                    parent_scope_hash: None,
                    tool_scope: None,
                    now_ms: 100,
                },
            )?;
            let su = conversation_scopes::open_or_get(
                w,
                &OpenScope {
                    scope_ref: &unclass,
                    title: Some("Unclassified"),
                    connection_id: None,
                    owner_user_id: "u_owner",
                    parent_scope_hash: None,
                    tool_scope: None,
                    now_ms: 100,
                },
            )?;
            conversation_scopes::enqueue_turn(
                w,
                "default",
                &NewScopeTurn {
                    scope_hash: &sa.scope.scope_hash,
                    generation: 0,
                    turn_seq: None,
                    trigger_message_id: "web_msg_shared",
                    trigger_external_id: None,
                    route_kind: TurnRouteKind::Answer,
                    target_item_id: None,
                    reaction_emoji: Some("👋"),
                    now_ms: 101,
                },
            )?;
            conversation_scopes::enqueue_turn(
                w,
                "default",
                &NewScopeTurn {
                    scope_hash: &sb.scope.scope_hash,
                    generation: 0,
                    turn_seq: None,
                    trigger_message_id: "web_msg_shared",
                    trigger_external_id: None,
                    route_kind: TurnRouteKind::Research,
                    target_item_id: None,
                    reaction_emoji: Some("👀"),
                    now_ms: 102,
                },
            )?;
            Ok::<_, StoreError>((sa.scope, sb.scope, su.scope))
        })
        .expect("open dual web topics");

    assert_ne!(sa.scope_hash, sb.scope_hash);
    assert_eq!(sa.connection_id, None);
    assert_eq!(sb.connection_id, None);
    assert_eq!(su.scope_kind, ScopeKind::Container);

    let turns_for_shared = store
        .read(|r| {
            conversation_scopes::list_turns_by_trigger_message(r, "default", "web_msg_shared", 50)
        })
        .unwrap();
    assert_eq!(turns_for_shared.len(), 2);

    // Build a chain exceeding MAX_SCOPE_MERGE_HOPS (8) and test resolution + cycle detection.
    let mut chain_hashes = Vec::new();
    store
        .write(|w| {
            for idx in 0..=(MAX_SCOPE_MERGE_HOPS + 1) {
                let r = ConversationScopeRef::web_topic("default", format!("hop_{idx}"));
                let opened = conversation_scopes::open_or_get(
                    w,
                    &OpenScope {
                        scope_ref: &r,
                        title: None,
                        connection_id: None,
                        owner_user_id: "u_owner",
                        parent_scope_hash: None,
                        tool_scope: None,
                        now_ms: 200,
                    },
                )?;
                chain_hashes.push(opened.scope.scope_hash);
            }
            for i in 0..MAX_SCOPE_MERGE_HOPS {
                conversation_scopes::merge_into(
                    w,
                    "default",
                    &chain_hashes[i],
                    &chain_hashes[i + 1],
                    210,
                )?;
            }
            // Extending the tail to a 9th hop via the repository helper is rejected (P0-1).
            let err = conversation_scopes::merge_into(
                w,
                "default",
                &chain_hashes[MAX_SCOPE_MERGE_HOPS],
                &chain_hashes[MAX_SCOPE_MERGE_HOPS + 1],
                210,
            )
            .expect_err("tail-ward 9th merge hop must be rejected");
            assert!(matches!(err, StoreError::Rejected(_)), "got {err:?}");
            Ok::<_, StoreError>(())
        })
        .expect("build merge chain");

    // Seed the 9th hop directly in SQL (mirroring the synthetic cycle check below) to exercise
    // `resolve_merge_target`'s defensive `hop_limit_reached` guard.
    {
        let conn = open_fk_conn(&path);
        conn.execute(
            "UPDATE conversation_scopes SET state = 'merged', merged_into_scope_hash = ?1 WHERE scope_hash = ?2",
            params![
                chain_hashes[MAX_SCOPE_MERGE_HOPS + 1],
                chain_hashes[MAX_SCOPE_MERGE_HOPS]
            ],
        )
        .expect("seed 9th merge hop");
    }

    // Starting at index 1 reaches index 9 in 8 hops.
    let resolved_ok = store
        .read(|r| conversation_scopes::resolve_merge_target(r, "default", &chain_hashes[1]))
        .unwrap();
    assert_eq!(resolved_ok.hops, MAX_SCOPE_MERGE_HOPS);
    assert!(!resolved_ok.hop_limit_reached);
    assert_eq!(
        resolved_ok.terminal.map(|s| s.scope_hash),
        Some(chain_hashes[MAX_SCOPE_MERGE_HOPS + 1].clone())
    );

    // Starting at index 0 requires 9 hops -> stopped at MAX_SCOPE_MERGE_HOPS.
    let resolved_limit = store
        .read(|r| conversation_scopes::resolve_merge_target(r, "default", &chain_hashes[0]))
        .unwrap();
    assert!(resolved_limit.hop_limit_reached);
    assert_eq!(resolved_limit.terminal, None);

    // 2-node cycle A <-> B detected cleanly.
    store
        .write(|w| {
            conversation_scopes::merge_into(w, "default", &sa.scope_hash, &sb.scope_hash, 300)
        })
        .unwrap();
    {
        let conn = open_fk_conn(&path);
        conn.execute(
            "UPDATE conversation_scopes SET state = 'merged', merged_into_scope_hash = ?1 WHERE scope_hash = ?2",
            params![sa.scope_hash, sb.scope_hash],
        )
        .expect("create 2-node merge cycle");
    }
    let cyc = store
        .read(|r| conversation_scopes::resolve_merge_target(r, "default", &sa.scope_hash))
        .unwrap();
    assert!(cyc.cycle_detected);
    assert_eq!(cyc.terminal, None);
}

#[test]
fn chan_messages_root_id_persists_and_queries_by_index() {
    let (_dir, _path, store) = setup_store_with_seed();
    let empty = serde_json::json!([]);

    let (id1, id2, id_other_root, id_no_root, id_other_space) = store
        .write(|w| {
            let id1 = ingress::insert(
                w,
                &NewInbound {
                    ws: "default",
                    space_id: "spc_1",
                    external_id: "ext_r1",
                    thread_key: None,
                    reply_to: Some("ext_parent_1"),
                    root_id: Some("om_root_tree"),
                    sender_account_id: None,
                    sender_party_id: None,
                    text: "first reply",
                    attachments: &empty,
                    mentions: &empty,
                    created: 100,
                    content_key: None,
                    fallback_from: None,
                    history: None,
                    seen_by: 1,
                },
            )?
            .unwrap();
            let id2 = ingress::insert(
                w,
                &NewInbound {
                    ws: "default",
                    space_id: "spc_1",
                    external_id: "ext_r2",
                    thread_key: None,
                    reply_to: Some("ext_r1"),
                    root_id: Some("om_root_tree"),
                    sender_account_id: None,
                    sender_party_id: None,
                    text: "second reply",
                    attachments: &empty,
                    mentions: &empty,
                    created: 200,
                    content_key: None,
                    fallback_from: None,
                    history: None,
                    seen_by: 1,
                },
            )?
            .unwrap();
            let id_other_root = ingress::insert(
                w,
                &NewInbound {
                    ws: "default",
                    space_id: "spc_1",
                    external_id: "ext_r3",
                    thread_key: None,
                    reply_to: None,
                    root_id: Some("om_other_tree"),
                    sender_account_id: None,
                    sender_party_id: None,
                    text: "other root",
                    attachments: &empty,
                    mentions: &empty,
                    created: 150,
                    content_key: None,
                    fallback_from: None,
                    history: None,
                    seen_by: 1,
                },
            )?
            .unwrap();
            let id_no_root = ingress::insert(
                w,
                &NewInbound {
                    ws: "default",
                    space_id: "spc_1",
                    external_id: "ext_top",
                    thread_key: None,
                    reply_to: None,
                    root_id: None,
                    sender_account_id: None,
                    sender_party_id: None,
                    text: "top level",
                    attachments: &empty,
                    mentions: &empty,
                    created: 50,
                    content_key: None,
                    fallback_from: None,
                    history: None,
                    seen_by: 1,
                },
            )?
            .unwrap();
            let id_other_space = ingress::insert(
                w,
                &NewInbound {
                    ws: "default",
                    space_id: "spc_2",
                    external_id: "ext_r_spc2",
                    thread_key: None,
                    reply_to: None,
                    root_id: Some("om_root_tree"),
                    sender_account_id: None,
                    sender_party_id: None,
                    text: "other space",
                    attachments: &empty,
                    mentions: &empty,
                    created: 120,
                    content_key: None,
                    fallback_from: None,
                    history: None,
                    seen_by: 1,
                },
            )?
            .unwrap();
            Ok::<_, StoreError>((id1, id2, id_other_root, id_no_root, id_other_space))
        })
        .expect("insert chan_messages");

    store
        .read(|r| {
            assert_eq!(
                ingress::root_id_of(r, "spc_1", &id1)?.as_deref(),
                Some("om_root_tree")
            );
            assert_eq!(ingress::root_id_of(r, "spc_1", &id_no_root)?, None);
            assert_eq!(ingress::root_id_of(r, "spc_2", &id1)?, None);
            assert_eq!(
                ingress::list_ids_by_root(r, "spc_1", "om_root_tree", 10)?,
                vec![id1.clone(), id2.clone()]
            );
            assert_eq!(
                ingress::list_ids_by_root(r, "spc_1", "om_root_tree", 1)?,
                vec![id1.clone()]
            );
            assert_eq!(
                ingress::list_ids_by_root(r, "spc_1", "om_other_tree", 10)?,
                vec![id_other_root]
            );
            assert_eq!(
                ingress::list_ids_by_root(r, "spc_2", "om_root_tree", 10)?,
                vec![id_other_space]
            );
            Ok::<_, StoreError>(())
        })
        .expect("query root_id");
}

#[test]
fn explain_query_plan_all_new_queries_use_indexes() {
    let (_dir, path, store) = setup_store_with_seed();
    let empty = serde_json::json!([]);

    let target_ref = ConversationScopeRef::im_topic("default", "spc_1", "omt_explain_hot");
    let target_hash = scope_hash(&target_ref).unwrap();
    let merge_ref = ConversationScopeRef::web_topic("default", "web_explain_merge_dest");
    let merge_hash = scope_hash(&merge_ref).unwrap();
    let trim_ref = ConversationScopeRef::web_topic("default", "web_explain_trim");
    let trim_hash = scope_hash(&trim_ref).unwrap();
    let overflow_ref = ConversationScopeRef::web_topic("default", "web_explain_overflow");
    let overflow_hash = scope_hash(&overflow_ref).unwrap();

    // Seed 500 mixed-status turns and realistic noise rows across all PR 1 tables.
    let (
        merged_noise_hash,
        open_noise_hash,
        queued_turn_id,
        running_task_id,
        t1_id,
        overflow_task_id,
        sample_msg_id,
    ) = store
        .write(|w| {
            conversation_scopes::open_or_get(
                w,
                &OpenScope {
                    scope_ref: &merge_ref,
                    title: Some("Merge Dest"),
                    connection_id: None,
                    owner_user_id: "u_owner",
                    parent_scope_hash: None,
                    tool_scope: None,
                    now_ms: 1000,
                },
            )?;
            conversation_scopes::open_or_get(
                w,
                &OpenScope {
                    scope_ref: &target_ref,
                    title: Some("Hot Scope"),
                    connection_id: Some("conn_1"),
                    owner_user_id: "u_owner",
                    parent_scope_hash: None,
                    tool_scope: Some(&sample_tool_scope("spc_1")),
                    now_ms: 1000,
                },
            )?;
            conversation_scopes::open_or_get(
                w,
                &OpenScope {
                    scope_ref: &trim_ref,
                    title: Some("Trim Scope"),
                    connection_id: None,
                    owner_user_id: "u_owner",
                    parent_scope_hash: None,
                    tool_scope: None,
                    now_ms: 1000,
                },
            )?;
            conversation_scopes::open_or_get(
                w,
                &OpenScope {
                    scope_ref: &overflow_ref,
                    title: Some("Overflow Scope"),
                    connection_id: None,
                    owner_user_id: "u_owner",
                    parent_scope_hash: None,
                    tool_scope: None,
                    now_ms: 1000,
                },
            )?;
            conversation_scopes::set_active_session(
                w,
                "default",
                &target_hash,
                Some("sess_1"),
                1001,
            )?;
            conversation_scopes::set_active_item(w, "default", &target_hash, Some("it_1"), 1002)?;

            let mut merged_noise_hash = String::new();
            let mut open_noise_hash = String::new();
            for i in 0..60usize {
                let noise_ref =
                    ConversationScopeRef::web_topic("default", format!("noise_matter_{i}"));
                let nh = conversation_scopes::open_or_get(
                    w,
                    &OpenScope {
                        scope_ref: &noise_ref,
                        title: None,
                        connection_id: None,
                        owner_user_id: "u_owner",
                        parent_scope_hash: None,
                        tool_scope: None,
                        now_ms: 500 + i as i64,
                    },
                )?
                .scope
                .scope_hash;
                if i < 5 {
                    conversation_scopes::merge_into(
                        w,
                        "default",
                        &nh,
                        &merge_hash,
                        600 + i as i64,
                    )?;
                    if i == 0 {
                        merged_noise_hash = nh;
                    }
                } else if i < 20 {
                    conversation_scopes::set_state(
                        w,
                        "default",
                        &nh,
                        ScopeState::Closed,
                        600 + i as i64,
                    )?;
                } else if i == 20 {
                    open_noise_hash = nh;
                }
            }

            for i in 0..MAX_SCOPE_MUTATION_HASHES {
                let mh = mutation_hash(&trim_hash, &format!("mh_trim_{i}")).unwrap();
                conversation_scopes::record_mutation(
                    w,
                    "default",
                    &trim_hash,
                    &mh,
                    700 + i as i64,
                )?;
            }

            for i in 0..45usize {
                let mh = mutation_hash(&target_hash, &format!("mh_noise_{i}")).unwrap();
                conversation_scopes::record_mutation(
                    w,
                    "default",
                    &target_hash,
                    &mh,
                    700 + i as i64,
                )?;
                conversation_scopes::record_foreground_knowledge(
                    w,
                    "default",
                    &target_hash,
                    0,
                    &mk_knowledge(i, Level::Conclusion, "private", Some(i as i64)),
                    950 + i as i64,
                )?;
            }

            let mut queued_turn_id = String::new();
            for i in 0..500usize {
                let turn = conversation_scopes::enqueue_turn(
                    w,
                    "default",
                    &NewScopeTurn {
                        scope_hash: &target_hash,
                        generation: 0,
                        turn_seq: None,
                        trigger_message_id: &format!("trig_noise_{i}"),
                        trigger_external_id: None,
                        route_kind: TurnRouteKind::Answer,
                        target_item_id: None,
                        reaction_emoji: None,
                        now_ms: 800 + i as i64,
                    },
                )?;
                if i == 0 {
                    queued_turn_id = turn.id;
                } else if (3..=5).contains(&i) {
                    conversation_scopes::update_turn_status(
                        w,
                        "default",
                        &turn.id,
                        TurnStatus::Running,
                        None,
                        None,
                    )?;
                } else if i > 5 {
                    conversation_scopes::update_turn_status(
                        w,
                        "default",
                        &turn.id,
                        TurnStatus::Delivered,
                        None,
                        Some(900 + i as i64),
                    )?;
                }
            }

            let mut running_task_id = String::new();
            for i in 0..60usize {
                let nt = conversation_scopes::create_task(
                    w,
                    "default",
                    &NewScopeTask {
                        scope_hash: &target_hash,
                        generation: 0,
                        task_kind: ScopeTaskKind::Research,
                        item_id: None,
                        session_id: Some("sess_1"),
                        ref_code: &format!("refnoise{i:04}"),
                        origin: ScopeTaskOrigin::Auto,
                        title: "Noise task",
                        workspace_key: None,
                        trigger_message_id: &format!("trig_noise_{i}"),
                        trigger_external_id: None,
                        now_ms: 960 + i as i64,
                    },
                )?;
                if i == 0 {
                    running_task_id = nt.id;
                } else if i >= 3 {
                    conversation_scopes::update_task_status(
                        w,
                        "default",
                        &nt.id,
                        ScopeTaskStatus::Completed,
                        Some(970 + i as i64),
                        970 + i as i64,
                    )?;
                }
            }

            let t1 = conversation_scopes::create_task(
                w,
                "default",
                &NewScopeTask {
                    scope_hash: &target_hash,
                    generation: 0,
                    task_kind: ScopeTaskKind::Item,
                    item_id: Some("it_1"),
                    session_id: None,
                    ref_code: "explaintask1",
                    origin: ScopeTaskOrigin::Explicit,
                    title: "Explain running task",
                    workspace_key: Some("node-e:/srv/e"),
                    trigger_message_id: "trig_noise_0",
                    trigger_external_id: None,
                    now_ms: 1100,
                },
            )?;
            conversation_scopes::record_task_knowledge(
                w,
                "default",
                &t1.id,
                &mk_knowledge(999, Level::Never, "private", None),
                1101,
            )?;

            conversation_scopes::create_task(
                w,
                "default",
                &NewScopeTask {
                    scope_hash: &overflow_hash,
                    generation: 0,
                    task_kind: ScopeTaskKind::Research,
                    item_id: None,
                    session_id: Some("sess_2"),
                    ref_code: "overflowfg01",
                    origin: ScopeTaskOrigin::Auto,
                    title: "Overflow propagation target",
                    workspace_key: None,
                    trigger_message_id: "trig_over_fg",
                    trigger_external_id: None,
                    now_ms: 1110,
                },
            )?;
            let overflow_task = conversation_scopes::create_task(
                w,
                "default",
                &NewScopeTask {
                    scope_hash: &overflow_hash,
                    generation: 0,
                    task_kind: ScopeTaskKind::Research,
                    item_id: None,
                    session_id: Some("sess_2"),
                    ref_code: "overflowtk01",
                    origin: ScopeTaskOrigin::Auto,
                    title: "Overflow task knowledge target",
                    workspace_key: None,
                    trigger_message_id: "trig_over_tk",
                    trigger_external_id: None,
                    now_ms: 1111,
                },
            )?;
            for k in 0..MAX_KNOWLEDGE_RECORDS_PER_GENERATION {
                conversation_scopes::record_foreground_knowledge(
                    w,
                    "default",
                    &overflow_hash,
                    0,
                    &mk_knowledge(10_000 + k, Level::Never, "private", None),
                    1200 + k as i64,
                )?;
                conversation_scopes::record_task_knowledge(
                    w,
                    "default",
                    &overflow_task.id,
                    &mk_knowledge(20_000 + k, Level::Never, "private", None),
                    1500 + k as i64,
                )?;
            }

            let mut sample_msg_id = String::new();
            for i in 0..100usize {
                let inserted_id = ingress::insert(
                    w,
                    &NewInbound {
                        ws: "default",
                        space_id: "spc_1",
                        external_id: &format!("ext_noise_{i}"),
                        thread_key: None,
                        reply_to: None,
                        root_id: (i % 3 == 0).then_some("om_root_explain"),
                        sender_account_id: None,
                        sender_party_id: None,
                        text: "noise message",
                        attachments: &empty,
                        mentions: &empty,
                        created: 100 + i as i64,
                        content_key: None,
                        fallback_from: None,
                        history: None,
                        seen_by: 1,
                    },
                )?
                .expect("inserted noise message");
                if i == 0 {
                    sample_msg_id = inserted_id;
                }
            }

            Ok::<_, StoreError>((
                merged_noise_hash,
                open_noise_hash,
                queued_turn_id,
                running_task_id,
                t1.id,
                overflow_task.id,
                sample_msg_id,
            ))
        })
        .expect("seed EXPLAIN dataset");

    drop(store);
    {
        let conn = open_fk_conn(&path);
        conn.execute_batch("ANALYZE;")
            .expect("run ANALYZE for realistic query plans");
    }
    let store = Store::open(&path, NoPublisher).expect("reopen store after ANALYZE");

    println!("RUSQLITE_VERSION={}", rusqlite::version());

    let mut checked = 0usize;
    let mut failures = Vec::new();
    let mut partial_index_sqls: Vec<(&'static str, String, &'static str)> = Vec::new();

    let mut record_plans = |label: &'static str, plans: Vec<CapturedQueryPlan>| {
        let query_plans: Vec<CapturedQueryPlan> = plans
            .into_iter()
            .filter(|p| {
                !p.sql
                    .trim_start()
                    .to_ascii_uppercase()
                    .starts_with("INSERT ")
            })
            .collect();
        let total = query_plans.len();
        for (idx, plan) in query_plans.into_iter().enumerate() {
            let name = if total == 1 {
                label.to_owned()
            } else {
                format!("{label}#{idx}")
            };
            let joined = plan.details.join(" ; ");
            println!(
                "EXPLAIN_SUMMARY | {name} | op={} | params={} | {joined}",
                plan.op, plan.param_count
            );
            let has_search = plan.details.iter().any(|d| d.contains("SEARCH "));
            let has_scan = plan.details.iter().any(|d| d.starts_with("SCAN "));
            if plan.details.is_empty() || !has_search || has_scan {
                failures.push(format!(
                    "{name}: expected indexed SEARCH without full table SCAN, got {:?} for SQL: {}",
                    plan.details, plan.sql
                ));
            }
            checked += 1;
        }
    };

    let mh_existing = mutation_hash(&target_hash, "mh_noise_0").unwrap();
    let (_, plans) = explain_read(&path, |r| {
        conversation_scopes::get(r, "default", &target_hash)
    })
    .expect("scopes.get");
    record_plans("scopes.get", plans);
    let (_, plans) = explain_read(&path, |r| conversation_scopes::get_by_ref(r, &target_ref))
        .expect("scopes.get_by_ref");
    record_plans("scopes.get_by_ref", plans);
    let (_, plans) = explain_read(&path, |r| {
        conversation_scopes::get_by_active_session(r, "default", "sess_1")
    })
    .expect("scopes.get_by_active_session");
    record_plans("scopes.get_by_active_session", plans);
    let (_, plans) = explain_read(&path, |r| {
        conversation_scopes::get_by_active_item(r, "default", "it_1")
    })
    .expect("scopes.get_by_active_item");
    record_plans("scopes.get_by_active_item", plans);
    let (_, plans) = explain_read(&path, |r| {
        conversation_scopes::list_idle_open(r, "default", 999, 50)
    })
    .expect("scopes.list_idle_open");
    record_plans("scopes.list_idle_open", plans);
    let (_, plans) = explain_read(&path, |r| {
        conversation_scopes::list_merged_into(r, "default", &merge_hash, 50)
    })
    .expect("scopes.list_merged_into");
    record_plans("scopes.list_merged_into", plans);
    let (_, plans) = explain_read(&path, |r| {
        conversation_scopes::resolve_merge_target(r, "default", &merged_noise_hash)
    })
    .expect("scopes.resolve_merge_target");
    record_plans("scopes.resolve_merge_target", plans);

    let (_, plans) = explain_read(&path, |r| {
        conversation_scopes::has_mutation(r, "default", &target_hash, &mh_existing)
    })
    .expect("mutations.has_mutation");
    record_plans("mutations.has_mutation", plans);
    let (_, plans) = explain_read(&path, |r| {
        conversation_scopes::list_mutations(r, "default", &target_hash)
    })
    .expect("mutations.list_mutations");
    record_plans("mutations.list_mutations", plans);
    let (_, plans) = explain_read(&path, |r| {
        conversation_scopes::count_mutations(r, "default", &target_hash)
    })
    .expect("mutations.count_mutations");
    record_plans("mutations.count_mutations", plans);

    let (_, plans) = explain_read(&path, |r| {
        conversation_scopes::get_turn(r, "default", &queued_turn_id)
    })
    .expect("turns.get_turn");
    record_plans("turns.get_turn", plans);

    let (_, plans) = explain_read(&path, |r| {
        conversation_scopes::get_active_turn_by_trigger(r, "default", &target_hash, "trig_noise_0")
    })
    .expect("turns.get_active_turn_by_trigger");
    if let Some(p) = plans.first() {
        partial_index_sqls.push((
            "turns.get_active_turn_by_trigger",
            p.sql.clone(),
            "status <> 'reclassified'",
        ));
    }
    record_plans("turns.get_active_turn_by_trigger", plans);

    let (_, plans) = explain_read(&path, |r| {
        conversation_scopes::list_turns_by_scope_status(
            r,
            "default",
            &target_hash,
            TurnStatus::Queued,
            None,
            50,
        )
    })
    .expect("turns.list_turns_by_scope_status");
    record_plans("turns.list_turns_by_scope_status", plans);

    let (_, plans) = explain_read(&path, |r| {
        conversation_scopes::list_pending_turns_in_workspace(r, "default", None, 50)
    })
    .expect("turns.list_pending_turns_in_workspace");
    if let Some(p) = plans.first() {
        partial_index_sqls.push((
            "turns.list_pending_turns_in_workspace",
            p.sql.clone(),
            "status IN ('queued', 'running')",
        ));
    }
    record_plans("turns.list_pending_turns_in_workspace", plans);

    let (_, plans) = explain_read(&path, |r| {
        conversation_scopes::list_turns_by_trigger_message(r, "default", "trig_noise_0", 50)
    })
    .expect("turns.list_turns_by_trigger_message");
    record_plans("turns.list_turns_by_trigger_message", plans);

    let (_, plans) = explain_read(&path, |r| {
        conversation_scopes::get_task(r, "default", &t1_id)
    })
    .expect("tasks.get_task");
    record_plans("tasks.get_task", plans);
    let (_, plans) = explain_read(&path, |r| {
        conversation_scopes::get_task_by_ref(r, "default", &target_hash, "explaintask1")
    })
    .expect("tasks.get_task_by_ref");
    record_plans("tasks.get_task_by_ref", plans);
    let (_, plans) = explain_read(&path, |r| {
        conversation_scopes::get_task_by_item(r, "default", "it_1")
    })
    .expect("tasks.get_task_by_item");
    record_plans("tasks.get_task_by_item", plans);

    let (_, plans) = explain_read(&path, |r| {
        conversation_scopes::get_running_task_by_workspace_key(r, "default", "node-e:/srv/e")
    })
    .expect("tasks.get_running_by_workspace_key");
    if let Some(p) = plans.first() {
        partial_index_sqls.push((
            "tasks.get_running_by_workspace_key",
            p.sql.clone(),
            "status = 'running'",
        ));
    }
    record_plans("tasks.get_running_by_workspace_key", plans);

    let (_, plans) = explain_read(&path, |r| {
        conversation_scopes::list_tasks_by_scope_status(
            r,
            "default",
            &target_hash,
            ScopeTaskStatus::Running,
            50,
        )
    })
    .expect("tasks.list_tasks_by_scope_status");
    record_plans("tasks.list_tasks_by_scope_status", plans);

    let (_, plans) = explain_read(&path, |r| {
        conversation_scopes::list_running_tasks_in_workspace(r, "default", 50)
    })
    .expect("tasks.list_running_tasks_in_workspace");
    if let Some(p) = plans.first() {
        partial_index_sqls.push((
            "tasks.list_running_tasks_in_workspace",
            p.sql.clone(),
            "status = 'running'",
        ));
    }
    record_plans("tasks.list_running_tasks_in_workspace", plans);

    let (_, plans) = explain_read(&path, |r| {
        conversation_scopes::list_foreground_knowledge(r, "default", &target_hash, 0)
    })
    .expect("knowledge.list_foreground");
    record_plans("knowledge.list_foreground", plans);
    let (_, plans) = explain_read(&path, |r| {
        conversation_scopes::list_task_knowledge(r, "default", &t1_id)
    })
    .expect("knowledge.list_task");
    record_plans("knowledge.list_task", plans);
    let (_, plans) = explain_read(&path, |r| {
        conversation_scopes::list_effective_task_knowledge(r, "default", &t1_id)
    })
    .expect("knowledge.list_effective_task");
    record_plans("knowledge.list_effective_task", plans);

    let (_, plans) = explain_read(&path, |r| ingress::root_id_of(r, "spc_1", &sample_msg_id))
        .expect("chan_messages.root_id_of");
    record_plans("chan_messages.root_id_of", plans);
    let (_, plans) = explain_read(&path, |r| {
        ingress::list_ids_by_root(r, "spc_1", "om_root_explain", 20)
    })
    .expect("chan_messages.list_ids_by_root");
    record_plans("chan_messages.list_ids_by_root", plans);

    // Rolled-back writes: real sea-query SELECT/UPDATE/DELETE statements under write lock.
    let (_, plans) = explain_write_rollback(&store, |w| {
        conversation_scopes::open_or_get(
            w,
            &OpenScope {
                scope_ref: &target_ref,
                title: Some("Hot Scope"),
                connection_id: Some("conn_1"),
                owner_user_id: "u_owner",
                parent_scope_hash: None,
                tool_scope: None,
                now_ms: 2000,
            },
        )
    })
    .expect("scopes.open_or_get_existing");
    record_plans("scopes.open_or_get_existing", plans);

    let (_, plans) = explain_write_rollback(&store, |w| {
        conversation_scopes::touch_activity(w, "default", &target_hash, 2001)
    })
    .expect("scopes.touch_activity");
    record_plans("scopes.touch_activity", plans);

    let (_, plans) = explain_write_rollback(&store, |w| {
        conversation_scopes::set_active_session(w, "default", &target_hash, Some("sess_2"), 2002)
    })
    .expect("scopes.set_active_session");
    record_plans("scopes.set_active_session", plans);

    let (_, plans) = explain_write_rollback(&store, |w| {
        conversation_scopes::set_active_item(w, "default", &target_hash, Some("it_2"), 2003)
    })
    .expect("scopes.set_active_item");
    record_plans("scopes.set_active_item", plans);

    let (_, plans) = explain_write_rollback(&store, |w| {
        conversation_scopes::set_tool_scope(w, "default", &target_hash, None, 2004)
    })
    .expect("scopes.set_tool_scope");
    record_plans("scopes.set_tool_scope", plans);

    let (_, plans) = explain_write_rollback(&store, |w| {
        conversation_scopes::set_state(w, "default", &target_hash, ScopeState::Closed, 2005)
    })
    .expect("scopes.set_state");
    record_plans("scopes.set_state", plans);

    let (_, plans) = explain_write_rollback(&store, |w| {
        conversation_scopes::merge_into(w, "default", &open_noise_hash, &merge_hash, 2006)
    })
    .expect("scopes.merge_into");
    record_plans("scopes.merge_into", plans);

    let mh_trim_new = mutation_hash(&trim_hash, "mh_trim_new").unwrap();
    let (_, plans) = explain_write_rollback(&store, |w| {
        conversation_scopes::record_mutation(w, "default", &trim_hash, &mh_trim_new, 2007)
    })
    .expect("mutations.record_mutation_trim");
    record_plans("mutations.record_mutation_trim", plans);

    let mh_reset = mutation_hash(&target_hash, "mh_explain_reset").unwrap();
    let (_, plans) = explain_write_rollback(&store, |w| {
        conversation_scopes::reset_generation(
            w,
            "default",
            &ResetGeneration {
                scope_hash: &target_hash,
                mutation_hash: &mh_reset,
                suffix_tail: "550e8400-e29b-41d4-a716-446655440006",
                now_ms: 2008,
            },
        )
    })
    .expect("scopes.reset_generation");
    record_plans("scopes.reset_generation", plans);

    let (_, plans) = explain_write_rollback(&store, |w| {
        conversation_scopes::enqueue_turn(
            w,
            "default",
            &NewScopeTurn {
                scope_hash: &target_hash,
                generation: 0,
                turn_seq: None,
                trigger_message_id: "trig_explain_new",
                trigger_external_id: None,
                route_kind: TurnRouteKind::Answer,
                target_item_id: None,
                reaction_emoji: None,
                now_ms: 2009,
            },
        )
    })
    .expect("turns.enqueue_turn_auto_seq");
    record_plans("turns.enqueue_turn_auto_seq", plans);

    let (_, plans) = explain_write_rollback(&store, |w| {
        conversation_scopes::update_turn_status(
            w,
            "default",
            &queued_turn_id,
            TurnStatus::Running,
            None,
            None,
        )
    })
    .expect("turns.update_turn_status");
    record_plans("turns.update_turn_status", plans);

    let (_, plans) = explain_write_rollback(&store, |w| {
        conversation_scopes::record_turn_send(
            w,
            "default",
            &queued_turn_id,
            0,
            true,
            false,
            Some(2010),
        )
    })
    .expect("turns.record_turn_send");
    record_plans("turns.record_turn_send", plans);

    let (_, plans) = explain_write_rollback(&store, |w| {
        conversation_scopes::set_turn_reaction(w, "default", &queued_turn_id, Some("👀"))
    })
    .expect("turns.set_turn_reaction");
    record_plans("turns.set_turn_reaction", plans);

    let (_, plans) = explain_write_rollback(&store, |w| {
        conversation_scopes::update_task_status(
            w,
            "default",
            &running_task_id,
            ScopeTaskStatus::Completed,
            Some(2011),
            2011,
        )
    })
    .expect("tasks.update_task_status");
    record_plans("tasks.update_task_status", plans);

    let (_, plans) = explain_write_rollback(&store, |w| {
        conversation_scopes::increment_task_milestone(w, "default", &running_task_id, 2012)
    })
    .expect("tasks.increment_task_milestone");
    record_plans("tasks.increment_task_milestone", plans);

    let (_, plans) = explain_write_rollback(&store, |w| {
        conversation_scopes::record_foreground_knowledge(
            w,
            "default",
            &target_hash,
            0,
            &mk_knowledge(30_000, Level::Conclusion, "private", None),
            2013,
        )
    })
    .expect("knowledge.record_foreground_insert");
    record_plans("knowledge.record_foreground_insert", plans);

    let (_, plans) = explain_write_rollback(&store, |w| {
        conversation_scopes::record_foreground_knowledge(
            w,
            "default",
            &overflow_hash,
            0,
            &mk_knowledge(30_001, Level::Never, "private", None),
            2014,
        )
    })
    .expect("knowledge.record_foreground_overflow");
    record_plans("knowledge.record_foreground_overflow", plans);

    let (_, plans) = explain_write_rollback(&store, |w| {
        conversation_scopes::record_task_knowledge(
            w,
            "default",
            &t1_id,
            &mk_knowledge(30_002, Level::Never, "private", None),
            2015,
        )
    })
    .expect("knowledge.record_task_insert");
    record_plans("knowledge.record_task_insert", plans);

    let (_, plans) = explain_write_rollback(&store, |w| {
        conversation_scopes::record_task_knowledge(
            w,
            "default",
            &overflow_task_id,
            &mk_knowledge(30_003, Level::Never, "private", None),
            2016,
        )
    })
    .expect("knowledge.record_task_overflow");
    record_plans("knowledge.record_task_overflow", plans);

    let (_, plans) = explain_write_rollback(&store, |w| {
        conversation_scopes::delete(w, "default", &target_hash)
    })
    .expect("scopes.delete");
    record_plans("scopes.delete", plans);

    for (name, sql, expected_literal) in &partial_index_sqls {
        if !sql.contains(expected_literal) {
            failures.push(format!(
                "{name}: expected literal partial-index predicate {expected_literal:?} in SQL, got {sql}"
            ));
        }
    }

    assert!(
        checked >= 28,
        "expected at least 28 checked non-INSERT query plans, got {checked}"
    );
    assert!(
        failures.is_empty(),
        "EXPLAIN QUERY PLAN / partial-index literal failures ({} of {checked} checked):\n{}",
        failures.len(),
        failures.join("\n")
    );
}

#[test]
fn m1_create_task_and_update_task_status_enforce_research_invariants() {
    let (_dir, path, store) = setup_store_with_seed();
    let scope_ref = ConversationScopeRef::im_topic("default", "spc_1", "omt_m1_test");
    let sh = store
        .write(|w| {
            conversation_scopes::open_or_get(
                w,
                &OpenScope {
                    scope_ref: &scope_ref,
                    title: Some("M1 test scope"),
                    connection_id: Some("conn_1"),
                    owner_user_id: "u_owner",
                    parent_scope_hash: None,
                    tool_scope: None,
                    now_ms: 100,
                },
            )
        })
        .expect("open m1 scope")
        .scope
        .scope_hash;

    // Negative create_task contract cases (N2.1 + N2.3).
    let (rt_orphan, rt_keep, it_task) = store
        .write(|w| {
            let err_research_no_sess = conversation_scopes::create_task(
                w,
                "default",
                &NewScopeTask {
                    scope_hash: &sh,
                    generation: 0,
                    task_kind: ScopeTaskKind::Research,
                    item_id: None,
                    session_id: None,
                    ref_code: "m1badnosess1",
                    origin: ScopeTaskOrigin::Auto,
                    title: "Missing session",
                    workspace_key: None,
                    trigger_message_id: "cm_m1_bad_1",
                    trigger_external_id: None,
                    now_ms: 101,
                },
            );
            assert!(
                matches!(err_research_no_sess, Err(StoreError::Rejected(_))),
                "Research without session_id must be Rejected, got {err_research_no_sess:?}"
            );

            let err_research_with_item = conversation_scopes::create_task(
                w,
                "default",
                &NewScopeTask {
                    scope_hash: &sh,
                    generation: 0,
                    task_kind: ScopeTaskKind::Research,
                    item_id: Some("it_1"),
                    session_id: Some("sess_1"),
                    ref_code: "m1baditem001",
                    origin: ScopeTaskOrigin::Auto,
                    title: "Stray item_id",
                    workspace_key: None,
                    trigger_message_id: "cm_m1_bad_2",
                    trigger_external_id: None,
                    now_ms: 102,
                },
            );
            assert!(
                matches!(err_research_with_item, Err(StoreError::Rejected(_))),
                "Research with item_id must be Rejected, got {err_research_with_item:?}"
            );

            let err_research_with_ws = conversation_scopes::create_task(
                w,
                "default",
                &NewScopeTask {
                    scope_hash: &sh,
                    generation: 0,
                    task_kind: ScopeTaskKind::Research,
                    item_id: None,
                    session_id: Some("sess_1"),
                    ref_code: "m1badwskey01",
                    origin: ScopeTaskOrigin::Auto,
                    title: "Stray workspace_key",
                    workspace_key: Some("node-1:/repo/a"),
                    trigger_message_id: "cm_m1_bad_3",
                    trigger_external_id: None,
                    now_ms: 103,
                },
            );
            assert!(
                matches!(err_research_with_ws, Err(StoreError::Rejected(_))),
                "Research with workspace_key must be Rejected, got {err_research_with_ws:?}"
            );

            let err_item_no_id = conversation_scopes::create_task(
                w,
                "default",
                &NewScopeTask {
                    scope_hash: &sh,
                    generation: 0,
                    task_kind: ScopeTaskKind::Item,
                    item_id: None,
                    session_id: None,
                    ref_code: "m1itemnoid01",
                    origin: ScopeTaskOrigin::Explicit,
                    title: "Item without item_id",
                    workspace_key: None,
                    trigger_message_id: "cm_m1_bad_4",
                    trigger_external_id: None,
                    now_ms: 104,
                },
            );
            assert!(
                matches!(err_item_no_id, Err(StoreError::Rejected(_))),
                "Item without item_id must be Rejected, got {err_item_no_id:?}"
            );

            let missing_update = conversation_scopes::update_task_status(
                w,
                "default",
                "csk_missing",
                ScopeTaskStatus::Running,
                None,
                105,
            )?;
            assert!(
                !missing_update,
                "updating nonexistent task should return Ok(false)"
            );

            let rt_orphan = conversation_scopes::create_task(
                w,
                "default",
                &NewScopeTask {
                    scope_hash: &sh,
                    generation: 0,
                    task_kind: ScopeTaskKind::Research,
                    item_id: None,
                    session_id: Some("sess_1"),
                    ref_code: "m1rtorphan01",
                    origin: ScopeTaskOrigin::Auto,
                    title: "Orphaned research",
                    workspace_key: None,
                    trigger_message_id: "cm_m1_ok_1",
                    trigger_external_id: None,
                    now_ms: 110,
                },
            )?;
            let rt_keep = conversation_scopes::create_task(
                w,
                "default",
                &NewScopeTask {
                    scope_hash: &sh,
                    generation: 0,
                    task_kind: ScopeTaskKind::Research,
                    item_id: None,
                    session_id: Some("sess_2"),
                    ref_code: "m1rtkeep0001",
                    origin: ScopeTaskOrigin::Auto,
                    title: "Session-backed research",
                    workspace_key: None,
                    trigger_message_id: "cm_m1_ok_2",
                    trigger_external_id: None,
                    now_ms: 111,
                },
            )?;
            let it_task = conversation_scopes::create_task(
                w,
                "default",
                &NewScopeTask {
                    scope_hash: &sh,
                    generation: 0,
                    task_kind: ScopeTaskKind::Item,
                    item_id: Some("it_1"),
                    session_id: None,
                    ref_code: "m1itemok0001",
                    origin: ScopeTaskOrigin::Explicit,
                    title: "Item task without session",
                    workspace_key: None,
                    trigger_message_id: "cm_m1_ok_3",
                    trigger_external_id: None,
                    now_ms: 112,
                },
            )?;
            Ok::<_, StoreError>((rt_orphan, rt_keep, it_task))
        })
        .expect("seed valid tasks and negative create_task checks");

    {
        let conn = open_fk_conn(&path);
        conn.execute("DELETE FROM sessions WHERE id = 'sess_1'", [])
            .expect("delete sess_1 to null out rt_orphan.session_id");
    }

    store
        .write(|w| {
            let orphaned = conversation_scopes::update_task_status(
                w, "default",
                &rt_orphan.id,
                ScopeTaskStatus::Orphaned,
                None,
                200,
            )?;
            assert!(orphaned, "marking research task Orphaned must succeed");

            let reactivate_err = conversation_scopes::update_task_status(
                w, "default",
                &rt_orphan.id,
                ScopeTaskStatus::Running,
                None,
                201,
            );
            assert!(
                matches!(reactivate_err, Err(StoreError::Rejected(_))),
                "reactivating session-less research task to Running must be Rejected, got {reactivate_err:?}"
            );

            let still_orphaned = conversation_scopes::get_task(w, "default", &rt_orphan.id)?
                .expect("rt_orphan still present");
            assert_eq!(still_orphaned.status, ScopeTaskStatus::Orphaned);
            assert_eq!(still_orphaned.session_id, None);

            assert!(conversation_scopes::update_task_status(
                w, "default",
                &rt_keep.id,
                ScopeTaskStatus::Failed,
                None,
                202,
            )?);
            assert!(
                conversation_scopes::update_task_status(
                    w, "default",
                    &rt_keep.id,
                    ScopeTaskStatus::Running,
                    None,
                    203,
                )?,
                "session-backed research task can transition back to Running"
            );

            assert!(conversation_scopes::update_task_status(
                w, "default",
                &it_task.id,
                ScopeTaskStatus::Failed,
                None,
                204,
            )?);
            assert!(
                conversation_scopes::update_task_status(
                    w, "default",
                    &it_task.id,
                    ScopeTaskStatus::Running,
                    None,
                    205,
                )?,
                "item task without session_id can transition back to Running"
            );
            Ok::<_, StoreError>(())
        })
        .expect("verify update_task_status invariants");
}

#[test]
fn m2_workspace_key_check_and_create_task_validation() {
    let (_dir_raw, _path_raw, conn) = setup_at_target_version();
    seed_core_entities(&conn);
    let raw_sh = seed_raw_scope(
        &conn,
        "default",
        "channel",
        "spc_1",
        "topic",
        "t_m2_raw",
        Some("conn_1"),
    );

    let bad_keys_sql = [
        "",
        "   ",
        "/repo/a",
        ":/repo/a",
        "   :/repo/a",
        "node-1:",
        "node-1:   ",
        "node-1:\t\r\n",
    ];
    for (idx, bad_key) in bad_keys_sql.iter().enumerate() {
        let res = conn.execute(
            "INSERT INTO conversation_scope_tasks(
                id, scope_hash, generation, task_kind, item_id, session_id, ref_code,
                origin, title, workspace_key, trigger_message_id, status, created_at, updated_at
            ) VALUES (?1, ?2, 0, 'item', 'it_1', NULL, ?3,
                      'explicit', 'Bad workspace key', ?4, ?5, 'running', 1000, 1000)",
            params![
                format!("csk_m2_bad_{idx}"),
                raw_sh,
                format!("m2badsql{idx:04}"),
                bad_key,
                format!("cm_m2_bad_{idx}"),
            ],
        );
        assert!(
            res.is_err(),
            "raw SQL INSERT with invalid workspace_key {bad_key:?} must fail CHECK constraint"
        );
    }

    let valid_sql_cases: [Option<&str>; 3] =
        [None, Some("node-1:/repo/a"), Some("node-1:C:\\repo\\a")];
    for (idx, good_key) in valid_sql_cases.iter().enumerate() {
        let id = format!("csk_m2_good_{idx}");
        conn.execute(
            "INSERT INTO conversation_scope_tasks(
                id, scope_hash, generation, task_kind, item_id, session_id, ref_code,
                origin, title, workspace_key, trigger_message_id, status, created_at, updated_at
            ) VALUES (?1, ?2, 0, 'item', 'it_1', NULL, ?3,
                      'explicit', 'Good workspace key', ?4, ?5, 'running', 1000, 1000)",
            params![
                id,
                raw_sh,
                format!("m2goodsq{idx:04}"),
                good_key,
                format!("cm_m2_good_{idx}"),
            ],
        )
        .unwrap_or_else(|e| panic!("expected raw SQL INSERT for {good_key:?} to succeed: {e}"));
        conn.execute(
            "DELETE FROM conversation_scope_tasks WHERE id = ?1",
            params![id],
        )
        .expect("cleanup good task row");
    }

    let (_dir, _path, store) = setup_store_with_seed();
    let scope_ref = ConversationScopeRef::im_topic("default", "spc_1", "omt_m2_store");
    let sh = store
        .write(|w| {
            conversation_scopes::open_or_get(
                w,
                &OpenScope {
                    scope_ref: &scope_ref,
                    title: Some("M2 store scope"),
                    connection_id: Some("conn_1"),
                    owner_user_id: "u_owner",
                    parent_scope_hash: None,
                    tool_scope: None,
                    now_ms: 100,
                },
            )
        })
        .expect("open m2 scope")
        .scope
        .scope_hash;

    let bad_keys_api = [
        "",
        "   ",
        "/repo/a",
        ":/repo/a",
        "   :/repo/a",
        "node-1:",
        "node-1:   ",
        "node-1:/repo\na",
        "nod\0_1:/repo/a",
    ];
    store
        .write(|w| {
            for (idx, bad_key) in bad_keys_api.iter().enumerate() {
                let err = conversation_scopes::create_task(
                    w, "default",
                    &NewScopeTask {
                        scope_hash: &sh,
                        generation: 0,
                        task_kind: ScopeTaskKind::Item,
                        item_id: Some("it_1"),
                        session_id: None,
                        ref_code: &format!("m2badapi{idx:04}"),
                        origin: ScopeTaskOrigin::Explicit,
                        title: "Invalid workspace key",
                        workspace_key: Some(bad_key),
                        trigger_message_id: &format!("cm_m2_api_bad_{idx}"),
                        trigger_external_id: None,
                        now_ms: 110 + idx as i64,
                    },
                );
                assert!(
                    matches!(err, Err(StoreError::Rejected(_))),
                    "create_task with invalid workspace_key {bad_key:?} must return Rejected, got {err:?}"
                );
            }

            let created = conversation_scopes::create_task(
                w, "default",
                &NewScopeTask {
                    scope_hash: &sh,
                    generation: 0,
                    task_kind: ScopeTaskKind::Item,
                    item_id: Some("it_1"),
                    session_id: None,
                    ref_code: "m2goodapi001",
                    origin: ScopeTaskOrigin::Explicit,
                    title: "Valid workspace key",
                    workspace_key: Some("node-1:/repo/a"),
                    trigger_message_id: "cm_m2_api_ok",
                    trigger_external_id: None,
                    now_ms: 200,
                },
            )?;
            assert_eq!(created.workspace_key.as_deref(), Some("node-1:/repo/a"));
            Ok::<_, StoreError>(())
        })
        .expect("verify create_task workspace_key validation");
}

#[test]
fn m3_reset_generation_rejects_active_merged_and_cancels_old_queued_turns() {
    let (_dir, path, store) = setup_store_with_seed();
    let src_ref = ConversationScopeRef::web_topic("default", "m3_src");
    let tgt_ref = ConversationScopeRef::web_topic("default", "m3_tgt");
    let other_ref = ConversationScopeRef::web_topic("default", "m3_other");
    let sibling_ref = ConversationScopeRef::web_topic("default", "m3_sibling");

    let (src_hash, tgt_hash, other_hash, sib_hash) = store
        .write(|w| {
            let src = conversation_scopes::open_or_get(
                w,
                &OpenScope {
                    scope_ref: &src_ref,
                    title: Some("M3 Src"),
                    connection_id: None,
                    owner_user_id: "u_owner",
                    parent_scope_hash: None,
                    tool_scope: None,
                    now_ms: 100,
                },
            )?
            .scope
            .scope_hash;
            let tgt = conversation_scopes::open_or_get(
                w,
                &OpenScope {
                    scope_ref: &tgt_ref,
                    title: Some("M3 Tgt"),
                    connection_id: None,
                    owner_user_id: "u_owner",
                    parent_scope_hash: None,
                    tool_scope: None,
                    now_ms: 101,
                },
            )?
            .scope
            .scope_hash;
            let other = conversation_scopes::open_or_get(
                w,
                &OpenScope {
                    scope_ref: &other_ref,
                    title: Some("M3 Other"),
                    connection_id: None,
                    owner_user_id: "u_owner",
                    parent_scope_hash: None,
                    tool_scope: None,
                    now_ms: 102,
                },
            )?
            .scope
            .scope_hash;
            let sibling = conversation_scopes::open_or_get(
                w,
                &OpenScope {
                    scope_ref: &sibling_ref,
                    title: Some("M3 Sibling"),
                    connection_id: None,
                    owner_user_id: "u_owner",
                    parent_scope_hash: None,
                    tool_scope: None,
                    now_ms: 103,
                },
            )?
            .scope
            .scope_hash;
            Ok::<_, StoreError>((src, tgt, other, sibling))
        })
        .expect("open m3 scopes");

    let m_before_merge = mutation_hash(&src_hash, "m3_src_before").unwrap();
    let m_blocked = mutation_hash(&src_hash, "m3_src_blocked").unwrap();
    let m_reopen = mutation_hash(&src_hash, "m3_src_reopen").unwrap();

    let t_src_q = store
        .write(|w| {
            conversation_scopes::reset_generation(
                w,
                "default",
                &ResetGeneration {
                    scope_hash: &src_hash,
                    mutation_hash: &m_before_merge,
                    suffix_tail: "550e8400-e29b-41d4-a716-446655440007",
                    now_ms: 110,
                },
            )?;
            let turn = conversation_scopes::enqueue_turn(
                w,
                "default",
                &NewScopeTurn {
                    scope_hash: &src_hash,
                    generation: 1,
                    turn_seq: None,
                    trigger_message_id: "cm_m3_src_q",
                    trigger_external_id: None,
                    route_kind: TurnRouteKind::Answer,
                    target_item_id: None,
                    reaction_emoji: None,
                    now_ms: 111,
                },
            )?;
            conversation_scopes::merge_into(w, "default", &src_hash, &tgt_hash, 120)?;
            Ok::<_, StoreError>(turn)
        })
        .expect("seed merged src with queued turn");

    store
        .write(|w| {
            let blocked_res = conversation_scopes::reset_generation(
                w, "default",
                &ResetGeneration {
                    scope_hash: &src_hash,
                    mutation_hash: &m_blocked,
                    suffix_tail: "550e8400-e29b-41d4-a716-446655440008",
                    now_ms: 130,
                },
            );
            assert!(
                matches!(blocked_res, Err(StoreError::Rejected(_))),
                "reset_generation on active merged scope must be Rejected, got {blocked_res:?}"
            );

            let src_now = conversation_scopes::get(w, "default", &src_hash)?.expect("src");
            assert_eq!(src_now.state, ScopeState::Merged);
            assert_eq!(src_now.effective_state(), ScopeState::Merged);
            assert_eq!(
                src_now.merged_into_scope_hash.as_deref(),
                Some(tgt_hash.as_str())
            );
            assert_eq!(src_now.generation, 1);
            assert!(!conversation_scopes::has_mutation(
                w, "default", &src_hash, &m_blocked
            )?);
            assert_eq!(
                conversation_scopes::get_turn(w, "default", &t_src_q.id)?
                    .expect("t_src_q")
                    .status,
                TurnStatus::Queued
            );

            let replay_res = conversation_scopes::reset_generation(
                w, "default",
                &ResetGeneration {
                    scope_hash: &src_hash,
                    mutation_hash: &m_before_merge,
                    suffix_tail: "550e8400-e29b-41d4-a716-446655440009",
                    now_ms: 131,
                },
            )?;
            assert!(
                matches!(
                    replay_res,
                    ResetGenerationOutcome::Duplicate { ref scope }
                        if scope.state == ScopeState::Merged
                            && scope.merged_into_scope_hash.as_deref() == Some(tgt_hash.as_str())
                ),
                "replaying pre-merge mutation_hash must still return Duplicate without mutating merged state, got {replay_res:?}"
            );

            assert!(conversation_scopes::delete(w, "default", &tgt_hash)?);
            let reopened = conversation_scopes::reset_generation(
                w, "default",
                &ResetGeneration {
                    scope_hash: &src_hash,
                    mutation_hash: &m_reopen,
                    suffix_tail: "550e8400-e29b-41d4-a716-44665544000a",
                    now_ms: 140,
                },
            )?;
            match reopened {
                ResetGenerationOutcome::Reset {
                    scope,
                    previous_generation,
                    ..
                } => {
                    assert_eq!(previous_generation, 1);
                    assert_eq!(scope.state, ScopeState::Open);
                    assert_eq!(scope.merged_into_scope_hash, None);
                    assert_eq!(scope.generation, 2);
                }
                other => panic!("expected Reset after merge target deleted, got {other:?}"),
            }
            assert_eq!(
                conversation_scopes::get_turn(w, "default", &t_src_q.id)?
                    .expect("t_src_q after reopen")
                    .status,
                TurnStatus::Cancelled
            );
            Ok::<_, StoreError>(())
        })
        .expect("verify merged reset guards");

    let m_other_1 = mutation_hash(&other_hash, "m3_other_1").unwrap();
    let m_other_bad = mutation_hash(&other_hash, "m3_other_bad").unwrap();
    let m_other_2 = mutation_hash(&other_hash, "m3_other_2").unwrap();

    store
        .write(|w| {
            conversation_scopes::reset_generation(
                w,
                "default",
                &ResetGeneration {
                    scope_hash: &other_hash,
                    mutation_hash: &m_other_1,
                    suffix_tail: "550e8400-e29b-41d4-a716-44665544000b",
                    now_ms: 200,
                },
            )?;
            // Stale-generation enqueue_turn must fail closed with Conflict.
            assert!(matches!(
                conversation_scopes::enqueue_turn(
                    w,
                    "default",
                    &NewScopeTurn {
                        scope_hash: &other_hash,
                        generation: 0,
                        turn_seq: None,
                        trigger_message_id: "cm_m3_old0",
                        trigger_external_id: None,
                        route_kind: TurnRouteKind::Answer,
                        target_item_id: None,
                        reaction_emoji: None,
                        now_ms: 202,
                    },
                ),
                Err(StoreError::Conflict(_))
            ));
            Ok::<_, StoreError>(())
        })
        .expect("reset other_hash to gen 1");
    let t_old_gen0_id = "cst_m3_legacy_old0".to_owned();
    {
        let conn = open_fk_conn(&path);
        conn.execute(
            "INSERT INTO conversation_scope_turns (
                id, scope_hash, generation, turn_seq, trigger_message_id,
                route_kind, status, created_at
             ) VALUES (?1, ?2, 0, 1, 'cm_m3_old0', 'answer', 'queued', 202)",
            params![t_old_gen0_id, other_hash],
        )
        .expect("seed legacy gen-0 turn");
    }

    let (t_sib_q, t_old_gen0_q, t_gen1_q1, t_gen1_q2, t_gen1_run, t_gen1_deliv, task_gen1) = store
        .write(|w| {
            let t_sib_q = conversation_scopes::enqueue_turn(
                w,
                "default",
                &NewScopeTurn {
                    scope_hash: &sib_hash,
                    generation: 0,
                    turn_seq: None,
                    trigger_message_id: "cm_m3_sib",
                    trigger_external_id: None,
                    route_kind: TurnRouteKind::Answer,
                    target_item_id: None,
                    reaction_emoji: None,
                    now_ms: 201,
                },
            )?;
            let t_old_gen0_q = conversation_scopes::get_turn(w, "default", &t_old_gen0_id)?
                .expect("seeded legacy gen-0 turn");
            let t_gen1_q1 = conversation_scopes::enqueue_turn(
                w,
                "default",
                &NewScopeTurn {
                    scope_hash: &other_hash,
                    generation: 1,
                    turn_seq: None,
                    trigger_message_id: "cm_m3_g1_q1",
                    trigger_external_id: None,
                    route_kind: TurnRouteKind::Answer,
                    target_item_id: None,
                    reaction_emoji: None,
                    now_ms: 203,
                },
            )?;
            let t_gen1_q2 = conversation_scopes::enqueue_turn(
                w,
                "default",
                &NewScopeTurn {
                    scope_hash: &other_hash,
                    generation: 1,
                    turn_seq: None,
                    trigger_message_id: "cm_m3_g1_q2",
                    trigger_external_id: None,
                    route_kind: TurnRouteKind::Ask,
                    target_item_id: None,
                    reaction_emoji: None,
                    now_ms: 204,
                },
            )?;
            let t_gen1_run = conversation_scopes::enqueue_turn(
                w,
                "default",
                &NewScopeTurn {
                    scope_hash: &other_hash,
                    generation: 1,
                    turn_seq: None,
                    trigger_message_id: "cm_m3_g1_run",
                    trigger_external_id: None,
                    route_kind: TurnRouteKind::Answer,
                    target_item_id: None,
                    reaction_emoji: None,
                    now_ms: 205,
                },
            )?;
            conversation_scopes::update_turn_status(
                w,
                "default",
                &t_gen1_run.id,
                TurnStatus::Running,
                None,
                None,
            )?;
            let t_gen1_deliv = conversation_scopes::enqueue_turn(
                w,
                "default",
                &NewScopeTurn {
                    scope_hash: &other_hash,
                    generation: 1,
                    turn_seq: None,
                    trigger_message_id: "cm_m3_g1_deliv",
                    trigger_external_id: None,
                    route_kind: TurnRouteKind::Answer,
                    target_item_id: None,
                    reaction_emoji: None,
                    now_ms: 206,
                },
            )?;
            conversation_scopes::update_turn_status(
                w,
                "default",
                &t_gen1_deliv.id,
                TurnStatus::Delivered,
                None,
                Some(215),
            )?;
            let task_gen1 = conversation_scopes::create_task(
                w,
                "default",
                &NewScopeTask {
                    scope_hash: &other_hash,
                    generation: 1,
                    task_kind: ScopeTaskKind::Research,
                    item_id: None,
                    session_id: Some("sess_1"),
                    ref_code: "m3taskgen101",
                    origin: ScopeTaskOrigin::Auto,
                    title: "Keep running after reset",
                    workspace_key: None,
                    trigger_message_id: "cm_m3_task",
                    trigger_external_id: None,
                    now_ms: 210,
                },
            )?;
            Ok::<_, StoreError>((
                t_sib_q,
                t_old_gen0_q,
                t_gen1_q1,
                t_gen1_q2,
                t_gen1_run,
                t_gen1_deliv,
                task_gen1,
            ))
        })
        .expect("seed other scope turns and task");

    store
        .write(|w| {
            let bad_suffix = conversation_scopes::reset_generation(
                w,
                "default",
                &ResetGeneration {
                    scope_hash: &other_hash,
                    mutation_hash: &m_other_bad,
                    suffix_tail: "   ",
                    now_ms: 220,
                },
            );
            assert!(
                matches!(bad_suffix, Err(StoreError::Rejected(_))),
                "blank suffix_tail must be Rejected, got {bad_suffix:?}"
            );
            assert_eq!(
                conversation_scopes::get_turn(w, "default", &t_gen1_q1.id)?
                    .expect("t_gen1_q1")
                    .status,
                TurnStatus::Queued
            );

            let res2 = conversation_scopes::reset_generation(
                w,
                "default",
                &ResetGeneration {
                    scope_hash: &other_hash,
                    mutation_hash: &m_other_2,
                    suffix_tail: "550e8400-e29b-41d4-a716-44665544000c",
                    now_ms: 230,
                },
            )?;
            assert!(matches!(
                res2,
                ResetGenerationOutcome::Reset {
                    previous_generation: 1,
                    ..
                }
            ));

            assert_eq!(
                conversation_scopes::get_turn(w, "default", &t_old_gen0_q.id)?
                    .expect("t_old_gen0_q")
                    .status,
                TurnStatus::Cancelled
            );
            assert_eq!(
                conversation_scopes::get_turn(w, "default", &t_gen1_q1.id)?
                    .expect("t_gen1_q1")
                    .status,
                TurnStatus::Cancelled
            );
            assert_eq!(
                conversation_scopes::get_turn(w, "default", &t_gen1_q2.id)?
                    .expect("t_gen1_q2")
                    .status,
                TurnStatus::Cancelled
            );
            assert_eq!(
                conversation_scopes::get_turn(w, "default", &t_gen1_run.id)?
                    .expect("t_gen1_run")
                    .status,
                TurnStatus::Running
            );
            assert_eq!(
                conversation_scopes::get_turn(w, "default", &t_gen1_deliv.id)?
                    .expect("t_gen1_deliv")
                    .status,
                TurnStatus::Delivered
            );
            assert_eq!(
                conversation_scopes::get_turn(w, "default", &t_sib_q.id)?
                    .expect("t_sib_q")
                    .status,
                TurnStatus::Queued
            );
            assert_eq!(
                conversation_scopes::get_task(w, "default", &task_gen1.id)?
                    .expect("task_gen1")
                    .status,
                ScopeTaskStatus::Running
            );
            Ok::<_, StoreError>(())
        })
        .expect("verify queued turn cancellation on reset_generation");
}

#[test]
fn m4_merge_into_validates_existence_workspace_surface_and_cycles() {
    let (_dir, path, store) = setup_store_with_seed();
    let web_a_ref = ConversationScopeRef::web_topic("default", "m4_a");
    let web_b_ref = ConversationScopeRef::web_topic("default", "m4_b");
    let web_c_ref = ConversationScopeRef::web_topic("default", "m4_c");
    let web_x_ref = ConversationScopeRef::web_topic("default", "m4_x");
    let web_y_ref = ConversationScopeRef::web_topic("default", "m4_y");
    let web_z_ref = ConversationScopeRef::web_topic("default", "m4_z");
    let ws2_ref = ConversationScopeRef::web_topic("ws_2", "m4_ws2");
    let chan_ref = ConversationScopeRef::im_topic("default", "spc_1", "omt_m4_chan");

    let (a, b, c, x, y, z, ws2_scope, chan_scope) = store
        .write(|w| {
            let mut open_web = |r: &ConversationScopeRef, ts: i64| -> Result<String, StoreError> {
                Ok(conversation_scopes::open_or_get(
                    w,
                    &OpenScope {
                        scope_ref: r,
                        title: None,
                        connection_id: None,
                        owner_user_id: "u_owner",
                        parent_scope_hash: None,
                        tool_scope: None,
                        now_ms: ts,
                    },
                )?
                .scope
                .scope_hash)
            };
            let a = open_web(&web_a_ref, 100)?;
            let b = open_web(&web_b_ref, 101)?;
            let c = open_web(&web_c_ref, 102)?;
            let x = open_web(&web_x_ref, 103)?;
            let y = open_web(&web_y_ref, 104)?;
            let z = open_web(&web_z_ref, 105)?;
            let ws2_scope = open_web(&ws2_ref, 106)?;
            let chan_scope = conversation_scopes::open_or_get(
                w,
                &OpenScope {
                    scope_ref: &chan_ref,
                    title: None,
                    connection_id: Some("conn_1"),
                    owner_user_id: "u_owner",
                    parent_scope_hash: None,
                    tool_scope: None,
                    now_ms: 107,
                },
            )?
            .scope
            .scope_hash;
            conversation_scopes::set_active_session(w, "default", &a, Some("sess_1"), 108)?;
            Ok::<_, StoreError>((a, b, c, x, y, z, ws2_scope, chan_scope))
        })
        .expect("open m4 scopes");

    let missing = "a".repeat(64);
    store
        .write(|w| {
            let err_self = conversation_scopes::merge_into(w, "default", &a, &a, 200);
            assert!(matches!(err_self, Err(StoreError::Rejected(_))));

            let err_missing_src = conversation_scopes::merge_into(w, "default", &missing, &b, 201);
            assert!(
                matches!(err_missing_src, Err(StoreError::NotFound(_))),
                "missing source must return NotFound, got {err_missing_src:?}"
            );

            let err_missing_tgt = conversation_scopes::merge_into(w, "default", &a, &missing, 202);
            assert!(
                matches!(err_missing_tgt, Err(StoreError::NotFound(_))),
                "missing target must return NotFound, got {err_missing_tgt:?}"
            );

            let err_cross_ws = conversation_scopes::merge_into(w, "default", &a, &ws2_scope, 203);
            assert!(
                matches!(err_cross_ws, Err(StoreError::NotFound(_))),
                "cross-workspace merge must return NotFound, got {err_cross_ws:?}"
            );

            let err_cross_surface = conversation_scopes::merge_into(w, "default", &a, &chan_scope, 204);
            assert!(
                matches!(err_cross_surface, Err(StoreError::Rejected(_))),
                "cross-surface merge must be Rejected, got {err_cross_surface:?}"
            );

            let a_row = conversation_scopes::get(w, "default", &a)?.expect("a");
            assert_eq!(a_row.state, ScopeState::Open);
            assert_eq!(a_row.merged_into_scope_hash, None);
            assert_eq!(a_row.active_session_id.as_deref(), Some("sess_1"));

            // 2-node cycle guard.
            assert!(conversation_scopes::merge_into(w, "default", &a, &b, 210)?);
            let err_2node = conversation_scopes::merge_into(w, "default", &b, &a, 211);
            assert!(
                matches!(err_2node, Err(StoreError::Rejected(_))),
                "2-node cycle b -> a must be Rejected, got {err_2node:?}"
            );
            assert_eq!(conversation_scopes::get(w, "default", &b)?.expect("b").state, ScopeState::Open);

            // 3-node cycle & intermediate re-point cycle guard (a -> b -> c, reject c -> a and b -> a).
            assert!(conversation_scopes::merge_into(w, "default", &b, &c, 212)?);
            let err_3node = conversation_scopes::merge_into(w, "default", &c, &a, 213);
            assert!(
                matches!(err_3node, Err(StoreError::Rejected(_))),
                "3-node cycle c -> a must be Rejected, got {err_3node:?}"
            );
            assert_eq!(conversation_scopes::get(w, "default", &c)?.expect("c").state, ScopeState::Open);

            let err_repoint_cycle = conversation_scopes::merge_into(w, "default", &b, &a, 214);
            assert!(
                matches!(err_repoint_cycle, Err(StoreError::Rejected(_))),
                "intermediate re-point b -> a (when a -> b -> c) must be Rejected, got {err_repoint_cycle:?}"
            );
            assert_eq!(
                conversation_scopes::get(w, "default", &b)?
                    .expect("b")
                    .merged_into_scope_hash
                    .as_deref(),
                Some(c.as_str())
            );

            // Valid flattening: a -> c while a -> b -> c.
            assert!(conversation_scopes::merge_into(w, "default", &a, &c, 215)?);
            assert_eq!(
                conversation_scopes::get(w, "default", &a)?
                    .expect("a")
                    .merged_into_scope_hash
                    .as_deref(),
                Some(c.as_str())
            );
            Ok::<_, StoreError>(())
        })
        .expect("verify merge_into guards");

    // Pre-existing raw-SQL cycle x <-> y rejects merge_into(z, x).
    store
        .write(|w| conversation_scopes::merge_into(w, "default", &x, &y, 300))
        .expect("merge x -> y");
    {
        let conn = open_fk_conn(&path);
        conn.execute(
            "UPDATE conversation_scopes SET state = 'merged', merged_into_scope_hash = ?1 WHERE scope_hash = ?2",
            params![x, y],
        )
        .expect("inject raw SQL cycle y -> x");
    }
    store
        .write(|w| {
            let err_existing_cycle = conversation_scopes::merge_into(w, "default", &z, &x, 301);
            assert!(
                matches!(err_existing_cycle, Err(StoreError::Rejected(_))),
                "merging into pre-existing cycle must be Rejected, got {err_existing_cycle:?}"
            );
            assert_eq!(
                conversation_scopes::get(w, "default", &z)?
                    .expect("z")
                    .state,
                ScopeState::Open
            );
            Ok::<_, StoreError>(())
        })
        .expect("verify pre-existing cycle guard");

    // Target chain exceeding MAX_SCOPE_MERGE_HOPS rejects merges targeting head h0.
    let mut chain = Vec::new();
    store
        .write(|w| {
            for i in 0..=(MAX_SCOPE_MERGE_HOPS + 1) {
                let r = ConversationScopeRef::web_topic("default", format!("m4_hop_{i}"));
                let h = conversation_scopes::open_or_get(
                    w,
                    &OpenScope {
                        scope_ref: &r,
                        title: None,
                        connection_id: None,
                        owner_user_id: "u_owner",
                        parent_scope_hash: None,
                        tool_scope: None,
                        now_ms: 400 + i as i64,
                    },
                )?
                .scope
                .scope_hash;
                chain.push(h);
            }
            for i in 0..MAX_SCOPE_MERGE_HOPS {
                assert!(conversation_scopes::merge_into(
                    w, "default",
                    &chain[i],
                    &chain[i + 1],
                    450 + i as i64
                )?);
            }
            let err_hop_extend_tail = conversation_scopes::merge_into(
                w,
                "default",
                &chain[MAX_SCOPE_MERGE_HOPS],
                &chain[MAX_SCOPE_MERGE_HOPS + 1],
                479,
            );
            assert!(
                matches!(err_hop_extend_tail, Err(StoreError::Rejected(_))),
                "extending 8-hop chain at tail to 9 hops must be Rejected, got {err_hop_extend_tail:?}"
            );
            let err_hop_tail =
                conversation_scopes::merge_into(w, "default", &chain[MAX_SCOPE_MERGE_HOPS], &chain[0], 480);
            assert!(
                matches!(err_hop_tail, Err(StoreError::Rejected(_))),
                "merging h9 into h0 past MAX_SCOPE_MERGE_HOPS must be Rejected, got {err_hop_tail:?}"
            );
            let err_hop_new = conversation_scopes::merge_into(w, "default", &z, &chain[0], 481);
            assert!(
                matches!(err_hop_new, Err(StoreError::Rejected(_))),
                "merging z into h0 past MAX_SCOPE_MERGE_HOPS must be Rejected, got {err_hop_new:?}"
            );
            Ok::<_, StoreError>(())
        })
        .expect("verify hop limit guard in merge_into");
}

#[test]
fn s7_exported_repository_helpers_and_s5_validations() {
    let (_dir, _path, store) = setup_store_with_seed();
    let ws1_ref = ConversationScopeRef::im_topic("default", "spc_1", "omt_s7_main");
    let child_ref = ConversationScopeRef::im_reply_tree("default", "spc_1", "om_s7_child");
    let ws2_ref = ConversationScopeRef::im_topic("ws_2", "spc_2", "omt_s7_ws2");
    let target_ref = ConversationScopeRef::web_topic("default", "s7_merge_target");
    let idle_ref = ConversationScopeRef::web_topic("default", "s7_idle_src");
    let other_ws_parent_ref =
        ConversationScopeRef::im_topic("default", "spc_1", "omt_s7_badparent");

    let missing_parent = "b".repeat(steve_types::SHA256_HEX_LEN);

    let (ws1_scope, _target_scope, _idle_scope, ws2_scope, t_q, task_item, task_res) = store
        .write(|w| {
            let ws1_scope = conversation_scopes::open_or_get(
                w,
                &OpenScope {
                    scope_ref: &ws1_ref,
                    title: Some("S7 Main"),
                    connection_id: Some("conn_1"),
                    owner_user_id: "u_owner",
                    parent_scope_hash: None,
                    tool_scope: None,
                    now_ms: 100,
                },
            )?
            .scope;
            let ws2_scope = conversation_scopes::open_or_get(
                w,
                &OpenScope {
                    scope_ref: &ws2_ref,
                    title: Some("S7 WS2"),
                    connection_id: Some("conn_2"),
                    owner_user_id: "u_owner",
                    parent_scope_hash: None,
                    tool_scope: None,
                    now_ms: 101,
                },
            )?
            .scope;

            // S5: open_or_get rejects nonexistent and cross-workspace parent_scope_hash.
            let err_missing_parent = conversation_scopes::open_or_get(
                w,
                &OpenScope {
                    scope_ref: &other_ws_parent_ref,
                    title: None,
                    connection_id: Some("conn_1"),
                    owner_user_id: "u_owner",
                    parent_scope_hash: Some(&missing_parent),
                    tool_scope: None,
                    now_ms: 102,
                },
            );
            assert!(
                matches!(err_missing_parent, Err(StoreError::NotFound(_))),
                "missing parent_scope_hash must return NotFound, got {err_missing_parent:?}"
            );
            let err_cross_ws_parent = conversation_scopes::open_or_get(
                w,
                &OpenScope {
                    scope_ref: &other_ws_parent_ref,
                    title: None,
                    connection_id: Some("conn_1"),
                    owner_user_id: "u_owner",
                    parent_scope_hash: Some(&ws2_scope.scope_hash),
                    tool_scope: None,
                    now_ms: 103,
                },
            );
            assert!(
                matches!(err_cross_ws_parent, Err(StoreError::NotFound(_))),
                "cross-workspace parent_scope_hash must return NotFound, got {err_cross_ws_parent:?}"
            );

            // Same-workspace parent succeeds.
            let child = conversation_scopes::open_or_get(
                w,
                &OpenScope {
                    scope_ref: &child_ref,
                    title: Some("S7 Child"),
                    connection_id: Some("conn_1"),
                    owner_user_id: "u_owner",
                    parent_scope_hash: Some(&ws1_scope.scope_hash),
                    tool_scope: None,
                    now_ms: 104,
                },
            )?
            .scope;
            assert_eq!(
                child.parent_scope_hash.as_deref(),
                Some(ws1_scope.scope_hash.as_str())
            );

            // S5: create_task rejects whitespace / control chars in ref_code.
            for bad_ref in ["            ", "abc def12345", "abc\ndef12345"] {
                let err_ref = conversation_scopes::create_task(
                    w, "default",
                    &NewScopeTask {
                        scope_hash: &ws1_scope.scope_hash,
                        generation: 0,
                        task_kind: ScopeTaskKind::Research,
                        item_id: None,
                        session_id: Some("sess_1"),
                        ref_code: bad_ref,
                        origin: ScopeTaskOrigin::Auto,
                        title: "Bad ref_code",
                        workspace_key: None,
                        trigger_message_id: "cm_s7_bad_ref",
                        trigger_external_id: None,
                        now_ms: 105,
                    },
                );
                assert!(
                    matches!(err_ref, Err(StoreError::Rejected(_))),
                    "create_task must reject invalid ref_code {bad_ref:?}, got {err_ref:?}"
                );
            }

            let target_scope = conversation_scopes::open_or_get(
                w,
                &OpenScope {
                    scope_ref: &target_ref,
                    title: None,
                    connection_id: None,
                    owner_user_id: "u_owner",
                    parent_scope_hash: None,
                    tool_scope: None,
                    now_ms: 110,
                },
            )?
            .scope;
            let idle_scope = conversation_scopes::open_or_get(
                w,
                &OpenScope {
                    scope_ref: &idle_ref,
                    title: None,
                    connection_id: None,
                    owner_user_id: "u_owner",
                    parent_scope_hash: None,
                    tool_scope: None,
                    now_ms: 50,
                },
            )?
            .scope;

            assert!(conversation_scopes::set_active_session(
                w, "default",
                &ws1_scope.scope_hash,
                Some("sess_1"),
                115
            )?);
            assert!(conversation_scopes::set_active_item(
                w, "default",
                &ws1_scope.scope_hash,
                Some("it_1"),
                116
            )?);
            assert!(conversation_scopes::touch_activity(
                w, "default",
                &ws1_scope.scope_hash,
                500
            )?);
            let tool = sample_tool_scope("spc_1");
            assert!(conversation_scopes::set_tool_scope(
                w, "default",
                &ws1_scope.scope_hash,
                Some(&tool),
                501
            )?);
            assert!(conversation_scopes::merge_into(
                w, "default",
                &idle_scope.scope_hash,
                &target_scope.scope_hash,
                120
            )?);

            let mh1 = mutation_hash(&ws1_scope.scope_hash, "s7_m1").unwrap();
            let mh2 = mutation_hash(&ws1_scope.scope_hash, "s7_m2").unwrap();
            assert!(matches!(
                conversation_scopes::record_mutation(w, "default", &ws1_scope.scope_hash, &mh1, 130)?,
                RecordMutationOutcome::Inserted { seq: 1 }
            ));
            assert!(matches!(
                conversation_scopes::record_mutation(w, "default", &ws1_scope.scope_hash, &mh2, 131)?,
                RecordMutationOutcome::Inserted { seq: 2 }
            ));
            assert_eq!(
                conversation_scopes::count_mutations(w, "default", &ws1_scope.scope_hash)?,
                2
            );

            let t_q = conversation_scopes::enqueue_turn(
                w, "default",
                &NewScopeTurn {
                    scope_hash: &ws1_scope.scope_hash,
                    generation: 0,
                    turn_seq: None,
                    trigger_message_id: "cm_s7_q",
                    trigger_external_id: None,
                    route_kind: TurnRouteKind::Answer,
                    target_item_id: None,
                    reaction_emoji: None,
                    now_ms: 140,
                },
            )?;
            assert!(conversation_scopes::set_turn_reaction(
                w, "default",
                &t_q.id,
                Some("👌")
            )?);
            assert!(!conversation_scopes::record_turn_send(
                w, "default", &t_q.id, 0, true, false, Some(141)
            )?);
            assert!(conversation_scopes::transition_turn_status(
                w,
                "default",
                &t_q.id,
                TurnStatus::Queued,
                0,
                TurnStatus::Running,
                None,
                None,
            )?);
            assert!(!conversation_scopes::record_turn_send(
                w, "default", &t_q.id, 1, true, false, Some(141)
            )?);
            assert!(conversation_scopes::record_turn_send(
                w, "default", &t_q.id, 0, true, false, Some(141)
            )?);
            assert!(conversation_scopes::record_turn_send(
                w, "default", &t_q.id, 0, false, true, Some(145)
            )?);
            assert!(!conversation_scopes::record_turn_send(
                w, "default", &t_q.id, 0, false, false, Some(146)
            )?);
            assert!(!conversation_scopes::record_turn_send(
                w,
                "default",
                "cst_missing",
                0,
                false,
                false,
                None
            )?);

            let task_item = conversation_scopes::create_task(
                w, "default",
                &NewScopeTask {
                    scope_hash: &ws1_scope.scope_hash,
                    generation: 0,
                    task_kind: ScopeTaskKind::Item,
                    item_id: Some("it_1"),
                    session_id: None,
                    ref_code: "s7itemtask01",
                    origin: ScopeTaskOrigin::Explicit,
                    title: "S7 Item Task",
                    workspace_key: Some("node-s7:/srv/s7"),
                    trigger_message_id: "cm_s7_item",
                    trigger_external_id: None,
                    now_ms: 150,
                },
            )?;
            let task_res = conversation_scopes::create_task(
                w, "default",
                &NewScopeTask {
                    scope_hash: &ws1_scope.scope_hash,
                    generation: 0,
                    task_kind: ScopeTaskKind::Research,
                    item_id: None,
                    session_id: Some("sess_2"),
                    ref_code: "s7restask001",
                    origin: ScopeTaskOrigin::Auto,
                    title: "S7 Research Task",
                    workspace_key: None,
                    trigger_message_id: "cm_s7_res",
                    trigger_external_id: None,
                    now_ms: 151,
                },
            )?;
            assert!(conversation_scopes::increment_task_milestone(
                w, "default",
                &task_item.id,
                160
            )?);
            assert!(!conversation_scopes::increment_task_milestone(
                w, "default",
                "csk_missing",
                161
            )?);
            assert!(conversation_scopes::update_task_status(
                w, "default",
                &task_res.id,
                ScopeTaskStatus::Completed,
                Some(165),
                165
            )?);

            Ok::<_, StoreError>((
                ws1_scope,
                target_scope,
                idle_scope,
                ws2_scope,
                t_q,
                task_item,
                task_res,
            ))
        })
        .expect("exercise s7 write helpers");

    store
        .read(|r| {
            let by_ref = conversation_scopes::get_by_ref(r, &ws1_ref)?.expect("get_by_ref");
            assert_eq!(by_ref.scope_hash, ws1_scope.scope_hash);
            assert_eq!(by_ref.last_activity_at, 500);
            assert!(by_ref.tool_scope.is_some());

            assert_eq!(
                conversation_scopes::get_by_active_session(r, "default", "sess_1")?
                    .map(|s| s.scope_hash),
                Some(ws1_scope.scope_hash.clone())
            );
            assert_eq!(
                conversation_scopes::get_by_active_item(r, "default", "it_1")?
                    .map(|s| s.scope_hash),
                Some(ws1_scope.scope_hash.clone())
            );
            assert!(
                conversation_scopes::get_by_ref(r, &ws2_ref)?.is_some()
                    && ws2_scope.workspace_id == "ws_2".into()
            );

            let idle = conversation_scopes::list_idle_open(r, "default", 200, 10)?;
            assert_eq!(
                idle.iter()
                    .map(|s| s.scope_hash.clone())
                    .collect::<Vec<_>>(),
                vec![
                    child_ref.scope_hash().unwrap(),
                    target_ref.scope_hash().unwrap(),
                ]
            );

            let merged = conversation_scopes::list_merged_into(
                r,
                "default",
                &target_ref.scope_hash().unwrap(),
                50,
            )?;
            assert_eq!(merged.len(), 1);

            let queued = conversation_scopes::list_turns_by_scope_status(
                r,
                "default",
                &ws1_scope.scope_hash,
                TurnStatus::Running,
                None,
                50,
            )?;
            assert_eq!(queued.len(), 1);
            assert_eq!(queued[0].reaction_emoji.as_deref(), Some("👌"));
            assert_eq!(queued[0].sent_message_count, 2);
            assert_eq!(queued[0].milestone_count, 1);
            assert!(queued[0].final_sent);
            assert_eq!(queued[0].delivered_at, Some(145));

            let pending =
                conversation_scopes::list_pending_turns_in_workspace(r, "default", None, 10)?;
            assert_eq!(pending.len(), 1);
            assert_eq!(pending[0].id, t_q.id);

            let by_task_ref = conversation_scopes::get_task_by_ref(
                r,
                "default",
                &ws1_scope.scope_hash,
                "s7itemtask01",
            )?
            .expect("get_task_by_ref");
            assert_eq!(by_task_ref.milestone_count, 1);
            assert_eq!(
                conversation_scopes::get_task_by_item(r, "default", "it_1")?.map(|t| t.id),
                Some(task_item.id.clone())
            );
            assert_eq!(
                conversation_scopes::get_running_task_by_workspace_key(
                    r,
                    "default",
                    "node-s7:/srv/s7"
                )?
                .map(|t| t.id),
                Some(task_item.id.clone())
            );
            let running = conversation_scopes::list_running_tasks_in_workspace(r, "default", 50)?;
            assert_eq!(running.len(), 1);
            assert_eq!(running[0].id, task_item.id);
            let completed = conversation_scopes::list_tasks_by_scope_status(
                r,
                "default",
                &ws1_scope.scope_hash,
                ScopeTaskStatus::Completed,
                50,
            )?;
            assert_eq!(completed.len(), 1);
            assert_eq!(completed[0].id, task_res.id);
            Ok::<_, StoreError>(())
        })
        .expect("exercise s7 read helpers");
}

#[test]
fn r2_security_concurrency_bounds_and_isolation_regressions() {
    const WS1: &str = "default";
    const WS2: &str = "ws_2";
    const UUID_1: &str = "550e8400-e29b-41d4-a716-446655440201";
    const UUID_2: &str = "550e8400-e29b-41d4-a716-446655440202";

    let (_dir, path, store) = setup_store_with_seed();
    {
        let conn = open_fk_conn(&path);
        conn.execute_batch(
            "INSERT INTO items(id, workspace_id, no, kind, title, phase, created, updated) VALUES
                ('it_ws1_3', 'default', 3, 'task', 'Item 3', 'active', 1, 1),
                ('it_ws2_1', 'ws_2', 1, 'task', 'WS2 Item', 'active', 1, 1);
             INSERT INTO sessions(id, workspace_id, item_id, no, harness, cwd, status, created, updated) VALUES
                ('sess_ws1_3', 'default', NULL, 3, 'claude', '/tmp/c', 'idle', 1, 1),
                ('sess_ws2_1', 'ws_2', NULL, 1, 'claude', '/tmp/d', 'idle', 1, 1);",
        )
        .expect("seed cross-workspace fixtures");
    }

    let ref_a = ConversationScopeRef::web_topic(WS1, "r2_scope_a");
    let ref_b = ConversationScopeRef::web_topic(WS1, "r2_scope_b");
    let ref_ws2 = ConversationScopeRef::web_topic(WS2, "r2_scope_ws2");
    let (sh_a, sh_b, sh_ws2) = store
        .write(|w| {
            // Cross-workspace connection_id and tool_scope.ws rejected as NotFound.
            let bad_conn_ref = ConversationScopeRef::im_topic(WS1, "spc_1", "r2_bad_conn");
            assert!(matches!(
                conversation_scopes::open_or_get(
                    w,
                    &OpenScope {
                        scope_ref: &bad_conn_ref,
                        title: None,
                        connection_id: Some("conn_2"),
                        owner_user_id: "u_owner",
                        parent_scope_hash: None,
                        tool_scope: None,
                        now_ms: 10,
                    },
                ),
                Err(StoreError::NotFound(_))
            ));
            let mut wrong_ts = sample_tool_scope("spc_1");
            wrong_ts.ws = WS2.to_owned();
            assert!(matches!(
                conversation_scopes::open_or_get(
                    w,
                    &OpenScope {
                        scope_ref: &ref_a,
                        title: None,
                        connection_id: None,
                        owner_user_id: "u_owner",
                        parent_scope_hash: None,
                        tool_scope: Some(&wrong_ts),
                        now_ms: 11,
                    },
                ),
                Err(StoreError::NotFound(_))
            ));

            let a = conversation_scopes::open_or_get(
                w,
                &OpenScope {
                    scope_ref: &ref_a,
                    title: Some("R2 A"),
                    connection_id: None,
                    owner_user_id: "u_owner",
                    parent_scope_hash: None,
                    tool_scope: None,
                    now_ms: 12,
                },
            )?
            .scope
            .scope_hash;
            let b = conversation_scopes::open_or_get(
                w,
                &OpenScope {
                    scope_ref: &ref_b,
                    title: Some("R2 B"),
                    connection_id: None,
                    owner_user_id: "u_owner",
                    parent_scope_hash: None,
                    tool_scope: None,
                    now_ms: 13,
                },
            )?
            .scope
            .scope_hash;
            let s2 = conversation_scopes::open_or_get(
                w,
                &OpenScope {
                    scope_ref: &ref_ws2,
                    title: Some("R2 WS2"),
                    connection_id: None,
                    owner_user_id: "u_owner_2",
                    parent_scope_hash: None,
                    tool_scope: None,
                    now_ms: 14,
                },
            )?
            .scope
            .scope_hash;

            // Cross-workspace setter rejections.
            assert!(matches!(
                conversation_scopes::set_tool_scope(w, WS1, &a, Some(&wrong_ts), 15),
                Err(StoreError::NotFound(_))
            ));
            assert!(matches!(
                conversation_scopes::set_active_session(w, WS1, &a, Some("sess_ws2_1"), 16),
                Err(StoreError::NotFound(_))
            ));
            assert!(matches!(
                conversation_scopes::set_active_item(w, WS1, &a, Some("it_ws2_1"), 17),
                Err(StoreError::NotFound(_))
            ));
            assert!(matches!(
                conversation_scopes::enqueue_turn(
                    w,
                    WS1,
                    &NewScopeTurn {
                        scope_hash: &a,
                        generation: 0,
                        turn_seq: None,
                        trigger_message_id: "r2_bad_item",
                        trigger_external_id: None,
                        route_kind: TurnRouteKind::Item,
                        target_item_id: Some("it_ws2_1"),
                        reaction_emoji: None,
                        now_ms: 18,
                    },
                ),
                Err(StoreError::NotFound(_))
            ));
            assert!(matches!(
                conversation_scopes::create_task(
                    w,
                    WS1,
                    &NewScopeTask {
                        scope_hash: &a,
                        generation: 0,
                        task_kind: ScopeTaskKind::Item,
                        item_id: Some("it_ws2_1"),
                        session_id: None,
                        ref_code: "r2baditem001",
                        origin: ScopeTaskOrigin::Auto,
                        title: "cross-ws item",
                        workspace_key: None,
                        trigger_message_id: "r2_t",
                        trigger_external_id: None,
                        now_ms: 19,
                    },
                ),
                Err(StoreError::NotFound(_))
            ));
            assert!(matches!(
                conversation_scopes::create_task(
                    w,
                    WS1,
                    &NewScopeTask {
                        scope_hash: &a,
                        generation: 0,
                        task_kind: ScopeTaskKind::Research,
                        item_id: None,
                        session_id: Some("sess_ws2_1"),
                        ref_code: "r2badsess001",
                        origin: ScopeTaskOrigin::Auto,
                        title: "cross-ws sess",
                        workspace_key: None,
                        trigger_message_id: "r2_t",
                        trigger_external_id: None,
                        now_ms: 20,
                    },
                ),
                Err(StoreError::NotFound(_))
            ));
            // Non-canonical workspace_key rejected on create_task.
            for bad_wk in [
                "nod_1:relative/dir",
                "nod_1:/repo/dir/",
                "nod_1:/repo/../other",
                "nod_1:/repo//dir",
                " nod_1:/repo/dir",
                "nod_1:C:\\repo/dir",
            ] {
                assert!(
                    matches!(
                        conversation_scopes::create_task(
                            w,
                            WS1,
                            &NewScopeTask {
                                scope_hash: &a,
                                generation: 0,
                                task_kind: ScopeTaskKind::Item,
                                item_id: Some("it_1"),
                                session_id: None,
                                ref_code: "r2badwk00001",
                                origin: ScopeTaskOrigin::Explicit,
                                title: "bad wk",
                                workspace_key: Some(bad_wk),
                                trigger_message_id: "r2_t",
                                trigger_external_id: None,
                                now_ms: 21,
                            },
                        ),
                        Err(StoreError::Rejected(_))
                    ),
                    "expected create_task to reject non-canonical workspace_key {bad_wk:?}"
                );
            }
            Ok::<_, StoreError>((a, b, s2))
        })
        .expect("cross-workspace and workspace_key setup");

    // Monotonic final_sent on record_turn_send + generation ordering in list_turns_by_scope_status.
    let (t_g0_1, t_g0_2, t_g1_1) = store
        .write(|w| {
            let t0_1 = conversation_scopes::enqueue_turn(
                w,
                WS1,
                &NewScopeTurn {
                    scope_hash: &sh_a,
                    generation: 0,
                    turn_seq: None,
                    trigger_message_id: "r2_msg_0_1",
                    trigger_external_id: None,
                    route_kind: TurnRouteKind::Answer,
                    target_item_id: None,
                    reaction_emoji: None,
                    now_ms: 30,
                },
            )?;
            let t0_2 = conversation_scopes::enqueue_turn(
                w,
                WS1,
                &NewScopeTurn {
                    scope_hash: &sh_a,
                    generation: 0,
                    turn_seq: None,
                    trigger_message_id: "r2_msg_0_2",
                    trigger_external_id: None,
                    route_kind: TurnRouteKind::Answer,
                    target_item_id: None,
                    reaction_emoji: None,
                    now_ms: 31,
                },
            )?;
            assert!(conversation_scopes::transition_turn_status(
                w,
                WS1,
                &t0_1.id,
                TurnStatus::Queued,
                0,
                TurnStatus::Running,
                None,
                None,
            )?);
            assert!(conversation_scopes::record_turn_send(
                w,
                WS1,
                &t0_1.id,
                0,
                true,
                true,
                Some(32)
            )?);
            // Subsequent call after `final_sent = 1` is rejected and leaves `final_sent` true.
            assert!(!conversation_scopes::record_turn_send(
                w,
                WS1,
                &t0_1.id,
                0,
                false,
                false,
                Some(99)
            )?);
            assert!(!conversation_scopes::record_turn_send(
                w,
                WS2,
                &t0_1.id,
                0,
                true,
                true,
                Some(100)
            )?);
            assert!(matches!(
                conversation_scopes::update_turn_status(
                    w,
                    WS1,
                    &t0_1.id,
                    TurnStatus::Delivered,
                    Some("it_ws2_1"),
                    Some(33),
                ),
                Err(StoreError::NotFound(_))
            ));
            assert!(conversation_scopes::update_turn_status(
                w,
                WS1,
                &t0_1.id,
                TurnStatus::Delivered,
                None,
                Some(33),
            )?);
            assert!(conversation_scopes::update_turn_status(
                w,
                WS1,
                &t0_2.id,
                TurnStatus::Delivered,
                None,
                Some(34),
            )?);

            // Reset generation rejects non-UUIDv4 suffix tail.
            let mh_r1 = mutation_hash(&sh_a, "r2_reset_1").unwrap();
            assert!(matches!(
                conversation_scopes::reset_generation(
                    w,
                    WS1,
                    &ResetGeneration {
                        scope_hash: &sh_a,
                        mutation_hash: &mh_r1,
                        suffix_tail: "not-a-uuid",
                        now_ms: 35,
                    },
                ),
                Err(StoreError::Rejected(_))
            ));
            assert!(matches!(
                conversation_scopes::reset_generation(
                    w,
                    WS1,
                    &ResetGeneration {
                        scope_hash: &sh_a,
                        mutation_hash: &mh_r1,
                        suffix_tail: UUID_1,
                        now_ms: 36,
                    },
                )?,
                ResetGenerationOutcome::Reset {
                    previous_generation: 0,
                    ..
                }
            ));
            // Replay returns Duplicate.
            assert!(matches!(
                conversation_scopes::reset_generation(
                    w,
                    WS1,
                    &ResetGeneration {
                        scope_hash: &sh_a,
                        mutation_hash: &mh_r1,
                        suffix_tail: UUID_2,
                        now_ms: 37,
                    },
                )?,
                ResetGenerationOutcome::Duplicate { .. }
            ));

            let t1_1 = conversation_scopes::enqueue_turn(
                w,
                WS1,
                &NewScopeTurn {
                    scope_hash: &sh_a,
                    generation: 1,
                    turn_seq: None,
                    trigger_message_id: "r2_msg_1_1",
                    trigger_external_id: None,
                    route_kind: TurnRouteKind::Answer,
                    target_item_id: None,
                    reaction_emoji: None,
                    now_ms: 38,
                },
            )?;
            assert!(conversation_scopes::update_turn_status(
                w,
                WS1,
                &t1_1.id,
                TurnStatus::Delivered,
                None,
                Some(39),
            )?);

            // Stale-generation foreground knowledge write fails closed with Conflict.
            assert!(matches!(
                conversation_scopes::record_foreground_knowledge(
                    w,
                    WS1,
                    &sh_a,
                    0,
                    &mk_knowledge(90_000, Level::Never, "private", None),
                    40,
                ),
                Err(StoreError::Conflict(_))
            ));
            Ok::<_, StoreError>((t0_1.id, t0_2.id, t1_1.id))
        })
        .expect("turn send monotonic + gen reset + stale knowledge");

    // Verify monotonic final_sent, non-interleaved generation order, limit == 0, and cross-ws isolation.
    store
        .read(|r| {
            let t0 = conversation_scopes::get_turn(r, WS1, &t_g0_1)?.unwrap();
            assert_eq!(t0.sent_message_count, 1);
            assert_eq!(t0.milestone_count, 1);
            assert!(t0.final_sent);
            assert_eq!(t0.delivered_at, Some(33));

            let all_deliv = conversation_scopes::list_turns_by_scope_status(
                r,
                WS1,
                &sh_a,
                TurnStatus::Delivered,
                None,
                10,
            )?;
            let ids: Vec<&str> = all_deliv.iter().map(|t| t.id.as_str()).collect();
            assert_eq!(ids, vec![t_g0_1.as_str(), t_g0_2.as_str(), t_g1_1.as_str()]);

            let gen1_only = conversation_scopes::list_turns_by_scope_status(
                r,
                WS1,
                &sh_a,
                TurnStatus::Delivered,
                Some(1),
                10,
            )?;
            assert_eq!(gen1_only.len(), 1);
            assert_eq!(gen1_only[0].id, t_g1_1);

            // limit == 0 short-circuits to empty across list APIs.
            assert!(conversation_scopes::list_idle_open(r, WS1, i64::MAX, 0)?.is_empty());
            assert!(conversation_scopes::list_merged_into(r, WS1, &sh_b, 0)?.is_empty());
            assert!(
                conversation_scopes::list_turns_by_scope_status(
                    r,
                    WS1,
                    &sh_a,
                    TurnStatus::Delivered,
                    None,
                    0,
                )?
                .is_empty()
            );
            assert!(
                conversation_scopes::list_pending_turns_in_workspace(r, WS1, None, 0)?.is_empty()
            );
            assert!(
                conversation_scopes::list_turns_by_trigger_message(r, WS1, "r2_msg_0_1", 0)?
                    .is_empty()
            );
            assert!(
                conversation_scopes::list_tasks_by_scope_status(
                    r,
                    WS1,
                    &sh_a,
                    ScopeTaskStatus::Running,
                    0,
                )?
                .is_empty()
            );
            assert!(conversation_scopes::list_running_tasks_in_workspace(r, WS1, 0)?.is_empty());

            // Cross-workspace reads return None / empty / 0 / false.
            assert!(conversation_scopes::get(r, WS2, &sh_a)?.is_none());
            assert!(conversation_scopes::get(r, WS1, &sh_ws2)?.is_none());
            assert!(conversation_scopes::get_turn(r, WS2, &t_g0_1)?.is_none());
            assert!(
                conversation_scopes::get_active_turn_by_trigger(r, WS2, &sh_a, "r2_msg_0_1")?
                    .is_none()
            );
            assert!(
                conversation_scopes::list_turns_by_scope_status(
                    r,
                    WS2,
                    &sh_a,
                    TurnStatus::Delivered,
                    None,
                    10,
                )?
                .is_empty()
            );
            assert!(
                conversation_scopes::list_turns_by_trigger_message(r, WS2, "r2_msg_0_1", 10)?
                    .is_empty()
            );
            assert!(conversation_scopes::list_mutations(r, WS2, &sh_a)?.is_empty());
            assert_eq!(conversation_scopes::count_mutations(r, WS2, &sh_a)?, 0);
            Ok::<_, StoreError>(())
        })
        .expect("verify ordering, limit==0, and cross-ws read isolation");

    // P0-3: foreground truncation propagates to completed-but-undelivered tasks (not delivered ones)
    // and persists even after a subsequent reset_generation.
    let (t_undeliv, t_deliv) = store
        .write(|w| {
            for k in 0..MAX_KNOWLEDGE_RECORDS_PER_GENERATION {
                conversation_scopes::record_foreground_knowledge(
                    w,
                    WS1,
                    &sh_b,
                    0,
                    &mk_knowledge(91_000 + k, Level::Never, "private", None),
                    50,
                )?;
            }
            let undeliv = conversation_scopes::create_task(
                w,
                WS1,
                &NewScopeTask {
                    scope_hash: &sh_b,
                    generation: 0,
                    task_kind: ScopeTaskKind::Item,
                    item_id: Some("it_1"),
                    session_id: None,
                    ref_code: "r2undeliv001",
                    origin: ScopeTaskOrigin::Auto,
                    title: "Completed undelivered",
                    workspace_key: None,
                    trigger_message_id: "r2_b_1",
                    trigger_external_id: None,
                    now_ms: 51,
                },
            )?;
            let deliv = conversation_scopes::create_task(
                w,
                WS1,
                &NewScopeTask {
                    scope_hash: &sh_b,
                    generation: 0,
                    task_kind: ScopeTaskKind::Item,
                    item_id: Some("it_2"),
                    session_id: None,
                    ref_code: "r2deliv00001",
                    origin: ScopeTaskOrigin::Auto,
                    title: "Already delivered",
                    workspace_key: None,
                    trigger_message_id: "r2_b_2",
                    trigger_external_id: None,
                    now_ms: 52,
                },
            )?;
            // Mark undeliv Completed with result_delivered_at = NULL; mark deliv Completed with timestamp.
            assert!(conversation_scopes::update_task_status(
                w,
                WS1,
                &undeliv.id,
                ScopeTaskStatus::Completed,
                None,
                53,
            )?);
            assert!(conversation_scopes::update_task_status(
                w,
                WS1,
                &deliv.id,
                ScopeTaskStatus::Completed,
                Some(54),
                54,
            )?);
            // Overflow foreground gen=0 on sh_b.
            assert_eq!(
                conversation_scopes::record_foreground_knowledge(
                    w,
                    WS1,
                    &sh_b,
                    0,
                    &mk_knowledge(99_999, Level::Never, "private", None),
                    55,
                )?,
                RecordKnowledgeOutcome::Truncated
            );
            // Reset sh_b gen 0 -> 1 to clear scope.knowledge_truncated.
            let mh_b = mutation_hash(&sh_b, "r2_reset_b").unwrap();
            conversation_scopes::reset_generation(
                w,
                WS1,
                &ResetGeneration {
                    scope_hash: &sh_b,
                    mutation_hash: &mh_b,
                    suffix_tail: UUID_1,
                    now_ms: 56,
                },
            )?;
            Ok::<_, StoreError>((undeliv.id, deliv.id))
        })
        .expect("completed-undelivered truncation propagation");

    store
        .read(|r| {
            assert!(
                conversation_scopes::list_effective_task_knowledge(r, WS1, &t_undeliv)?.truncated,
                "completed-but-undelivered same-gen task must inherit knowledge_truncated=true"
            );
            assert!(
                !conversation_scopes::list_effective_task_knowledge(r, WS1, &t_deliv)?.truncated,
                "already-delivered same-gen task must remain knowledge_truncated=false"
            );
            assert!(matches!(
                conversation_scopes::list_effective_task_knowledge(r, WS2, &t_undeliv),
                Err(StoreError::NotFound(_))
            ));
            Ok::<_, StoreError>(())
        })
        .expect("verify effective task truncation");

    // P0-2: enqueue_turn rejected on merged scope.
    // P1-1: middle-join merge exceeding MAX_SCOPE_MERGE_HOPS rejected.
    store
        .write(|w| {
            assert!(conversation_scopes::merge_into(w, WS1, &sh_a, &sh_b, 60)?);
            assert!(matches!(
                conversation_scopes::enqueue_turn(
                    w,
                    WS1,
                    &NewScopeTurn {
                        scope_hash: &sh_a,
                        generation: 1,
                        turn_seq: None,
                        trigger_message_id: "r2_on_merged",
                        trigger_external_id: None,
                        route_kind: TurnRouteKind::Answer,
                        target_item_id: None,
                        reaction_emoji: None,
                        now_ms: 61,
                    },
                ),
                Err(StoreError::Conflict(_))
            ));
            let mut left = Vec::new();
            let mut right = Vec::new();
            for i in 0..5 {
                left.push(
                    conversation_scopes::open_or_get(
                        w,
                        &OpenScope {
                            scope_ref: &ConversationScopeRef::web_topic(WS1, format!("r2_l_{i}")),
                            title: None,
                            connection_id: None,
                            owner_user_id: "u_owner",
                            parent_scope_hash: None,
                            tool_scope: None,
                            now_ms: 70 + i,
                        },
                    )?
                    .scope
                    .scope_hash,
                );
                right.push(
                    conversation_scopes::open_or_get(
                        w,
                        &OpenScope {
                            scope_ref: &ConversationScopeRef::web_topic(WS1, format!("r2_r_{i}")),
                            title: None,
                            connection_id: None,
                            owner_user_id: "u_owner",
                            parent_scope_hash: None,
                            tool_scope: None,
                            now_ms: 80 + i,
                        },
                    )?
                    .scope
                    .scope_hash,
                );
            }
            for i in 0..4 {
                assert!(conversation_scopes::merge_into(
                    w,
                    WS1,
                    &left[i],
                    &left[i + 1],
                    90 + i as i64
                )?);
                assert!(conversation_scopes::merge_into(
                    w,
                    WS1,
                    &right[i],
                    &right[i + 1],
                    95 + i as i64
                )?);
            }
            // Joining two 4-hop chains creates 4 + 1 + 4 = 9 > MAX_SCOPE_MERGE_HOPS (8) -> Rejected.
            assert!(matches!(
                conversation_scopes::merge_into(w, WS1, &left[4], &right[0], 100),
                Err(StoreError::Rejected(_))
            ));
            Ok::<_, StoreError>(())
        })
        .expect("merged enqueue guard and middle-join hop guard");

    // P2-10: ingress trims root_id, maps whitespace-only to None, filters purged IS NULL, and ties by id ASC.
    let empty = serde_json::json!([]);
    let (id_trim_a, id_trim_b, id_blank, id_purged) = store
        .write(|w| {
            let a = ingress::insert(
                w,
                &NewInbound {
                    ws: WS1,
                    space_id: "spc_1",
                    external_id: "ext_r2_a",
                    thread_key: None,
                    reply_to: None,
                    root_id: Some("  om_r2_trim  "),
                    sender_account_id: None,
                    sender_party_id: None,
                    text: "a",
                    attachments: &empty,
                    mentions: &empty,
                    created: 500,
                    content_key: None,
                    fallback_from: None,
                    history: None,
                    seen_by: 0,
                },
            )?
            .unwrap();
            let b = ingress::insert(
                w,
                &NewInbound {
                    ws: WS1,
                    space_id: "spc_1",
                    external_id: "ext_r2_b",
                    thread_key: None,
                    reply_to: None,
                    root_id: Some("om_r2_trim"),
                    sender_account_id: None,
                    sender_party_id: None,
                    text: "b",
                    attachments: &empty,
                    mentions: &empty,
                    created: 500,
                    content_key: None,
                    fallback_from: None,
                    history: None,
                    seen_by: 0,
                },
            )?
            .unwrap();
            let blank = ingress::insert(
                w,
                &NewInbound {
                    ws: WS1,
                    space_id: "spc_1",
                    external_id: "ext_r2_blank",
                    thread_key: None,
                    reply_to: None,
                    root_id: Some("   \t  "),
                    sender_account_id: None,
                    sender_party_id: None,
                    text: "blank",
                    attachments: &empty,
                    mentions: &empty,
                    created: 501,
                    content_key: None,
                    fallback_from: None,
                    history: None,
                    seen_by: 0,
                },
            )?
            .unwrap();
            let purged = ingress::insert(
                w,
                &NewInbound {
                    ws: WS1,
                    space_id: "spc_1",
                    external_id: "ext_r2_purged",
                    thread_key: None,
                    reply_to: None,
                    root_id: Some("om_r2_trim"),
                    sender_account_id: None,
                    sender_party_id: None,
                    text: "purged",
                    attachments: &empty,
                    mentions: &empty,
                    created: 502,
                    content_key: None,
                    fallback_from: None,
                    history: None,
                    seen_by: 0,
                },
            )?
            .unwrap();
            Ok::<_, StoreError>((a, b, blank, purged))
        })
        .expect("insert ingress root_id regression rows");
    {
        let conn = open_fk_conn(&path);
        conn.execute(
            "UPDATE chan_messages SET purged = 600 WHERE id = ?1",
            params![id_purged],
        )
        .expect("mark message purged");
    }
    store
        .read(|r| {
            assert_eq!(
                ingress::root_id_of(r, "spc_1", &id_trim_a)?.as_deref(),
                Some("om_r2_trim")
            );
            assert_eq!(ingress::root_id_of(r, "spc_1", &id_blank)?, None);
            let mut expected = vec![id_trim_a.clone(), id_trim_b.clone()];
            expected.sort();
            assert_eq!(
                ingress::list_ids_by_root(r, "spc_1", "  om_r2_trim ", 10)?,
                expected
            );
            assert!(ingress::list_ids_by_root(r, "spc_1", "om_r2_trim", 0)?.is_empty());
            assert!(ingress::list_ids_by_root(r, "spc_1", "   ", 10)?.is_empty());
            Ok::<_, StoreError>(())
        })
        .expect("verify ingress root_id trimming, purged filter, and id tie-break");
}

#[test]
fn r3_create_task_rejects_merged_scope_with_conflict() {
    let (_dir, _path, store) = setup_store_with_seed();
    let ref_src = ConversationScopeRef::web_topic("default", "r3_merged_src");
    let ref_tgt = ConversationScopeRef::web_topic("default", "r3_merged_tgt");
    store
        .write(|w| {
            let src = conversation_scopes::open_or_get(
                w,
                &OpenScope {
                    scope_ref: &ref_src,
                    title: None,
                    connection_id: None,
                    owner_user_id: "u_owner",
                    parent_scope_hash: None,
                    tool_scope: None,
                    now_ms: 100,
                },
            )?;
            let tgt = conversation_scopes::open_or_get(
                w,
                &OpenScope {
                    scope_ref: &ref_tgt,
                    title: None,
                    connection_id: None,
                    owner_user_id: "u_owner",
                    parent_scope_hash: None,
                    tool_scope: None,
                    now_ms: 101,
                },
            )?;
            assert!(conversation_scopes::merge_into(
                w,
                "default",
                &src.scope.scope_hash,
                &tgt.scope.scope_hash,
                102,
            )?);
            let err = conversation_scopes::create_task(
                w,
                "default",
                &NewScopeTask {
                    scope_hash: &src.scope.scope_hash,
                    generation: 0,
                    task_kind: ScopeTaskKind::Research,
                    item_id: None,
                    session_id: Some("sess_1"),
                    ref_code: "r3merged0001",
                    origin: ScopeTaskOrigin::Auto,
                    title: "Task on merged scope",
                    workspace_key: None,
                    trigger_message_id: "msg_r3_merged",
                    trigger_external_id: None,
                    now_ms: 103,
                },
            )
            .expect_err("create_task on merged scope must return Conflict");
            assert!(matches!(err, StoreError::Conflict(_)), "got {err:?}");
            Ok::<_, StoreError>(())
        })
        .expect("verify create_task merged-scope guard");
}

#[test]
fn r3_create_task_rejects_stale_generation_with_conflict() {
    const UUID_GEN1: &str = "550e8400-e29b-41d4-a716-446655440301";
    let (_dir, _path, store) = setup_store_with_seed();
    let scope_ref = ConversationScopeRef::web_topic("default", "r3_stale_gen");
    store
        .write(|w| {
            let opened = conversation_scopes::open_or_get(
                w,
                &OpenScope {
                    scope_ref: &scope_ref,
                    title: None,
                    connection_id: None,
                    owner_user_id: "u_owner",
                    parent_scope_hash: None,
                    tool_scope: None,
                    now_ms: 200,
                },
            )?;
            let sh = opened.scope.scope_hash;
            let mh = mutation_hash(&sh, "r3_reset_1").expect("valid mutation hash");
            assert!(matches!(
                conversation_scopes::reset_generation(
                    w,
                    "default",
                    &ResetGeneration {
                        scope_hash: &sh,
                        mutation_hash: &mh,
                        suffix_tail: UUID_GEN1,
                        now_ms: 201,
                    },
                )?,
                ResetGenerationOutcome::Reset {
                    previous_generation: 0,
                    ..
                }
            ));
            let err = conversation_scopes::create_task(
                w,
                "default",
                &NewScopeTask {
                    scope_hash: &sh,
                    generation: 0,
                    task_kind: ScopeTaskKind::Research,
                    item_id: None,
                    session_id: Some("sess_1"),
                    ref_code: "r3stale00001",
                    origin: ScopeTaskOrigin::Auto,
                    title: "Task on stale generation",
                    workspace_key: None,
                    trigger_message_id: "msg_r3_stale",
                    trigger_external_id: None,
                    now_ms: 202,
                },
            )
            .expect_err("create_task on stale generation must return Conflict");
            assert!(matches!(err, StoreError::Conflict(_)), "got {err:?}");
            Ok::<_, StoreError>(())
        })
        .expect("verify create_task stale-generation guard");
}

#[test]
fn pr2b_cas_helpers_and_workspace_scoped_sweeps() {
    const UUID_G1: &str = "550e8400-e29b-41d4-a716-446655440401";
    let (_dir, path, store) = setup_store_with_seed();
    {
        let conn = open_fk_conn(&path);
        conn.execute_batch(
            "INSERT INTO items(id, workspace_id, no, kind, title, phase, created, updated) VALUES
                ('it_ws2_cas', 'ws_2', 1, 'task', 'WS2 Item', 'active', 1, 1);
             INSERT INTO sessions(id, workspace_id, item_id, no, harness, cwd, status, created, updated) VALUES
                ('sess_ws2_cas', 'ws_2', NULL, 1, 'claude', '/srv/ws2', 'idle', 1, 1);",
        )
        .expect("seed ws2 rows");
    }

    let ref_a = ConversationScopeRef::im_topic("default", "spc_1", "thr_cas_a");
    let ref_b = ConversationScopeRef::im_topic("default", "spc_1", "thr_cas_b");
    let ref_ws2 = ConversationScopeRef::im_topic("ws_2", "spc_2_other", "thr_cas_ws2");
    store
        .write(|w| {
            let sa = conversation_scopes::open_or_get(
                w,
                &OpenScope {
                    scope_ref: &ref_a,
                    title: Some("A"),
                    connection_id: Some("conn_1"),
                    owner_user_id: "u_owner",
                    parent_scope_hash: None,
                    tool_scope: None,
                    now_ms: 1_000,
                },
            )?
            .scope;
            let sb = conversation_scopes::open_or_get(
                w,
                &OpenScope {
                    scope_ref: &ref_b,
                    title: Some("B"),
                    connection_id: Some("conn_1"),
                    owner_user_id: "u_owner",
                    parent_scope_hash: None,
                    tool_scope: None,
                    now_ms: 1_000,
                },
            )?
            .scope;
            let s2 = conversation_scopes::open_or_get(
                w,
                &OpenScope {
                    scope_ref: &ref_ws2,
                    title: Some("WS2"),
                    connection_id: Some("conn_2"),
                    owner_user_id: "u_owner_2",
                    parent_scope_hash: None,
                    tool_scope: None,
                    now_ms: 1_000,
                },
            )?
            .scope;

            // `set_active_session_if_generation`: matches generation, rejects wrong generation and cross-ws session.
            assert!(matches!(
                conversation_scopes::set_active_session_if_generation(
                    w,
                    "default",
                    &sa.scope_hash,
                    0,
                    Some("sess_ws2_cas"),
                    1_001,
                ),
                Err(StoreError::NotFound(_))
            ));
            assert!(conversation_scopes::set_active_session_if_generation(
                w,
                "default",
                &sa.scope_hash,
                0,
                Some("sess_1"),
                1_002,
            )?);
            let t0 = conversation_scopes::enqueue_turn(
                w,
                "default",
                &NewScopeTurn {
                    scope_hash: &sa.scope_hash,
                    generation: 0,
                    turn_seq: None,
                    trigger_message_id: "msg_cas_0",
                    trigger_external_id: Some("om_cas_0"),
                    route_kind: TurnRouteKind::Answer,
                    target_item_id: None,
                    reaction_emoji: None,
                    now_ms: 1_003,
                },
            )?;
            let mh = mutation_hash(&sa.scope_hash, "cas_reset_1").unwrap();
            let _ = conversation_scopes::reset_generation(
                w,
                "default",
                &ResetGeneration {
                    scope_hash: &sa.scope_hash,
                    mutation_hash: &mh,
                    suffix_tail: UUID_G1,
                    now_ms: 1_004,
                },
            )?;
            // Stale generation session bind returns false and keeps active_session_id cleared.
            assert!(!conversation_scopes::set_active_session_if_generation(
                w,
                "default",
                &sa.scope_hash,
                0,
                Some("sess_1"),
                1_005,
            )?);
            assert_eq!(
                conversation_scopes::get(w, "default", &sa.scope_hash)?
                    .unwrap()
                    .active_session_id,
                None
            );
            // `transition_turn_status`: cannot revive queued turn concurrently cancelled by reset.
            assert!(!conversation_scopes::transition_turn_status(
                w,
                "default",
                &t0.id,
                TurnStatus::Queued,
                0,
                TurnStatus::Running,
                None,
                None,
            )?);

            // Workspace-scoped pending turn & running task queries isolate tenants and paginate.
            let t1 = conversation_scopes::enqueue_turn(
                w,
                "default",
                &NewScopeTurn {
                    scope_hash: &sa.scope_hash,
                    generation: 1,
                    turn_seq: None,
                    trigger_message_id: "msg_cas_1",
                    trigger_external_id: Some("om_cas_1"),
                    route_kind: TurnRouteKind::Answer,
                    target_item_id: None,
                    reaction_emoji: None,
                    now_ms: 1_006,
                },
            )?;
            let t2 = conversation_scopes::enqueue_turn(
                w,
                "ws_2",
                &NewScopeTurn {
                    scope_hash: &s2.scope_hash,
                    generation: 0,
                    turn_seq: None,
                    trigger_message_id: "msg_cas_ws2",
                    trigger_external_id: Some("om_cas_ws2"),
                    route_kind: TurnRouteKind::Answer,
                    target_item_id: None,
                    reaction_emoji: None,
                    now_ms: 1_007,
                },
            )?;
            let p_ws1 =
                conversation_scopes::list_pending_turns_in_workspace(w, "default", None, 10)?;
            assert_eq!(
                p_ws1.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(),
                vec![t1.id.as_str()]
            );
            let p_ws2 = conversation_scopes::list_pending_turns_in_workspace(w, "ws_2", None, 10)?;
            assert_eq!(
                p_ws2.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(),
                vec![t2.id.as_str()]
            );

            let tk1 = conversation_scopes::create_task(
                w,
                "default",
                &NewScopeTask {
                    scope_hash: &sa.scope_hash,
                    generation: 1,
                    task_kind: ScopeTaskKind::Research,
                    item_id: None,
                    session_id: Some("sess_1"),
                    ref_code: "casref000001",
                    origin: ScopeTaskOrigin::Auto,
                    title: "WS1 task",
                    workspace_key: None,
                    trigger_message_id: "msg_cas_1",
                    trigger_external_id: None,
                    now_ms: 1_008,
                },
            )?;
            let tk2 = conversation_scopes::create_task(
                w,
                "ws_2",
                &NewScopeTask {
                    scope_hash: &s2.scope_hash,
                    generation: 0,
                    task_kind: ScopeTaskKind::Research,
                    item_id: None,
                    session_id: Some("sess_ws2_cas"),
                    ref_code: "casref000002",
                    origin: ScopeTaskOrigin::Auto,
                    title: "WS2 task",
                    workspace_key: None,
                    trigger_message_id: "msg_cas_ws2",
                    trigger_external_id: None,
                    now_ms: 1_009,
                },
            )?;
            assert_eq!(
                conversation_scopes::list_running_tasks_in_workspace(w, "default", 10)?
                    .into_iter()
                    .map(|t| t.id)
                    .collect::<Vec<_>>(),
                vec![tk1.id]
            );
            assert_eq!(
                conversation_scopes::list_running_tasks_in_workspace(w, "ws_2", 10)?
                    .into_iter()
                    .map(|t| t.id)
                    .collect::<Vec<_>>(),
                vec![tk2.id]
            );
            assert_eq!(
                conversation_scopes::list_open_scopes_for_container(
                    w,
                    "default",
                    ScopeSurface::Channel,
                    "spc_1",
                    None,
                    10,
                )?
                .len(),
                2
            );

            // `expire_scope_if_idle`: skips recently touched scope and merged scope (preserving `merged_into_scope_hash`).
            assert!(conversation_scopes::touch_activity(
                w,
                "default",
                &sb.scope_hash,
                50_000
            )?);
            assert_eq!(
                conversation_scopes::expire_scope_if_idle(
                    w,
                    "default",
                    &sb.scope_hash,
                    10_000,
                    50_001
                )?,
                None
            );
            assert!(conversation_scopes::merge_into(
                w,
                "default",
                &sa.scope_hash,
                &sb.scope_hash,
                50_002,
            )?);
            assert_eq!(
                conversation_scopes::expire_scope_if_idle(
                    w,
                    "default",
                    &sa.scope_hash,
                    99_999,
                    99_999
                )?,
                None
            );
            let merged_after = conversation_scopes::get(w, "default", &sa.scope_hash)?.unwrap();
            assert_eq!(merged_after.state, ScopeState::Merged);
            assert_eq!(
                merged_after.merged_into_scope_hash.as_deref(),
                Some(sb.scope_hash.as_str())
            );
            // Idle open scope expires cleanly and returns its prior active_session_id.
            assert!(conversation_scopes::set_active_session_if_generation(
                w,
                "default",
                &sb.scope_hash,
                0,
                Some("sess_1"),
                50_003,
            )?);
            assert_eq!(
                conversation_scopes::expire_scope_if_idle(
                    w,
                    "default",
                    &sb.scope_hash,
                    99_999,
                    99_999
                )?,
                Some(Some("sess_1".to_string()))
            );
            let expired_after = conversation_scopes::get(w, "default", &sb.scope_hash)?.unwrap();
            assert_eq!(expired_after.state, ScopeState::Expired);
            assert_eq!(expired_after.active_session_id, None);
            Ok::<_, StoreError>(())
        })
        .expect("verify PR 2b CAS helpers and workspace-scoped sweeps");
}

#[test]
fn r2_scope_session_cas_claim_tighten_and_keyset_guards() {
    use steve_types::{CommandBoundary, CommandToolScope, CommandToolTier, Level};

    const UUID_G1: &str = "550e8400-e29b-41d4-a716-446655440501";
    let (_dir, path, store) = setup_store_with_seed();
    let conn_id = "conn_1";
    let owner_id = "u_owner";
    let ts_private = CommandToolScope {
        tier: CommandToolTier::FullReadOnly,
        boundary: CommandBoundary::Private,
        space_disclosure: Level::Public,
        ws: "default".into(),
        space_id: "spc_r2".into(),
        connection_id: conn_id.into(),
        user_id: owner_id.into(),
        owner_only: true,
        has_cal_read: true,
        external_or_unknown: false,
    };
    let ts_external = CommandToolScope {
        tier: CommandToolTier::SpaceOnly,
        boundary: CommandBoundary::External,
        space_disclosure: Level::Conclusion,
        ws: "default".into(),
        space_id: "spc_r2".into(),
        connection_id: conn_id.into(),
        user_id: owner_id.into(),
        owner_only: false,
        has_cal_read: false,
        external_or_unknown: true,
    };
    let ts_other_ws = CommandToolScope {
        ws: "ws_other".into(),
        ..ts_external.clone()
    };

    {
        let conn = open_fk_conn(&path);
        conn.execute_batch(
            "INSERT INTO items(id, workspace_id, no, kind, title, phase, created, updated) VALUES
                ('it_r2', 'default', 901, 'task', 'Item R2', 'active', 1, 1);
             INSERT INTO sessions(id, workspace_id, item_id, no, harness, cwd, status, readonly, created, updated) VALUES
                ('sess_r2_ok', 'default', NULL, 1, 'codex', '', 'idle', 0, 1, 1),
                ('sess_r2_item', 'default', 'it_r2', 1, 'codex', '', 'idle', 0, 1, 1),
                ('sess_r2_ro', 'default', NULL, 2, 'codex', '', 'idle', 1, 1, 1),
                ('sess_r2_ended', 'default', NULL, 3, 'codex', '', 'ended', 0, 1, 1),
                ('sess_r2_plain', 'default', NULL, 4, 'codex', '', 'idle', 0, 1, 1),
                ('sess_r2_badjson', 'default', NULL, 5, 'codex', '', 'idle', 0, 1, 1),
                ('sess_r2_nobind', 'default', NULL, 6, 'codex', '', 'idle', 0, 1, 1);",
        )
        .expect("seed r2 rows");
    }

    let (s1_hash, s2_hash, s3_hash, t1_id, t2_id) = store
        .write(|w| {
            let s1 = conversation_scopes::open_or_get(
                w,
                &OpenScope {
                    scope_ref: &ConversationScopeRef::im_topic("default", "spc_r2", "th_1"),
                    title: Some("T1"),
                    connection_id: Some(conn_id),
                    owner_user_id: owner_id,
                    parent_scope_hash: None,
                    tool_scope: Some(&ts_private),
                    now_ms: 100,
                },
            )?
            .scope;
            let s2 = conversation_scopes::open_or_get(
                w,
                &OpenScope {
                    scope_ref: &ConversationScopeRef::im_topic("default", "spc_r2", "th_2"),
                    title: Some("T2"),
                    connection_id: Some(conn_id),
                    owner_user_id: owner_id,
                    parent_scope_hash: None,
                    tool_scope: Some(&ts_private),
                    now_ms: 100,
                },
            )?
            .scope;
            let s3 = conversation_scopes::open_or_get(
                w,
                &OpenScope {
                    scope_ref: &ConversationScopeRef::im_topic("default", "spc_r2", "th_3"),
                    title: Some("T3"),
                    connection_id: Some(conn_id),
                    owner_user_id: owner_id,
                    parent_scope_hash: None,
                    tool_scope: Some(&ts_private),
                    now_ms: 90,
                },
            )?
            .scope;

            for bad_sid in ["sess_r2_item", "sess_r2_ro", "sess_r2_ended"] {
                assert!(matches!(
                    conversation_scopes::set_active_session_if_generation(
                        w,
                        "default",
                        &s1.scope_hash,
                        0,
                        Some(bad_sid),
                        101,
                    ),
                    Err(StoreError::Rejected(_))
                ));
            }
            assert!(conversation_scopes::set_state(
                w,
                "default",
                &s3.scope_hash,
                ScopeState::Closed,
                101,
            )?);
            assert!(!conversation_scopes::set_active_session_if_generation(
                w,
                "default",
                &s3.scope_hash,
                0,
                Some("sess_r2_ok"),
                102,
            )?);
            assert!(conversation_scopes::set_state(
                w,
                "default",
                &s3.scope_hash,
                ScopeState::Open,
                103,
            )?);

            let mut seen_scopes = Vec::new();
            let mut cursor: Option<(i64, String)> = None;
            loop {
                let page = conversation_scopes::list_open_scopes_for_container(
                    w,
                    "default",
                    ScopeSurface::Channel,
                    "spc_r2",
                    cursor.as_ref().map(|(ts, h)| (*ts, h.as_str())),
                    1,
                )?;
                if page.is_empty() {
                    break;
                }
                cursor = page.last().map(|s| (s.last_activity_at, s.scope_hash.clone()));
                seen_scopes.extend(page.into_iter().map(|s| s.scope_hash));
            }
            assert_eq!(seen_scopes.len(), 3);

            let t1 = conversation_scopes::enqueue_turn(
                w,
                "default",
                &NewScopeTurn {
                    scope_hash: &s1.scope_hash,
                    generation: 0,
                    turn_seq: None,
                    trigger_message_id: "m_r2_1",
                    trigger_external_id: None,
                    route_kind: TurnRouteKind::Answer,
                    target_item_id: None,
                    reaction_emoji: None,
                    now_ms: 200,
                },
            )?;
            let t2 = conversation_scopes::enqueue_turn(
                w,
                "default",
                &NewScopeTurn {
                    scope_hash: &s1.scope_hash,
                    generation: 0,
                    turn_seq: None,
                    trigger_message_id: "m_r2_2",
                    trigger_external_id: None,
                    route_kind: TurnRouteKind::Answer,
                    target_item_id: None,
                    reaction_emoji: None,
                    now_ms: 200,
                },
            )?;
            assert_eq!(
                conversation_scopes::expire_scope_if_idle(w, "default", &s1.scope_hash, 999, 999)?,
                None
            );

            let p1 = conversation_scopes::list_pending_turns_in_workspace(w, "default", None, 1)?;
            assert_eq!(p1.len(), 1);
            let p2 = conversation_scopes::list_pending_turns_in_workspace(
                w,
                "default",
                Some((p1[0].created_at, p1[0].id.as_str())),
                1,
            )?;
            assert_eq!(p2.len(), 1);
            assert_ne!(p1[0].id, p2[0].id);

            assert!(matches!(
                conversation_scopes::claim_next_queued_turn(w, "default", &s1.scope_hash)?,
                conversation_scopes::ClaimNextTurnOutcome::Claimed { ref turn, .. } if turn.id == t1.id
            ));
            assert!(matches!(
                conversation_scopes::claim_next_queued_turn(w, "default", &s1.scope_hash)?,
                conversation_scopes::ClaimNextTurnOutcome::AlreadyRunning { ref turn, .. } if turn.id == t1.id
            ));
            assert_eq!(
                conversation_scopes::expire_scope_if_idle(w, "default", &s1.scope_hash, 999, 999)?,
                None
            );
            assert!(conversation_scopes::set_active_session_if_generation(
                w,
                "default",
                &s2.scope_hash,
                0,
                Some("sess_r2_nobind"),
                205,
            )?);
            Ok::<_, StoreError>((s1.scope_hash, s2.scope_hash, s3.scope_hash, t1.id, t2.id))
        })
        .expect("run r2 store guard setup");

    {
        let conn = open_fk_conn(&path);
        let bind_json = serde_json::json!({
            "scope_session": true,
            "scope_hash": s1_hash,
            "generation": 0,
            "read_only": true,
            "tool_scope": ts_private,
        })
        .to_string();
        let bad_json = serde_json::json!({
            "scope_session": true,
            "scope_hash": s1_hash,
            "generation": 0,
            "read_only": true,
            "tool_scope": {"bogus": true},
        })
        .to_string();
        conn.execute(
            "INSERT INTO events (session_id, ts, kind, data) VALUES (?1, 1, 'system', ?2)",
            rusqlite::params!["sess_r2_ok", bind_json],
        )
        .expect("insert valid binding");
        conn.execute(
            "INSERT INTO events (session_id, ts, kind, data) VALUES (?1, 1, 'system', ?2)",
            rusqlite::params!["sess_r2_badjson", bad_json],
        )
        .expect("insert malformed binding");
    }

    store
        .write(|w| {
            let _ = (&s2_hash, &s3_hash);
            assert_eq!(
                conversation_scopes::validate_live_scope_session_in(w, "default", "sess_r2_plain")?,
                conversation_scopes::LiveScopeSessionState::NotScope
            );
            assert!(matches!(
                conversation_scopes::validate_live_scope_session_in(
                    w,
                    "default",
                    "sess_r2_badjson"
                )?,
                conversation_scopes::LiveScopeSessionState::Denied {
                    reason: "malformed_tool_scope"
                }
            ));
            assert!(matches!(
                conversation_scopes::validate_live_scope_session_in(w, "default", "sess_r2_ok")?,
                conversation_scopes::LiveScopeSessionState::Active {
                    ref effective_tool_scope,
                    ..
                } if effective_tool_scope.owner_only && effective_tool_scope.has_cal_read
            ));
            assert!(matches!(
                conversation_scopes::validate_live_scope_session_in(
                    w,
                    "default",
                    "sess_r2_nobind"
                )?,
                conversation_scopes::LiveScopeSessionState::Denied {
                    reason: "active_scope_session_missing_binding"
                }
            ));
            let intersected = conversation_scopes::intersect_command_tool_scope(
                &ts_private,
                &ts_external,
                "default",
            )
            .expect("same identity intersects");
            assert_eq!(intersected.tier, CommandToolTier::SpaceOnly);
            assert_eq!(intersected.boundary, CommandBoundary::External);
            assert_eq!(intersected.space_disclosure, Level::Conclusion);
            assert!(!intersected.owner_only);
            assert!(!intersected.has_cal_read);
            assert!(intersected.external_or_unknown);

            let mh_fail = mutation_hash(&s1_hash, "tighten_fail").unwrap();
            assert!(matches!(
                conversation_scopes::tighten_and_reset_generation(
                    w,
                    "default",
                    &ResetGeneration {
                        scope_hash: &s1_hash,
                        mutation_hash: &mh_fail,
                        suffix_tail: UUID_G1,
                        now_ms: 210,
                    },
                    Some(&ts_other_ws),
                ),
                Err(StoreError::NotFound(_))
            ));
            let unchanged = conversation_scopes::get(w, "default", &s1_hash)?.unwrap();
            assert_eq!(unchanged.generation, 0);
            assert_eq!(unchanged.tool_scope.as_ref(), Some(&ts_private));

            let mh_ok = mutation_hash(&s1_hash, "tighten_ok").unwrap();
            assert!(matches!(
                conversation_scopes::tighten_and_reset_generation(
                    w,
                    "default",
                    &ResetGeneration {
                        scope_hash: &s1_hash,
                        mutation_hash: &mh_ok,
                        suffix_tail: UUID_G1,
                        now_ms: 211,
                    },
                    Some(&ts_external),
                )?,
                ResetGenerationOutcome::Reset { ref scope, .. }
                    if scope.generation == 1 && scope.tool_scope.as_ref() == Some(&ts_external)
            ));
            assert!(matches!(
                conversation_scopes::validate_live_scope_session_in(w, "default", "sess_r2_ok")?,
                conversation_scopes::LiveScopeSessionState::Denied {
                    reason: "scope_generation_stale"
                }
            ));
            assert!(!conversation_scopes::record_turn_send(
                w,
                "default",
                &t1_id,
                0,
                false,
                true,
                Some(212)
            )?);
            assert!(!conversation_scopes::record_turn_send(
                w,
                "default",
                &t2_id,
                0,
                false,
                true,
                Some(212)
            )?);
            assert!(
                !conversation_scopes::get_turn(w, "default", &t1_id)?
                    .unwrap()
                    .final_sent
            );
            assert!(
                !conversation_scopes::get_turn(w, "default", &t2_id)?
                    .unwrap()
                    .final_sent
            );
            Ok::<_, StoreError>(())
        })
        .expect("verify r2 binding, atomic tighten, and guarded record_turn_send");
}

#[test]
fn pr4a_bounded_turn_send_task_cap_workspace_busy_and_cas_helpers() {
    let (_dir, path, store) = setup_store_with_seed();
    {
        let conn = open_fk_conn(&path);
        conn.execute_batch(
            "INSERT INTO items(id, workspace_id, no, kind, title, phase, created, updated) VALUES
                ('it_pr4a_3', 'default', 3, 'task', 'Item 3', 'active', 1, 1),
                ('it_pr4a_other', 'ws_2', 1, 'task', 'Other Item', 'active', 1, 1);",
        )
        .expect("seed extra items");
    }
    let (it1, it2, it3, it_other) = ("it_1", "it_2", "it_pr4a_3", "it_pr4a_other");
    let other_ws_id = "ws_2";
    let other_owner = "u_other_pr4a";

    let sref = ConversationScopeRef::im_topic("default", "spc_1", "omt_pr4a");
    let sref_other = ConversationScopeRef::im_topic(other_ws_id, "spc_o", "omt_pr4a_o");
    let sref_closed = ConversationScopeRef::im_topic("default", "spc_1", "omt_pr4a_closed");
    let sref_expired = ConversationScopeRef::im_topic("default", "spc_1", "omt_pr4a_expired");
    let wk = steve_types::format_workspace_key("nod_1", "/repos/app").unwrap();

    let (scope_hash, wk_other) = store
        .write(|w| {
            let scope = conversation_scopes::open_or_get(
                w,
                &OpenScope {
                    scope_ref: &sref,
                    title: Some("PR4a"),
                    connection_id: Some("conn_1"),
                    owner_user_id: "u_owner",
                    parent_scope_hash: None,
                    tool_scope: None,
                    now_ms: 100,
                },
            )?
            .scope;
            let scope_other = conversation_scopes::open_or_get(
                w,
                &OpenScope {
                    scope_ref: &sref_other,
                    title: Some("Other"),
                    connection_id: Some("conn_2"),
                    owner_user_id: other_owner,
                    parent_scope_hash: None,
                    tool_scope: None,
                    now_ms: 100,
                },
            )?
            .scope;
            let scope_closed = conversation_scopes::open_or_get(
                w,
                &OpenScope {
                    scope_ref: &sref_closed,
                    title: Some("Closed"),
                    connection_id: Some("conn_1"),
                    owner_user_id: "u_owner",
                    parent_scope_hash: None,
                    tool_scope: None,
                    now_ms: 100,
                },
            )?
            .scope;
            let scope_expired = conversation_scopes::open_or_get(
                w,
                &OpenScope {
                    scope_ref: &sref_expired,
                    title: Some("Expired"),
                    connection_id: Some("conn_1"),
                    owner_user_id: "u_owner",
                    parent_scope_hash: None,
                    tool_scope: None,
                    now_ms: 100,
                },
            )?
            .scope;
            assert!(conversation_scopes::set_state(
                w,
                "default",
                &scope_closed.scope_hash,
                ScopeState::Closed,
                101,
            )?);
            assert!(conversation_scopes::set_state(
                w,
                "default",
                &scope_expired.scope_hash,
                ScopeState::Expired,
                101,
            )?);

            let turn = conversation_scopes::enqueue_turn(
                w,
                "default",
                &NewScopeTurn {
                    scope_hash: &scope.scope_hash,
                    generation: 0,
                    turn_seq: None,
                    trigger_message_id: "cm_t1",
                    trigger_external_id: Some("om_t1"),
                    route_kind: TurnRouteKind::Answer,
                    target_item_id: None,
                    reaction_emoji: None,
                    now_ms: 110,
                },
            )?;
            assert_eq!(
                conversation_scopes::try_record_turn_send(
                    w,
                    "default",
                    &turn.id,
                    0,
                    false,
                    false,
                    6,
                    5,
                    Some(111)
                )?,
                conversation_scopes::RecordTurnSendOutcome::NotRunning
            );
            assert!(conversation_scopes::transition_turn_status(
                w,
                "default",
                &turn.id,
                TurnStatus::Queued,
                0,
                TurnStatus::Running,
                None,
                None,
            )?);
            for i in 1..=5 {
                assert_eq!(
                    conversation_scopes::try_record_turn_send(
                        w,
                        "default",
                        &turn.id,
                        0,
                        true,
                        false,
                        6,
                        5,
                        Some(110 + i),
                    )?,
                    conversation_scopes::RecordTurnSendOutcome::Recorded
                );
            }
            assert_eq!(
                conversation_scopes::try_record_turn_send(
                    w,
                    "default",
                    &turn.id,
                    0,
                    true,
                    false,
                    6,
                    5,
                    Some(120)
                )?,
                conversation_scopes::RecordTurnSendOutcome::MilestoneLimitReached
            );
            assert_eq!(
                conversation_scopes::try_record_turn_send(
                    w,
                    "default",
                    &turn.id,
                    1,
                    false,
                    false,
                    6,
                    5,
                    Some(121)
                )?,
                conversation_scopes::RecordTurnSendOutcome::StaleGeneration
            );
            assert_eq!(
                conversation_scopes::try_record_turn_send(
                    w,
                    "default",
                    &turn.id,
                    0,
                    false,
                    false,
                    6,
                    5,
                    Some(122)
                )?,
                conversation_scopes::RecordTurnSendOutcome::Recorded
            );
            assert_eq!(
                conversation_scopes::try_record_turn_send(
                    w,
                    "default",
                    &turn.id,
                    0,
                    false,
                    false,
                    6,
                    5,
                    Some(123)
                )?,
                conversation_scopes::RecordTurnSendOutcome::MessageLimitReached
            );
            assert_eq!(
                conversation_scopes::try_record_turn_send(
                    w,
                    "default",
                    &turn.id,
                    0,
                    false,
                    true,
                    7,
                    5,
                    Some(124)
                )?,
                conversation_scopes::RecordTurnSendOutcome::Recorded
            );
            assert_eq!(
                conversation_scopes::try_record_turn_send(
                    w,
                    "default",
                    &turn.id,
                    0,
                    false,
                    true,
                    10,
                    5,
                    Some(125)
                )?,
                conversation_scopes::RecordTurnSendOutcome::AlreadyFinal
            );

            let t1 = match conversation_scopes::create_task_bounded(
                w,
                "default",
                &NewScopeTask {
                    scope_hash: &scope.scope_hash,
                    generation: 0,
                    task_kind: ScopeTaskKind::Item,
                    item_id: Some(it1),
                    session_id: None,
                    ref_code: "aabbccddeef1",
                    origin: ScopeTaskOrigin::Explicit,
                    title: "Task 1",
                    workspace_key: Some(&wk),
                    trigger_message_id: "cm_t1",
                    trigger_external_id: None,
                    now_ms: 200,
                },
                2,
            )? {
                conversation_scopes::CreateTaskOutcome::Created(t) => t,
                other => panic!("expected Created t1, got {other:?}"),
            };
            assert_eq!(
                conversation_scopes::create_task_bounded(
                    w,
                    "default",
                    &NewScopeTask {
                        scope_hash: &scope.scope_hash,
                        generation: 0,
                        task_kind: ScopeTaskKind::Item,
                        item_id: Some(it2),
                        session_id: None,
                        ref_code: "aabbccddeef2",
                        origin: ScopeTaskOrigin::Explicit,
                        title: "Same WS busy",
                        workspace_key: Some(&wk),
                        trigger_message_id: "cm_t2",
                        trigger_external_id: None,
                        now_ms: 201,
                    },
                    2,
                )?,
                conversation_scopes::CreateTaskOutcome::WorkspaceBusy {
                    conflicting_ref: Some("aabbccddeef1".into()),
                }
            );
            assert_eq!(
                conversation_scopes::create_task_bounded(
                    w,
                    other_ws_id,
                    &NewScopeTask {
                        scope_hash: &scope_other.scope_hash,
                        generation: 0,
                        task_kind: ScopeTaskKind::Item,
                        item_id: Some(it_other),
                        session_id: None,
                        ref_code: "aabbccddeef9",
                        origin: ScopeTaskOrigin::Explicit,
                        title: "Cross WS busy",
                        workspace_key: Some(&wk),
                        trigger_message_id: "cm_to",
                        trigger_external_id: None,
                        now_ms: 202,
                    },
                    2,
                )?,
                conversation_scopes::CreateTaskOutcome::WorkspaceBusy {
                    conflicting_ref: None,
                }
            );
            let t2 = match conversation_scopes::create_task_bounded(
                w,
                "default",
                &NewScopeTask {
                    scope_hash: &scope.scope_hash,
                    generation: 0,
                    task_kind: ScopeTaskKind::Item,
                    item_id: Some(it2),
                    session_id: None,
                    ref_code: "aabbccddeef2",
                    origin: ScopeTaskOrigin::Explicit,
                    title: "Task 2",
                    workspace_key: None,
                    trigger_message_id: "cm_t2",
                    trigger_external_id: None,
                    now_ms: 203,
                },
                2,
            )? {
                conversation_scopes::CreateTaskOutcome::Created(t) => t,
                other => panic!("expected Created t2, got {other:?}"),
            };
            assert_eq!(
                conversation_scopes::create_task_bounded(
                    w,
                    "default",
                    &NewScopeTask {
                        scope_hash: &scope.scope_hash,
                        generation: 0,
                        task_kind: ScopeTaskKind::Item,
                        item_id: Some(it3),
                        session_id: None,
                        ref_code: "aabbccddeef3",
                        origin: ScopeTaskOrigin::Explicit,
                        title: "Cap exceeded",
                        workspace_key: None,
                        trigger_message_id: "cm_t3",
                        trigger_external_id: None,
                        now_ms: 204,
                    },
                    2,
                )?,
                conversation_scopes::CreateTaskOutcome::CapExceeded
            );
            for closed_hash in [&scope_closed.scope_hash, &scope_expired.scope_hash] {
                assert_eq!(
                    conversation_scopes::create_task_bounded(
                        w,
                        "default",
                        &NewScopeTask {
                            scope_hash: closed_hash,
                            generation: 0,
                            task_kind: ScopeTaskKind::Item,
                            item_id: Some(it3),
                            session_id: None,
                            ref_code: "aabbccddeef4",
                            origin: ScopeTaskOrigin::Explicit,
                            title: "Closed reject",
                            workspace_key: None,
                            trigger_message_id: "cm_t4",
                            trigger_external_id: None,
                            now_ms: 205,
                        },
                        2,
                    )?,
                    conversation_scopes::CreateTaskOutcome::ScopeNotOpen
                );
            }
            assert!(conversation_scopes::transition_task_status(
                w,
                "default",
                &t1.id,
                ScopeTaskStatus::Running,
                ScopeTaskStatus::Completed,
                Some(300),
                300,
            )?);
            assert!(!conversation_scopes::transition_task_status(
                w,
                "default",
                &t1.id,
                ScopeTaskStatus::Running,
                ScopeTaskStatus::Failed,
                Some(301),
                301,
            )?);
            let recent = conversation_scopes::list_recent_tasks_by_scope(
                w,
                "default",
                &scope.scope_hash,
                10,
            )?;
            assert_eq!(recent.len(), 2);
            assert_eq!(recent[0].id, t2.id);
            assert_eq!(recent[1].id, t1.id);
            assert!(
                conversation_scopes::list_recent_tasks_by_scope(
                    w,
                    other_ws_id,
                    &scope.scope_hash,
                    10,
                )?
                .is_empty()
            );

            // P1-3 regression: when `workspace_key` is held by another workspace's running task,
            // an unrelated constraint violation (e.g. duplicate `item_id` or `(scope_hash, ref_code)`)
            // must surface as `Err(StoreError::Rejected(_))` instead of `WorkspaceBusy`.
            let wk_other = steve_types::format_workspace_key("nod_2", "/repos/isolated").unwrap();
            assert!(matches!(
                conversation_scopes::create_task_bounded(
                    w,
                    other_ws_id,
                    &NewScopeTask {
                        scope_hash: &scope_other.scope_hash,
                        generation: 0,
                        task_kind: ScopeTaskKind::Item,
                        item_id: Some(it_other),
                        session_id: None,
                        ref_code: "bbccddeeff01",
                        origin: ScopeTaskOrigin::Explicit,
                        title: "Hold wk in ws_2",
                        workspace_key: Some(&wk_other),
                        trigger_message_id: "cm_other_hold",
                        trigger_external_id: None,
                        now_ms: 400,
                    },
                    2,
                )?,
                conversation_scopes::CreateTaskOutcome::Created(_)
            ));
            assert_eq!(
                conversation_scopes::create_task_bounded(
                    w,
                    "default",
                    &NewScopeTask {
                        scope_hash: &scope.scope_hash,
                        generation: 0,
                        task_kind: ScopeTaskKind::Item,
                        item_id: Some(it3),
                        session_id: None,
                        ref_code: "bbccddeeff03",
                        origin: ScopeTaskOrigin::Explicit,
                        title: "Real cross-workspace busy",
                        workspace_key: Some(&wk_other),
                        trigger_message_id: "cm_real_busy",
                        trigger_external_id: None,
                        now_ms: 400,
                    },
                    4,
                )?,
                conversation_scopes::CreateTaskOutcome::WorkspaceBusy {
                    conflicting_ref: None,
                }
            );
            Ok::<_, StoreError>((scope.scope_hash, wk_other))
        })
        .expect("verify pr4a bounded helpers");
    // SQLite inspects indexes in reverse creation order, so `conversation_scope_tasks_workspace_busy`
    // otherwise fires before table-level `UNIQUE` constraints when both collide on the same row.
    // Adding matching unique indexes after migration exposes SQLite's genuine `item_id` and
    // `(scope_hash, ref_code)` `SQLITE_CONSTRAINT_UNIQUE` errors while `wk_other` stays running in `ws_2`.
    {
        let conn = open_fk_conn(&path);
        conn.execute_batch(
            "CREATE UNIQUE INDEX test_p1_3_item_first ON conversation_scope_tasks(item_id);
             CREATE UNIQUE INDEX test_p1_3_ref_first ON conversation_scope_tasks(scope_hash, ref_code);",
        )
        .expect("install test index order");
    }
    store
        .write(|w| {
            let dup_item_err = conversation_scopes::create_task_bounded(
                w,
                "default",
                &NewScopeTask {
                    scope_hash: &scope_hash,
                    generation: 0,
                    task_kind: ScopeTaskKind::Item,
                    item_id: Some(it2),
                    session_id: None,
                    ref_code: "bbccddeeff02",
                    origin: ScopeTaskOrigin::Explicit,
                    title: "Duplicate item_id while wk_other is busy",
                    workspace_key: Some(&wk_other),
                    trigger_message_id: "cm_dup_item",
                    trigger_external_id: None,
                    now_ms: 401,
                },
                4,
            );
            assert!(
                matches!(dup_item_err, Err(StoreError::Rejected(_))),
                "expected unrelated unique constraint rejection, got {dup_item_err:?}"
            );
            let dup_ref_err = conversation_scopes::create_task_bounded(
                w,
                "default",
                &NewScopeTask {
                    scope_hash: &scope_hash,
                    generation: 0,
                    task_kind: ScopeTaskKind::Item,
                    item_id: Some(it3),
                    session_id: None,
                    ref_code: "aabbccddeef2",
                    origin: ScopeTaskOrigin::Explicit,
                    title: "Duplicate (scope_hash, ref_code) while wk_other is busy",
                    workspace_key: Some(&wk_other),
                    trigger_message_id: "cm_dup_ref",
                    trigger_external_id: None,
                    now_ms: 402,
                },
                4,
            );
            assert!(
                matches!(dup_ref_err, Err(StoreError::Rejected(_))),
                "expected unrelated ref_code unique rejection, got {dup_ref_err:?}"
            );
            Ok::<_, StoreError>(())
        })
        .expect("verify unrelated constraint rejections while workspace_key is busy");
}

#[test]
fn pr4b_validate_live_scope_session_promote_prior_turns_and_task_counters() {
    use steve_store::conversation_scopes::{
        self, LiveScopeSessionState, NewScopeTask, NewScopeTurn, OpenScope, PromoteTurnOutcome,
        ResetGeneration, ScopeSessionRole, ScopeTaskKind, ScopeTaskOrigin, ScopeTaskStatus,
        TurnRouteKind, TurnStatus,
    };
    use steve_types::{
        CommandBoundary, CommandToolScope, CommandToolTier, ConversationScopeRef, Level,
        mutation_hash,
    };

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("pr4b_store.sqlite3");
    let store = Store::open(&path, NoPublisher).unwrap();
    store.ensure_workspace().unwrap();
    {
        let conn = open_fk_conn(&path);
        conn.execute_batch(
            "INSERT OR IGNORE INTO parties(id, workspace_id, type, name, created_by, created, updated) VALUES
                ('p_pr4b', 'default', 'person', 'Owner', 'u_owner', 1, 1);
             INSERT OR IGNORE INTO accounts(id, workspace_id, system_id, family, party_id, kind, handle, handle_display, display_name, source, created, updated) VALUES
                ('acc_pr4b', 'default', 'chat', 'other', 'p_pr4b', 'personal', 'u_pr4b', 'u_pr4b', 'Owner', 'connect', 1, 1);
             INSERT OR IGNORE INTO connections(id, workspace_id, account_id, adapter, auth, status, caps, created_by, created, updated) VALUES
                ('conn_pr4b', 'default', 'acc_pr4b', 'ext_ws', 'credential', 'ok', '[]', 'u_owner', 1, 1);",
        )
        .unwrap();
    }
    let ts_priv = CommandToolScope {
        tier: CommandToolTier::FullReadOnly,
        boundary: CommandBoundary::Private,
        space_disclosure: Level::Conclusion,
        ws: "default".into(),
        space_id: "sp_pr4b".into(),
        connection_id: "conn_pr4b".into(),
        user_id: "u_owner".into(),
        owner_only: true,
        has_cal_read: true,
        external_or_unknown: false,
    };
    let ts_wide = CommandToolScope {
        boundary: CommandBoundary::External,
        owner_only: false,
        external_or_unknown: true,
        ..ts_priv.clone()
    };
    let sref = ConversationScopeRef::im_topic("default", "sp_pr4b", "th_pr4b");
    let sh = store
        .write(|w| {
            Ok::<_, StoreError>(
                conversation_scopes::open_or_get(
                    w,
                    &OpenScope {
                        scope_ref: &sref,
                        title: Some("PR4b Scope"),
                        connection_id: Some("conn_pr4b"),
                        owner_user_id: "u_owner",
                        parent_scope_hash: None,
                        tool_scope: Some(&ts_priv),
                        now_ms: 1_000,
                    },
                )?
                .scope
                .scope_hash,
            )
        })
        .unwrap();

    for sid in ["sess_fg_1", "sess_fg_2", "sess_nobind", "sess_dup_task"] {
        let created = store
            .sessions()
            .create(&steve_store::NewSession {
                workspace_id: "default".into(),
                item_id: None,
                cycle: 1,
                bot_id: None,
                harness: "codex".into(),
                model: None,
                reasoning_effort: Default::default(),
                cwd: "/tmp".into(),
                title: sid.into(),
                token: format!("tok_{sid}"),
            })
            .unwrap();
        let conn = open_fk_conn(&path);
        conn.execute(
            "UPDATE sessions SET id = ?1 WHERE id = ?2",
            rusqlite::params![sid, created.id],
        )
        .unwrap();
    }
    for sid in ["sess_fg_1", "sess_fg_2", "sess_dup_task"] {
        store
            .events()
            .add(
                sid,
                "system",
                serde_json::json!({
                    "scope_session": true,
                    "scope_hash": sh,
                    "generation": 0,
                    "read_only": true,
                    "tool_scope": ts_priv,
                }),
            )
            .unwrap();
    }

    store
        .write(|w| {
            // Pre-CAS window (`active_session_id = None`) stays Active foreground.
            assert!(matches!(
                conversation_scopes::validate_live_scope_session_in(w, "default", "sess_fg_1")?,
                LiveScopeSessionState::Active {
                    role: ScopeSessionRole::Foreground,
                    ..
                }
            ));
            // Binding `sess_fg_2` in the same generation supersedes `sess_fg_1`.
            assert!(conversation_scopes::set_active_session_if_generation(
                w,
                "default",
                &sh,
                0,
                Some("sess_fg_2"),
                1_001,
            )?);
            assert!(matches!(
                conversation_scopes::validate_live_scope_session_in(w, "default", "sess_fg_1")?,
                LiveScopeSessionState::Denied {
                    reason: "scope_session_superseded"
                }
            ));
            assert!(matches!(
                conversation_scopes::validate_live_scope_session_in(w, "default", "sess_fg_2")?,
                LiveScopeSessionState::Active {
                    role: ScopeSessionRole::Foreground,
                    ..
                }
            ));

            let t1 = conversation_scopes::enqueue_turn(
                w,
                "default",
                &NewScopeTurn {
                    scope_hash: &sh,
                    generation: 0,
                    turn_seq: None,
                    trigger_message_id: "m1",
                    trigger_external_id: Some("e1"),
                    route_kind: TurnRouteKind::Answer,
                    target_item_id: None,
                    reaction_emoji: None,
                    now_ms: 1_002,
                },
            )?;
            let t2 = conversation_scopes::enqueue_turn(
                w,
                "default",
                &NewScopeTurn {
                    scope_hash: &sh,
                    generation: 0,
                    turn_seq: None,
                    trigger_message_id: "m2",
                    trigger_external_id: Some("e2"),
                    route_kind: TurnRouteKind::Answer,
                    target_item_id: None,
                    reaction_emoji: None,
                    now_ms: 1_003,
                },
            )?;
            let t3 = conversation_scopes::enqueue_turn(
                w,
                "default",
                &NewScopeTurn {
                    scope_hash: &sh,
                    generation: 0,
                    turn_seq: None,
                    trigger_message_id: "m3",
                    trigger_external_id: Some("e3"),
                    route_kind: TurnRouteKind::Answer,
                    target_item_id: None,
                    reaction_emoji: None,
                    now_ms: 1_004,
                },
            )?;
            let prior = conversation_scopes::list_prior_turns_in_generation(
                w,
                "default",
                &sh,
                0,
                t3.turn_seq,
                1,
            )?;
            assert_eq!(prior.len(), 1);
            assert_eq!(prior[0].id, t2.id, "must keep most recent turn in ascending order");

            assert!(matches!(
                conversation_scopes::claim_next_queued_turn(w, "default", &sh)?,
                conversation_scopes::ClaimNextTurnOutcome::Claimed { .. }
            ));
            assert!(conversation_scopes::update_turn_route(
                w,
                "default",
                &t1.id,
                0,
                TurnRouteKind::Research,
                None,
            )?);
            assert_eq!(
                conversation_scopes::get_turn(w, "default", &t1.id)?
                    .unwrap()
                    .route_kind,
                TurnRouteKind::Research
            );
            assert_eq!(
                conversation_scopes::promote_running_turn_to_research_task(
                    w,
                    "default",
                    &sh,
                    &t1.id,
                    0,
                    "refprom00001",
                    "Deep check",
                    0,
                    1_005,
                )?,
                PromoteTurnOutcome::CapExceeded
            );
            let task = match conversation_scopes::promote_running_turn_to_research_task(
                w,
                "default",
                &sh,
                &t1.id,
                0,
                "refprom00001",
                "Deep check",
                2,
                1_005,
            )? {
                PromoteTurnOutcome::Promoted { task, session_id } => {
                    assert_eq!(session_id, "sess_fg_2");
                    task
                }
                other => panic!("expected Promoted, got {other:?}"),
            };
            let scope_after = conversation_scopes::get(w, "default", &sh)?.unwrap();
            assert_eq!(scope_after.generation, 0, "promote must not bump generation");
            assert_eq!(scope_after.active_session_id, None);
            assert_eq!(
                conversation_scopes::get_turn(w, "default", &t1.id)?
                    .unwrap()
                    .status,
                TurnStatus::Promoted
            );

            // Milestone cap and monotonic final delivery lock.
            assert!(conversation_scopes::try_increment_task_milestone(
                w,
                "default",
                &task.id,
                2,
                1_006,
            )?);
            assert!(conversation_scopes::try_increment_task_milestone(
                w,
                "default",
                &task.id,
                2,
                1_007,
            )?);
            assert!(!conversation_scopes::try_increment_task_milestone(
                w,
                "default",
                &task.id,
                2,
                1_008,
            )?);

            // Same-generation promoted research is Active.
            assert!(matches!(
                conversation_scopes::validate_live_scope_session_in(w, "default", "sess_fg_2")?,
                LiveScopeSessionState::Active {
                    role: ScopeSessionRole::PromotedResearch { ref task_id, task_generation: 0 },
                    ..
                } if task_id == &task.id
            ));

            // Surviving `/new` (G=0 -> G=1) remains Active.
            let mh = mutation_hash(&sh, "pr4b_reset").unwrap();
            let _ = conversation_scopes::reset_generation(
                w,
                "default",
                &ResetGeneration {
                    scope_hash: &sh,
                    mutation_hash: &mh,
                    suffix_tail: "550e8400-e29b-41d4-a716-446655440991",
                    now_ms: 1_009,
                },
            )?;
            assert!(matches!(
                conversation_scopes::validate_live_scope_session_in(w, "default", "sess_fg_2")?,
                LiveScopeSessionState::Active {
                    role: ScopeSessionRole::PromotedResearch { task_generation: 0, .. },
                    ..
                }
            ));

            // Audience widening immediately revokes promoted research authorization.
            assert!(conversation_scopes::set_tool_scope(
                w,
                "default",
                &sh,
                Some(&ts_wide),
                1_010,
            )?);
            assert!(matches!(
                conversation_scopes::validate_live_scope_session_in(w, "default", "sess_fg_2")?,
                LiveScopeSessionState::Denied {
                    reason: "scope_audience_widened"
                }
            ));
            assert!(conversation_scopes::set_tool_scope(
                w,
                "default",
                &sh,
                Some(&ts_priv),
                1_011,
            )?);

            assert!(conversation_scopes::try_mark_task_final_delivered(
                w,
                "default",
                &task.id,
                1_012,
            )?);
            assert!(!conversation_scopes::try_increment_task_milestone(
                w,
                "default",
                &task.id,
                8,
                1_013,
            )?);
            assert!(!conversation_scopes::try_mark_task_final_delivered(
                w,
                "default",
                &task.id,
                1_014,
            )?);

            assert!(conversation_scopes::transition_task_status(
                w,
                "default",
                &task.id,
                ScopeTaskStatus::Running,
                ScopeTaskStatus::Cancelled,
                None,
                1_015,
            )?);
            assert!(matches!(
                conversation_scopes::validate_live_scope_session_in(w, "default", "sess_fg_2")?,
                LiveScopeSessionState::Denied {
                    reason: "scope_task_not_running"
                }
            ));

            // Unmarked `NotScope` session referenced by `conversation_scope_tasks` fails closed.
            let _ = conversation_scopes::create_task(
                w,
                "default",
                &NewScopeTask {
                    scope_hash: &sh,
                    generation: 1,
                    task_kind: ScopeTaskKind::Research,
                    item_id: None,
                    session_id: Some("sess_nobind"),
                    ref_code: "refprom00002",
                    origin: ScopeTaskOrigin::Promoted,
                    title: "Missing marker",
                    workspace_key: None,
                    trigger_message_id: "m4",
                    trigger_external_id: None,
                    now_ms: 1_016,
                },
            )?;
            assert!(matches!(
                conversation_scopes::validate_live_scope_session_in(w, "default", "sess_nobind")?,
                LiveScopeSessionState::Denied {
                    reason: "task_scope_session_missing_binding"
                }
            ));

            // Duplicate task rows mapped to the same `session_id` fail closed.
            for (code, msg) in [("refprom00003", "m5"), ("refprom00004", "m6")] {
                let _ = conversation_scopes::create_task(
                    w,
                    "default",
                    &NewScopeTask {
                        scope_hash: &sh,
                        generation: 1,
                        task_kind: ScopeTaskKind::Research,
                        item_id: None,
                        session_id: Some("sess_dup_task"),
                        ref_code: code,
                        origin: ScopeTaskOrigin::Promoted,
                        title: "Duplicate session row",
                        workspace_key: None,
                        trigger_message_id: msg,
                        trigger_external_id: None,
                        now_ms: 1_017,
                    },
                )?;
            }
            assert!(matches!(
                conversation_scopes::get_latest_task_by_session(w, "default", "sess_dup_task"),
                Err(StoreError::Conflict(_))
            ));
            assert!(matches!(
                conversation_scopes::validate_live_scope_session_in(
                    w,
                    "default",
                    "sess_dup_task",
                )?,
                LiveScopeSessionState::Denied {
                    reason: "scope_task_ambiguous"
                }
            ));
            Ok::<_, StoreError>(())
        })
        .unwrap();
}
