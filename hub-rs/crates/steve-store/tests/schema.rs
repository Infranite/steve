//! Migrations and the schema_version they leave.

use steve_store::testkit::SqliteFixtures;
mod common;

use common::*;
use rusqlite::Connection;
use sha2::{Digest, Sha256};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use steve_store::{NoPublisher, Store, db};

/// Counts WARN events (enough to see the newer-schema warning without a subscriber crate).
struct Warns(Arc<AtomicUsize>);

impl tracing::Subscriber for Warns {
    fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
        true
    }
    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }
    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn event(&self, e: &tracing::Event<'_>) {
        if *e.metadata().level() == tracing::Level::WARN {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }
    fn enter(&self, _: &tracing::span::Id) {}
    fn exit(&self, _: &tracing::span::Id) {}
}

#[test]
fn compiled_migrations_match_the_release_lock() {
    // Only `027_items.sql` is an allowlisted helper SQL file; every other LOCK entry must be a
    // strictly contiguous numbered migration (`001.sql`, `002.sql`, ..., `999.sql`, `1000.sql`).
    const ALLOWED_HELPER: &str = "027_items.sql";
    let entries: Vec<_> = include_str!("../migrations/LOCK")
        .lines()
        .filter(|line| !line.trim().is_empty() && !line.starts_with('#'))
        .map(|line| line.split_once(' ').expect("`<file> <sha256>`"))
        .collect();
    let mut locked = Vec::new();
    let mut saw_helper = false;
    for (file, digest) in entries {
        if file == ALLOWED_HELPER {
            assert!(!saw_helper, "duplicate {ALLOWED_HELPER} entry in LOCK");
            saw_helper = true;
            let actual: String =
                Sha256::digest(include_str!("../migrations/027_items.sql").as_bytes())
                    .iter()
                    .map(|byte| format!("{byte:02x}"))
                    .collect();
            assert_eq!(
                actual, digest,
                "compiled {ALLOWED_HELPER} differs from LOCK"
            );
            continue;
        }
        let stem = file
            .strip_suffix(".sql")
            .unwrap_or_else(|| panic!("unexpected migration filename in LOCK: {file}"));
        assert!(
            stem.len() >= 3 && stem.bytes().all(|b| b.is_ascii_digit()),
            "unexpected non-numeric or suffixed migration in LOCK: {file}"
        );
        locked.push((file, digest));
    }
    assert!(saw_helper, "missing allowlisted {ALLOWED_HELPER} in LOCK");
    assert_eq!(
        db::MIGRATIONS.len(),
        locked.len(),
        "compiled migration count"
    );
    for (index, ((file, expected), sql)) in locked.iter().zip(db::MIGRATIONS).enumerate() {
        assert_eq!(
            *file,
            format!("{:03}.sql", index + 1),
            "migrations in LOCK must be strictly contiguous without gaps"
        );
        let actual: String = Sha256::digest(sql.as_bytes())
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        assert_eq!(actual, *expected, "compiled migration differs from {file}");
    }
}

#[test]
fn opening_an_up_to_date_db_executes_zero_write_transactions() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("steve.sqlite3");
    let first = Store::open(&path, NoPublisher).unwrap();
    drop(first);

    // Observer connection tracks PRAGMA data_version (increments on every write transaction
    // committed by another connection).
    let observer = Connection::open(&path).unwrap();
    let version_before: i64 = observer
        .query_row("PRAGMA data_version", [], |r| r.get(0))
        .unwrap();

    // Hold SQLite's write lock via BEGIN IMMEDIATE on a separate connection. Any write transaction
    // attempted during Store::open or db::migrate would block until busy_timeout and fail.
    let blocker = Connection::open(&path).unwrap();
    blocker.execute_batch("BEGIN IMMEDIATE;").unwrap();

    let ro =
        Connection::open_with_flags(&path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    db::migrate(&ro).expect("db::migrate must not write on an up-to-date database");
    drop(ro);

    let completed = Arc::new(AtomicUsize::new(0));
    let seen = completed.clone();
    let reopened = Store::open_with_migration_progress(
        &path,
        NoPublisher,
        Arc::new(move |snap| {
            if snap.complete && snap.migration == db::SCHEMA_VERSION as u32 {
                seen.fetch_add(1, Ordering::SeqCst);
            }
        }),
    )
    .expect("Store::open must not begin a write transaction on an up-to-date database");
    assert_eq!(completed.load(Ordering::SeqCst), 1);
    drop(reopened);

    blocker.execute_batch("ROLLBACK;").unwrap();
    let version_after: i64 = observer
        .query_row("PRAGMA data_version", [], |r| r.get(0))
        .unwrap();
    assert_eq!(
        version_after, version_before,
        "opening an up-to-date database must execute 0 write transactions"
    );
}

#[test]
fn pragmas_and_version() {
    let t = fresh();
    t.store
        .fixture_write(|c| {
            let mode: String = c.query_row("PRAGMA journal_mode", [], |r| r.get(0))?;
            assert_eq!(mode, "wal");
            assert_eq!(
                c.query_row("PRAGMA foreign_keys", [], |r| r.get::<_, i64>(0))?,
                1
            );
            assert_eq!(
                c.query_row("PRAGMA busy_timeout", [], |r| r.get::<_, i64>(0))?,
                5000
            );
            // synchronous = NORMAL (1) under WAL
            assert_eq!(
                c.query_row("PRAGMA synchronous", [], |r| r.get::<_, i64>(0))?,
                1
            );
            assert_eq!(count(c, "SELECT count(*) FROM schema_version"), 1);
            assert_eq!(count(c, "SELECT v FROM schema_version"), db::SCHEMA_VERSION);
            Ok(())
        })
        .unwrap();
}

#[test]
fn reopen_changes_nothing() {
    let t = fresh();
    let path = t.store.path().to_path_buf();
    t.store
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
    t.store
        .items()
        .create(
            "default",
            &steve_store::NewItem {
                tags: common::task_tags(&t.store, "default"),
                title: "a".into(),
                goal: "g".into(),
                bot_id: "steve".into(),
                project_id: None,
                kind: None,
                phase: None,
                source: None,
                parent: None,
                requested_by: Some("usr_dev".into()),
                title_fallback: false,
                origin: steve_types::ItemOrigin::Requested {
                    by: steve_types::RequestedBy::Member {
                        id: "usr_dev".into(),
                    },
                },
            },
        )
        .unwrap();
    drop(t.store);
    let before = schema_of(&path);
    let s = Store::open(&path, NoPublisher).unwrap();
    assert_eq!(schema_of(&path), before);
    s.fixture_write(|c| {
        assert_eq!(count(c, "SELECT count(*) FROM schema_version"), 1);
        assert_eq!(count(c, "SELECT v FROM schema_version"), db::SCHEMA_VERSION);
        assert_eq!(count(c, "SELECT count(*) FROM items"), 1);
        Ok(())
    })
    .unwrap();
}

#[test]
fn upgrades_a_version_1_database() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("steve.sqlite3");
    {
        let c = Connection::open(&path).unwrap();
        c.execute_batch("CREATE TABLE schema_version (v INTEGER NOT NULL); INSERT INTO schema_version (v) VALUES (1);").unwrap();
        c.execute_batch(db::MIGRATIONS[0]).unwrap();
        c.execute_batch(
            "INSERT INTO workspaces (id, name, created) VALUES ('default', '默认工作空间', 1);
             INSERT INTO users (id, workspace_id, subject, name, email, role, created) VALUES ('usr_1', 'default', 'sub', 'Lee', NULL, 'owner', 2);
             INSERT INTO bots (id, workspace_id, name, harness, updated) VALUES ('steve', 'default', 'Steve', 'claude-code', 3);
             INSERT INTO counters (workspace_id, name, value) VALUES ('default', 'item', 7);",
        )
        .unwrap();
    }
    let s = Store::open(&path, NoPublisher).unwrap();
    s.ensure_workspace().unwrap();
    s.fixture_write(|c| {
        assert_eq!(count(c, "SELECT v FROM schema_version"), db::SCHEMA_VERSION);
        assert_eq!(count(c, "SELECT count(*) FROM workspace_members WHERE user_id = 'usr_1' AND role = 'owner' AND created = 2"), 1);
        assert_eq!(count(c, "SELECT count(*) FROM bot_workspaces WHERE bot_id = 'steve' AND workspace_id = 'default' AND created = 3"), 1);
        Ok(())
    })
    .unwrap();
    assert_eq!(s.workspaces().get("default").unwrap().unwrap().name, "个人");
    assert_eq!(s.peek_counter("item:ST").unwrap(), 7);
    let fresh_schema = schema(&Connection::open(fresh().store.path()).unwrap());
    assert_eq!(schema_of(&path), fresh_schema);
}

#[test]
fn newer_schema_is_opened_unchanged() {
    let t = fresh();
    let path = t.store.path().to_path_buf();
    t.store
        .fixture_write(|c| {
            // what a newer build would have left behind
            c.execute(
                "UPDATE schema_version SET v = ?",
                [db::SCHEMA_VERSION + 1],
            )?;
            c.execute_batch("CREATE TABLE future (id TEXT PRIMARY KEY); ALTER TABLE queued ADD COLUMN later TEXT;")?;
            Ok(())
        })
        .unwrap();
    drop(t.store);
    let before = schema_of(&path);
    let warns = Arc::new(AtomicUsize::new(0));
    let s = tracing::subscriber::with_default(Warns(warns.clone()), || {
        Store::open(&path, NoPublisher).unwrap()
    });
    assert_eq!(warns.load(Ordering::SeqCst), 1, "one warning");
    assert_eq!(schema_of(&path), before, "no migration ran");
    s.fixture_write(|c| {
        assert_eq!(
            count(c, "SELECT v FROM schema_version"),
            db::SCHEMA_VERSION + 1,
            "version is never written down"
        );
        assert_eq!(count(c, "SELECT count(*) FROM schema_version"), 1);
        Ok(())
    })
    .unwrap();
    // the repositories still work on the newer schema
    s.ensure_workspace().unwrap();
    assert!(s.workspaces().get("default").unwrap().is_some());
}

#[test]
fn row_types_follow_column_order() {
    use steve_store::*;
    let t = fresh();
    let s = &t.store;
    let c = Connection::open(s.path()).unwrap();
    let cols = |t: &str| columns(&c, t);
    let without = |t: &str, drop: &[&str]| {
        cols(t)
            .into_iter()
            .filter(|k| !drop.contains(&k.as_str()))
            .collect::<Vec<_>>()
    };

    s.bots()
        .seed(
            "steve",
            true,
            &NewBot {
                name: "Steve".into(),
                harness: "claude-code".into(),
                ..Default::default()
            },
            WS,
        )
        .unwrap();
    let item = s
        .items()
        .create(
            WS,
            &NewItem {
                tags: common::task_tags(&s, WS),
                title: "t".into(),
                goal: "g".into(),
                bot_id: "steve".into(),
                project_id: None,
                kind: None,
                phase: None,
                source: None,
                parent: None,
                requested_by: Some("usr_dev".into()),
                title_fallback: false,
                origin: steve_types::ItemOrigin::Requested {
                    by: steve_types::RequestedBy::Member {
                        id: "usr_dev".into(),
                    },
                },
            },
        )
        .unwrap()
        .unwrap();
    // who asked for it is read where a run's principal is decided, not with every item
    let mut columns = without("items", &["requested_by", "cas_revision"]);
    let revision = columns.iter().position(|name| name == "revision").unwrap();
    columns[revision] = "delivery_revision".into();
    columns.insert(revision + 1, "cas_revision".into());
    assert_eq!(keys(&item), columns);
    assert_eq!(
        keys(&s.bots().get("steve").unwrap().unwrap()),
        without("bots", &["deleted"])
    );
    let prj = s
        .projects()
        .create(
            WS,
            &NewProject {
                name: "p".into(),
                path: "/x".into(),
                kind: "dir".into(),
                device_id: "hub".into(),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(keys(&prj), cols("projects"));
    assert_eq!(
        keys(&s.workspaces().get(WS).unwrap().unwrap()),
        cols("workspaces")
    );
    let ses = s
        .sessions()
        .create(&NewSession {
            workspace_id: WS.into(),
            harness: "claude-code".into(),
            cwd: "/".into(),
            token: "x".into(),
            ..Default::default()
        })
        .unwrap();
    // when its first tool call came is read by the statistics, not with every session
    assert_eq!(keys(&ses), without("sessions", &["first_tool_at"]));
    let dec = s
        .decisions()
        .create(&NewDecision {
            workspace_id: WS.into(),
            kind: "ask".into(),
            subject_type: "item".into(),
            subject_id: item.id.clone(),
            question: "q".into(),
            requested_by: "steve".into(),
            ..Default::default()
        })
        .unwrap()
        .unwrap();
    let mut dec_columns = without(
        "decisions",
        &[
            "source_revision",
            "question_template",
            "wait_owner",
            "wait_started_at",
            "wait_deadline",
            "wait_on_timeout",
        ],
    );
    dec_columns.push("wait".into());
    assert_eq!(keys(&dec), dec_columns);
    let mid = s
        .messages()
        .add(WS, "me", "hi", None, &serde_json::Value::Null, "steve")
        .unwrap();
    assert_eq!(
        keys(&s.messages().get(&mid).unwrap().unwrap()),
        cols("messages")
    );
    let tag = s
        .tags()
        .create(
            WS,
            &NewTag {
                name: "n".into(),
                cat: "c".into(),
                description: "d".into(),
            },
            "me",
        )
        .unwrap();
    assert_eq!(keys(&tag), cols("tags"));
    let mem = s.memories().add("steve", WS, "m", "me").unwrap();
    assert_eq!(
        keys(&s.memories().get(&mem).unwrap().unwrap()),
        cols("bot_memories")
    );
    s.devices()
        .upsert(&DeviceInfo {
            id: "hub".into(),
            name: "Hub".into(),
            roles: vec!["Hub".into()],
            os: "darwin".into(),
            version: "1".into(),
        })
        .unwrap();
    assert_eq!(keys(&s.devices().list().unwrap()[0]), cols("devices"));
    s.artifacts().add(&item.id, "pr", "t", None).unwrap();
    // delivery_id is a derived, scope-checked association, not a second stored location.
    let mut artifact_keys = cols("artifacts");
    artifact_keys.push("delivery_id".into());
    let artifacts = s.artifacts().list(&item.id).unwrap();
    assert_eq!(keys(&artifacts[0]), artifact_keys);
    assert!(artifacts[0].delivery_id.is_none());
    s.timeline()
        .add(&item.id, "me", "me", "x", None, &[])
        .unwrap();
    assert_eq!(
        keys(&s.timeline().list(&item.id).unwrap()[0]),
        without("timeline", &["item_id"])
    );
    s.queued().add(&ses.id, "q", "me", &[]).unwrap();
    assert_eq!(keys(&s.queued().list(&ses.id).unwrap()[0]), cols("queued"));
    s.links()
        .add(
            WS,
            ("item", &item.id),
            "about",
            ("project", &prj.id),
            "me",
            &serde_json::json!({}),
        )
        .unwrap();
    assert_eq!(
        keys(&s.links().from(WS, "item", &item.id).unwrap()[0]),
        cols("links")
    );
    let uid = s.users().create("sub", "Lee", None, "owner").unwrap();
    assert_eq!(keys(&s.users().get(&uid).unwrap().unwrap()), cols("users"));
    let mut ws_role = cols("workspaces");
    ws_role.push("role".into());
    assert_eq!(keys(&s.workspaces().of_user(&uid).unwrap()[0]), ws_role);
}

#[test]
fn upgrades_a_version_2_database_with_attachments() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("steve.sqlite3");
    {
        let c = Connection::open(&path).unwrap();
        c.execute_batch("CREATE TABLE schema_version (v INTEGER NOT NULL); INSERT INTO schema_version (v) VALUES (2);").unwrap();
        c.execute_batch(db::MIGRATIONS[0]).unwrap();
        c.execute_batch(db::MIGRATIONS[1]).unwrap();
        c.execute_batch(
            "INSERT INTO workspaces (id, name, created) VALUES ('default', '个人', 1);
             INSERT INTO items(id, workspace_id, no, title, status, stage, created, updated) VALUES ('ST-1', 'default', 1, 't', 'run', 'Work', 1, 1);
             INSERT INTO timeline (item_id, ts, actor, kind, text) VALUES ('ST-1', 1, 'me', 'me', 'old');
             INSERT INTO sessions (id, workspace_id, harness, cwd, status, token_hash, created, updated) VALUES ('ses_1', 'default', 'claude-code', '/', 'idle', 'h', 1, 1);
             INSERT INTO queued (id, session_id, text, via, created) VALUES ('q_1', 'ses_1', 'old', 'me', 1);",
        )
        .unwrap();
    }
    let s = Store::open(&path, NoPublisher).unwrap();
    s.fixture_write(|c| {
        assert_eq!(count(c, "SELECT v FROM schema_version"), db::SCHEMA_VERSION);
        Ok(())
    })
    .unwrap();
    assert_eq!(schema_of(&path), schema_of(fresh().store.path()));
    // rows from before the migration read with `files: []`
    assert!(s.timeline().list("ST-1").unwrap()[0].files.is_empty());
    assert!(s.queued().list("ses_1").unwrap()[0].files.is_empty());

    let f = s
        .files()
        .create(&steve_store::NewFile {
            id: "fil_0123456789abcdef".into(),
            workspace_id: "default".into(),
            sha256: "ab".repeat(32),
            name: "a.png".into(),
            mime: "image/png".into(),
            size: 3,
            created_by: "usr_1".into(),
        })
        .unwrap();
    assert_eq!(s.files().get(&f.id).unwrap().unwrap(), f);
    assert_eq!(
        s.files()
            .same("default", &f.sha256, "a.png")
            .unwrap()
            .map(|x| x.id),
        Some(f.id.clone())
    );
    assert!(
        s.files()
            .same("other", &f.sha256, "a.png")
            .unwrap()
            .is_none()
    );
    assert!(
        s.files()
            .same("default", &f.sha256, "b.png")
            .unwrap()
            .is_none()
    );
    let r = f.file_ref();
    s.timeline()
        .add("ST-1", "me", "me", "with", None, std::slice::from_ref(&r))
        .unwrap();
    s.queued()
        .add("ses_1", "with", "me", std::slice::from_ref(&r))
        .unwrap();
    assert_eq!(
        s.timeline().list("ST-1").unwrap()[1].files,
        std::slice::from_ref(&r)
    );
    assert_eq!(
        s.queued().list("ses_1").unwrap()[1].files,
        std::slice::from_ref(&r)
    );
    s.fixture_write(|c| {
        // stored as JSON FileRef[]; an empty list is NULL like TS
        let j: String = c.query_row("SELECT files FROM queued WHERE text = 'with'", [], |r| {
            r.get(0)
        })?;
        assert_eq!(
            j,
            r#"[{"id":"fil_0123456789abcdef","name":"a.png","mime":"image/png","size":3}]"#
        );
        assert_eq!(
            count(c, "SELECT count(*) FROM timeline WHERE files IS NULL"),
            1
        );
        Ok(())
    })
    .unwrap();
    assert_eq!(
        keys(&f),
        columns(&Connection::open(&path).unwrap(), "files")
    );
}

#[test]
fn migration_144_backfills_node_id_and_preserves_stat_daily() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("v140.sqlite3");
    {
        let c = Connection::open(&path).unwrap();
        c.execute_batch(
            "CREATE TABLE schema_version (v INTEGER NOT NULL);
             CREATE TABLE schema_compat (min_reader INTEGER NOT NULL);
             INSERT INTO schema_version VALUES (140);
             INSERT INTO schema_compat VALUES (140);",
        )
        .unwrap();
        for (i, m) in db::MIGRATIONS[..140].iter().enumerate() {
            if i == 119 || i == 135 || i == 137 {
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
            if i == 121 {
                let phase: bool = c
                    .query_row(
                        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('items') WHERE name = 'phase')",
                        [],
                        |r| r.get(0),
                    )
                    .unwrap();
                if !phase {
                    c.execute_batch(db::ITEM_LIFECYCLE).unwrap();
                }
            }
            c.execute_batch(m).unwrap();
        }
        c.execute_batch(
            "INSERT INTO workspaces(id,name,created) VALUES('default','Personal',1);
             INSERT INTO sessions(id,workspace_id,harness,cwd,status,created,updated) VALUES('ses_1','default','claude-code','.','idle',1,1);
             INSERT INTO runtime_sessions(session_id,node_id,workspace_ref,node_session_id,config_revision,phase,updated)
               VALUES('ses_1','node_a','ws','ns_1','1','idle',1);
             INSERT INTO agent_turns(id,workspace_id,session_id,harness,started,ended)
               VALUES('tn_1','default','ses_1','claude-code',10,20);
             INSERT INTO usage_records(workspace_id,ts,day,source,purpose,harness,model,turn_id,session_id,input,output)
               VALUES('default',20,'2026-11-01','agent','turn','claude-code','opus','tn_1','ses_1',100,50);
             INSERT INTO stat_daily(workspace_id,day,source,purpose,harness,model,bot_id,project_id,input,output,calls,turns)
               VALUES('default','2026-11-01','agent','turn','claude-code','opus','','',100,50,1,1);
             INSERT INTO stat_daily(workspace_id,day,source,purpose,harness,model,bot_id,project_id,input,output,calls,turns)
               VALUES('default','2026-10-01','gateway','route','claude-code','haiku','','',10,5,1,0);",
        )
        .unwrap();
    }
    let s = Store::open(&path, NoPublisher).unwrap();
    assert_eq!(schema_of(&path), schema_of(fresh().store.path()));
    s.fixture_write(|c| {
        let turn_node: String =
            c.query_row("SELECT node_id FROM agent_turns WHERE id='tn_1'", [], |r| {
                r.get(0)
            })?;
        assert_eq!(turn_node, "node_a");
        let usage_node: String = c.query_row(
            "SELECT node_id FROM usage_records WHERE turn_id='tn_1'",
            [],
            |r| r.get(0),
        )?;
        assert_eq!(usage_node, "node_a");
        let daily_node: String = c.query_row(
            "SELECT node_id FROM stat_daily WHERE day='2026-11-01'",
            [],
            |r| r.get(0),
        )?;
        assert_eq!(daily_node, "node_a");
        let legacy_node: String = c.query_row(
            "SELECT node_id FROM stat_daily WHERE day='2026-10-01'",
            [],
            |r| r.get(0),
        )?;
        assert_eq!(legacy_node, "");
        Ok(())
    })
    .unwrap();
}

#[test]
fn migration_156_backfills_project_node_bindings() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("v155.sqlite3");
    {
        let c = Connection::open(&path).unwrap();
        c.execute_batch(
            "CREATE TABLE schema_version (v INTEGER NOT NULL);
             CREATE TABLE schema_compat (min_reader INTEGER NOT NULL);
             INSERT INTO schema_version VALUES (155);
             INSERT INTO schema_compat VALUES (155);",
        )
        .unwrap();
        for (i, m) in db::MIGRATIONS[..155].iter().enumerate() {
            if i == 119 || i == 135 || i == 137 {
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
            if i == 121 {
                let phase: bool = c
                    .query_row(
                        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('items') WHERE name = 'phase')",
                        [],
                        |r| r.get(0),
                    )
                    .unwrap();
                if !phase {
                    c.execute_batch(db::ITEM_LIFECYCLE).unwrap();
                }
            }
            c.execute_batch(m).unwrap();
        }
        c.execute_batch(
            "INSERT INTO workspaces(id,name,created) VALUES('default','Personal',1);
             INSERT INTO projects(id,workspace_id,name,description,device_id,path,kind,worktree,default_bot,release,archived,created,updated)
               VALUES('prj_hub','default','Hub Repo','','hub','/repo/hub','git',1,NULL,NULL,0,10,20);
             INSERT INTO projects(id,workspace_id,name,description,device_id,path,kind,worktree,default_bot,release,archived,created,updated)
               VALUES('prj_mbp','default','MBP Repo','','nod_mbp','/srv/work/repo','git',1,NULL,NULL,0,30,40);",
        )
        .unwrap();
    }
    let s = Store::open(&path, NoPublisher).unwrap();
    assert_eq!(schema_of(&path), schema_of(fresh().store.path()));
    let (hub_bindings, mbp_bindings) = s
        .read::<_, steve_store::StoreError>(|r| {
            Ok((
                steve_store::projects::bindings(r, "default", "prj_hub")?,
                steve_store::projects::bindings(r, "default", "prj_mbp")?,
            ))
        })
        .unwrap();
    assert_eq!(hub_bindings.len(), 1);
    assert_eq!(hub_bindings[0].node_id.as_str(), "local");
    assert_eq!(
        hub_bindings[0].status,
        steve_types::ProjectNodeBindingStatus::Active
    );
    assert_eq!(
        hub_bindings[0].mode,
        steve_types::ProjectNodeBindingMode::Directory
    );
    assert_eq!(hub_bindings[0].path.as_deref(), Some("/repo/hub"));
    assert_eq!(
        hub_bindings[0].access_status,
        steve_types::ProjectNodeAccessStatus::Unknown
    );
    assert_eq!(mbp_bindings.len(), 1);
    assert_eq!(mbp_bindings[0].node_id.as_str(), "nod_mbp");
    assert_eq!(mbp_bindings[0].path.as_deref(), Some("/srv/work/repo"));
}

#[test]
fn migration_157_enforces_project_node_binding_mode_path_check() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("v156.sqlite3");
    {
        let c = Connection::open(&path).unwrap();
        c.execute_batch(
            "CREATE TABLE schema_version (v INTEGER NOT NULL);
             CREATE TABLE schema_compat (min_reader INTEGER NOT NULL);
             INSERT INTO schema_version VALUES (156);
             INSERT INTO schema_compat VALUES (156);",
        )
        .unwrap();
        for (i, m) in db::MIGRATIONS[..156].iter().enumerate() {
            if i == 119 || i == 135 || i == 137 {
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
            if i == 121 {
                let phase: bool = c
                    .query_row(
                        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('items') WHERE name = 'phase')",
                        [],
                        |r| r.get(0),
                    )
                    .unwrap();
                if !phase {
                    c.execute_batch(db::ITEM_LIFECYCLE).unwrap();
                }
            }
            c.execute_batch(m).unwrap();
        }
        c.execute_batch(
            "INSERT INTO workspaces(id,name,created) VALUES('default','Personal',1);
             INSERT INTO projects(id,workspace_id,name,description,device_id,path,kind,worktree,default_bot,release,archived,created,updated,remote_url)
               VALUES('prj_1','default','Core','','hub','/repo/core','git',1,NULL,NULL,0,10,20,'https://example.com/core.git');
             -- Valid directory binding (kept as-is)
             INSERT INTO project_node_bindings(project_id,workspace_id,node_id,status,mode,path,access_status,created,updated)
               VALUES('prj_1','default','local','active','directory','/repo/core','unknown',10,20);
             -- Malformed directory binding with empty path (dropped during rebuild)
             INSERT INTO project_node_bindings(project_id,workspace_id,node_id,status,mode,path,access_status,created,updated)
               VALUES('prj_1','default','nod_bad_dir','active','directory','','unknown',10,20);
             -- Malformed remote_git binding with stray path (normalized to NULL)
             INSERT INTO project_node_bindings(project_id,workspace_id,node_id,status,mode,path,access_status,created,updated)
               VALUES('prj_1','default','nod_git','active','remote_git','/stray','unknown',10,20);",
        )
        .unwrap();
    }
    let s = Store::open(&path, NoPublisher).unwrap();
    assert_eq!(schema_of(&path), schema_of(fresh().store.path()));
    let bindings = s
        .read::<_, steve_store::StoreError>(|r| {
            steve_store::projects::bindings(r, "default", "prj_1")
        })
        .unwrap();
    assert_eq!(bindings.len(), 2);
    assert_eq!(bindings[0].node_id.as_str(), "local");
    assert_eq!(bindings[0].path.as_deref(), Some("/repo/core"));
    assert_eq!(bindings[1].node_id.as_str(), "nod_git");
    assert_eq!(
        bindings[1].mode,
        steve_types::ProjectNodeBindingMode::RemoteGit
    );
    assert_eq!(bindings[1].path, None);

    // CHECK constraint rejects subsequent invalid rows and foreign keys remain intact.
    s.fixture_write(|c| {
        let fk_violations: i64 = c.query_row("SELECT COUNT(*) FROM pragma_foreign_key_check", [], |r| r.get(0))?;
        assert_eq!(fk_violations, 0);
        assert!(
            c.execute(
                "INSERT INTO project_node_bindings(project_id,workspace_id,node_id,status,mode,path,access_status,created,updated)
                 VALUES('prj_1','default','nod_x','active','directory',NULL,'unknown',1,1)",
                [],
            )
            .is_err()
        );
        assert!(
            c.execute(
                "INSERT INTO project_node_bindings(project_id,workspace_id,node_id,status,mode,path,access_status,created,updated)
                 VALUES('prj_1','default','nod_x','active','directory','','unknown',1,1)",
                [],
            )
            .is_err()
        );
        assert!(
            c.execute(
                "INSERT INTO project_node_bindings(project_id,workspace_id,node_id,status,mode,path,access_status,created,updated)
                 VALUES('prj_1','default','nod_x','active','remote_git','/not-allowed','unknown',1,1)",
                [],
            )
            .is_err()
        );
        Ok(())
    })
    .unwrap();
}

fn open_pre_thread_routing(path: &std::path::Path) -> (Connection, usize) {
    let before = db::MIGRATIONS
        .iter()
        .position(|sql| sql.contains("ALTER TABLE thread_reply_tasks ADD COLUMN refs_json"))
        .expect("thread-routing migration registered in db::MIGRATIONS");
    let c = Connection::open(path).unwrap();
    c.execute_batch(&format!(
        "CREATE TABLE schema_version (v INTEGER NOT NULL);
         CREATE TABLE schema_compat (min_reader INTEGER NOT NULL);
         INSERT INTO schema_version VALUES ({before});
         INSERT INTO schema_compat VALUES ({before});",
    ))
    .unwrap();
    for (i, m) in db::MIGRATIONS[..before].iter().enumerate() {
        if i == 119 || i == 135 || i == 137 {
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
        if i == 121 {
            let phase: bool = c
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM pragma_table_info('items') WHERE name = 'phase')",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            if !phase {
                c.execute_batch(db::ITEM_LIFECYCLE).unwrap();
            }
        }
        c.execute_batch(m).unwrap();
    }
    (c, before)
}

#[test]
fn migration_189_backfills_session_cycles_with_same_ms_boundary_and_adds_relation_columns() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("steve.sqlite3");
    {
        let (c, _) = open_pre_thread_routing(&path);
        c.execute_batch(
            "INSERT OR IGNORE INTO workspaces(id,name,created) VALUES('default','Personal',1);
             -- Case 1: normal diff-ms close & reopen
             INSERT INTO items(id,workspace_id,no,kind,title,phase,cycle,revision,outcome,created,updated)
               VALUES('ST-1','default',1,'task','DiffMs','active',2,1,NULL,10,500);
             INSERT INTO item_cycles(item_id,cycle,revision,outcome,acceptance,reason,closed,source)
               VALUES('ST-1',1,1,'completed','owner','accepted',100,'steve');
             INSERT INTO sessions(id,workspace_id,item_id,no,harness,cwd,status,token_hash,created,updated)
               VALUES('ses_1_c1','default','ST-1',1,'claude-code','.','ended','h1',20,90),
                     ('ses_1_c2','default','ST-1',2,'claude-code','.','idle','h2',200,250);

             -- Case 2: same-ms close+reopen with earlier cycle 1 session at earlier ts
             INSERT INTO items(id,workspace_id,no,kind,title,phase,cycle,revision,outcome,created,updated)
               VALUES('ST-2','default',2,'task','SameMsReopen','active',2,1,NULL,10,500);
             INSERT INTO item_cycles(item_id,cycle,revision,outcome,acceptance,reason,closed,source)
               VALUES('ST-2',1,1,'completed','owner','accepted',100,'steve');
             INSERT INTO sessions(id,workspace_id,item_id,no,harness,cwd,status,token_hash,created,updated)
               VALUES('ses_2_c1','default','ST-2',1,'claude-code','.','ended','h3',50,100),
                     ('ses_2_c2','default','ST-2',2,'claude-code','.','idle','h4',100,100);

             -- Case 3: same-ms create+close+reopen (both c1 and c2 created at ts=300, closed at 300)
             INSERT INTO items(id,workspace_id,no,kind,title,phase,cycle,revision,outcome,created,updated)
               VALUES('ST-3','default',3,'task','SameMsBoth','active',2,1,NULL,300,300);
             INSERT INTO item_cycles(item_id,cycle,revision,outcome,acceptance,reason,closed,source)
               VALUES('ST-3',1,1,'completed','owner','accepted',300,'steve');
             INSERT INTO sessions(id,workspace_id,item_id,no,harness,cwd,status,token_hash,created,updated)
               VALUES('ses_3_c1','default','ST-3',1,'claude-code','.','ended','h5',300,300),
                     ('ses_3_c2','default','ST-3',2,'claude-code','.','idle','h6',300,300);

             -- Case 4: same-ms close WITHOUT reopen (items.cycle stays 1; session must clamp to 1)
             INSERT INTO items(id,workspace_id,no,kind,title,phase,cycle,revision,outcome,created,updated)
               VALUES('ST-4','default',4,'task','SameMsClosedNoReopen','closed',1,1,'completed',400,400);
             INSERT INTO item_cycles(item_id,cycle,revision,outcome,acceptance,reason,closed,source)
               VALUES('ST-4',1,1,'completed','owner','accepted',400,'steve');
             INSERT INTO sessions(id,workspace_id,item_id,no,harness,cwd,status,token_hash,created,updated)
               VALUES('ses_4_c1','default','ST-4',1,'claude-code','.','ended','h7',400,400);

             -- Case 5: cycle 1 had 0 sessions; cycle 2 opened & started session in same ms as cycle 1 close
             INSERT INTO items(id,workspace_id,no,kind,title,phase,cycle,revision,outcome,created,updated)
               VALUES('ST-5','default',5,'task','ZeroSessC1','active',2,1,NULL,500,500);
             INSERT INTO item_cycles(item_id,cycle,revision,outcome,acceptance,reason,closed,source)
               VALUES('ST-5',1,1,'completed','owner','accepted',500,'steve');
             INSERT INTO sessions(id,workspace_id,item_id,no,harness,cwd,status,token_hash,created,updated)
               VALUES('ses_5_c2','default','ST-5',1,'claude-code','.','idle','h8',500,500);

             -- Case 6: adhoc session without item
             INSERT INTO sessions(id,workspace_id,item_id,no,harness,cwd,status,token_hash,created,updated)
               VALUES('ses_adhoc','default',NULL,1,'claude-code','.','idle','h9',30,40);

             -- Case 7: cycle 1 had earlier session, second cycle-1 session created at ic1.closed (no cycle-2 session yet)
             INSERT INTO items(id,workspace_id,no,kind,title,phase,cycle,revision,outcome,created,updated)
               VALUES('ST-6','default',6,'task','SecondC1AtClose','active',2,1,NULL,10,500);
             INSERT INTO item_cycles(item_id,cycle,revision,outcome,acceptance,reason,closed,source)
               VALUES('ST-6',1,1,'completed','owner','accepted',100,'steve');
             INSERT INTO sessions(id,workspace_id,item_id,no,harness,cwd,status,token_hash,created,updated)
               VALUES('ses_6_c1a','default','ST-6',1,'claude-code','.','ended','h10',50,60),
                     ('ses_6_c1b','default','ST-6',2,'claude-code','.','ended','h11',100,100);",
        )
        .unwrap();
    }
    let s = Store::open(&path, NoPublisher).unwrap();
    assert_eq!(schema_of(&path), schema_of(fresh().store.path()));
    s.fixture_write(|c| {
        let cycle_of = |sid: &str| -> i64 {
            c.query_row("SELECT cycle FROM sessions WHERE id = ?", [sid], |r| {
                r.get(0)
            })
            .unwrap()
        };
        assert_eq!(cycle_of("ses_1_c1"), 1);
        assert_eq!(cycle_of("ses_1_c2"), 2);
        assert_eq!(cycle_of("ses_2_c1"), 1);
        assert_eq!(cycle_of("ses_2_c2"), 2);
        assert_eq!(cycle_of("ses_3_c1"), 1);
        assert_eq!(cycle_of("ses_3_c2"), 2);
        assert_eq!(cycle_of("ses_4_c1"), 1);
        assert_eq!(cycle_of("ses_5_c2"), 2);
        assert_eq!(cycle_of("ses_adhoc"), 1);
        assert_eq!(cycle_of("ses_6_c1a"), 1);
        assert_eq!(cycle_of("ses_6_c1b"), 1);
        let has_refs: bool = c.query_row(
            "SELECT EXISTS(SELECT 1 FROM pragma_table_info('thread_reply_tasks') WHERE name = 'refs_json')",
            [],
            |r| r.get(0),
        )?;
        let has_dep_reason: bool = c.query_row(
            "SELECT EXISTS(SELECT 1 FROM pragma_table_info('item_deps') WHERE name = 'reason')",
            [],
            |r| r.get(0),
        )?;
        let has_dep_source: bool = c.query_row(
            "SELECT EXISTS(SELECT 1 FROM pragma_table_info('item_deps') WHERE name = 'source')",
            [],
            |r| r.get(0),
        )?;
        assert!(has_refs && has_dep_reason && has_dep_source);
        Ok(())
    })
    .unwrap();
}

#[test]
fn migration_189_skips_orphan_session_without_null_constraint_error() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("orphan.sqlite3");
    let (c, before) = open_pre_thread_routing(&path);
    c.execute_batch(
        "INSERT OR IGNORE INTO workspaces(id,name,created) VALUES('default','Personal',1);
         PRAGMA foreign_keys = OFF;
         INSERT INTO item_cycles(item_id,cycle,revision,outcome,acceptance,reason,closed,source)
           VALUES('ST-ORPHAN',1,1,'completed','owner','accepted',100,'steve');
         INSERT INTO sessions(id,workspace_id,item_id,no,harness,cwd,status,token_hash,created,updated)
           VALUES('ses_orphan','default','ST-ORPHAN',1,'claude-code','.','ended','h12',200,250);",
    )
    .unwrap();
    c.execute_batch(db::MIGRATIONS[before]).unwrap();
    let cycle: i64 = c
        .query_row(
            "SELECT cycle FROM sessions WHERE id = 'ses_orphan'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(cycle, 1);
}
