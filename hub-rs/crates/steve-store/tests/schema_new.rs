//! Migrations 5–22 (slice M0, YOLO Y0, stats ST0, thread routing R0, reasoning effort, ownership, space attention, IM reactions): the new module tables appear on an empty database and on databases left
//! at v2, v3 and v4, running them again changes nothing, and the bundled SQLite has what `kb_fts` needs.

use steve_store::testkit::SqliteFixtures;
mod common;

use common::*;
use rusqlite::Connection;
use steve_store::{NoPublisher, Store, db};

/// One table of each module migration, in migration order.
const NEW_TABLES: [(&str, i64); 72] = [
    ("connections", 5),
    ("ext_events", 6),
    ("spaces", 7),
    ("kb_chunks", 8),
    ("mail_drafts", 9),
    ("gh_prs", 10),
    ("chan_cursors", 11),
    ("agent_turns", 15),
    ("usage_records", 15),
    ("item_marks", 15),
    ("stat_daily", 15),
    ("item_stats", 15),
    ("stewards", 18),
    ("space_prefs", 19),
    ("chan_reactions", 20),
    ("outbox_events", 21),
    ("outbox_consumers", 21),
    ("outbox_receipts", 21),
    ("outbox_leases", 21),
    ("event_payloads", 22),
    ("event_payload_refs", 22),
    ("chan_app_registrations", 23),
    ("session_resume", 24),
    ("session_dispatch", 24),
    ("approval_policies", 121),
    ("approval_turns", 121),
    ("telemetry_daily", 125),
    ("thread_submit_keys", 130),
    ("thread_reply_tasks", 130),
    ("thread_reply_receipts", 130),
    ("thread_dispatch_refs", 130),
    ("thread_forwarded", 130),
    ("thread_delivery_refs", 130),
    ("thread_notices", 130),
    ("chan_message_reactions", 146),
    ("chan_reply_sources", 146),
    ("item_dispatch_jobs", 148),
    ("wf_deferred_wakeups", 154),
    ("task_channel_bindings", 164),
    ("channel_proactive_outbox", 164),
    ("member_settings", 172),
    ("item_proposals", 184),
    ("digest_daily_parents", 186),
    ("digest_batch_runs", 186),
    ("auto_outputs", 186),
    ("node_harness_state", 187),
    ("node_maintenance_log", 187),
    ("profile_facts", 188),
    ("profile_source_exclusions", 188),
    ("change_request_states", 191),
    ("change_request_timeline", 191),
    ("item_delivery_payloads", 191),
    ("todo_waits", 192),
    ("goal_proposals", 192),
    ("goal_pending_ticks", 192),
    ("plugin_install_effects", 193),
    ("attention_type_settings", 195),
    ("attention_tombstones", 195),
    ("attention_candidates_log", 195),
    ("attention_type_reviews", 195),
    ("proposals", 197),
    ("proposal_links", 197),
    ("proposal_mentions", 197),
    ("proposal_settings", 197),
    ("proposal_audit_logs", 197),
    ("proposal_filter_rules", 197),
    ("proposal_external_links", 197),
    ("conversation_scopes", 198),
    ("conversation_scope_mutations", 198),
    ("conversation_scope_turns", 198),
    ("conversation_scope_tasks", 198),
    ("conversation_scope_knowledge", 198),
];

fn has_table(c: &Connection, name: &str) -> bool {
    count(
        c,
        &format!("SELECT count(*) FROM sqlite_master WHERE type = 'table' AND name = '{name}'"),
    ) == 1
}

/// A database the way a build with `v` migrations left it, with a row in an old table.
fn at_version(v: usize) -> (tempfile::TempDir, std::path::PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("steve.sqlite3");
    let c = Connection::open(&path).unwrap();
    c.execute_batch("CREATE TABLE schema_version (v INTEGER NOT NULL)")
        .unwrap();
    for (i, m) in db::MIGRATIONS[..v].iter().enumerate() {
        if i == 119 {
            for table in ["bots", "sessions"] {
                let present: bool = c
                    .query_row(
                        &format!("SELECT EXISTS(SELECT 1 FROM pragma_table_info('{table}') WHERE name = 'reasoning_effort')"),
                        [],
                        |r| r.get(0),
                    )
                    .unwrap();
                if !present {
                    c.execute_batch(&format!(
                        "ALTER TABLE {table} ADD COLUMN reasoning_effort TEXT"
                    ))
                    .unwrap();
                }
            }
        }
        c.execute_batch(m).unwrap();
        if i + 1 == 122 {
            c.execute_batch(db::ITEM_LIFECYCLE).unwrap();
        }
    }
    c.execute("INSERT INTO schema_version (v) VALUES (?)", [v as i64])
        .unwrap();
    c.execute_batch("INSERT INTO workspaces (id, name, created) VALUES ('default', '个人', 1);")
        .unwrap();
    (dir, path)
}

// Use the contract boundary so a merge-time renumber cannot silently skip a published migration.
fn before_usage_ledger() -> usize {
    db::MIGRATIONS
        .iter()
        .position(|sql| sql.contains("CREATE TABLE usage_reports"))
        .unwrap()
}

fn seed_pre_usage_ledger(c: &Connection) {
    c.execute_batch(
        "INSERT INTO devices(id,name,roles,max_sessions,revision,seen,created)
         VALUES ('ledger-device','Device','[]',32,9,1,1);
         INSERT INTO usage_records(workspace_id,ts,day,source,purpose,harness,model,
             input,output,cache_read,cache_write,reasoning,cost_reported,detail)
         VALUES ('default',1,'2026-01-01','gateway','legacy','custom','model',
             40,20,60,7,5,0.25,'{\"scope\":\"all\"}');",
    )
    .unwrap();
}

fn assert_pre_usage_ledger_facts(c: &Connection) {
    assert_eq!(
        count(c, "SELECT revision FROM devices WHERE id='ledger-device'"),
        9
    );
    assert_eq!(
        count(
            c,
            "SELECT max_sessions FROM devices WHERE id='ledger-device'"
        ),
        32
    );
    assert_eq!(count(c, "SELECT count(*) FROM usage_records"), 1);
    assert_eq!(
        count(
            c,
            "SELECT count(*) FROM usage_records WHERE input=40 AND output=20
             AND cache_read=60 AND cache_write=7 AND reasoning=5 AND cost_reported=0.25
             AND detail='{\"scope\":\"all\"}'",
        ),
        1
    );
    assert_eq!(count(c, "SELECT count(*) FROM pragma_foreign_key_check"), 0);
}

#[test]
fn usage_ledger_upgrade_preserves_published_device_revision_and_legacy_bill() {
    let (_dir, path) = at_version(before_usage_ledger());
    let c = Connection::open(&path).unwrap();
    seed_pre_usage_ledger(&c);
    db::migrate(&c).unwrap();
    db::migrate(&c).unwrap();
    assert_pre_usage_ledger_facts(&c);
    assert_eq!(
        count(&c, "SELECT v FROM schema_version"),
        db::SCHEMA_VERSION
    );
    assert_eq!(count(&c, "SELECT count(*) FROM usage_reports"), 0);
    assert_eq!(count(&c, "SELECT count(*) FROM gateway_result_ready"), 0);
    drop(c);
    let store = Store::open(&path, NoPublisher).unwrap();
    store
        .fixture_read(|c| -> steve_store::Result<()> {
            assert_pre_usage_ledger_facts(c);
            Ok::<_, steve_store::StoreError>(())
        })
        .unwrap();
}

#[test]
fn usage_ledger_upgrade_rolls_back_all_pending_migrations_then_retries() {
    let before = before_usage_ledger();
    let (_dir, path) = at_version(before);
    let c = Connection::open(&path).unwrap();
    seed_pre_usage_ledger(&c);
    // Fail the last migration after the earlier pending migrations have run in the transaction.
    c.execute_batch("CREATE TABLE gateway_result_ready(collision INTEGER)")
        .unwrap();
    assert!(db::migrate(&c).is_err());
    assert_eq!(count(&c, "SELECT v FROM schema_version"), before as i64);
    assert!(!has_table(&c, "usage_reports"));
    assert!(!has_table(&c, "gateway_calls"));
    assert!(!columns(&c, "usage_records").contains(&"live_turn_id".to_string()));
    assert_pre_usage_ledger_facts(&c);
    c.execute_batch("DROP TABLE gateway_result_ready").unwrap();
    db::migrate(&c).unwrap();
    assert_eq!(
        count(&c, "SELECT v FROM schema_version"),
        db::SCHEMA_VERSION
    );
    assert_pre_usage_ledger_facts(&c);
}

#[test]
fn realtime_upgrade_preserves_baselines_and_repairs_backwards_stop_boundaries() {
    let (_dir, path) = at_version(74);
    let c = Connection::open(&path).unwrap();
    c.execute_batch("INSERT INTO sessions(id,workspace_id,harness,cwd,status,created,updated) VALUES ('s','default','custom','.','ended',1,100);
        INSERT INTO runtime_sessions(session_id,node_id,workspace_ref,node_session_id,config_revision,phase,updated) VALUES ('s','n','{}','s','r','idle',100);
        INSERT INTO runtime_turns(turn_id,session_id,state,created,updated) VALUES ('t','s','finished',1,100);
        INSERT INTO runtime_attempts(attempt_id,turn_id,ordinal,node_id,operation_id,execution,spec,digest,state,created,updated) VALUES ('a','t',0,'n','o','{}','{}','d','finished',1,100);
        INSERT INTO realtime_output_attempts(attempt_id,session_id,workspace_id,node_id,started,ended) VALUES ('a','s','default','n',1,20);
        INSERT INTO realtime_output_samples VALUES ('n','st','e',1,'text','a',99,99,100,'text',400);
        INSERT INTO realtime_output_samples VALUES ('n','st','e',2,'stop','a',100,20,100,'gap',0);").unwrap();
    db::migrate(&c).unwrap();
    db::migrate(&c).unwrap(); // the repair is migration-once, subsequent opens keep the same record
    assert_eq!(
        c.query_row(
            "SELECT baseline,ended FROM realtime_output_attempts",
            [],
            |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?))
        )
        .unwrap(),
        (1, 100)
    );
    assert_eq!(
        c.query_row(
            "SELECT source_at FROM realtime_output_samples WHERE event_id='stop'",
            [],
            |r| r.get::<_, i64>(0)
        )
        .unwrap(),
        20
    );
    assert_eq!(count(&c, "SELECT COUNT(*) FROM realtime_output_samples"), 2);
}

#[test]
fn reasoning_migration_accepts_columns_previously_added_by_ts_hub() {
    for v in [12, 16] {
        let (_dir, path) = at_version(v);
        let c = Connection::open(&path).unwrap();
        c.execute_batch("ALTER TABLE bots ADD COLUMN reasoning_effort TEXT; ALTER TABLE sessions ADD COLUMN reasoning_effort TEXT;").unwrap();
        db::migrate(&c).unwrap();
        db::migrate(&c).unwrap();
        assert_eq!(
            count(&c, "SELECT v FROM schema_version"),
            db::SCHEMA_VERSION
        );
    }
}

#[test]
fn empty_database_migrates_to_v20() {
    let t = fresh();
    t.store
        .fixture_write(|c| {
            assert_eq!(count(c, "SELECT v FROM schema_version"), db::SCHEMA_VERSION);
            for (name, _) in NEW_TABLES {
                assert!(has_table(c, name), "{name}");
            }
            assert_eq!(
                c.query_row("PRAGMA integrity_check", [], |r| r.get::<_, String>(0))?,
                "ok"
            );
            assert_eq!(count(c, "SELECT count(*) FROM pragma_foreign_key_check"), 0);
            Ok(())
        })
        .unwrap();
}

#[test]
fn v2_v3_v4_databases_migrate_to_the_fresh_schema() {
    let want = schema_of(fresh().store.path());
    for v in [2, 3, 4, 12, 16, 17, 18, 19, 49] {
        let (_dir, path) = at_version(v);
        let s = Store::open(&path, NoPublisher).unwrap();
        s.fixture_write(|c| {
            assert_eq!(
                count(c, "SELECT v FROM schema_version"),
                db::SCHEMA_VERSION,
                "from v{v}"
            );
            assert_eq!(count(c, "SELECT count(*) FROM schema_version"), 1);
            assert_eq!(count(c, "SELECT count(*) FROM workspaces"), 1, "data kept");
            assert_eq!(
                c.query_row("PRAGMA integrity_check", [], |r| r.get::<_, String>(0))?,
                "ok"
            );
            Ok(())
        })
        .unwrap();
        drop(s);
        assert_eq!(schema_of(&path), want, "from v{v}");
    }
}

#[test]
fn rerunning_the_module_migrations_changes_nothing() {
    let t = fresh();
    let path = t.store.path().to_path_buf();
    drop(t.store);
    let before = schema_of(&path);
    let c = Connection::open(&path).unwrap();
    // Historical module migrations are directly repeatable, except:
    // - 012 (index 11) rebuilds `spaces` to its v12 column list, which would drop columns added by
    //   later migrations (e.g. 160, 161, 162);
    // - 019 (index 18) runs DML referencing `space_settings.muted`, which migration 184 retired
    //   (019's merge behavior is verified at its historical schema version by `tests/migration_019.rs`);
    // - 034 (index 33) contains one-shot ALTERs.
    // Their replay protection is the runner's schema_version transaction, exercised below.
    // 035 is indexes only and repeatable again (036's indexes went with their table).
    for m in db::MIGRATIONS[3..11]
        .iter()
        .chain(&db::MIGRATIONS[12..18])
        .chain(&db::MIGRATIONS[19..33])
        .chain(&db::MIGRATIONS[34..35])
    {
        c.execute_batch(m).unwrap();
    }
    // 031 made the merge lane's tables, which a later migration dropped: replayed, they go again
    let dropped = db::MIGRATIONS
        .iter()
        .find(|m| m.contains("DROP TABLE IF EXISTS lanes;"))
        .unwrap();
    c.execute_batch(dropped).unwrap();
    // Replaying the early module SQL also recreates the tables retired by 121 and 127. Replay
    // those drops here; production never reapplies earlier migrations to an up-to-date store.
    c.execute_batch(
        "DROP TABLE IF EXISTS yolo_actions;
         DROP TABLE IF EXISTS yolo_windows;
         DROP TABLE IF EXISTS yolo_scopes;
         DROP TABLE IF EXISTS thread_resume;
         DROP TABLE IF EXISTS thread_runs;
         DROP TABLE IF EXISTS route_log;
         DROP TABLE IF EXISTS thread_items;",
    )
    .unwrap();
    drop(c);
    assert_eq!(schema_of(&path), before);
    db::migrate(&Connection::open(&path).unwrap()).unwrap();
    // Opening again at the current version runs no one-shot ALTERs.
    drop(Store::open(&path, NoPublisher).unwrap());
    assert_eq!(schema_of(&path), before);
}

#[test]
fn each_migration_brings_its_own_tables() {
    for (name, v) in NEW_TABLES {
        let (_dir, path) = at_version(v as usize - 1);
        let c = Connection::open(&path).unwrap();
        assert!(!has_table(&c, name), "{name} before v{v}");
        c.execute_batch(db::MIGRATIONS[v as usize - 1]).unwrap();
        assert!(has_table(&c, name), "{name} after v{v}");
    }
}

#[test]
fn kb_fts_writes_queries_and_deletes() {
    let t = fresh();
    t.store
        .fixture_write(|c| {
            let ver: String = c.query_row("SELECT sqlite_version()", [], |r| r.get(0))?;
            assert!(
                c.query_row("SELECT sqlite_compileoption_used('ENABLE_FTS5')", [], |r| r
                    .get::<_, i64>(0))?
                    == 1,
                "FTS5 in SQLite {ver}"
            );
            c.execute(
                "INSERT INTO kb_fts (rowid, seg, title) VALUES (1, '合同 同说 说明 acme contract', 'Acme 合同说明')",
                [],
            )?;
            c.execute(
                "INSERT INTO kb_fts (rowid, seg, title) VALUES (2, '周报 报告 weekly', '周报')",
                [],
            )?;
            let hits = |q: &str| -> rusqlite::Result<Vec<i64>> {
                let mut st =
                    c.prepare("SELECT rowid FROM kb_fts WHERE kb_fts MATCH ? ORDER BY rank")?;
                st.query_map([q], |r| r.get(0))?.collect()
            };
            assert_eq!(hits("合同")?, vec![1]);
            assert_eq!(hits("weekly OR contract")?.len(), 2);
            // contentless_delete = 1: rows can be deleted by rowid (needs SQLite >= 3.43)
            c.execute("DELETE FROM kb_fts WHERE rowid = 1", [])?;
            assert!(hits("合同")?.is_empty());
            assert_eq!(hits("周报")?, vec![2]);
            Ok(())
        })
        .unwrap();
}

/// 014 (YOLO) does not depend on 013: it runs after the comment-only placeholder, after a stand-in for
/// a real 013, and a second time, leaving the same tables; a database left at v13 migrates to v20.
#[test]
fn yolo_migration_does_not_depend_on_013() {
    fn yolo(c: &Connection) -> Vec<String> {
        let mut st = c
            .prepare("SELECT type || ' ' || name FROM sqlite_master WHERE name LIKE '%yolo%' ORDER BY name")
            .unwrap();
        st.query_map([], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    }
    let (_a, path) = at_version(12);
    let c = Connection::open(&path).unwrap();
    assert!(
        db::MIGRATIONS[12]
            .lines()
            .all(|l| l.trim().is_empty() || l.starts_with("--"))
    );
    c.execute_batch(db::MIGRATIONS[12]).unwrap();
    c.execute_batch(db::MIGRATIONS[13]).unwrap();
    let want = yolo(&c);
    for t in ["yolo_scopes", "yolo_windows", "yolo_actions"] {
        assert!(has_table(&c, t), "{t}");
    }

    let (_b, path) = at_version(12);
    let c = Connection::open(&path).unwrap();
    c.execute_batch(
        "CREATE TABLE delivery_batches (id TEXT PRIMARY KEY, workspace_id TEXT NOT NULL);",
    )
    .unwrap();
    c.execute_batch(db::MIGRATIONS[13]).unwrap();
    assert_eq!(yolo(&c), want);
    c.execute_batch(db::MIGRATIONS[13]).unwrap();
    assert_eq!(yolo(&c), want);

    let (_c, path) = at_version(13);
    let s = Store::open(&path, NoPublisher).unwrap();
    s.fixture_write(|c| {
        assert_eq!(count(c, "SELECT v FROM schema_version"), db::SCHEMA_VERSION);
        assert!(yolo(c).is_empty(), "obsolete engine tables are gone");
        Ok(())
    })
    .unwrap();
}

#[test]
fn placeholder_13_is_comments_only() {
    assert!(
        db::MIGRATIONS[12]
            .lines()
            .all(|l| l.trim().is_empty() || l.starts_with("--")),
        "013 stays comment-only"
    );
    for v in 14..=16 {
        assert!(
            db::MIGRATIONS[v - 1]
                .lines()
                .any(|l| !l.trim().is_empty() && !l.starts_with("--")),
            "{v:03} is a real migration"
        );
    }
}

#[test]
fn v12_database_gets_016_without_013_to_015() {
    // production is at v12; 016 must not depend on anything 13–15 would create
    let (_dir, path) = at_version(12);
    let c = Connection::open(&path).unwrap();
    c.execute_batch(db::MIGRATIONS[15]).unwrap();
    for t in ["route_log", "thread_runs", "thread_items"] {
        assert!(has_table(&c, t), "{t}");
    }
    // and again: IF NOT EXISTS throughout
    c.execute_batch(db::MIGRATIONS[15]).unwrap();
}

/// 15 (statistics) does not depend on 13 or 14: it applies on a v12 database directly, twice.
#[test]
fn migration_15_does_not_need_13_or_14() {
    let (_dir, path) = at_version(12);
    let c = Connection::open(&path).unwrap();
    c.execute_batch(db::MIGRATIONS[14]).unwrap();
    c.execute_batch(db::MIGRATIONS[14]).unwrap();
    for t in [
        "agent_turns",
        "usage_records",
        "item_marks",
        "stat_daily",
        "item_stats",
    ] {
        assert!(has_table(&c, t), "{t}");
    }
}

/// 18 backfills stewards once: “我” owns the live bots (in every workspace they serve), the
/// personas, the Hub device and the connections of their own accounts; objects that already have a
/// steward, deleted bots and other devices are left alone, and running it again adds nothing.
#[test]
fn migration_18_backfills_owners() {
    let (_dir, path) = at_version(17);
    let c = Connection::open(&path).unwrap();
    c.execute_batch(
        "INSERT INTO workspaces (id, name, created) VALUES ('w2', '团队', 1);
         INSERT INTO users (id, workspace_id, subject, name, role, created) VALUES ('usr_1', 'default', 's1', '李', 'owner', 1);
         INSERT INTO workspace_members (workspace_id, user_id, role, created) VALUES ('default', 'usr_1', 'owner', 1), ('w2', 'usr_1', 'owner', 2);
         INSERT INTO parties (id, workspace_id, type, name, contact_kind, user_id, created_by, created, updated)
           VALUES ('ct_me', 'default', 'contact', '李', 'real', 'usr_1', 'usr_1', 1, 1),
                  ('ct_me2', 'w2', 'contact', '李', 'real', 'usr_1', 'usr_1', 1, 1),
                  ('ct_zhang', 'default', 'contact', '张三', 'real', NULL, 'usr_1', 1, 1);
         INSERT INTO bots (id, workspace_id, name, harness, updated) VALUES ('steve', 'default', 'Steve', 'claude-code', 1), ('dev', 'default', '开发', 'claude-code', 1), ('old', 'default', '旧', 'claude-code', 1), ('ops', 'default', '运维', 'claude-code', 1);
         UPDATE bots SET deleted = 1 WHERE id = 'old';
         INSERT INTO bot_workspaces (bot_id, workspace_id, created) VALUES ('steve', 'w2', 1);
         INSERT INTO personas (id, workspace_id, name, bot_id, created, updated) VALUES ('per_1', 'default', 'Steve', 'steve', 1, 1);
         INSERT INTO devices (id, name, roles, seen, created) VALUES ('hub', 'Mac', '[\"Hub\"]', 1, 1), ('dev_2', 'Laptop', '[]', 1, 1);
         INSERT INTO systems (id, workspace_id, name, kind, family, created) VALUES ('mail', '*', '邮箱', 'comm', 'email', 1);
         INSERT INTO accounts (id, workspace_id, system_id, family, party_id, kind, handle, handle_display, source, created, updated)
           VALUES ('acc_1', 'default', 'mail', 'email', 'ct_me', 'personal', 'li@x.com', 'li@x.com', 'connect', 1, 1);
         INSERT INTO connections (id, workspace_id, account_id, adapter, auth, created_by, created, updated)
           VALUES ('cn_1', 'default', 'acc_1', 'imap', 'credential', 'usr_1', 1, 1);
         CREATE TABLE IF NOT EXISTS stewards (workspace_id TEXT NOT NULL, object_type TEXT NOT NULL, object_id TEXT NOT NULL, person_id TEXT NOT NULL REFERENCES parties(id), role TEXT NOT NULL DEFAULT 'owner', source TEXT NOT NULL, confidence REAL NOT NULL DEFAULT 1, status TEXT NOT NULL DEFAULT 'confirmed', source_ref TEXT, decision_id TEXT, created INTEGER NOT NULL, updated INTEGER NOT NULL, PRIMARY KEY (workspace_id, object_type, object_id, person_id, role));
         INSERT INTO stewards (workspace_id, object_type, object_id, person_id, source, created, updated) VALUES ('default', 'bot', 'ops', 'ct_zhang', 'manual', 1, 1);",
    )
    .unwrap();
    db::migrate(&c).unwrap();
    let rows = |c: &Connection| -> Vec<String> {
        let mut st = c
            .prepare("SELECT workspace_id || ' ' || object_type || ' ' || object_id || ' ' || person_id || ' ' || source FROM stewards ORDER BY 1")
            .unwrap();
        st.query_map([], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    };
    let want = vec![
        "default bot dev ct_me seed",
        "default bot ops ct_zhang manual",
        "default bot steve ct_me seed",
        "default connection cn_1 ct_me seed",
        "default device hub ct_me seed",
        "default persona per_1 ct_me seed",
        "w2 bot steve ct_me2 seed",
        "w2 device hub ct_me2 seed",
    ];
    assert_eq!(rows(&c), want);
    c.execute_batch(db::MIGRATIONS[17]).unwrap();
    assert_eq!(rows(&c), want);
    assert_eq!(
        count(&c, "SELECT count(*) FROM pragma_foreign_key_check"),
        0
    );
}

/// 20 (IM reactions) runs on a database left at v19 (space attention) and a second time without change.
#[test]
fn migration_20_reactions_after_19() {
    let (_dir, path) = at_version(19);
    let c = Connection::open(&path).unwrap();
    c.execute_batch(db::MIGRATIONS[19]).unwrap();
    c.execute_batch(db::MIGRATIONS[19]).unwrap();
    assert!(has_table(&c, "chan_reactions"));
    assert!(has_table(&c, "space_prefs"));
}

#[test]
fn migration_42_records_how_a_message_was_sent() {
    let (_dir, path) = at_version(41);
    let c = Connection::open(&path).unwrap();
    c.execute_batch("PRAGMA foreign_keys = ON;").unwrap();
    assert!(!columns(&c, "chan_messages").contains(&"sent_via".to_string()));
    assert!(!has_table(&c, "chan_message_seen"));
    db::migrate(&c).unwrap();
    let cols = columns(&c, "chan_messages");
    assert!(cols.contains(&"sent_via".to_string()), "{cols:?}");
    assert!(cols.contains(&"ext_created".to_string()), "{cols:?}");
    assert_eq!(
        columns(&c, "chan_message_seen"),
        ["connection_id", "source_id", "message_id"]
    );
    // a delivery id goes with its message
    c.execute_batch(
        "INSERT INTO spaces (id, workspace_id, system_id, kind, external_id, name, created, updated)
           VALUES ('sp1', 'default', 'feishu', 'group', 'oc_1', '群', 1, 1);
         INSERT INTO chan_messages (id, workspace_id, space_id, direction, status, text, created)
           VALUES ('cm1', 'default', 'sp1', 'out', 'sent', 'hi', 1);
         INSERT INTO chan_message_seen (connection_id, source_id, message_id) VALUES ('con1', 'ev1', 'cm1');
         DELETE FROM chan_messages WHERE id = 'cm1';",
    )
    .unwrap();
    assert_eq!(count(&c, "SELECT count(*) FROM chan_message_seen"), 0);
    // opening again runs nothing twice
    db::migrate(&c).unwrap();
    assert_eq!(
        count(&c, "SELECT v FROM schema_version"),
        db::SCHEMA_VERSION
    );
}

#[test]
fn migration_43_keeps_content_keys_of_messages() {
    let (_dir, path) = at_version(42);
    let c = Connection::open(&path).unwrap();
    assert!(!columns(&c, "chan_messages").contains(&"content_key".to_string()));
    db::migrate(&c).unwrap();
    let cols = columns(&c, "chan_messages");
    assert!(cols.contains(&"content_key".to_string()), "{cols:?}");
    assert!(cols.contains(&"fallback_from".to_string()), "{cols:?}");
    assert_eq!(
        count(
            &c,
            "SELECT count(*) FROM sqlite_master WHERE type = 'index' AND name = 'chan_messages_content_key'"
        ),
        1
    );
    // a lookup by space and key uses the index
    let plan: String = c
        .query_row(
            "EXPLAIN QUERY PLAN SELECT id FROM chan_messages
              WHERE space_id = 'sp1' AND content_key = 'v1:k' AND created BETWEEN 1 AND 2",
            [],
            |r| r.get(3),
        )
        .unwrap();
    assert!(plan.contains("chan_messages_content_key"), "{plan}");
    // opening again runs nothing twice
    db::migrate(&c).unwrap();
    assert_eq!(
        count(&c, "SELECT v FROM schema_version"),
        db::SCHEMA_VERSION
    );
}

#[test]
fn migration_44_finds_the_start_of_a_message_by_index() {
    let (_dir, path) = at_version(43);
    let c = Connection::open(&path).unwrap();
    db::migrate(&c).unwrap();
    assert_eq!(
        count(
            &c,
            "SELECT count(*) FROM sqlite_master WHERE type = 'index' AND name = 'events_message_start'"
        ),
        1
    );
    // the role lookup of a text delta goes by the index, not back through the session's rows
    let plan: String = c
        .query_row(
            "EXPLAIN QUERY PLAN SELECT json_extract(data,'$.role') FROM events
              WHERE session_id = 's1' AND kind = 'message' AND format = 'steve.v1'
                AND json_extract(data,'$.message') = 'm1' ORDER BY seq DESC LIMIT 1",
            [],
            |r| r.get(3),
        )
        .unwrap();
    assert!(plan.contains("events_message_start"), "{plan}");
    db::migrate(&c).unwrap();
    assert_eq!(
        count(&c, "SELECT v FROM schema_version"),
        db::SCHEMA_VERSION
    );
}

#[test]
fn migration_45_adds_the_failure_clock_and_the_compaction_table() {
    let (_dir, path) = at_version(44);
    let c = Connection::open(&path).unwrap();
    /* keepSess chosen while it did nothing must not start compacting after the upgrade */
    c.execute_batch(
        "INSERT INTO workspaces (id, name, created) VALUES ('w2', 'w2', 1), ('w3', 'w3', 1);
         INSERT INTO settings (workspace_id, key, value, updated) VALUES
           ('default', 'keepSess', '\"90 天\"', 1), ('w2', 'keepSess', '\"1 年\"', 1),
           ('w3', 'keepSess', '\"永久\"', 1), ('default', 'keepRaw', '\"30\"', 1);",
    )
    .unwrap();
    db::migrate(&c).unwrap();
    assert_eq!(
        count(
            &c,
            "SELECT count(*) FROM settings WHERE key = 'keepSess' AND value = '\"永久\"'"
        ),
        3
    );
    assert_eq!(
        count(
            &c,
            "SELECT count(*) FROM settings WHERE key = 'keepSess' AND updated = 1"
        ),
        1,
        "an untouched 永久 keeps its timestamp"
    );
    assert_eq!(
        count(
            &c,
            "SELECT count(*) FROM settings WHERE key = 'keepRaw' AND value = '\"30\"'"
        ),
        1
    );
    let col = |t: &str, n: &str| {
        count(
            &c,
            &format!("SELECT count(*) FROM pragma_table_info('{t}') WHERE name = '{n}'"),
        )
    };
    assert_eq!(col("outbox_leases", "failing_since"), 1);
    assert!(has_table(&c, "session_compactions"));
    assert_eq!(col("session_compactions", "upto"), 1);
    assert_eq!(
        count(&c, "SELECT v FROM schema_version"),
        db::SCHEMA_VERSION
    );
}

#[test]
fn migration_48_adds_the_model_of_a_turn() {
    let (_dir, path) = at_version(47);
    let c = Connection::open(&path).unwrap();
    assert!(!columns(&c, "agent_turns").contains(&"model".to_string()));
    c.execute_batch(
        "INSERT INTO agent_turns (id, workspace_id, session_id, harness, user_seq, attempt, started, ended)
         VALUES ('tn_old', 'default', 'ses_1', 'claude-code', 1, 0, 1, 2);",
    )
    .unwrap();
    db::migrate(&c).unwrap();
    assert!(columns(&c, "agent_turns").contains(&"model".to_string()));
    // a turn ended before keeps no model: it is attributed as before
    let m: Option<String> = c
        .query_row(
            "SELECT model FROM agent_turns WHERE id = 'tn_old'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(m, None);
    db::migrate(&c).unwrap();
    assert_eq!(
        count(&c, "SELECT v FROM schema_version"),
        db::SCHEMA_VERSION
    );
}

#[test]
fn capacity_migration_updates_old_display_defaults_preserves_custom_values_and_reopens() {
    // Locate by contract, not merge-time migration number (other branches also add migrations).
    let before = db::MIGRATIONS
        .iter()
        .position(|sql| sql.contains("CREATE INDEX node_commands_session_room"))
        .unwrap();
    let (_dir, path) = at_version(before);
    let c = Connection::open(&path).unwrap();
    c.execute_batch("INSERT INTO devices(id,name,roles,max_sessions,seen,created) VALUES ('hub','Hub','[]',4,1,1),('custom','Custom','[]',8,1,1);
        INSERT INTO nodes(node_id,owner,name,pubkey,fingerprint,state,created) VALUES ('n','u','Node',zeroblob(32),'fp','active',1);") .unwrap();
    db::migrate(&c).unwrap();
    db::migrate(&c).unwrap();
    assert_eq!(
        count(&c, "SELECT max_sessions FROM devices WHERE id='hub'"),
        32
    );
    assert_eq!(
        count(&c, "SELECT max_sessions FROM devices WHERE id='custom'"),
        8
    );
    assert_eq!(
        count(&c, "SELECT max_sessions FROM nodes WHERE node_id='n'"),
        32
    );
    c.execute(
        "INSERT INTO devices(id,name,roles,seen,created) VALUES ('new','New','[]',2,2)",
        [],
    )
    .unwrap();
    assert_eq!(
        count(&c, "SELECT max_sessions FROM devices WHERE id='new'"),
        32
    );
    for invalid in [0, 257] {
        assert!(
            c.execute(
                "UPDATE devices SET max_sessions=? WHERE id='new'",
                [invalid]
            )
            .is_err()
        );
        assert!(
            c.execute(
                "UPDATE nodes SET max_sessions=? WHERE node_id='n'",
                [invalid]
            )
            .is_err()
        );
    }
    assert_eq!(
        count(&c, "SELECT count(*) FROM pragma_foreign_key_check"),
        0
    );
    drop(c);
    let reopened = Store::open(&path, NoPublisher).unwrap();
    assert_eq!(
        reopened
            .fixture_read(|c| Ok::<_, steve_store::StoreError>(count(
                c,
                "SELECT max_sessions FROM devices WHERE id='hub'"
            )))
            .unwrap(),
        32
    );
}

#[test]
fn device_revision_migration_preserves_existing_limits_and_reopens() {
    let before = db::MIGRATIONS
        .iter()
        .position(|sql| sql.contains("ALTER TABLE devices ADD COLUMN revision"))
        .unwrap();
    let (_dir, path) = at_version(before);
    let c = Connection::open(&path).unwrap();
    assert!(!columns(&c, "devices").contains(&"revision".to_string()));
    c.execute_batch(
        "INSERT INTO devices(id,name,roles,status,max_sessions,seen,created)
        VALUES ('hub','Hub','[]','暂停接活',32,1,1),('custom','Custom','[]','正常',256,1,1);",
    )
    .unwrap();
    db::migrate(&c).unwrap();
    db::migrate(&c).unwrap();
    assert_eq!(
        count(&c, "SELECT count(*) FROM devices WHERE revision=0"),
        2
    );
    assert_eq!(
        count(
            &c,
            "SELECT max_sessions FROM devices WHERE id='hub' AND status='paused'"
        ),
        32
    );
    assert_eq!(
        count(&c, "SELECT max_sessions FROM devices WHERE id='custom'"),
        256
    );
    c.execute("UPDATE devices SET revision=7 WHERE id='hub'", [])
        .unwrap();
    drop(c);
    let store = Store::open(path, NoPublisher).unwrap();
    store
        .fixture_read(|c| -> steve_store::Result<()> {
            assert_eq!(count(c, "SELECT revision FROM devices WHERE id='hub'"), 7);
            assert_eq!(
                count(c, "SELECT max_sessions FROM devices WHERE id='custom'"),
                256
            );
            Ok(())
        })
        .unwrap();
}

#[test]
fn replacing_legacy_approval_preserves_human_and_external_facts() {
    let before = db::MIGRATIONS
        .iter()
        .position(|sql| sql.contains("CREATE TABLE approval_policies"))
        .unwrap();
    let (_dir, path) = at_version(before);
    let c = Connection::open(&path).unwrap();
    c.execute_batch(
        r#"INSERT INTO settings VALUES ('default','yolo.policy','{}',1),
               ('default','models.yolo','{}',1), ('default','models.draft','{}',1);
           INSERT INTO yolo_scopes(workspace_id,object_type,object_id,mode,set_by,updated)
               VALUES ('default','workspace','default','full','owner',1);
           INSERT INTO yolo_windows(id,workspace_id,started)
               VALUES ('old-window','default',1);
           INSERT INTO yolo_actions(id,workspace_id,window_id,kind,subject_type,rule,outcome,reason,created)
               VALUES ('old-action','default','old-window','approve','tool_call','legacy','scheduled','fixture',1);
           INSERT INTO decisions(id,workspace_id,kind,subject_type,subject_id,question,status,result,requested_by,created)
               VALUES ('old','default','approve','mail_draft','x','old','resolved','{"decided_by":"yolo"}','steve',1),
                      ('human','default','approve','mail_draft','y','human','resolved','{"decided_by":"owner"}','steve',1),
                      ('unsent','default','approve','tool_call','r1','old','open','{"decided_by":"yolo"}','steve',1),
                      ('maybe','default','approve','tool_call','r2','old','open','{"decided_by":"yolo"}','steve',1);
           INSERT INTO sessions(id,workspace_id,harness,cwd,status,created,updated)
               VALUES ('s1','default','mock','/fixture','running',1,1);
           INSERT INTO runtime_sessions(session_id,node_id,workspace_ref,node_session_id,config_revision,phase,updated)
               VALUES ('s1','local','{}','s1','r1','active',1);
           INSERT INTO runtime_turns(turn_id,session_id,state,created,updated)
               VALUES ('t1','s1','active',1,1);
           INSERT INTO runtime_attempts(attempt_id,turn_id,ordinal,node_id,operation_id,execution,spec,digest,state,created,updated)
               VALUES ('a1','t1',0,'local','start','{}','{}','hash','active',1,1);
           INSERT INTO node_commands(operation_id,node_id,method,request,digest,target_attempt,state,maybe_sent,created,updated)
               VALUES ('never-sent','local','resolve_permission','{}','hash','a1','pending',0,1,1),
                      ('possibly-sent','local','resolve_permission','{}','hash','a1','pending',1,1,1);
           INSERT INTO runtime_permissions(decision_id,node_id,session_id,attempt_id,permission_id,request,expires_at,state,answer_operation,created,updated)
               VALUES ('unsent','local','s1','a1','r1','{}',100,'answering','never-sent',1,1),
                      ('maybe','local','s1','a1','r2','{}',100,'answering','possibly-sent',1,1);
           INSERT INTO item_stats(item_id,workspace_id,created,updated,yolo_decided,decisions)
               VALUES ('old-stat','default',1,1,4,7);
           INSERT INTO mail_drafts(id,workspace_id,connection_id,mode,to_addrs,subject,body,author,
               decision_id,content_hash,status,send_at,created,updated,sent)
             VALUES ('queued','default','test','new','[]','q','queued','bot','old','hash','approved',10,1,1,NULL),
               ('claimed','default','test','new','[]','q','claimed','bot','old','hash','sending',10,1,1,10),
               ('sent','default','test','new','[]','q','sent','bot','old','hash','sent',10,1,1,10),
               ('owner','default','test','new','[]','q','owner','bot','human','hash','approved',10,1,1,NULL);"#,
    )
    .unwrap();
    drop(c);
    let store = Store::open(&path, NoPublisher).unwrap();
    assert_eq!(
        store
            .read(|r| steve_store::approval::policy(r, "default"))
            .unwrap(),
        steve_types::ApprovalPolicy::default(),
    );
    store.fixture_write(|c| {
        assert_eq!(count(c, "SELECT COUNT(*) FROM decisions WHERE id='human' AND status='resolved'"), 1);
        assert_eq!(count(c, "SELECT COUNT(*) FROM decisions WHERE id='old' AND status='resolved' AND json_extract(result, '$.decided_by')='steve'"), 1);
        assert_eq!(count(c, "SELECT COUNT(*) FROM settings WHERE key IN ('yolo.policy','models.yolo')"), 0);
        assert_eq!(count(c, "SELECT COUNT(*) FROM settings WHERE key='models.draft'"), 1);
        assert_eq!(count(c, "SELECT COUNT(*) FROM mail_drafts WHERE id='queued' AND status='discarded' AND send_at IS NULL"), 1);
        assert_eq!(count(c, "SELECT COUNT(*) FROM mail_drafts WHERE id='claimed' AND status='sending' AND sent=10"), 1);
        assert_eq!(count(c, "SELECT COUNT(*) FROM mail_drafts WHERE id='sent' AND status='sent' AND sent=10"), 1);
        assert_eq!(count(c, "SELECT COUNT(*) FROM mail_drafts WHERE id='owner' AND status='approved' AND send_at=10"), 1);
        assert_eq!(count(c, "SELECT COUNT(*) FROM node_commands WHERE operation_id='never-sent' AND state='rejected'"), 1);
        assert_eq!(count(c, "SELECT COUNT(*) FROM decisions WHERE id='unsent' AND status='expired'"), 1);
        assert_eq!(count(c, "SELECT COUNT(*) FROM runtime_permissions WHERE decision_id='unsent' AND state='expired'"), 1);
        // Approval migration 121 leaves this answer for reconciliation. Migration 122 marks
        // possibly dispatched pre-cutover commands unknown and preserves their dispatch evidence.
        assert_eq!(count(c, "SELECT COUNT(*) FROM node_commands WHERE operation_id='possibly-sent' AND state='unknown' AND maybe_sent=1 AND json_extract(receipt, '$.payload.state.state')='unknown'"), 1);
        assert_eq!(count(c, "SELECT COUNT(*) FROM runtime_permissions WHERE decision_id='maybe' AND state='answering' AND resolver='legacy'"), 1);
        assert_eq!(count(c, "SELECT decisions FROM item_stats WHERE item_id='old-stat'"), 7);
        assert_eq!(count(c, "SELECT COUNT(*) FROM sqlite_master WHERE name LIKE 'yolo_%'"), 0);
        assert_eq!(count(c, "SELECT COUNT(*) FROM pragma_foreign_key_check"), 0);
        Ok(())
    }).unwrap();
}

#[test]
fn approval_policy_is_an_owner_cas_and_only_emits_changes() {
    use steve_types::ApprovalMode::*;
    let dir = tempfile::tempdir().unwrap();
    let (bus, mut receiver) = tokio::sync::broadcast::channel::<steve_types::BusEvent>(16);
    let store = Store::open(dir.path().join("approval.sqlite3"), bus).unwrap();
    store.ensure_workspace().unwrap();
    store.fixture_write(|c| {
        c.execute_batch(
            "INSERT INTO users(id,workspace_id,subject,name,role,created)
               VALUES ('o','default','o','Owner','owner',1),('m','default','m','Member','member',1);
             INSERT INTO workspace_members VALUES ('default','o','owner',1),('default','m','member',1);",
        )?;
        Ok(())
    }).unwrap();
    while receiver.try_recv().is_ok() {}
    let set = |who, revision, mode, preauth| {
        store.write(|w| steve_store::approval::set(w, "default", who, revision, mode, preauth))
    };
    let all_on = steve_types::RoutinePreauthorizations::default();
    assert!(all_on.public_repo_push && all_on.plugin_repo_merge && all_on.plugin_install);
    assert!(matches!(
        set("m", 0, Auto, all_on.clone()),
        Err(steve_store::StoreError::Rejected(_))
    ));
    assert!(receiver.try_recv().is_err());
    let policy = set("o", 0, Auto, all_on.clone()).unwrap();
    assert_eq!(
        (
            policy.mode,
            policy.preauthorized.clone(),
            policy.revision,
            policy.actor.as_ref().map(|s| s.as_str())
        ),
        (Auto, all_on.clone(), 1, Some("o"))
    );
    assert_eq!(set("o", 1, Auto, all_on.clone()).unwrap(), policy);
    assert!(matches!(
        set("o", 0, Ask, all_on.clone()),
        Err(steve_store::StoreError::Conflict(_))
    ));
    let full = set("o", 1, FullAccess, all_on.clone()).unwrap();
    assert_eq!((full.mode, full.revision), (FullAccess, 2));
    let restricted = steve_types::RoutinePreauthorizations {
        public_repo_push: false,
        plugin_repo_merge: true,
        plugin_install: false,
    };
    let toggled = set("o", 2, Ask, restricted.clone()).unwrap();
    assert_eq!(
        (toggled.revision, toggled.preauthorized.clone()),
        (3, restricted.clone())
    );
    assert_eq!(
        store
            .read(|r| steve_store::approval::policy(r, "default"))
            .unwrap()
            .preauthorized,
        restricted
    );
    let mut emitted = Vec::new();
    while let Ok(ev) = receiver.try_recv() {
        let value = serde_json::to_value(ev).unwrap();
        if value["type"] == "approval_policy" {
            emitted.push(value["policy"]["revision"].as_i64().unwrap());
        }
    }
    assert_eq!(emitted, [1, 2, 3]);
}

#[test]
fn delegated_approval_policy_breaker_and_ledger_contracts() {
    use steve_types::{
        DELEGATED_APPROVAL_ACTOR, DelegatedApprovalCategories, DelegatedApprovalCategory,
        DelegatedApprovalOutcome, DelegatedApprovalRecord, DelegatedApprovalStats,
    };
    let dir = tempfile::tempdir().unwrap();
    let (bus, mut receiver) = tokio::sync::broadcast::channel::<steve_types::BusEvent>(16);
    let store = Store::open(dir.path().join("delegated.sqlite3"), bus).unwrap();
    store.ensure_workspace().unwrap();
    store
        .fixture_write(|c| {
            c.execute_batch(
                "INSERT INTO users(id,workspace_id,subject,name,role,created)
                   VALUES ('o','default','o','Owner','owner',1),('m','default','m','Member','member',1);
                 INSERT INTO workspace_members VALUES ('default','o','owner',1),('default','m','member',1);
                 INSERT INTO decisions(id,workspace_id,kind,subject_type,subject_id,question,options,status,requested_by,created)
                   VALUES ('dec_1','default','approve','tool_call','tc_1','Run cargo test?', '[\"allow_once\",\"reject_once\"]', 'open', 'bot_1', 10),
                          ('dec_2','default','ask','question','q_1','Continue?', '[\"yes\",\"no\"]', 'open', 'bot_1', 20);",
            )?;
            Ok(())
        })
        .unwrap();
    while receiver.try_recv().is_ok() {}

    let cats = DelegatedApprovalCategories {
        tool_call: true,
        question: false,
        action: false,
        stall: true,
        acceptance: false,
    };
    // Non-owner and out-of-range confidence are rejected.
    assert!(matches!(
        store.write(|w| steve_store::delegated_approval::set_policy(
            w,
            "default",
            "m",
            0,
            true,
            80,
            cats.clone(),
            100,
        )),
        Err(steve_store::StoreError::Rejected(_))
    ));
    assert!(matches!(
        store.write(|w| steve_store::delegated_approval::set_policy(
            w,
            "default",
            "o",
            0,
            true,
            49,
            cats.clone(),
            100,
        )),
        Err(steve_store::StoreError::Rejected(_))
    ));

    // Owner CAS updates and emits DelegatedApprovalPolicy.
    let p1 = store
        .write(|w| {
            steve_store::delegated_approval::set_policy(
                w,
                "default",
                "o",
                0,
                true,
                85,
                cats.clone(),
                100,
            )
        })
        .unwrap();
    assert_eq!(
        (p1.enabled, p1.min_confidence_pct, p1.revision),
        (true, 85, 1)
    );
    assert_eq!(
        store
            .read(|r| steve_store::delegated_approval::enabled_workspaces(r))
            .unwrap(),
        vec!["default".to_string()]
    );
    assert!(matches!(
        store.write(|w| steve_store::delegated_approval::set_policy(
            w,
            "default",
            "o",
            0,
            false,
            85,
            cats.clone(),
            101
        )),
        Err(steve_store::StoreError::Conflict(_))
    ));
    let mut emitted = Vec::new();
    while let Ok(ev) = receiver.try_recv() {
        let v = serde_json::to_value(ev).unwrap();
        if v["type"] == "delegated_approval_policy" {
            emitted.push(v["policy"]["revision"].as_i64().unwrap());
        }
    }
    assert_eq!(emitted, [1]);

    // Single-attempt ledger prevents re-evaluation of the same decision_id, and deleting a
    // decision row preserves the audit ledger (no ON DELETE CASCADE on decision_id).
    let rec = DelegatedApprovalRecord {
        decision_id: "dec_1".into(),
        item_id: None,
        category: DelegatedApprovalCategory::ToolCall,
        outcome: DelegatedApprovalOutcome::Approved,
        choice: Some("allow_once".into()),
        confidence_pct: Some(92),
        reason: "safe local test".into(),
        rule_code: None,
        model: Some("test-model".into()),
        created_at: 200,
    };
    assert!(
        store
            .write(|w| steve_store::delegated_approval::record_attempt(w, "default", &rec))
            .unwrap()
    );
    assert!(
        !store
            .write(|w| steve_store::delegated_approval::record_attempt(w, "default", &rec))
            .unwrap()
    );
    // dec_2 is `question`, which is disabled in `cats`, so candidates returns empty instead of
    // wasting batch slots on disabled/unsupported/unready cards.
    let cands_disabled = store
        .read(|r| steve_store::delegated_approval::candidates(r, "default", &cats, 200, 10))
        .unwrap();
    assert!(cands_disabled.is_empty());

    // Delete dec_1 and verify its audit record remains intact.
    store
        .fixture_write(|c| {
            c.execute("DELETE FROM decisions WHERE id = 'dec_1'", [])?;
            Ok(())
        })
        .unwrap();
    let stats = store
        .read(|r| steve_store::delegated_approval::stats(r, "default"))
        .unwrap();
    assert_eq!(
        stats,
        DelegatedApprovalStats {
            approved: 1,
            rejected: 0,
            escalated: 0,
            blocked_red_line: 0,
            errors: 0,
        }
    );
    let recent = store
        .read(|r| steve_store::delegated_approval::recent(r, "default", 10))
        .unwrap();
    assert_eq!(recent.len(), 1);
    assert_eq!(recent[0].decision_id, "dec_1");

    // Starvation check: seed 15 older unsupported/disabled/unready cards before a newer eligible
    // question card; a limit=10 candidates query with question enabled must return the eligible card.
    store
        .fixture_write(|c| {
            for idx in 1..=12 {
                c.execute(
                    "INSERT INTO decisions(id,workspace_id,kind,subject_type,subject_id,question,options,status,requested_by,created)
                     VALUES (?1,'default','ask','design_decision',?2,'Approve design?','[\"implement\"]','open','bot_1',?3)",
                    rusqlite::params![format!("dec_old_{idx}"), format!("dd_{idx}"), idx],
                )?;
            }
            // Unready tool_call (no runtime_permissions row) + disabled action card.
            c.execute_batch(
                "INSERT INTO decisions(id,workspace_id,kind,subject_type,subject_id,question,options,status,requested_by,created)
                   VALUES ('dec_unready_tc','default','approve','tool_call','tc_unready','Run?', '[\"allow_once\"]','open','bot_1',13),
                          ('dec_disabled_act','default','approve','action','act_1','Proceed?', '[\"yes\",\"no\"]','open','bot_1',14),
                          ('dec_eligible_q','default','ask','question','q_eligible','Pick?', '[\"yes\",\"no\"]','open','bot_1',25);",
            )?;
            Ok(())
        })
        .unwrap();
    let mut cats_q = cats.clone();
    cats_q.question = true;
    let cands_q = store
        .read(|r| steve_store::delegated_approval::candidates(r, "default", &cats_q, 200, 10))
        .unwrap();
    assert_eq!(
        cands_q.iter().map(|d| d.id.as_str()).collect::<Vec<_>>(),
        vec!["dec_2", "dec_eligible_q"]
    );

    // commit_settlement_in enforces live policy/category/threshold/breaker atomically.
    let q_rec = DelegatedApprovalRecord {
        decision_id: "dec_eligible_q".into(),
        item_id: None,
        category: DelegatedApprovalCategory::Question,
        outcome: DelegatedApprovalOutcome::Approved,
        choice: Some("yes".into()),
        confidence_pct: Some(80),
        reason: "goal answered".into(),
        rule_code: None,
        model: Some("test-model".into()),
        created_at: 210,
    };
    // Question is disabled in current stored `p1` (rev 1) -> Conflict.
    assert!(matches!(
        store.write(|w| steve_store::delegated_approval::commit_settlement_in(
            w,
            "default",
            DelegatedApprovalCategory::Question,
            &q_rec
        )),
        Err(steve_store::StoreError::Conflict(_))
    ));
    // Enable question with threshold 85 -> confidence 80 still conflicts.
    store
        .write(|w| {
            steve_store::delegated_approval::set_policy(
                w,
                "default",
                "o",
                1,
                true,
                85,
                cats_q.clone(),
                215,
            )
        })
        .unwrap();
    assert!(matches!(
        store.write(|w| steve_store::delegated_approval::commit_settlement_in(
            w,
            "default",
            DelegatedApprovalCategory::Question,
            &q_rec
        )),
        Err(steve_store::StoreError::Conflict(_))
    ));
    // Confidence 90 >= 85 commits and clears transient errors.
    let q_rec_hi = DelegatedApprovalRecord {
        confidence_pct: Some(90),
        ..q_rec.clone()
    };
    store
        .write(|w| {
            steve_store::delegated_approval::commit_settlement_in(
                w,
                "default",
                DelegatedApprovalCategory::Question,
                &q_rec_hi,
            )
        })
        .unwrap();
    // Duplicate commit on same decision_id conflicts.
    assert!(matches!(
        store.write(|w| steve_store::delegated_approval::commit_settlement_in(
            w,
            "default",
            DelegatedApprovalCategory::Question,
            &q_rec_hi
        )),
        Err(steve_store::StoreError::Conflict(_))
    ));

    // Consecutive errors trip the breaker on error #3, clear_errors never resets a tripped breaker,
    // and only the owner can reset it.
    let b1 = store
        .write(|w| steve_store::delegated_approval::record_error(w, "default", "timeout", 300))
        .unwrap();
    assert!(!b1.tripped && b1.consecutive_errors == 1);
    store
        .write(|w| steve_store::delegated_approval::clear_errors(w, "default", 301))
        .unwrap();
    assert_eq!(
        store
            .read(|r| steve_store::delegated_approval::breaker(r, "default"))
            .unwrap()
            .consecutive_errors,
        0
    );
    for step in 1..=3 {
        store
            .write(|w| {
                steve_store::delegated_approval::record_error(
                    w,
                    "default",
                    &format!("err {step}"),
                    310 + step,
                )
            })
            .unwrap();
    }
    let tripped = store
        .read(|r| steve_store::delegated_approval::breaker(r, "default"))
        .unwrap();
    assert!(tripped.tripped && tripped.consecutive_errors == 3);
    store
        .write(|w| steve_store::delegated_approval::clear_errors(w, "default", 320))
        .unwrap();
    assert!(
        store
            .read(|r| steve_store::delegated_approval::breaker(r, "default"))
            .unwrap()
            .tripped
    );
    assert!(matches!(
        store.write(|w| steve_store::delegated_approval::reset_breaker(w, "default", "m", 321)),
        Err(steve_store::StoreError::Rejected(_))
    ));
    let reset = store
        .write(|w| steve_store::delegated_approval::reset_breaker(w, "default", "o", 322))
        .unwrap();
    assert!(
        !reset.tripped
            && reset.consecutive_errors == 0
            && DELEGATED_APPROVAL_ACTOR.contains("delegated")
    );
}

#[test]
fn migration_147_rewrites_approval_policies_and_tracks_turn_modes() {
    let before_147 = db::MIGRATIONS
        .iter()
        .position(|sql| sql.contains("CREATE TABLE approval_policies_new"))
        .unwrap();
    let (_dir, path) = at_version(before_147);
    let c = Connection::open(&path).unwrap();
    c.execute_batch(
        r#"INSERT INTO workspaces(id,name,description,item_prefix,sort,created)
             VALUES ('ws_ask','Ask','','AK',1,1),
                    ('ws_auto','Auto','','AU',2,1);
           INSERT INTO approval_policies(workspace_id,mode,revision,actor)
             VALUES ('ws_ask','ask_owner',1,'o'),
                    ('ws_auto','harness_auto',2,'o');
           INSERT INTO sessions(id,workspace_id,device_id,source,harness,title,cwd,status,created,updated)
             VALUES ('s_147','ws_auto','hub','Steve','claude-code','t','', 'idle', 1, 1);
           INSERT INTO approval_turns(session_id,turn_id,created)
             VALUES ('s_147','turn_legacy',10);"#,
    )
    .unwrap();
    drop(c);

    let store = Store::open(&path, NoPublisher).unwrap();
    assert_eq!(
        store
            .read(|r| steve_store::approval::policy(r, "ws_ask"))
            .unwrap()
            .mode,
        steve_types::ApprovalMode::Ask
    );
    assert_eq!(
        store
            .read(|r| steve_store::approval::policy(r, "ws_auto"))
            .unwrap()
            .mode,
        steve_types::ApprovalMode::Auto
    );
    store
        .fixture_write(|c| {
            assert_eq!(
                count(
                    c,
                    "SELECT COUNT(*) FROM approval_turns WHERE session_id='s_147' AND turn_id='turn_legacy' AND mode='auto'"
                ),
                1
            );
            assert!(
                c.execute(
                    "INSERT INTO approval_policies(workspace_id,mode,revision,actor) VALUES ('default','harness_auto',1,'o')",
                    [],
                )
                .is_err(),
                "legacy harness_auto must be rejected by CHECK constraint"
            );
            assert!(
                c.execute(
                    "INSERT INTO approval_policies(workspace_id,mode,revision,actor) VALUES ('default','ask_owner',1,'o')",
                    [],
                )
                .is_err(),
                "legacy ask_owner must be rejected by CHECK constraint"
            );
            c.execute(
                "INSERT INTO approval_policies(workspace_id,mode,revision,actor) VALUES ('default','full_access',1,'o')",
                [],
            )?;
            assert_eq!(count(c, "SELECT COUNT(*) FROM pragma_foreign_key_check"), 0);
            Ok(())
        })
        .unwrap();
}

#[test]
fn migration_135_retires_yolo_rows_and_backfills_node_bindings() {
    let before_135 = db::MIGRATIONS
        .iter()
        .position(|sql| sql.contains("DELETE FROM audit WHERE action LIKE 'yolo.%'"))
        .unwrap();
    let (_dir, path) = at_version(before_135);
    let c = Connection::open(&path).unwrap();
    c.execute_batch(
        r#"INSERT INTO bots(id,workspace_id,name,harness,updated)
             VALUES ('b1','default','Bot1','claude-code',1),
                    ('b2','default','Bot2','claude-code',1),
                    ('b3','default','Bot3','claude-code',1);
           INSERT INTO bot_workspaces(bot_id,workspace_id,created)
             VALUES ('b1','default',1), ('b2','default',1), ('b3','default',1);
           INSERT INTO bot_node_bindings(workspace_id,bot_id,nodes)
             VALUES ('default','b2','["remote-1"]');
           INSERT INTO nodes(node_id,owner,name,pubkey,fingerprint,state,local,created,revoked_at)
             VALUES ('local','owner','Hub',zeroblob(32),'fp-l','active',1,1,NULL),
                    ('remote-active','owner','Mac',zeroblob(32),'fp-a','active',0,1,NULL),
                    ('remote-revoked','owner','Old',zeroblob(32),'fp-r','revoked',0,1,10);
           INSERT INTO sessions(id,workspace_id,bot_id,harness,cwd,status,created,updated)
             VALUES ('s1','default','b3','claude-code','.','ended',1,1),
                    ('s2','default','b3','claude-code','.','ended',1,1),
                    ('s3','default','b3','claude-code','.','ended',1,1);
           INSERT INTO runtime_sessions(session_id,node_id,workspace_ref,node_session_id,config_revision,phase,updated)
             VALUES ('s1','local','{}','s1','r1','idle',1),
                    ('s2','remote-active','{}','s2','r1','idle',1),
                    ('s3','remote-revoked','{}','s3','r1','idle',1);
           INSERT INTO decisions(id,workspace_id,kind,subject_type,subject_id,question,status,result,requested_by,resolved_by,created)
             VALUES ('d_yolo','default','approve','mail_draft','m1','q','resolved','{"decided_by":"yolo","choice":"approve","yolo_action":"a1","yolo_reason":"auto","yolo_rule":"r1","hash":"h","send_at":10,"content_hash":"ch"}','steve','yolo',1),
                    ('d_human','default','approve','mail_draft','m2','q','resolved','{"decided_by":"owner","choice":"approve"}','steve','owner',1);
           INSERT INTO parties(id,workspace_id,type,name,created_by,created,updated)
             VALUES ('p1','default','person','Owner','owner',1,1);
           INSERT INTO accounts(id,workspace_id,system_id,family,party_id,kind,handle,handle_display,source,created,updated)
             VALUES ('acc1','default','feishu','feishu_app','p1','app_bot','bot','bot','me',1,1);
           INSERT INTO connections(id,workspace_id,account_id,adapter,auth,created_by,created,updated)
             VALUES ('c1','default','acc1','feishu','none','owner',1,1);
           INSERT INTO spaces(id,workspace_id,system_id,connection_id,kind,external_id,name,created,updated)
             VALUES ('sp','default','feishu','c1','group','ext_sp','Group',1,1);
           INSERT INTO chan_messages(id,workspace_id,space_id,direction,status,decision_id,created,sent)
             VALUES ('cm_pending','default','sp','out','pending','d_yolo',1,NULL),
                    ('cm_sent','default','sp','out','sent','d_yolo',1,10);
           INSERT INTO mail_drafts(id,workspace_id,connection_id,mode,to_addrs,subject,body,author,decision_id,content_hash,status,send_at,created,updated,sent)
             VALUES ('md_queued','default','c1','new','[]','s','b','bot','d_yolo','h','approved',10,1,1,NULL),
                    ('md_sending','default','c1','new','[]','s','b','bot','d_yolo','h','sending',10,1,1,10),
                    ('md_sent','default','c1','new','[]','s','b','bot','d_yolo','h','sent',10,1,1,10);
           INSERT INTO audit(ts,actor,action,target,detail,workspace_id)
             VALUES (1,'yolo','decision.resolve','d_yolo','{}','default'),
                    (2,'owner','yolo.window.start','w1','{}','default'),
                    (3,'owner','bot.update','b1','{}','default');"#,
    )
    .unwrap();
    drop(c);

    let store = Store::open(&path, NoPublisher).unwrap();
    store
        .fixture_write(|c| {
            assert_eq!(
                count(
                    c,
                    "SELECT COUNT(*) FROM decisions WHERE id='d_yolo' AND status='resolved'
                       AND resolved_by='steve'
                       AND json_extract(result,'$.decided_by')='steve'
                       AND json_extract(result,'$.choice')='approve'
                       AND json_extract(result,'$.yolo_action') IS NULL
                       AND json_extract(result,'$.yolo_reason') IS NULL
                       AND json_extract(result,'$.yolo_rule') IS NULL
                       AND json_extract(result,'$.hash') IS NULL
                       AND json_extract(result,'$.send_at') IS NULL
                       AND json_extract(result,'$.content_hash') IS NULL"
                ),
                1
            );
            assert_eq!(
                count(
                    c,
                    "SELECT COUNT(*) FROM decisions WHERE id='d_human' AND status='resolved' AND resolved_by='owner' AND json_extract(result,'$.decided_by')='owner'"
                ),
                1
            );
            assert_eq!(
                count(
                    c,
                    "SELECT COUNT(*) FROM chan_messages WHERE id='cm_pending' AND status='discarded'"
                ),
                1
            );
            assert_eq!(
                count(
                    c,
                    "SELECT COUNT(*) FROM chan_messages WHERE id='cm_sent' AND status='sent' AND sent=10"
                ),
                1
            );
            assert_eq!(
                count(
                    c,
                    "SELECT COUNT(*) FROM mail_drafts WHERE id='md_queued' AND status='discarded' AND send_at IS NULL"
                ),
                1
            );
            assert_eq!(
                count(
                    c,
                    "SELECT COUNT(*) FROM mail_drafts WHERE id='md_sending' AND status='sending' AND sent=10"
                ),
                1
            );
            assert_eq!(
                count(
                    c,
                    "SELECT COUNT(*) FROM mail_drafts WHERE id='md_sent' AND status='sent' AND sent=10"
                ),
                1
            );
            assert_eq!(count(c, "SELECT COUNT(*) FROM audit WHERE actor='yolo'"), 0);
            assert_eq!(
                count(c, "SELECT COUNT(*) FROM audit WHERE action LIKE 'yolo.%'"),
                0
            );
            assert_eq!(
                count(
                    c,
                    "SELECT COUNT(*) FROM audit WHERE actor='steve' AND target='d_yolo'"
                ),
                1
            );
            assert_eq!(
                count(
                    c,
                    "SELECT COUNT(*) FROM bot_node_bindings WHERE bot_id='b1' AND nodes='[\"local\"]'"
                ),
                1
            );
            assert_eq!(
                count(
                    c,
                    "SELECT COUNT(*) FROM bot_node_bindings WHERE bot_id='b2' AND nodes='[\"remote-1\"]'"
                ),
                1
            );
            assert_eq!(
                count(
                    c,
                    "SELECT COUNT(*) FROM bot_node_bindings WHERE bot_id='b3' AND nodes='[\"local\",\"remote-active\"]'"
                ),
                1
            );
            Ok(())
        })
        .unwrap();
}

#[test]
fn migration_136_migrates_bot_perm_modes_to_steve_vocabulary() {
    let before_136 = db::MIGRATIONS
        .iter()
        .position(|sql| sql.contains("perm_mode TEXT NOT NULL DEFAULT 'ask'"))
        .unwrap();
    let (_dir, path) = at_version(before_136);
    let c = Connection::open(&path).unwrap();
    c.execute_batch(
        r#"INSERT INTO bots(id,workspace_id,name,harness,perm_mode,updated)
             VALUES ('b_def','default','Default','claude-code','default',1),
                    ('b_ask','default','Ask','claude-code','ask',1),
                    ('b_auto','default','Auto','claude-code','auto',1),
                    ('b_edit','default','Edit','claude-code','acceptEdits',1),
                    ('b_edit2','default','Edit2','claude-code','accept_edits',1),
                    ('b_plan','default','Plan','claude-code','plan',1),
                    ('b_full','default','Full','claude-code','bypassPermissions',1),
                    ('b_full2','default','Full2','claude-code','full_access',1),
                    ('b_bad','default','Bad','claude-code','dontAsk',1);"#,
    )
    .unwrap();
    drop(c);

    let store = Store::open(&path, NoPublisher).unwrap();
    store
        .fixture_write(|c| {
            assert_eq!(
                count(
                    c,
                    "SELECT COUNT(*) FROM bots WHERE id IN ('b_def','b_ask','b_bad') AND perm_mode='ask'"
                ),
                3
            );
            assert_eq!(
                count(
                    c,
                    "SELECT COUNT(*) FROM bots WHERE id='b_auto' AND perm_mode='auto'"
                ),
                1
            );
            assert_eq!(
                count(
                    c,
                    "SELECT COUNT(*) FROM bots WHERE id IN ('b_edit','b_edit2') AND perm_mode='accept_edits'"
                ),
                2
            );
            assert_eq!(
                count(
                    c,
                    "SELECT COUNT(*) FROM bots WHERE id='b_plan' AND perm_mode='plan'"
                ),
                1
            );
            assert_eq!(
                count(
                    c,
                    "SELECT COUNT(*) FROM bots WHERE id IN ('b_full','b_full2') AND perm_mode='full_access'"
                ),
                2
            );
            // Column default is now Steve's 'ask', never Claude Code's 'default'.
            c.execute(
                "INSERT INTO bots(id,workspace_id,name,harness,updated) VALUES ('b_new','default','New','claude-code',1)",
                [],
            )?;
            assert_eq!(
                count(
                    c,
                    "SELECT COUNT(*) FROM bots WHERE id='b_new' AND perm_mode='ask'"
                ),
                1
            );
            assert_eq!(count(c, "SELECT COUNT(*) FROM pragma_foreign_key_check"), 0);
            Ok(())
        })
        .unwrap();
}

#[test]
fn migration_137_drops_legacy_project_dir_and_worktree_columns() {
    let before_137 = db::MIGRATIONS
        .iter()
        .position(|sql| sql.contains("ALTER TABLE bots DROP COLUMN project_dir"))
        .unwrap();
    let (_dir, path) = at_version(before_137);
    let c = Connection::open(&path).unwrap();
    c.execute_batch(
        r#"INSERT INTO bots(id,workspace_id,name,harness,project_dir,worktree,updated)
             VALUES ('b1','default','Bot1','claude-code','/old',1,1);
           INSERT INTO items(id,workspace_id,no,title,phase,bot_id,project_dir,created,updated)
             VALUES ('ST-1','default',1,'Item','active','b1','/old',1,1);"#,
    )
    .unwrap();
    drop(c);

    let store = Store::open(&path, NoPublisher).unwrap();
    store
        .fixture_write(|c| {
            let bot_cols = columns(c, "bots");
            assert!(!bot_cols.contains(&"project_dir".to_string()));
            assert!(!bot_cols.contains(&"worktree".to_string()));
            let item_cols = columns(c, "items");
            assert!(!item_cols.contains(&"project_dir".to_string()));
            assert_eq!(count(c, "SELECT COUNT(*) FROM bots WHERE id='b1'"), 1);
            assert_eq!(count(c, "SELECT COUNT(*) FROM items WHERE id='ST-1'"), 1);
            assert_eq!(count(c, "SELECT COUNT(*) FROM pragma_foreign_key_check"), 0);
            Ok(())
        })
        .unwrap();
    let item = store.items().get("ST-1").unwrap().unwrap();
    let j = serde_json::to_value(&item).unwrap();
    assert!(j.get("project_dir").is_none());
}

#[test]
fn migration_139_adds_mems_pinned_and_orders_anchors_by_pin_and_kind_priority() {
    let before_139 = db::MIGRATIONS
        .iter()
        .position(|sql| sql.contains("ALTER TABLE mems ADD COLUMN pinned"))
        .unwrap();
    let (_dir, path) = at_version(before_139);
    let c = Connection::open(&path).unwrap();
    c.execute_batch(
        r#"INSERT INTO mems(id,workspace_id,kind,text,source_type,source_label,visibility,level,status,writer,created_by,created,updated)
             VALUES ('mm_pre','default','fact','pre-existing fact','me','','private','conclusion','confirmed','me','u1',10,10);
           INSERT INTO mem_about(mem_id,workspace_id,object_type,object_id)
             VALUES ('mm_pre','default','party','ct_me');"#,
    )
    .unwrap();
    drop(c);

    let store = Store::open(&path, NoPublisher).unwrap();
    let viewer = steve_store::base::Viewer::bare("default", "u1");
    let me = [steve_store::base::ObjRef::new("party", "ct_me")];

    let pre = store
        .read(|r| steve_store::knowledge::Memories(r).get("mm_pre"))
        .unwrap()
        .unwrap();
    assert!(!pre.pinned);

    store
        .write(|w| {
            let mut mems = steve_store::knowledge::Memories(w);
            mems.create(
                "default",
                &steve_store::base::mems::NewMem {
                    kind: "event".into(),
                    text: "pinned event".into(),
                    pinned: true,
                    created_by: "u1".into(),
                    about: me.to_vec(),
                    ..Default::default()
                },
            )?;
            mems.create(
                "default",
                &steve_store::base::mems::NewMem {
                    kind: "rule".into(),
                    text: "unpinned rule".into(),
                    pinned: false,
                    created_by: "u1".into(),
                    about: me.to_vec(),
                    ..Default::default()
                },
            )?;
            mems.create(
                "default",
                &steve_store::base::mems::NewMem {
                    kind: "preference".into(),
                    text: "unpinned pref".into(),
                    pinned: false,
                    created_by: "u1".into(),
                    about: me.to_vec(),
                    ..Default::default()
                },
            )?;
            Ok::<_, steve_store::StoreError>(())
        })
        .unwrap();

    let ordered = store
        .read(|r| {
            steve_store::knowledge::Memories(r).anchors(
                &viewer,
                &me,
                steve_store::now(),
                steve_store::knowledge::AnchorQuery::default(),
            )
        })
        .unwrap();
    let texts: Vec<&str> = ordered.iter().map(|m| m.text.as_str()).collect();
    assert_eq!(
        texts,
        vec![
            "pinned event",
            "unpinned rule",
            "unpinned pref",
            "pre-existing fact"
        ]
    );
}

#[test]
fn migration_140_canonicalizes_reasoning_effort_and_adds_effort_mapping() {
    let before_145 = db::MIGRATIONS
        .iter()
        .position(|sql| sql.contains("ALTER TABLE sessions ADD COLUMN effort_mapping TEXT"))
        .unwrap();
    let (_dir, path) = at_version(before_145);
    let c = Connection::open(&path).unwrap();
    c.execute_batch(
        r#"INSERT INTO bots(id,workspace_id,name,harness,reasoning_effort,updated)
             VALUES ('b_null','default','Null','claude-code',NULL,1),
                    ('b_min','default','Min','codex','minimal',1),
                    ('b_low','default','Low','codex','low',1),
                    ('b_med','default','Med','codex','med',1),
                    ('b_medium','default','Medium','codex','medium',1),
                    ('b_high','default','High','claude-code','high',1),
                    ('b_xhigh','default','XHigh','codex','xhigh',1),
                    ('b_max','default','Max','claude-code','max',1),
                    ('b_ultra','default','Ultra','codex','ultra',1),
                    ('b_none','default','None','antigravity','none',1),
                    ('b_off','default','Off','antigravity','off',1),
                    ('b_bad','default','Bad','antigravity','turbo',1);
           INSERT INTO bot_fallback_surfaces(bot_id,ordinal,harness,model,reasoning_effort)
             VALUES ('b_high',0,'codex','gpt-6.2-sol','xhigh'),
                    ('b_high',1,'antigravity','gemini-pro-orchestrator-neon',NULL),
                    ('b_high',2,'pi','m1','minimal');
           INSERT INTO sessions(id,workspace_id,no,harness,reasoning_effort,cwd,status,title,created,updated)
             VALUES ('s_xhigh','default',1,'codex','xhigh','/','ended','S1',1,1),
                    ('s_null','default',2,'antigravity',NULL,'/','ended','S2',1,1),
                    ('s_med','default',3,'claude-code','med','/','ended','S3',1,1);
           INSERT INTO settings(workspace_id,key,value,updated)
             VALUES ('default','models.research','{"harness":"codex","model":"gpt-6.2-sol","effort":"ultra"}',1),
                    ('default','models.compose','{"harness":"claude-code","effort":"none"}',1);
           INSERT INTO items(id,workspace_id,no,title,phase,created,updated)
             VALUES ('ST-1','default',1,'I1','active',1,1),
                    ('ST-2','default',2,'I2','active',1,1);
           INSERT INTO bot_placements(item_id,session_id,fact)
             VALUES ('ST-1','s_xhigh','{"rule_version":1,"bot_revision":1,"at":1,"node":"local","required_node":null,"node_priority":0,"harness":"codex","model":"gpt-6.2-sol","reasoning_effort":"xhigh","explanation":{"bot":"b_high","reason":"manual","matched":[],"rejected":[],"fallback":null}}'),
                    ('ST-2','s_null','{"rule_version":1,"bot_revision":1,"at":1,"node":"local","required_node":null,"node_priority":0,"harness":"antigravity","model":null,"reasoning_effort":null,"explanation":{"bot":"b_null","reason":"manual","matched":[],"rejected":[],"fallback":null}}');"#,
    )
    .unwrap();
    drop(c);

    let store = Store::open(&path, NoPublisher).unwrap();
    store
        .fixture_write(|c| {
            assert_eq!(
                count(
                    c,
                    "SELECT COUNT(*) FROM bots WHERE id IN ('b_null','b_none','b_off','b_bad') AND reasoning_effort='default'"
                ),
                4
            );
            assert_eq!(
                count(
                    c,
                    "SELECT COUNT(*) FROM bots WHERE id IN ('b_min','b_low') AND reasoning_effort='low'"
                ),
                2
            );
            assert_eq!(
                count(
                    c,
                    "SELECT COUNT(*) FROM bots WHERE id IN ('b_med','b_medium') AND reasoning_effort='medium'"
                ),
                2
            );
            assert_eq!(
                count(c, "SELECT COUNT(*) FROM bots WHERE id='b_high' AND reasoning_effort='high'"),
                1
            );
            assert_eq!(
                count(
                    c,
                    "SELECT COUNT(*) FROM bots WHERE id IN ('b_xhigh','b_max','b_ultra') AND reasoning_effort='max'"
                ),
                3
            );
            // Default on bots.reasoning_effort is now 'default' (NOT NULL).
            c.execute(
                "INSERT INTO bots(id,workspace_id,name,harness,updated) VALUES ('b_new','default','New','claude-code',1)",
                [],
            )?;
            assert_eq!(
                count(c, "SELECT COUNT(*) FROM bots WHERE id='b_new' AND reasoning_effort='default'"),
                1
            );
            // Fallback surfaces normalized.
            assert_eq!(
                count(c, "SELECT COUNT(*) FROM bot_fallback_surfaces WHERE ordinal=0 AND reasoning_effort='max'"),
                1
            );
            assert_eq!(
                count(c, "SELECT COUNT(*) FROM bot_fallback_surfaces WHERE ordinal=1 AND reasoning_effort='default'"),
                1
            );
            assert_eq!(
                count(c, "SELECT COUNT(*) FROM bot_fallback_surfaces WHERE ordinal=2 AND reasoning_effort='low'"),
                1
            );
            // Sessions normalized and effort_mapping column present.
            assert!(columns(c, "sessions").contains(&"effort_mapping".to_string()));
            assert_eq!(
                count(c, "SELECT COUNT(*) FROM sessions WHERE id='s_xhigh' AND reasoning_effort='max'"),
                1
            );
            assert_eq!(
                count(c, "SELECT COUNT(*) FROM sessions WHERE id='s_null' AND reasoning_effort='default'"),
                1
            );
            assert_eq!(
                count(c, "SELECT COUNT(*) FROM sessions WHERE id='s_med' AND reasoning_effort='medium'"),
                1
            );
            // Settings models.* normalized.
            let research: String = c.query_row(
                "SELECT json_extract(value, '$.effort') FROM settings WHERE key='models.research'",
                [],
                |r| r.get(0),
            )?;
            let compose: String = c.query_row(
                "SELECT json_extract(value, '$.effort') FROM settings WHERE key='models.compose'",
                [],
                |r| r.get(0),
            )?;
            assert_eq!(research, "max");
            assert_eq!(compose, "default");
            // Placements normalized so typed BotPlacement deserializes cleanly.
            let p1: String = c.query_row(
                "SELECT json_extract(fact, '$.reasoning_effort') FROM bot_placements WHERE item_id='ST-1'",
                [],
                |r| r.get(0),
            )?;
            let p2: String = c.query_row(
                "SELECT json_extract(fact, '$.reasoning_effort') FROM bot_placements WHERE item_id='ST-2'",
                [],
                |r| r.get(0),
            )?;
            assert_eq!(p1, "max");
            assert_eq!(p2, "default");
            assert_eq!(count(c, "SELECT COUNT(*) FROM pragma_foreign_key_check"), 0);
            Ok(())
        })
        .unwrap();
}

#[test]
fn migration_130_preserves_history_commits_seq_and_notices() {
    let before_130 = db::MIGRATIONS
        .iter()
        .position(|sql| sql.contains("CREATE TABLE thread_submit_keys"))
        .unwrap();
    let (_dir, path) = at_version(before_130);
    let c = Connection::open(&path).unwrap();
    c.execute_batch(
        "INSERT INTO users(id,workspace_id,subject,name,role,created) VALUES('u1','default','u1','U1','owner',1);
         INSERT INTO workspace_members(workspace_id,user_id,role,created) VALUES('default','u1','owner',1);
         INSERT INTO items(id,workspace_id,no,title,phase,created,updated) VALUES
           ('ST-1','default',1,'T1','active',1,1),
           ('ST-2','default',2,'T2','active',1,1),
           ('ST-3','default',3,'T3','active',1,1);
         INSERT INTO messages(id,workspace_id,space,author,text,created) VALUES
           ('m_done','default','steve','me','done q',10),
           ('m_done_r','default','steve','steve','done a',11),
           ('m_run','default','steve','me','running q',12),
           ('m_route','default','steve','me','route only q',13),
           ('m_route_r','default','steve','steve','route only a',14),
           ('m_ans','default','steve','me','ans fallback q',15),
           ('m_ans_r','default','steve','steve','ans fallback a',16),
           ('m_dup','default','steve','me','rerun q',17),
           ('m_dup_r','default','steve','steve','rerun a',18),
           ('m_item','default','steve','me','item q',19),
           ('m_item_r','default','steve','steve','item a',19),
           ('m_supp','default','steve','me','supp q',20),
           ('m_supp_r','default','steve','steve','supp a',20),
           ('n_fail_1','default','notify','steve','fail 1',20),
           ('n_ok_2','default','notify','steve','ok 2',21),
           ('n_fail_3','default','notify','steve','fail 3',22);
         UPDATE messages SET item_id='ST-1', meta='{\"notice\":{\"kind\":\"release\",\"level\":\"fail\"}}' WHERE id='n_fail_1';
         UPDATE messages SET item_id='ST-1', meta='{\"notice\":{\"kind\":\"release\",\"level\":\"success\"}}' WHERE id='n_ok_2';
         UPDATE messages SET item_id='ST-2', meta='{\"notice\":{\"kind\":\"release\",\"level\":\"fail\"}}' WHERE id='n_fail_3';
         INSERT INTO messages(id,workspace_id,space,author,text,item_id,meta,created) VALUES
           ('h_1','default','steve','steve','fail 1','ST-1','{\"notice\":{\"kind\":\"release\",\"level\":\"fail\",\"ref\":\"n_fail_1\"}}',20),
           ('h_3','default','steve','steve','fail 3','ST-2','{\"notice\":{\"kind\":\"release\",\"level\":\"fail\",\"ref\":\"n_fail_3\"}}',22);
         INSERT INTO settings(workspace_id,key,value,updated) VALUES
           ('default','noticeDismissed','[\"n_fail_3\",\"dec_alert_9\"]',25),
           ('default','thread.pending.m_run','{}',12);
         INSERT INTO route_log(id,workspace_id,message_id,reply_id,model_kind,kind,item_id,ms,created) VALUES
           ('rl_1','default','m_done','m_done_r','research','research','ST-2',50,10),
           ('rl_2','default','m_route','m_route_r','answer','answer',NULL,30,13),
           ('rl_ans','default','m_ans','m_ans_r','answer','answer',NULL,20,15),
           ('rl_dup','default','m_dup','m_dup_r','answer','answer',NULL,20,17),
           ('rl_item','default','m_item','m_item_r','item','item','ST-3',20,19),
           ('rl_supp','default','m_supp','m_supp_r','supplement','supplement','ST-3',20,20);
         INSERT INTO thread_runs(id,workspace_id,message_id,reply_id,user_id,status,created,started,ended) VALUES
           ('tr_done','default','m_done','m_done_r','u1','done',10,10,11),
           ('tr_run','default','m_run',NULL,'u1','running',12,12,NULL),
           ('tr_ans','default','m_ans',NULL,'u1','done',15,15,16),
           ('tr_dup_fail','default','m_dup',NULL,'u1','failed',17,17,17),
           ('tr_dup_done','default','m_dup',NULL,'u1','done',18,18,18);
         INSERT INTO thread_resume(run_id,created,attempts) VALUES('tr_run',12,1);
         INSERT INTO thread_items(item_id,workspace_id,origin_msg,reply_msg,from_question,follow,last_post,created) VALUES
           ('ST-1','default','m_done','m_done_r',1,1,15,10),
           ('ST-2','default','m_done',NULL,0,0,NULL,11),
           ('ST-3','default','m_item','m_item_r',0,1,19,19);
         INSERT INTO thread_reply_commits(seq,message_id,run_id,workspace_id,user_id) VALUES(7,'m_done_r','tr_done','default','u1');
         DELETE FROM sqlite_sequence WHERE name='thread_reply_commits';
         INSERT INTO sqlite_sequence(name,seq) VALUES('thread_reply_commits',19);",
    )
    .unwrap();
    drop(c);

    let store = Store::open(&path, NoPublisher).unwrap();
    store
        .fixture_read(|c| -> steve_store::Result<()> {
            assert_eq!(count(c, "SELECT count(*) FROM pragma_foreign_key_check"), 0);
            for gone in ["thread_resume", "thread_runs", "route_log", "thread_items"] {
                assert!(!has_table(c, gone), "{gone} must be dropped");
            }
            assert_eq!(
                c.query_row(
                    "SELECT outcome FROM thread_reply_receipts WHERE id='tr_done'",
                    [],
                    |r| r.get::<_, String>(0)
                )?,
                "answered"
            );
            assert_eq!(
                c.query_row(
                    "SELECT outcome FROM thread_reply_receipts WHERE id='tr_run'",
                    [],
                    |r| r.get::<_, String>(0)
                )?,
                "unknown"
            );
            assert_eq!(
                c.query_row(
                    "SELECT reply_message_id FROM thread_reply_receipts WHERE id='tr_ans'",
                    [],
                    |r| r.get::<_, Option<String>>(0)
                )?
                .as_deref(),
                Some("m_ans_r"),
                "null thread_runs.reply_id falls back to route_log.reply_id"
            );
            assert_eq!(
                c.query_row(
                    "SELECT reply_message_id FROM thread_reply_receipts WHERE id='tr_dup_done'",
                    [],
                    |r| r.get::<_, Option<String>>(0)
                )?
                .as_deref(),
                Some("m_dup_r"),
                "done rerun wins UNIQUE reply_message_id fallback"
            );
            assert_eq!(
                c.query_row(
                    "SELECT reply_message_id FROM thread_reply_receipts WHERE id='tr_dup_fail'",
                    [],
                    |r| r.get::<_, Option<String>>(0)
                )?,
                None,
                "failed sibling rerun stays NULL after losing UNIQUE fallback"
            );
            assert_eq!(
                c.query_row(
                    "SELECT dispatch_ref_id FROM thread_reply_receipts WHERE id='tr_done'",
                    [],
                    |r| r.get::<_, Option<String>>(0)
                )?
                .as_deref(),
                Some("mig_disp_ST-2"),
                "multi-item legacy origin prefers the dispatch ref matching receipt item_id"
            );
            assert_eq!(
                c.query_row(
                    "SELECT dispatch_ref_id FROM thread_reply_receipts WHERE id='mig_route_rl_item'",
                    [],
                    |r| r.get::<_, Option<String>>(0)
                )?
                .as_deref(),
                Some("mig_disp_ST-3"),
                "non-run route_log item receipt backfills dispatch_ref_id"
            );
            assert_eq!(
                c.query_row(
                    "SELECT dispatch_ref_id FROM thread_reply_receipts WHERE id='mig_route_rl_supp'",
                    [],
                    |r| r.get::<_, Option<String>>(0)
                )?,
                None,
                "supplement targeting an earlier origin's item does not borrow that origin's create_item ref"
            );
            assert_eq!(
                count(
                    c,
                    "SELECT count(*) FROM thread_reply_receipts WHERE origin_message_id='m_route'"
                ),
                1
            );
            assert_eq!(
                c.query_row(
                    "SELECT seq FROM thread_reply_commits WHERE message_id='m_done_r' AND receipt_id='tr_done'",
                    [],
                    |r| r.get::<_, i64>(0)
                )?,
                7
            );
            assert_eq!(
                c.query_row(
                    "SELECT seq FROM sqlite_sequence WHERE name='thread_reply_commits'",
                    [],
                    |r| r.get::<_, i64>(0)
                )?,
                19
            );
            assert_eq!(count(c, "SELECT count(*) FROM thread_dispatch_refs"), 3);
            assert_eq!(count(c, "SELECT count(*) FROM messages WHERE space='notify'"), 0);
            assert_eq!(
                count(
                    c,
                    "SELECT count(*) FROM settings WHERE key='noticeDismissed' OR key LIKE 'thread.pending.%'"
                ),
                0
            );
            assert_eq!(
                count(
                    c,
                    "SELECT count(*) FROM thread_notices WHERE id IN ('n_fail_1','n_fail_3') AND closed_at IS NOT NULL"
                ),
                2
            );
            assert_eq!(
                count(
                    c,
                    "SELECT count(*) FROM thread_notices WHERE kind='alert' AND causal_key='dec_alert_9' AND closed_at IS NOT NULL"
                ),
                1
            );
            Ok(())
        })
        .unwrap();
    drop(store);
    drop(Store::open(&path, NoPublisher).unwrap());
}

#[test]
fn migration_128_strips_main_bot_from_teams_and_rewrites_steve_fallback() {
    let before_128 = db::MIGRATIONS
        .iter()
        .position(|sql| sql.contains("CREATE TABLE item_placement_waits"))
        .unwrap();
    let (_dir, path) = at_version(before_128);
    let c = Connection::open(&path).unwrap();
    c.execute_batch(
        r#"INSERT INTO bots(id,workspace_id,name,main,harness,updated)
             VALUES ('steve','default','Steve',1,'claude-code',1),
                    ('dev','default','Dev',0,'claude-code',1);
           INSERT INTO bot_workspaces(workspace_id,bot_id,created)
             VALUES ('default','steve',1),('default','dev',1);
           INSERT INTO bot_teams(id,workspace_id,name,members)
             VALUES ('team-mixed','default','Mixed','[{"bot":"steve","nodes":null},{"bot":"dev","nodes":["local"]}]'),
                    ('team-only-main','default','OnlyMain','[{"bot":"steve","nodes":null}]');
           INSERT INTO items(id,workspace_id,no,title,bot_id,phase,created,updated)
             VALUES ('ST-1','default',1,'Legacy fallback','steve','active',1,1),
                    ('ST-2','default',2,'Normal placement','dev','active',1,1);
           INSERT INTO bot_placements(item_id,session_id,fact,blocked)
             VALUES ('ST-1',NULL,'{"rule_version":1,"bot_revision":1,"at":1,"node":"local","required_node":null,"node_priority":0,"harness":"claude-code","model":null,"reasoning_effort":null,"explanation":{"bot":"steve","reason":"steve_fallback","matched":[],"rejected":[{"bot":"dev","reason":"offline"}],"fallback":"offline"}}',NULL),
                    ('ST-2',NULL,'{"rule_version":1,"bot_revision":1,"at":1,"node":"local","required_node":null,"node_priority":0,"harness":"claude-code","model":null,"reasoning_effort":null,"explanation":{"bot":"dev","reason":"specialty","matched":["rust"],"rejected":[],"fallback":null}}',NULL);"#,
    )
    .unwrap();
    drop(c);

    let store = Store::open(&path, NoPublisher).unwrap();
    // Idempotent re-migration changes nothing.
    db::migrate_file(&path).unwrap();

    let teams = store
        .read(|r| steve_store::bot_dispatch::teams(r, "default"))
        .unwrap();
    let mixed = teams.iter().find(|t| t.id == "team-mixed").unwrap();
    assert_eq!(mixed.members.len(), 1);
    assert_eq!(mixed.members[0].bot, "dev");
    assert_eq!(mixed.members[0].nodes, Some(vec!["local".into()]));
    let only_main = teams.iter().find(|t| t.id == "team-only-main").unwrap();
    assert!(only_main.members.is_empty());

    let migrated = store
        .read(|r| steve_store::bot_dispatch::initial(r, "ST-1"))
        .unwrap()
        .unwrap();
    assert_eq!(
        migrated.explanation.reason,
        steve_types::PlacementReason::CoordinatorDeferred
    );
    assert_eq!(
        migrated.explanation.deferred_by,
        Some(steve_types::CoordinatorDeferSource::Setting)
    );
    assert_eq!(
        migrated.explanation.fallback,
        Some(steve_types::PlacementRejection::Offline)
    );

    let untouched = store
        .read(|r| steve_store::bot_dispatch::initial(r, "ST-2"))
        .unwrap()
        .unwrap();
    assert_eq!(
        untouched.explanation.reason,
        steve_types::PlacementReason::ExistingAssignment
    );
    assert_eq!(untouched.explanation.deferred_by, None);

    // Store contract refuses adding main bot into Team members.
    let err = store
        .write(|w| {
            steve_store::bot_admin::save(
                w,
                "default",
                None,
                "Bad Team",
                &[steve_store::bot_dispatch::Member {
                    bot: "steve".into(),
                    nodes: None,
                }],
            )
        })
        .unwrap_err();
    assert!(matches!(err, steve_store::StoreError::Rejected(_)), "{err}");

    store
        .fixture_write(|c| {
            assert!(has_table(c, "item_placement_waits"));
            assert_eq!(count(c, "SELECT count(*) FROM pragma_foreign_key_check"), 0);
            Ok(())
        })
        .unwrap();
}

#[test]
fn migration_146_adds_reactions_reply_sources_burst_and_ai_mark() {
    let before_146 = db::MIGRATIONS
        .iter()
        .position(|sql| sql.contains("CREATE TABLE chan_message_reactions"))
        .unwrap();
    let (_dir, path) = at_version(before_146);
    let c = Connection::open(&path).unwrap();
    assert!(!has_table(&c, "chan_message_reactions"));
    assert!(!has_table(&c, "chan_reply_sources"));
    assert!(!columns(&c, "channel_settings").contains(&"ai_mark".to_string()));
    assert!(!columns(&c, "space_prefs").contains(&"ai_mark".to_string()));
    assert!(!columns(&c, "chan_messages").contains(&"burst_id".to_string()));
    drop(c);

    let store = Store::open(&path, NoPublisher).unwrap();
    db::migrate_file(&path).unwrap();
    store
        .fixture_write(|c| {
            assert!(has_table(c, "chan_message_reactions"));
            assert!(has_table(c, "chan_reply_sources"));
            assert!(columns(c, "channel_settings").contains(&"ai_mark".to_string()));
            assert!(columns(c, "space_prefs").contains(&"ai_mark".to_string()));
            assert!(columns(c, "chan_messages").contains(&"burst_id".to_string()));
            assert_eq!(count(c, "SELECT count(*) FROM pragma_foreign_key_check"), 0);
            Ok(())
        })
        .unwrap();
}

#[test]
fn migration_145_adds_file_truth_memory_tables_and_supersedes_mem_confirm_cards() {
    let before_145 = db::MIGRATIONS
        .iter()
        .position(|sql| sql.contains("CREATE TABLE memory_entries"))
        .unwrap();
    let (_dir, path) = at_version(before_145);
    let c = Connection::open(&path).unwrap();
    c.execute_batch(
        r#"INSERT INTO kb_sources(id,workspace_id,kind,name,config,visibility,level,created_by,created,updated)
             VALUES ('ks_mems','default','mems','Memories','{}','private','reasoning','usr_dev',1,1),
                    ('ks_docs','default','folder','Docs','{"path":"/tmp/docs"}','workspace','public','usr_dev',1,1);
           INSERT INTO projects(id,workspace_id,name,kind,path,created,updated)
             VALUES ('pr_1','default','Repo','git','/tmp/repo',1,1);
           INSERT INTO project_proposals(id,workspace_id,project_id,kind,text,reason,evidence,origin_kind,origin_label,status,writer,created_by,created,updated)
             VALUES ('pp_1','default','pr_1','agents_md','Run fmt','keep style','quote','item','ST-1','pending','steve','usr_dev',1,1);
           INSERT INTO decisions(id,workspace_id,kind,subject_type,subject_id,question,draft,options,status,requested_by,created)
             VALUES ('dec_mem_open','default','confirm','mem','mm_1','Keep?','','["yes","no"]','open','steve',10),
                    ('dec_other_open','default','confirm','project_proposal','pp_1','Apply?','','["yes","no"]','open','steve',11);"#,
    )
    .unwrap();
    drop(c);

    let store = Store::open(&path, NoPublisher).unwrap();
    store
        .fixture_write(|c| {
            // 1. kb_sources role & write_mode backfill
            assert_eq!(
                count(
                    c,
                    "SELECT count(*) FROM kb_sources WHERE id='ks_mems' AND role='memory' AND write_mode='direct_write'"
                ),
                1
            );
            assert_eq!(
                count(
                    c,
                    "SELECT count(*) FROM kb_sources WHERE id='ks_docs' AND role='knowledge' AND write_mode='read_only'"
                ),
                1
            );
            // 2. All 5 sidecar tables exist and `memory_entries` has NO prose text column
            for t in [
                "memory_entries",
                "memory_evidence",
                "observations",
                "rejected_patterns",
                "memory_revisions",
            ] {
                assert!(has_table(c, t), "missing table {t}");
            }
            assert_eq!(
                count(
                    c,
                    "SELECT count(*) FROM pragma_table_info('memory_entries') WHERE name IN ('text','body','content')"
                ),
                0,
                "memory_entries must not store a duplicate prose column"
            );
            // 3. project_proposals preserves existing rows and accepts nullable project_id + skill_md
            assert_eq!(
                count(
                    c,
                    "SELECT count(*) FROM project_proposals WHERE id='pp_1' AND project_id='pr_1' AND target_path='AGENTS.md'"
                ),
                1
            );
            c.execute(
                "INSERT INTO project_proposals(id,workspace_id,project_id,kind,target_path,text,reason,evidence,origin_kind,origin_label,status,writer,created_by,created,updated)
                 VALUES ('pp_skill','default',NULL,'skill_md','SKILL.md','Check contrast','workflow','quote','item','ST-2','pending','steve','usr_dev',2,2)",
                [],
            )?;
            // 4. Legacy open `mem` decisions are superseded; non-mem decisions remain open
            assert_eq!(
                count(
                    c,
                    "SELECT count(*) FROM decisions WHERE id='dec_mem_open' AND status='superseded' AND resolved=10"
                ),
                1
            );
            assert_eq!(
                count(
                    c,
                    "SELECT count(*) FROM decisions WHERE id='dec_other_open' AND status='open'"
                ),
                1
            );
            assert_eq!(count(c, "SELECT count(*) FROM pragma_foreign_key_check"), 0);
            Ok(())
        })
        .unwrap();
}

#[test]
fn migration_141_rebinds_work_tidy_to_item_lifecycle_preserving_cursor() {
    let (_dir, path) = at_version(140);
    let c = Connection::open(&path).unwrap();
    c.execute_batch(
        "INSERT INTO outbox_events (seq, id, workspace_id, topic, version, payload, created)
         VALUES
           (10, 'evt_10', 'default', 'work.item.done', 1, '{}', 100),
           (25, 'evt_25', 'default', 'work.item.done', 1, '{}', 200);
         INSERT INTO outbox_consumers (id, topic, since_seq, enabled, registered)
         VALUES
           ('work.tidy', 'work.item.done', 0, 1, 100),
           ('flow.item_events', 'work.item.done', 0, 1, 100);
         INSERT INTO outbox_receipts (event_seq, consumer_id, workspace_id, done, outcome)
         VALUES
           (10, 'work.tidy', 'default', 150, 'ok'),
           (25, 'work.tidy', 'default', 250, 'ok'),
           (25, 'flow.item_events', 'default', 250, 'ok');
         INSERT INTO outbox_leases (event_seq, consumer_id, attempts, last_error, next_at, dead, failing_since, updated)
         VALUES (25, 'work.tidy', 2, 'retry', 300, 0, 200, 250);",
    )
    .unwrap();
    db::migrate(&c).unwrap();
    db::migrate(&c).unwrap();
    let (topic, since_seq): (String, i64) = c
        .query_row(
            "SELECT topic, since_seq FROM outbox_consumers WHERE id = 'work.tidy'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(topic, "work.item.lifecycle");
    assert_eq!(since_seq, 25);
    assert_eq!(
        count(
            &c,
            "SELECT COUNT(*) FROM outbox_receipts WHERE consumer_id = 'work.tidy'"
        ),
        0
    );
    assert_eq!(
        count(
            &c,
            "SELECT COUNT(*) FROM outbox_leases WHERE consumer_id = 'work.tidy'"
        ),
        0
    );
    let other_topic: String = c
        .query_row(
            "SELECT topic FROM outbox_consumers WHERE id = 'flow.item_events'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(other_topic, "work.item.done");
    assert_eq!(
        count(
            &c,
            "SELECT COUNT(*) FROM outbox_receipts WHERE consumer_id = 'flow.item_events'"
        ),
        1
    );
}

#[test]
fn migration_148_creates_dispatch_jobs_and_cleans_legacy_scoring_reasons() {
    let (_dir, path) = at_version(147);
    let c = Connection::open(&path).unwrap();
    c.execute_batch(
        r#"INSERT INTO bots(id,workspace_id,name,main,harness,updated)
             VALUES ('dev','default','Dev',0,'claude-code',1);
           INSERT INTO items(id,workspace_id,no,title,bot_id,phase,created,updated)
             VALUES ('ST-1','default',1,'A','dev','active',1,1),
                    ('ST-2','default',2,'B','dev','active',1,1),
                    ('ST-3','default',3,'C','dev','active',1,1),
                    ('ST-4','default',4,'D','dev','active',1,1),
                    ('ST-5','default',5,'E','dev','active',1,1);
           INSERT INTO bot_placements(item_id,session_id,fact,blocked)
             VALUES
               ('ST-1',NULL,'{"rule_version":2,"bot_revision":1,"at":1,"node":"local","required_node":null,"node_priority":0,"harness":"claude-code","model":null,"reasoning_effort":"default","explanation":{"bot":"dev","reason":"specialty","matched":["rust"],"rejected":[],"fallback":null}}',NULL),
               ('ST-2',NULL,'{"rule_version":2,"bot_revision":1,"at":1,"node":"local","required_node":null,"node_priority":0,"harness":"claude-code","model":null,"reasoning_effort":"default","explanation":{"bot":"dev","reason":"description","matched":["docs"],"rejected":[],"fallback":null}}',NULL),
               ('ST-3',NULL,'{"rule_version":2,"bot_revision":1,"at":1,"node":"local","required_node":null,"node_priority":0,"harness":"claude-code","model":null,"reasoning_effort":"default","explanation":{"bot":"dev","reason":"project_preference","matched":[],"rejected":[],"fallback":null}}',NULL),
               ('ST-4',NULL,'{"rule_version":2,"bot_revision":1,"at":1,"node":"local","required_node":null,"node_priority":0,"harness":"claude-code","model":null,"reasoning_effort":"default","explanation":{"bot":"dev","reason":"stable_order","matched":[],"rejected":[],"fallback":null}}',NULL),
               ('ST-5',NULL,'{"rule_version":2,"bot_revision":1,"at":1,"node":"local","required_node":null,"node_priority":0,"harness":"claude-code","model":null,"reasoning_effort":"default","explanation":{"bot":"dev","reason":"explicit","matched":[],"rejected":[],"fallback":null}}',NULL);
           INSERT INTO messages(id,workspace_id,space,author,text,meta,created)
             VALUES
               ('msg_1','default','main','steve','ans','{"offer":{"title":"T","goal":"G","bot":"dev","reason":"specialty","matched":["rust"],"state":"open"}}',1),
               ('msg_2','default','main','steve','ans2','{"offer":{"title":"T2","goal":"G2","bot":"dev","reason":"explicit","matched":["x"],"state":"open"}}',2);"#,
    )
    .unwrap();
    drop(c);

    let store = Store::open(&path, NoPublisher).unwrap();
    db::migrate_file(&path).unwrap();

    for id in ["ST-1", "ST-2", "ST-3", "ST-4"] {
        let fact = store
            .read(|r| steve_store::bot_dispatch::initial(r, id))
            .unwrap()
            .unwrap();
        assert_eq!(
            fact.explanation.reason,
            steve_types::PlacementReason::ExistingAssignment,
            "{id}"
        );
    }
    let explicit = store
        .read(|r| steve_store::bot_dispatch::initial(r, "ST-5"))
        .unwrap()
        .unwrap();
    assert_eq!(
        explicit.explanation.reason,
        steve_types::PlacementReason::Explicit
    );

    let msg1 = store.messages().get("msg_1").unwrap().unwrap();
    assert!(msg1.meta.get("offer").is_none());
    assert_eq!(msg1.meta["offers"][0]["id"], "1");
    assert_eq!(msg1.meta["offers"][0]["reason"], "existing_assignment");
    assert!(msg1.meta["offers"][0].get("matched").is_none());
    let msg2 = store.messages().get("msg_2").unwrap().unwrap();
    assert!(msg2.meta.get("offer").is_none());
    assert_eq!(msg2.meta["offers"][0]["id"], "1");
    assert_eq!(msg2.meta["offers"][0]["reason"], "explicit");
    assert!(msg2.meta["offers"][0].get("matched").is_none());

    store
        .write(|w| {
            let constraints = steve_store::bot_dispatch::DispatchConstraints {
                required_node: Some("local".into()),
                required_specialties: vec!["rust".into()],
                project_explicit: false,
            };
            steve_store::bot_dispatch::enqueue_dispatch(w, "default", "ST-5", &constraints)?;
            assert!(steve_store::bot_dispatch::is_dispatching(w, "ST-5")?);
            let job = steve_store::bot_dispatch::claim_next_dispatch(w, "att_1")?
                .expect("claimed pending dispatch");
            assert_eq!(job.item_id, "ST-5");
            assert_eq!(job.required_node.as_deref(), Some("local"));
            assert_eq!(job.required_specialties, vec!["rust"]);
            assert!(!job.project_explicit);
            assert_eq!(steve_store::bot_dispatch::reset_running_dispatches(w)?, 1);
            let job2 = steve_store::bot_dispatch::claim_next_dispatch(w, "att_2")?
                .expect("re-claimed after reset");
            assert_eq!(job2.attempt_id.as_deref(), Some("att_2"));
            assert!(!steve_store::bot_dispatch::finish_dispatch_if_matching(
                w, "default", "ST-5", "att_1"
            )?);
            assert!(steve_store::bot_dispatch::finish_dispatch_if_matching(
                w, "default", "ST-5", "att_2"
            )?);
            assert!(!steve_store::bot_dispatch::is_dispatching(w, "ST-5")?);

            steve_store::bot_dispatch::record_wait(
                w,
                "default",
                "ST-5",
                &steve_types::PlacementBlocked {
                    reason: steve_types::PlacementRejection::DispatchFailed,
                    rejected: vec![],
                },
                None,
                &constraints,
            )?;
            Ok::<_, steve_store::StoreError>(())
        })
        .unwrap();
    store
        .fixture_write(|c| {
            c.execute("UPDATE items SET bot_id = NULL WHERE id = 'ST-5'", [])?;
            Ok(())
        })
        .unwrap();
    let waits = store
        .read(|r| steve_store::bot_dispatch::waiting_items(r, "default"))
        .unwrap();
    assert_eq!(waits.len(), 1);
    assert_eq!(waits[0].constraints.required_node.as_deref(), Some("local"));
    assert_eq!(waits[0].constraints.required_specialties, vec!["rust"]);
    assert!(!waits[0].constraints.project_explicit);
}

#[test]
fn ordinary_rpc_error_migration_converts_legacy_retry_shapes() {
    use steve_node_api::{Code, Completion, Error, NodeReason, Observed, Outcome, Receipt, Retry};

    let before_122 = db::MIGRATIONS
        .iter()
        .position(|sql| sql.contains("CREATE TEMP TABLE ordinary_rpc_errors"))
        .unwrap();
    let (_dir, path) = at_version(before_122);
    let c = Connection::open(&path).unwrap();
    c.execute_batch(
        r#"INSERT INTO sessions(id,workspace_id,harness,cwd,status,created,updated)
             VALUES ('s122','default','mock','/fixture','running',1,1);
           INSERT INTO runtime_sessions(session_id,node_id,workspace_ref,node_session_id,config_revision,phase,updated)
             VALUES ('s122','n1','{}','s122','r1','active',1);
           INSERT INTO runtime_turns(turn_id,session_id,state,created,updated)
             VALUES ('t122','s122','active',1,1);
           INSERT INTO runtime_attempts(attempt_id,turn_id,ordinal,node_id,operation_id,execution,spec,digest,state,receipt,completion,created,updated)
             VALUES
               ('a_same','t122',0,'n1','op_a1','{}','{}','d1','finished',
                '{"operation":"op_a1","state":{"state":"finished","outcome":"failed","error":{"code":"busy","retry":"same_operation","operation":"op_a1","state":"unknown","safe_detail":"busy attempt"}}}',
                '{"outcome":"failed","stop_reason":"error","error":{"code":"denied","retry":"after_reconcile","safe_detail":"denied completion"}}',
                1,1),
               ('a_down','t122',1,'n1','op_a2','{}','{}','d2','finished',
                '{"operation":"op_a2","state":{"state":"finished","outcome":"failed","error":{"code":"downgrade","retry":"never","operation":"op_a2","state":"unknown","safe_detail":"old peer"}}}',
                '{"outcome":"failed","stop_reason":"error","error":{"code":"expired","retry":"never","safe_detail":"expired completion"}}',
                2,2);
           INSERT INTO runtime_jobs(job_id,kind,purpose,workspace_id,node_id,state,created,updated)
             VALUES ('j122','think','test','default','n1','open',1,1);
           INSERT INTO runtime_job_attempts(attempt_id,job_id,ordinal,model,node_id,operation_id,execution,spec,digest,state,receipt,completion,created,updated)
             VALUES ('ja_1','j122',0,'m1','n1','op_ja1','{}','{}','dj1','finished',
                '{"operation":"op_ja1","state":{"state":"finished","outcome":"failed","error":{"code":"expired","retry":"never","safe_detail":"job expired"}}}',
                '{"outcome":"failed","stop_reason":"error","error":{"code":"offline","retry":"after_reconcile","operation":"op_ja1","state":"unknown","safe_detail":"job offline"}}',
                1,1);
           INSERT INTO node_commands(operation_id,node_id,method,request,digest,target_attempt,state,receipt,maybe_sent,lease_generation,created,updated)
             VALUES
               ('op_cmd_off','n1','start_turn','{"body":{"turn":"t1"}}','dc1','a_same','rejected',
                '{"success":false,"payload":{"code":"offline","retry":"same_operation","safe_detail":"offline"}}',0,1,1,1),
               ('op_cmd_unk','n1','open_session','{"body":{"session":"s122"}}','dc2',NULL,'rejected',
                '{"success":false,"payload":{"code":"busy","retry":"after_reconcile","safe_detail":"busy"},"last_error":{"code":"outcome_unknown","retry":"same_operation","operation":"op_cmd_unk","state":"unknown","safe_detail":"lost reply"}}',1,1,2,2),
               ('op_cmd_fin','n1','start_turn','{"body":{"turn":"t2"}}','dc3','a_down','finished',
                '{"success":true,"payload":{"operation":"op_a2","state":{"state":"finished","outcome":"failed","error":{"code":"downgrade","retry":"after_reconcile","operation":"op_a2","state":"unknown","safe_detail":"downgrade"}}}}',1,1,3,3);"#,
    )
    .unwrap();
    db::migrate(&c).unwrap();
    db::migrate(&c).unwrap();

    // Verify realtime stop query filter compatibility (retry.kind == 'text').
    let retry_kind_type: String = c
        .query_row(
            "SELECT json_type(receipt,'$.payload.retry.kind') FROM node_commands WHERE operation_id='op_cmd_off'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(retry_kind_type, "text");

    let payload_off: Error = serde_json::from_str(
        &c.query_row::<String, _, _>(
            "SELECT json_extract(receipt,'$.payload') FROM node_commands WHERE operation_id='op_cmd_off'",
            [],
            |r| r.get(0),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(payload_off.code, Code::Unavailable);
    assert_eq!(payload_off.retry, Retry::Later { after_ms: None });

    let payload_busy: Error = serde_json::from_str(
        &c.query_row::<String, _, _>(
            "SELECT json_extract(receipt,'$.payload') FROM node_commands WHERE operation_id='op_cmd_unk'",
            [],
            |r| r.get(0),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(payload_busy.code, Code::Busy);
    assert_eq!(payload_busy.retry, Retry::Never);

    let last_unk: Error = serde_json::from_str(
        &c.query_row::<String, _, _>(
            "SELECT json_extract(receipt,'$.last_error') FROM node_commands WHERE operation_id='op_cmd_unk'",
            [],
            |r| r.get(0),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(last_unk.code, Code::OutcomeUnknown);
    assert_eq!(last_unk.retry, Retry::Never);
    assert_eq!(last_unk.params.0["operation"], "op_cmd_unk".into());
    assert_eq!(last_unk.params.0["state"], "unknown".into());

    let cmd_fin_receipt: Receipt = serde_json::from_str(
        &c.query_row::<String, _, _>(
            "SELECT json_extract(receipt,'$.payload') FROM node_commands WHERE operation_id='op_cmd_fin'",
            [],
            |r| r.get(0),
        )
        .unwrap(),
    )
    .unwrap();
    match cmd_fin_receipt.state {
        Observed::Finished {
            outcome: Outcome::Failed,
            error: Some(err),
            ..
        } => {
            assert_eq!(err.code, Code::Invalid);
            assert_eq!(err.retry, Retry::Never);
            assert_eq!(err.reason, Some(NodeReason::Downgrade.into()));
            assert_eq!(err.params.0["operation"], "op_a2".into());
            assert_eq!(err.params.0["state"], "unknown".into());
        }
        other => panic!("unexpected cmd_fin_receipt: {other:?}"),
    }

    let att_receipt: Receipt = serde_json::from_str(
        &c.query_row::<String, _, _>(
            "SELECT receipt FROM runtime_attempts WHERE attempt_id='a_same'",
            [],
            |r| r.get(0),
        )
        .unwrap(),
    )
    .unwrap();
    assert!(matches!(
        att_receipt.state,
        Observed::Finished {
            error: Some(ref err),
            ..
        } if err.code == Code::Busy
            && err.retry == Retry::Never
            && err.params.0.get("operation") == Some(&"op_a1".into())
    ));

    let att_comp: Completion = serde_json::from_str(
        &c.query_row::<String, _, _>(
            "SELECT completion FROM runtime_attempts WHERE attempt_id='a_same'",
            [],
            |r| r.get(0),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(att_comp.error.unwrap().code, Code::Forbidden);

    let att_comp2: Completion = serde_json::from_str(
        &c.query_row::<String, _, _>(
            "SELECT completion FROM runtime_attempts WHERE attempt_id='a_down'",
            [],
            |r| r.get(0),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(att_comp2.error.unwrap().code, Code::Stale);

    let job_receipt: Receipt = serde_json::from_str(
        &c.query_row::<String, _, _>(
            "SELECT receipt FROM runtime_job_attempts WHERE attempt_id='ja_1'",
            [],
            |r| r.get(0),
        )
        .unwrap(),
    )
    .unwrap();
    assert!(matches!(
        job_receipt.state,
        Observed::Finished {
            error: Some(ref err),
            ..
        } if err.code == Code::Stale && err.retry == Retry::Never
    ));

    let job_comp: Completion = serde_json::from_str(
        &c.query_row::<String, _, _>(
            "SELECT completion FROM runtime_job_attempts WHERE attempt_id='ja_1'",
            [],
            |r| r.get(0),
        )
        .unwrap(),
    )
    .unwrap();
    let job_err = job_comp.error.unwrap();
    assert_eq!(job_err.code, Code::Unavailable);
    assert_eq!(job_err.retry, Retry::Never);
    assert_eq!(job_err.params.0["operation"], "op_ja1".into());
    assert_eq!(job_err.params.0["state"], "unknown".into());
}

#[test]
fn migration_150_moves_default_project_to_bot_workspaces() {
    let before_150 = db::MIGRATIONS
        .iter()
        .position(|sql| sql.contains("ALTER TABLE bots DROP COLUMN default_project"))
        .unwrap();
    let (_dir, path) = at_version(before_150);
    let c = Connection::open(&path).unwrap();
    c.execute_batch(
        r#"INSERT INTO workspaces(id,name,created) VALUES ('w2','W2',1);
           INSERT INTO projects(id,workspace_id,name,description,device_id,path,kind,worktree,default_bot,archived,created,updated)
             VALUES ('prj_1','default','P1','','hub','/p1','dir',0,NULL,0,1,1),
                    ('prj_2','w2','P2','','hub','/p2','dir',0,NULL,0,1,1);
           INSERT INTO bots(id,workspace_id,name,main,harness,perm_mode,default_project,updated)
             VALUES ('b_match','default','Match',0,'claude-code','ask','prj_1',1),
                    ('b_foreign','default','Foreign',0,'claude-code','ask','prj_2',1),
                    ('b_orphan','default','Orphan',0,'claude-code','ask','prj_missing',1);
           INSERT INTO bot_workspaces(bot_id,workspace_id,created)
             VALUES ('b_match','default',1),('b_match','w2',1),
                    ('b_foreign','default',1),('b_foreign','w2',1),
                    ('b_orphan','default',1),('b_orphan','w2',1);"#,
    )
    .unwrap();
    drop(c);

    let store = Store::open(&path, NoPublisher).unwrap();
    // Idempotent re-migration changes nothing.
    db::migrate_file(&path).unwrap();

    let has_default_project_col: bool = Connection::open(&path)
        .unwrap()
        .prepare("PRAGMA table_info(bots)")
        .unwrap()
        .query_map([], |r| r.get::<_, String>(1))
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap()
        .into_iter()
        .any(|c| c == "default_project");
    assert!(
        !has_default_project_col,
        "bots.default_project column must be dropped by migration 150"
    );
    assert_eq!(
        store
            .bots()
            .default_project("b_match", "default")
            .unwrap()
            .as_deref(),
        Some("prj_1")
    );
    assert_eq!(store.bots().default_project("b_match", "w2").unwrap(), None);
    assert_eq!(
        store
            .bots()
            .default_project("b_foreign", "default")
            .unwrap(),
        None
    );
    assert_eq!(
        store
            .bots()
            .default_project("b_foreign", "w2")
            .unwrap()
            .as_deref(),
        Some("prj_2")
    );
    assert_eq!(
        store.bots().default_project("b_orphan", "default").unwrap(),
        None
    );
    assert_eq!(
        store.bots().default_project("b_orphan", "w2").unwrap(),
        None
    );
}

#[test]
fn migration_152_migrates_chinese_enums_and_adds_notice_code_columns() {
    let before_152 = db::MIGRATIONS
        .iter()
        .position(|sql| sql.contains("ALTER TABLE thread_notices ADD COLUMN code"))
        .unwrap();
    let (_dir, path) = at_version(before_152);
    let c = Connection::open(&path).unwrap();
    c.execute_batch(
        r#"INSERT OR IGNORE INTO workspaces(id,name,created) VALUES ('default','Personal',1);
           INSERT INTO items(id,workspace_id,no,kind,title,phase,priority,created,updated)
             VALUES ('ST-1','default',1,'task','Hi','active','高',1,1),
                    ('ST-2','default',2,'task','Mid','active','中',1,1),
                    ('ST-3','default',3,'task','Lo','active','低',1,1);
           INSERT INTO tags(id,workspace_id,name,cat,description,created_by,created)
             VALUES ('t_prj','default','p','项目','','你',1),
                    ('t_kind','default','bug','类型','','Steve',1),
                    ('t_del','default','plan','交付','','你',1),
                    ('t_dom','default','d','领域','','me',1),
                    ('t_cli','default','c','客户','','me',1),
                    ('t_top','default','t','主题','','me',1);
           INSERT INTO devices(id,name,roles,status,max_sessions,seen,created)
             VALUES ('hub','Hub','[]','正常',32,1,1),
                    ('n2','N2','[]','暂停接活',8,1,1);
           INSERT INTO artifacts(id,item_id,kind,title,location,created)
             VALUES ('a_br','ST-1','分支','b',NULL,1),
                    ('a_co','ST-1','提交','c',NULL,1),
                    ('a_gc','ST-1','Git 提交','gc',NULL,1),
                    ('a_gb','ST-1','Git 分支','gb',NULL,1),
                    ('a_fi','ST-1','文件','f',NULL,1),
                    ('a_do','ST-1','文档','d',NULL,1),
                    ('a_re','ST-1','报告','r',NULL,1),
                    ('a_de','ST-1','设计','g',NULL,1),
                    ('a_pl','ST-1','方案','p',NULL,1);
           INSERT INTO settings(workspace_id,key,value,updated)
             VALUES (
               'default',
               'stats.prices',
               '[{"match":"claude-opus-5-5","input":4,"output":20,"cache_read":0.2,"cache_write":5,"note":"官方标价"},{"match":"claude-haiku-5-5","input":0.1,"output":0.5,"cache_read":0.01,"cache_write":0.125,"note":"官方标价，提示词 ≤100K；更长的提示词官方价是 0.50/2.50，这里不区分"},{"match":"m1","input":1,"output":2,"cache_read":1,"cache_write":1,"note":"Models.dev 没列缓存价，缓存按输入价估；另有长上下文或分档价，这里按基础价"},{"match":"m2","input":1,"output":2,"cache_read":1,"cache_write":1,"note":"我自己的价；官方标价"}]',
               1
             );
           INSERT INTO changesets(id,workspace_id,target_type,target_id,title,ops,status,origin,created_by,created)
             VALUES (
               'cs_draft','default','tags',NULL,'标签','[{"op":"core.tags.apply","patch":{"create":[{"name":"前端","cat":"领域","description":"UI"}],"edit":[{"name":"legacy","cat":"主题"}],"remove":[]}}]',
               'draft','chat','me',1
             ),
             (
               'cs_create_only','default','tags',NULL,'标签','[{"op":"core.tags.apply","patch":{"create":[{"name":"后端","cat":"领域","description":"API"}]}}]',
               'draft','chat','me',1
             );
           INSERT INTO changesets(id,workspace_id,target_type,target_id,title,ops,before,status,origin,created_by,created,applied)
             VALUES (
               'cs_done','default','tags',NULL,'标签','[{"op":"core.tags.apply","patch":{"create":[],"edit":[{"name":"t_old","cat":"客户"}],"remove":[]}}]',
               '[{"op":{"op":"core.tags.apply","patch":{"create":[],"edit":[{"name":"t_old","cat":"客户"}],"remove":[]}},"before":{"made":[],"edits":{"t_1":{"name":"t_old","cat":"领域","description":""}},"removed":[{"name":"t_rm","cat":"交付","description":""}]}}]',
               'applied','chat','me',2,3
             );
           INSERT INTO messages(id,workspace_id,space,author,text,meta,created)
             VALUES ('m_old_ntc','default','steve','steve','你的飞书账号（Alice）现在发不出消息：渠道没有说明原因。触发词的回复和失败说明只记在 Steve 里这个聊天的对话中，不会发回聊天。到“接入”里给这个账号打开发送后恢复。','{"notice":{"kind":"channel","level":"fail","ref":"n_old_unsend"}}',10);
           INSERT INTO thread_notices(id,workspace_id,host_message_id,kind,level,text,created)
             VALUES ('n_old_unsend','default','m_old_ntc','channel','fail','你的飞书账号（Alice）现在发不出消息：渠道没有说明原因。触发词的回复和失败说明只记在 Steve 里这个聊天的对话中，不会发回聊天。到“接入”里给这个账号打开发送后恢复。',10),
                    ('n_old_arch','default',NULL,'archive','info','自动归档了 4 件完成满 30 天的事项：ST-1、ST-2、ST-3 等',11),
                    ('n_old_disk','default',NULL,'disk','warn','磁盘只剩 12 GB（提醒线 40 GB）：Steve 已回收已完成和闲置事项的构建缓存。低于 10 GB 时新事项将暂时不建工作区，可以在“设置 · 数据 · 工作区与磁盘”查看占用。',12),
                    ('n_old_outbox','default',NULL,'system','fail','后台投递 work（work.item.done）有事件一直没能送达，Steve 已停止自动重试（boom）。原因排除后，到“设置 · 数据 · 后台投递”重新投递。',13),
                    ('n_old_takeover','default',NULL,'system','fail','设备「mac-mini」的连接在一分钟内被反复抢占，像是有另一方持有它的密钥。Steve 已暂停这台设备接活。请在设备页检查：如果确实只有你自己的那台机器在运行，在那台机器上运行 steve-node rotate 更换密钥；否则直接撤销这台设备。',14),
                    ('n_old_norel_then','default',NULL,'release','warn','批准了发布，但没有发布：CI 未通过；请修复后重来',15);"#,
    )
    .unwrap();
    drop(c);

    let store = Store::open(&path, NoPublisher).unwrap();
    db::migrate_file(&path).unwrap();

    let cols = columns(&Connection::open(&path).unwrap(), "thread_notices");
    assert!(cols.contains(&"code".to_string()));
    assert!(cols.contains(&"params".to_string()));
    let tl_cols = columns(&Connection::open(&path).unwrap(), "timeline");
    assert!(tl_cols.contains(&"code".to_string()));
    assert!(tl_cols.contains(&"params".to_string()));

    let c = Connection::open(&path).unwrap();
    // Column defaults were updated to ASCII and triggers on `items` survived the rebuild.
    c.execute_batch(
        "INSERT INTO items(id,workspace_id,no,title,created,updated) VALUES ('ST-4','default',4,'DefaultPri',1,1);
         INSERT INTO devices(id,name,roles,seen,created) VALUES ('n3','N3','[]',1,1);",
    )
    .unwrap();
    let default_pri: String = c
        .query_row("SELECT priority FROM items WHERE id='ST-4'", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(default_pri, "medium");
    let default_dev: String = c
        .query_row("SELECT status FROM devices WHERE id='n3'", [], |r| r.get(0))
        .unwrap();
    assert_eq!(default_dev, "active");
    let cas_before: i64 = c
        .query_row("SELECT cas_revision FROM items WHERE id='ST-1'", [], |r| {
            r.get(0)
        })
        .unwrap();
    c.execute("UPDATE items SET title='Updated' WHERE id='ST-1'", [])
        .unwrap();
    let cas_after: i64 = c
        .query_row("SELECT cas_revision FROM items WHERE id='ST-1'", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(
        cas_after,
        cas_before + 1,
        "item_cas_update trigger preserved"
    );

    let pris: Vec<String> = c
        .prepare("SELECT priority FROM items WHERE id IN ('ST-1','ST-2','ST-3') ORDER BY id")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert_eq!(pris, ["high", "medium", "low"]);

    let cats: Vec<String> = c
        .prepare("SELECT cat FROM tags ORDER BY rowid")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert_eq!(
        cats,
        ["project", "kind", "delivery", "domain", "client", "topic"]
    );
    let creators: Vec<String> = c
        .prepare("SELECT created_by FROM tags ORDER BY rowid")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert_eq!(creators, ["user", "Steve", "user", "me", "me", "me"]);

    let devs: Vec<String> = c
        .prepare("SELECT status FROM devices WHERE id IN ('hub','n2') ORDER BY id")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert_eq!(devs, ["active", "paused"]);

    let arts: Vec<String> = c
        .prepare("SELECT kind FROM artifacts ORDER BY rowid")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert_eq!(
        arts,
        [
            "branch", "commit", "commit", "branch", "file", "document", "report", "design", "plan"
        ]
    );

    let draft_ops: serde_json::Value = serde_json::from_str(
        &c.query_row("SELECT ops FROM changesets WHERE id='cs_draft'", [], |r| {
            r.get::<_, String>(0)
        })
        .unwrap(),
    )
    .unwrap();
    assert_eq!(draft_ops[0]["patch"]["create"][0]["cat"], "domain");
    assert_eq!(draft_ops[0]["patch"]["edit"][0]["cat"], "topic");
    let create_only_ops: serde_json::Value = serde_json::from_str(
        &c.query_row(
            "SELECT ops FROM changesets WHERE id='cs_create_only'",
            [],
            |r| r.get::<_, String>(0),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(create_only_ops[0]["patch"]["create"][0]["cat"], "domain");
    assert!(
        create_only_ops[0]["patch"].get("edit").is_none(),
        "missing optional edit key must not materialize as null: {create_only_ops}"
    );
    let done_before: serde_json::Value = serde_json::from_str(
        &c.query_row(
            "SELECT before FROM changesets WHERE id='cs_done'",
            [],
            |r| r.get::<_, String>(0),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(done_before[0]["op"]["patch"]["edit"][0]["cat"], "client");
    assert_eq!(done_before[0]["before"]["edits"]["t_1"]["cat"], "domain");
    assert_eq!(done_before[0]["before"]["removed"][0]["cat"], "delivery");

    let host_meta: serde_json::Value = serde_json::from_str(
        &c.query_row("SELECT meta FROM messages WHERE id='m_old_ntc'", [], |r| {
            r.get::<_, String>(0)
        })
        .unwrap(),
    )
    .unwrap();
    assert_eq!(host_meta["notice"]["code"], "hub.notice.trigger_unsendable");
    assert_eq!(
        host_meta["notice"]["params"],
        serde_json::json!({"provider": "飞书", "account": "Alice", "error": ""})
    );

    let prices: serde_json::Value = store
        .settings()
        .get("default", "stats.prices", None)
        .unwrap()
        .unwrap();
    assert_eq!(prices[0]["note"], "official");
    assert_eq!(prices[1]["note"], "haiku");
    assert_eq!(prices[2]["note"], "no_cache; tiered");
    assert_eq!(prices[3]["note"], "我自己的价；官方标价");

    let existing_notices = store
        .read(|r| steve_store::thread::list_notices(r, "default", 10))
        .unwrap();
    let find_notice = |id: &str| existing_notices.iter().find(|n| n.id == id).unwrap();
    assert_eq!(
        find_notice("n_old_unsend").code.as_deref(),
        Some("hub.notice.trigger_unsendable")
    );
    assert_eq!(
        find_notice("n_old_arch").code.as_deref(),
        Some("hub.notice.archived_more")
    );
    assert_eq!(
        find_notice("n_old_arch").params,
        Some(serde_json::json!({"n": "4", "days": "30", "ids": "ST-1、ST-2、ST-3"}))
    );
    assert_eq!(
        find_notice("n_old_disk").code.as_deref(),
        Some("hub.notice.disk_low")
    );
    assert_eq!(
        find_notice("n_old_disk").params,
        Some(serde_json::json!({"free": "12 GB", "low": "40 GB", "floor": "10 GB"}))
    );
    assert_eq!(
        find_notice("n_old_outbox").code.as_deref(),
        Some("hub.notice.outbox_dead")
    );
    assert_eq!(
        find_notice("n_old_outbox").params,
        Some(serde_json::json!({"consumer": "work", "topic": "work.item.done", "why": "boom"}))
    );
    assert_eq!(
        find_notice("n_old_takeover").code.as_deref(),
        Some("hub.node.takeover_suspected")
    );
    assert_eq!(
        find_notice("n_old_takeover").params,
        Some(serde_json::json!({"name": "mac-mini"}))
    );
    assert_eq!(
        find_notice("n_old_norel_then").code.as_deref(),
        Some("hub.notice.not_released_then")
    );
    assert_eq!(
        find_notice("n_old_norel_then").params,
        Some(serde_json::json!({"reason": "CI 未通过", "then": "请修复后重来"}))
    );

    let n = store
        .write(|w| {
            steve_store::thread::post_notice_with_causal_key(
                w,
                "default",
                "system",
                "fail",
                "fallback",
                Some("hub.notice.outbox_dead"),
                Some(&serde_json::json!({ "group": "g1" })),
                None,
                Some(
                    steve_store::notify::NoticeCause::OutboxDead { consumer_id: "g1" }
                        .causal_key()
                        .as_str(),
                ),
                true,
                100,
            )
        })
        .unwrap();
    assert_eq!(n.code.as_deref(), Some("hub.notice.outbox_dead"));
    assert_eq!(n.params, Some(serde_json::json!({ "group": "g1" })));
    let list = store
        .read(|r| steve_store::thread::list_notices(r, "default", 10))
        .unwrap();
    assert_eq!(list[0].code.as_deref(), Some("hub.notice.outbox_dead"));
    assert_eq!(list[0].params, Some(serde_json::json!({ "group": "g1" })));
}

#[test]
fn migration_153_supports_multi_tag_node_constraints_dispatch_slots_and_offers_array() {
    let (_dir, path) = at_version(152);
    let c = Connection::open(&path).unwrap();
    c.execute_batch(
        r#"INSERT INTO items(id, workspace_id, no, title, bot_id, phase, created, updated)
             VALUES ('ST-10', 'default', 10, 'Legacy', NULL, 'active', 1, 1),
                    ('ST-11', 'default', 11, 'Second', NULL, 'active', 1, 1);
           INSERT INTO item_node_tags(item_id, tag) VALUES ('ST-10', 'gpu');
           INSERT INTO thread_dispatch_refs(id, workspace_id, origin_message_id, effect_kind, target_item_id, from_question, follow, state, created, updated)
             VALUES ('disp_1', 'default', 'msg_orig', 'create_item', 'ST-10', 0, 1, 'applied', 1, 1);
           INSERT INTO messages(id, workspace_id, space, author, text, meta, created)
             VALUES ('m_old', 'default', 'steve', 'steve', 'hi', '{"offer":{"title":"Do A","goal":"Goal A","bot":"dev","state":"open"}}', 1),
                    ('m_keep_id', 'default', 'steve', 'steve', 'hi2', '{"offer":{"id":"custom","title":"Do B","goal":"Goal B","state":"taken","item":"ST-10"}}', 2);"#,
    )
    .unwrap();
    drop(c);

    let store = Store::open(&path, NoPublisher).unwrap();
    db::migrate_file(&path).unwrap();

    // 1. Legacy single item_node_tags row survived and multiple tags per item now work.
    assert_eq!(
        store
            .read(|r| steve_store::nodes::item_tags(r, "ST-10"))
            .unwrap(),
        vec!["gpu"]
    );
    assert!(
        store
            .write(|w| steve_store::nodes::set_item_tags(
                w,
                "ST-10",
                &["macos".into(), "gpu".into()]
            ))
            .unwrap()
    );
    assert_eq!(
        store
            .read(|r| steve_store::nodes::item_tags(r, "ST-10"))
            .unwrap(),
        vec!["gpu", "macos"]
    );

    // 2. Legacy thread_dispatch_refs got dispatch_slot = '' and multi-slot claims on the same origin do not collide.
    let legacy_disp = store
        .read(|r| steve_store::thread::dispatch_by_origin(r, "default", "msg_orig", "create_item"))
        .unwrap()
        .unwrap();
    assert_eq!(legacy_disp.dispatch_slot, "");
    let slot_claim = store
        .write(|w| {
            steve_store::thread::claim_dispatch_slot(
                w,
                "default",
                "msg_orig",
                "create_item",
                "offer:m:2",
                false,
                5,
            )
        })
        .unwrap();
    assert!(matches!(
        slot_claim,
        steve_store::DispatchClaim::Claimed(ref d) if d.dispatch_slot == "offer:m:2"
    ));

    // 3. messages.meta.offer migrated into messages.meta.offers and decision promoted_to matches it.
    let m_old = store.messages().get("m_old").unwrap().unwrap();
    assert!(m_old.meta.get("offer").is_none(), "{}", m_old.meta);
    assert_eq!(m_old.meta["offers"][0]["id"], "1");
    assert_eq!(m_old.meta["offers"][0]["title"], "Do A");
    let m_keep = store.messages().get("m_keep_id").unwrap().unwrap();
    assert!(m_keep.meta.get("offer").is_none(), "{}", m_keep.meta);
    assert_eq!(m_keep.meta["offers"][0]["id"], "custom");
    assert_eq!(
        store
            .messages()
            .promoted_to("default", "ST-10")
            .unwrap()
            .map(|m| m.id),
        Some("m_keep_id".into())
    );
}

#[test]
fn migration_155_persists_and_clears_title_fallback() {
    use steve_store::Views as _;

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("steve_155.sqlite3");
    let store = Store::open(&path, NoPublisher).unwrap();
    store.ensure_workspace().unwrap();
    store
        .bots()
        .seed(
            "steve",
            true,
            &steve_store::NewBot {
                name: "Steve".into(),
                harness: "claude-code".into(),
                ..Default::default()
            },
            "default",
        )
        .unwrap();
    let compat = store.schema_compat().unwrap();
    assert!(compat.schema >= 155);

    let item = store
        .items()
        .create(
            "default",
            &steve_store::NewItem {
                tags: task_tags(&store, "default"),
                title: "0.18 的事项页和会话页降噪以后虽然简洁了".into(),
                goal: "full prompt".into(),
                bot_id: "steve".into(),
                project_id: None,
                kind: None,
                phase: None,
                source: None,
                parent: None,
                requested_by: Some("usr_dev".into()),
                title_fallback: true,
                origin: steve_types::ItemOrigin::Requested {
                    by: steve_types::RequestedBy::Member {
                        id: "usr_dev".into(),
                    },
                },
            },
        )
        .unwrap()
        .expect("created item");
    assert!(item.title_fallback);

    let views = store
        .read(|r| r.item_views().of("default", &[item.id.clone()]))
        .unwrap();
    let view = views.iter().find(|v| v.id.as_str() == item.id).unwrap();
    assert!(view.title_fallback);

    let changed = store
        .items()
        .patch(
            &item.id,
            &steve_store::ItemPatch {
                title: Some("优化事项页和会话页信息密度".into()),
                ..Default::default()
            },
        )
        .unwrap()
        .expect("patched item");
    assert_eq!(changed.title, "优化事项页和会话页信息密度");
    assert!(!changed.title_fallback);

    let updated = store.items().get(&item.id).unwrap().unwrap();
    assert_eq!(updated.title, "优化事项页和会话页信息密度");
    assert!(!updated.title_fallback);

    let views2 = store
        .read(|r| r.item_views().of("default", &[item.id.clone()]))
        .unwrap();
    let view2 = views2.iter().find(|v| v.id.as_str() == item.id).unwrap();
    assert!(!view2.title_fallback);
}

#[test]
fn migration_158_upgrades_subscribed_calendars_and_adds_color_set() {
    use steve_store::calendar::{CalendarRepo, CalendarSettings};

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("steve_158.sqlite3");
    steve_store::db::testkit::migrate_to(&path, 157).unwrap();
    {
        let c = rusqlite::Connection::open(&path).unwrap();
        c.execute(
            "INSERT INTO workspaces (id, name, description, item_prefix, sort, created)
             VALUES ('default', 'Default', '', 'ST', 0, 1)",
            [],
        )
        .unwrap();
        c.execute(
            "INSERT INTO parties (id, workspace_id, type, name, status, source, created_by, created, updated)
             VALUES ('p_me', 'default', 'contact', 'Owner', 'active', 'me', 'u1', 1, 1)",
            [],
        )
        .unwrap();
        c.execute(
            "INSERT INTO accounts (id, workspace_id, system_id, family, party_id, kind, handle, handle_display, source, created, updated)
             VALUES ('acc_1', 'default', 'ext_ws', 'other', 'p_me', 'calendar', 'cal1', 'cal1', 'connect', 1, 1)",
            [],
        )
        .unwrap();
        c.execute(
            "INSERT INTO connections (id, workspace_id, adapter, auth, account_id, created_by, status, caps, created, updated)
             VALUES ('conn_1', 'default', 'ext_ws', 'credential', 'acc_1', 'u1', 'ok', '[\"cal.read\"]', 1, 1)",
            [],
        )
        .unwrap();
        let insert_cal = |id: &str, role: &str, party: Option<&str>, party_set: i64, cur: &str| {
            c.execute(
                "INSERT INTO cal_calendars
                 (id, workspace_id, connection_id, owner_user, ext_id, name, color, kind, role, share,
                  party_id, party_set, detail, enabled, tz, sync_cursor, synced_at, full_at, sync_state, gone, created, updated)
                 VALUES (?1, 'default', 'conn_1', 'u1', ?1, ?1, '#3b82f6', 'shared', ?2, 'private',
                         ?3, ?4, 'busy', 1, 'Asia/Shanghai', ?5, 1000, 1000, 'ok', 0, 1, 1)",
                rusqlite::params![id, role, party, party_set, cur],
            )
            .unwrap();
            c.execute(
                "INSERT INTO cal_events
                 (id, calendar_id, workspace_id, owner_user, ext_id, version, fingerprint,
                  start_ms, end_ms, all_day, status, busy_only, origin, created, updated)
                 VALUES (?1, ?2, 'default', 'u1', ?1, 1, 'fp', 100, 200, 0, 'confirmed', 1, 'source', 1, 1)",
                rusqlite::params![format!("ev_{id}"), id],
            )
            .unwrap();
        };
        insert_cal("cal_sub", "reader", None, 0, "cur_sub");
        insert_cal("cal_fb", "free_busy", None, 0, "cur_fb");
        insert_cal("cal_col", "reader", Some("p_col"), 0, "cur_col");
        insert_cal("cal_manual_busy", "reader", None, 1, "cur_man");
    }

    let store = Store::open(&path, NoPublisher).unwrap();
    assert!(store.schema_compat().unwrap().schema >= 158);

    store
        .read(|r| {
            let mut repo = CalendarRepo::new(r);
            let sub = repo.calendar("cal_sub")?.expect("cal_sub");
            assert_eq!(sub.detail, "full");
            assert_eq!(sub.sync_cursor, None);
            assert_eq!(sub.full_at, None);
            assert!(!sub.color_set);
            assert!(repo.events_of("cal_sub")?.is_empty());

            let fb = repo.calendar("cal_fb")?.expect("cal_fb");
            assert_eq!(fb.detail, "busy");
            assert_eq!(fb.sync_cursor.as_deref(), Some("cur_fb"));
            assert_eq!(fb.full_at, Some(1000));
            assert_eq!(repo.events_of("cal_fb")?.len(), 1);

            let col = repo.calendar("cal_col")?.expect("cal_col");
            assert_eq!(col.detail, "busy");
            assert_eq!(col.sync_cursor.as_deref(), Some("cur_col"));
            assert_eq!(repo.events_of("cal_col")?.len(), 1);

            let manual = repo.calendar("cal_manual_busy")?.expect("cal_manual_busy");
            assert_eq!(manual.detail, "busy");
            assert_eq!(manual.sync_cursor.as_deref(), Some("cur_man"));
            assert_eq!(repo.events_of("cal_manual_busy")?.len(), 1);
            Ok::<_, steve_store::StoreError>(())
        })
        .unwrap();

    store
        .write(|tx| {
            CalendarRepo::new(tx).set_settings(
                "cal_sub",
                CalendarSettings {
                    enabled: true,
                    party: None,
                    party_set: false,
                    detail: "full",
                    color: Some("#10b981"),
                    color_set: true,
                },
                2000,
            )
        })
        .unwrap();
    let updated = store
        .read(|r| CalendarRepo::new(r).calendar("cal_sub"))
        .unwrap()
        .unwrap();
    assert_eq!(updated.color.as_deref(), Some("#10b981"));
    assert!(updated.color_set);
}

#[test]
fn migration_163_adds_decision_kind_and_indexes_memory_entries() {
    let before = db::MIGRATIONS
        .iter()
        .position(|sql| sql.contains("CREATE TABLE memory_entries_new"))
        .expect("163.sql registered");
    let (_dir, path) = at_version(before);
    {
        let c = Connection::open(&path).unwrap();
        c.execute_batch(
            "INSERT INTO kb_sources (id, workspace_id, kind, name, config, visibility, level, role, write_mode, created_by, created, updated)
             VALUES ('ks_mem', 'default', 'folder', 'Context', '{}', 'private', 'reasoning', 'memory', 'direct_write', 'u1', 1, 1);
             INSERT INTO memory_entries (id, workspace_id, source_id, rel_path, block_anchor, content_sha256, kind, created_at, updated_at)
             VALUES ('me_old', 'default', 'ks_mem', 'me.md', 'blk_1', 'sha1', 'rule', 1, 1);
             INSERT INTO memory_evidence (id, workspace_id, entry_id, origin_kind, episode_key, created_at)
             VALUES ('mev_old', 'default', 'me_old', 'chat', 'chat:1', 1);
             INSERT INTO observations (id, workspace_id, kind, target_rel_path, proposed_text, content_sha256, origin_class, source_tier, created_at, updated_at, expires_at)
             VALUES ('obs_old', 'default', 'fact', 'people/a.md', 'fact', 'sha2', 'implicit_pattern', 1, 1, 1, 9999);
             INSERT INTO mems (id, workspace_id, kind, text, source_type, writer, created_by, created, updated)
             VALUES ('mm_old', 'default', 'fact', 'legacy', 'me', 'me', 'u1', 1, 1);
             INSERT INTO mem_about (mem_id, workspace_id, object_type, object_id)
             VALUES ('mm_old', 'default', 'party', 'ct_1');
             INSERT INTO mem_ranges (mem_id, workspace_id, conv, first_id, last_id, first_at, last_at)
             VALUES ('mm_old', 'default', 'space:s1', 'm1', 'm2', 10, 20);",
        )
        .unwrap();
    }

    let store = Store::open(&path, NoPublisher).unwrap();
    assert_eq!(store.schema_compat().unwrap().schema, db::SCHEMA_VERSION);

    store
        .write(|tx| {
            let entry = steve_store::knowledge::MemoryEntries(tx).insert(
                &steve_store::knowledge::NewMemoryEntry {
                    id: Some("me_dec"),
                    workspace_id: "default",
                    source_id: "ks_mem",
                    doc_id: None,
                    rel_path: "projects/p1.md",
                    block_anchor: "blk_dec",
                    obsidian_id: None,
                    heading_path: "Decisions",
                    line_start: 5,
                    line_end: 5,
                    content_sha256: "sha_dec",
                    simhash: 0,
                    bigram_fingerprint: "",
                    kind: steve_store::knowledge::MemoryKind::Decision,
                    subject_type: "project",
                    subject_id: "p1",
                    scope_hint: "architecture",
                    confidence_tier: steve_store::knowledge::ConfidenceTier::Verified,
                    origin_class: steve_store::knowledge::OriginClass::OwnerExplicit,
                    source_tier: steve_store::knowledge::SourceTrustTier::Tier1Owner,
                    episode_count: 1,
                    correction_count: 0,
                    has_conflict: false,
                    level: steve_store::base::Level::Reasoning,
                    visibility: &steve_store::base::Visibility::Private,
                    pinned: false,
                    status: steve_store::knowledge::EntryStatus::Active,
                    verified_at: Some(100),
                    created_by: "u1",
                    now: 100,
                },
            )?;
            assert_eq!(entry.kind, steve_store::knowledge::MemoryKind::Decision);

            let obs = steve_store::knowledge::Observations(tx).insert(
                &steve_store::knowledge::NewObservation {
                    workspace_id: "default",
                    kind: steve_store::knowledge::MemoryKind::Decision,
                    subject_type: "project",
                    subject_id: "p1",
                    scope_hint: "architecture",
                    target_rel_path: "projects/p1.md",
                    proposed_text: "Use WAL mode for SQLite",
                    why: "Durability",
                    content_sha256: "sha_obs_dec",
                    simhash: 0,
                    bigram_fingerprint: "",
                    origin_class: steve_store::knowledge::OriginClass::ImplicitPattern,
                    source_tier: steve_store::knowledge::SourceTrustTier::Tier2Indirect,
                    episode_key: "ep:1",
                    evidence: steve_store::knowledge::ObservationEvidenceRef {
                        origin_kind: "digest".into(),
                        origin_id: "pkt_1".into(),
                        origin_label: "space:s1".into(),
                        episode_key: "ep:1".into(),
                        quote_hash: "qh".into(),
                    },
                    level: steve_store::base::Level::Reasoning,
                    visibility: &steve_store::base::Visibility::Private,
                    created_by: "u1",
                    now: 100,
                    expires_at: 9999,
                },
            )?;
            assert_eq!(obs.kind, steve_store::knowledge::MemoryKind::Decision);

            // `MemoryIndex` now indexes file-backed `me_*` entries without FK failure.
            assert!(tx.memory_index().exists("default", "me_dec")?);
            let range = steve_store::MemoryRange {
                conv: "space:s1".into(),
                first_id: "m10".into(),
                last_id: "m12".into(),
                first_at: 100,
                last_at: 120,
            };
            let added = tx.memory_index().add(
                "default",
                "me_dec",
                vec![("space".into(), "s1".into())],
                Some(&range),
                Some("pkt_1"),
                200,
            )?;
            assert_eq!(added.about.len(), 1);
            assert!(added.range.is_some());
            Ok::<_, steve_store::StoreError>(())
        })
        .unwrap();

    store
        .fixture_read(|c| {
            assert_eq!(count(c, "SELECT count(*) FROM pragma_foreign_key_check"), 0);
            assert_eq!(count(c, "SELECT count(*) FROM memory_entries"), 2);
            assert_eq!(count(c, "SELECT count(*) FROM memory_evidence"), 1);
            assert_eq!(count(c, "SELECT count(*) FROM observations"), 2);
            assert_eq!(count(c, "SELECT count(*) FROM mem_about"), 2);
            assert_eq!(count(c, "SELECT count(*) FROM mem_ranges"), 2);
            Ok::<_, steve_store::StoreError>(())
        })
        .unwrap();
}
