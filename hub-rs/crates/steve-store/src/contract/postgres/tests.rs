use std::sync::{Arc, Mutex};

use rusqlite::{
    Connection,
    hooks::{AuthContext, Authorization},
};
use sea_query::{Expr, ExprTrait, Query, Values};
use serde_json::json;

use super::{Backend, Pg};
use crate::contract::{Q, audit};
use crate::views::Views;
use crate::{
    BusEvent, DecisionRows, EventSource, Fault, FaultNote, FnPublisher, Ingest, KeptFacts,
    MeterKey, NewDecision, R, Result, Store, StoreError, StreamKey, W, WorkspaceSettings,
    Workspaces, channel_write_policy as policy, stats_changed,
};

const MIGRATIONS: &[&str] = &[include_str!("001.sql"), include_str!("002.sql")];

fn migrate(db: &mut Pg) -> Result<()> {
    db.batch(
        "CREATE TABLE IF NOT EXISTS schema_version (version BIGINT NOT NULL);
              INSERT INTO schema_version SELECT 0 WHERE NOT EXISTS (SELECT 1 FROM schema_version);",
    )?;
    let mut version = 0;
    db.query(
        "SELECT version FROM schema_version",
        &Values(vec![]),
        &mut |row| {
            version = row.get::<i64>(0)?;
            Ok(())
        },
    )?;
    let current = usize::try_from(version)
        .ok()
        .filter(|n| *n <= MIGRATIONS.len())
        .ok_or_else(|| StoreError::Rejected(format!("unknown schema version {version}")))?;
    for (offset, migration) in MIGRATIONS[current..].iter().enumerate() {
        db.begin_write()?;
        let next = current + offset + 1;
        if let Err(err) = db.batch(migration).and_then(|_| {
            db.exec(
                "UPDATE schema_version SET version = $1",
                &Values(vec![(next as i64).into()]),
            )?;
            db.batch("COMMIT")
        }) {
            db.batch("ROLLBACK")?;
            return Err(err);
        }
    }
    Ok(())
}

struct Fixture {
    _directory: tempfile::TempDir,
    pg: Pg,
    schema: String,
    // Store owns the real staging machinery. SQL for these handles exclusively uses pg.
    events: Store,
    seen: Arc<Mutex<Vec<BusEvent>>>,
    no_sqlite: Connection,
}

impl Fixture {
    fn open(url: &str) -> Result<Self> {
        let directory = tempfile::tempdir().map_err(|e| StoreError::Storage(e.to_string()))?;
        let seen = Arc::new(Mutex::new(Vec::new()));
        let sink = seen.clone();
        let events = Store::open(
            directory.path().join("events.sqlite3"),
            FnPublisher(move |event| sink.lock().unwrap().push(event)),
        )?;
        let no_sqlite = Connection::open_in_memory()?;
        no_sqlite.authorizer(Some(|_: AuthContext<'_>| Authorization::Deny))?;
        let mut pg = Pg::connect(url)?;
        let schema = format!("contract_{}", uuid::Uuid::new_v4().simple());
        pg.batch(&format!(
            "CREATE SCHEMA {schema}; SET search_path TO {schema}"
        ))?;
        Ok(Self {
            _directory: directory,
            pg,
            schema,
            events,
            seen,
            no_sqlite,
        })
    }

    fn write<T>(&mut self, f: impl FnOnce(&mut W<'_>) -> Result<T>) -> Result<T> {
        self.events
            .root_on(&self.no_sqlite, &mut self.pg, |conn, db| {
                f(&mut W {
                    db,
                    conn,
                    store: &self.events,
                })
            })
    }

    fn read<T>(&mut self, f: impl FnOnce(&mut R<'_>) -> Result<T>) -> Result<T> {
        self.pg.begin_read()?;
        let result = f(&mut R {
            db: &mut self.pg,
            conn: &self.no_sqlite,
            windows: None,
        });
        self.pg
            .batch(if result.is_ok() { "COMMIT" } else { "ROLLBACK" })?;
        result
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = self.pg.batch("ROLLBACK");
        let dropped = self
            .pg
            .batch(&format!("DROP SCHEMA {} CASCADE", self.schema));
        if !std::thread::panicking() {
            dropped.expect("remove the contract test schema");
        }
    }
}

#[test]
#[ignore = "requires the isolated STEVE_TEST_POSTGRES_URL service"]
fn postgres_contract() -> Result<()> {
    let url = std::env::var("STEVE_TEST_POSTGRES_URL").expect("set the isolated PostgreSQL URL");
    let mut f = Fixture::open(&url)?;
    migrate(&mut f.pg)?;
    migrate(&mut f.pg)?;
    f.write(|w| {
        Workspaces(w).insert("w", "Workspace", 1)?;
        WorkspaceSettings(w).set("w", "locale", "en", 1)?;
        WorkspaceSettings(w).set("w", "locale", "zh", 2)?;
        w.db().batch(
            "INSERT INTO sessions (id, workspace_id) VALUES ('s', 'w');
             INSERT INTO runtime_attempts (attempt_id, state) VALUES ('a', 'running');
             INSERT INTO runtime_sessions (session_id, node_id) VALUES ('s', 'n');",
        )
    })?;
    let k = StreamKey {
        node: "n",
        stream: "turn",
        epoch: "e",
    };
    let meter = MeterKey {
        node: k.node,
        stream: k.stream,
        epoch: k.epoch,
        meter_epoch: "meter",
    };
    let facts = KeptFacts {
        tools: json!(["inspect"]),
        permissions: 4_000_000_000,
        model: None,
        cost: Some(1.25),
    };
    let source = EventSource {
        node: k.node,
        stream: k.stream,
        epoch: k.epoch,
        seq: 4_000_000_001,
        attempt: Some("a"),
    };
    let seen = f.seen.clone();
    let (seq, decision, expected_card) = f.write(|w| {
        assert_eq!(w.streams().open(k, Some("s"))?.applied, 0);
        w.streams().applied(k, source.seq)?;
        w.streams().applied(k, 1)?;
        assert!(w.streams().fault(k, Fault::Gap, FaultNote::default())?);
        w.attempts().keep_facts("a", &facts)?;
        w.attempts().touch("a", 3)?;
        w.cost_marks().raise(meter, 1.25)?;
        w.cost_marks().raise(meter, 0.5)?;
        w.runtime().seen_view("s", "n", "v1", Some("resume"))?;
        w.runtime().seen_view("s", "n", "v2", None)?;
        w.emit(stats_changed("before", None));
        let rejected = w.scope(|w| {
            w.emit(stats_changed("discarded", None));
            w.events().add_local("absent", "text", json!({}), 1)
        });
        assert!(
            matches!(rejected, Err(StoreError::Rejected(_))),
            "{rejected:?}"
        );
        let seq = w
            .events()
            .add(
                "s",
                "user",
                json!({"text":"kept", "steve_protocol_hash":"hash"}),
                Some(source),
                2,
            )?
            .expect("new event");
        assert_eq!(
            w.events().add("s", "user", json!({}), Some(source), 3)?,
            None
        );
        let expected_card = steve_types::build_template_card(&steve_types::TemplateCardInput {
            title: "确认执行测试操作？".into(),
            impact: "确认后将记录测试结果".into(),
            body: "- **范围**：Postgres contract 往返校验".into(),
            sources: vec![],
            options: vec![steve_types::CardOption {
                id: "yes".into(),
                label: "确认".into(),
                effect: "完成测试确认".into(),
                recommended: true,
            }],
            terms: vec![],
            allow_free_text: false,
            fallback_used: false,
        });
        let decision = DecisionRows(w).open(&NewDecision {
            workspace_id: "w".into(),
            kind: "confirm".into(),
            subject_type: "test".into(),
            subject_id: "subject".into(),
            options: Some(vec!["yes".into()]),
            card: Some(expected_card.clone()),
            ..Default::default()
        })?;
        assert!(DecisionRows(w).settle(
            &decision.id,
            &json!({"choice":"yes"}),
            crate::decision_repo::DecisionChange::Resolve,
            None
        )?);
        assert!(policy::record(
            w,
            policy::WriteRefusal {
                ws: "w",
                connection: "c",
                chat: Some("chat"),
                reason: "read-only",
                now: 4,
                memory_ms: 10,
            }
        )?);
        audit::record(
            w,
            "w",
            "test",
            "chan_message.send.failed",
            "message",
            &json!({"error":"refused"}),
        )?;
        audit::revise(
            w,
            "w",
            "chan_message",
            "message",
            1,
            &json!("before"),
            &json!("after"),
            "test",
        )?;
        assert!(seen.lock().unwrap().is_empty());
        Ok((seq, decision.id, expected_card))
    })?;
    assert_eq!(seen.lock().unwrap().len(), 4);
    f.read(|r| {
        assert_eq!(Workspaces(r).name("w")?.as_deref(), Some("Workspace"));
        assert_eq!(
            WorkspaceSettings(r).get("w", "locale")?.as_deref(),
            Some("zh")
        );
        let stream = r.streams().state(k)?.unwrap();
        assert!(stream.faulted);
        assert_eq!(stream.applied, source.seq);
        assert_eq!(r.attempts().facts("a")?, Some(facts));
        assert_eq!(r.cost_marks().mark(meter)?, Some(1.25));
        assert!(r.runtime().on_node("s", "n")?);
        let runtime: Option<(String, String, String)> = r.one(
            Query::select()
                .columns(["node_revision", "node_resume", "node_views"])
                .from("runtime_sessions")
                .and_where(Expr::col("session_id").eq("s")),
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )?;
        let (rev, resume, views) = runtime.unwrap();
        assert_eq!(rev, "v2");
        assert_eq!(resume, "resume");
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&views)?,
            json!(["v1", "v2"])
        );
        assert_eq!(
            r.events().latest_protocol_hash("s")?.as_deref(),
            Some("hash")
        );
        assert_eq!(r.events().latest_input_seq("s")?, Some(seq));
        assert!(r.transcript().exists("w", "s")?);
        assert_eq!(r.transcript().marks("s", 1)?.marks, [seq]);
        let stored_decision = DecisionRows(r).get(&decision)?.unwrap();
        assert_eq!(stored_decision.result, json!({"choice":"yes"}));
        assert_eq!(stored_decision.card.as_ref(), Some(&expected_card));
        assert_eq!(
            policy::active(r, "c", "chat", 5)?.as_deref(),
            Some("read-only")
        );
        assert_eq!(
            audit::channel_send_error(r, "w", "message")?.as_deref(),
            Some("refused")
        );
        assert_eq!(audit::next_revision(r, "w", "chan_message", "message")?, 2);
        Ok(())
    })?;
    let aborted = f.write::<()>(|w| {
        WorkspaceSettings(w).set("w", "locale", "de", 5)?;
        w.emit(stats_changed("rolled-back", None));
        Err(StoreError::Conflict("abort".into()))
    });
    assert!(matches!(aborted, Err(StoreError::Conflict(_))));
    assert_eq!(seen.lock().unwrap().len(), 4);
    assert_eq!(
        f.read(|r| WorkspaceSettings(r).get("w", "locale"))?
            .as_deref(),
        Some("zh")
    );
    domain_round_trips(&mut f)?;
    f.pg.batch("UPDATE schema_version SET version = 9223372036854775807")?;
    assert!(matches!(migrate(&mut f.pg), Err(StoreError::Rejected(_))));
    Ok(())
}

fn domain_round_trips(f: &mut Fixture) -> Result<()> {
    use crate::calendar::CalendarRepo;
    use crate::contract::{FlowSources, SourceConfig, github::Repositories, mail};
    use crate::digest::{Briefings, NewBriefing};
    use crate::knowledge::Documents;
    use crate::statistics::Catalog;
    use crate::{node_directory, nodes::NewNode};

    let at = 4_000_000_200;
    let material = json!({"changes":["build"]});
    let types = json!({"mail.new":{"on":true}});
    let poll_state = json!({"after":at});
    let key = [7; 32];
    f.write(|w| {
        w.db().batch(
            "INSERT INTO connections (id, workspace_id) VALUES ('c','w');
             INSERT INTO gh_repos (id, workspace_id, ingest) VALUES ('gh','w','poll');
             INSERT INTO cal_calendars (id,workspace_id,connection_id,owner_user,ext_id,name,created,updated)
                 VALUES ('cal','w','c','user','ext','Calendar',0,0);",
        )?;
        node_directory::register_local(w, &NewNode {
            node_id: "n", name: "Node", pubkey: &key, fingerprint: "fp",
        }, "owner", at)?;
        let config = SourceConfig {
            connection: "c", ws: "w", paused: false, triage_bot: None, types: &types,
            scopes: &json!([]), cursor: None, now: at,
        };
        FlowSources(w).save(&config)?;
        FlowSources(w).save(&SourceConfig { paused: true, ..config })?;
        FlowSources(w).save_cursor("w", "c", "next", at)?;
        Repositories::new(w).set_poll_state("gh", &poll_state)?;
        mail::ensure_settings(w, "w", "c", at)?;
        let mut mail = mail::settings(w, "c")?.unwrap();
        mail.archive_on_done = true;
        mail::update_settings(w, "c", &mail, at)?;
        CalendarRepo::new(w).set_synced("cal", Some("next"), true, at)?;
        Briefings(w).insert(NewBriefing {
            ws: "w", owner: "user", day: "2026-11-23", schedule: "schedule", event: "event",
            material: &material, pushed: true, created: at,
        })?;
        Documents(w).set_mark("w", "cursor", "next", at)?;
        Catalog(w).record_ok("provider", at, Some("etag"), Some(2))?;
        Catalog(w).record_err("provider", at + 1, "unavailable")?;
        Ok(())
    })?;
    f.read(|r| {
        assert_eq!(node_directory::link_key(r, "n")?, Some(key.to_vec()));
        let source = FlowSources(r).get("w", "c")?.unwrap();
        assert!(source.paused);
        assert_eq!(source.types, types);
        assert_eq!(source.cursor.as_deref(), Some("next"));
        assert_eq!(FlowSources(r).revision("w", &["c".into()])?, 2);
        assert_eq!(
            Repositories::new(r).poll_target("gh")?.unwrap().state,
            poll_state
        );
        let mail = mail::settings(r, "c")?.unwrap();
        assert!(mail.archive_on_done);
        assert_eq!(mail.revision, 2);
        let cal = CalendarRepo::new(r).calendar("cal")?.unwrap();
        assert_eq!(cal.sync_cursor.as_deref(), Some("next"));
        assert_eq!(cal.full_at, Some(at));
        let briefing = Briefings(r).get("w", "user", "2026-11-23")?.unwrap();
        assert_eq!(briefing.material, material);
        assert!(briefing.pushed);
        assert_eq!(Documents(r).mark("w", "cursor")?.as_deref(), Some("next"));
        let prices = Catalog(r).state("provider")?;
        assert_eq!(prices.synced, Some(at));
        assert_eq!(prices.tried, Some(at + 1));
        assert_eq!(prices.etag.as_deref(), Some("etag"));
        assert_eq!(prices.error.as_deref(), Some("unavailable"));
        Ok(())
    })?;
    workflow_ledger_round_trip(f)?;
    stat_rebuilds_and_foreign_bot_round_trip(f)?;
    profile_round_trip(f)?;
    goals_round_trip(f)?;
    preauth_and_plugin_install_effects_round_trip(f)?;
    postgres_contract_conversation_scopes(f)?;
    Ok(())
}

fn workflow_ledger_round_trip(f: &mut Fixture) -> Result<()> {
    use crate::workflow_runs::{
        NewWfAttempt, NewWfCall, ReviewGateFailure, ReviewGateVerdict, WfAttemptStatus,
        WfChildOutcome, WorkflowRuns,
    };

    let (run_id, work_call_id, rev_call_id) = f.write(|w| {
        let run = WorkflowRuns(w).create_run(
            "w",
            "item-pg",
            1,
            1,
            "export default async () => 1",
            "sha1",
            None,
        )?;
        let (work_call, created) = WorkflowRuns(w).ensure_call(&NewWfCall {
            run_id: &run.id,
            workspace_id: "w",
            identity_hash: "h-work",
            phase: Some("impl"),
            title: Some("Implement"),
            prompt: "do work",
            options_canonical_json: "{}",
            schema_json: None,
            occurrence: 0,
            is_review: false,
            mutex_key: None,
        })?;
        assert!(created);
        WorkflowRuns(w).record_version_call(&run.id, 1, 0, &work_call.id, None)?;
        WorkflowRuns(w).create_attempt(&NewWfAttempt {
            call_id: &work_call.id,
            run_id: &run.id,
            parent_item_id: "item-pg",
            parent_cycle: 1,
            attempt_no: 1,
            child_item_id: Some("child-work"),
            bot_id: Some("bot-worker"),
            placement_id: None,
            harness: Some("claude-code"),
            model: Some("sonnet"),
            status: WfAttemptStatus::Dispatched,
            dispatched_at_revision: run.run_revision,
            error_code: None,
            error_message: None,
        })?;
        WorkflowRuns(w).stage_attempt_closing("child-work", 1, r#"{"done":true}"#, "[]")?;
        let fin = WorkflowRuns(w)
            .finalize_attempt("child-work", 1, WfChildOutcome::Completed, None, None)?
            .expect("finalized work");
        let (rev_call, _) = WorkflowRuns(w).ensure_call(&NewWfCall {
            run_id: &run.id,
            workspace_id: "w",
            identity_hash: "h-rev",
            phase: Some("review"),
            title: Some("Review"),
            prompt: "review work",
            options_canonical_json: r#"{"review":true}"#,
            schema_json: None,
            occurrence: 0,
            is_review: true,
            mutex_key: None,
        })?;
        WorkflowRuns(w).record_version_call(&run.id, 1, 1, &rev_call.id, None)?;
        WorkflowRuns(w).create_attempt(&NewWfAttempt {
            call_id: &rev_call.id,
            run_id: &run.id,
            parent_item_id: "item-pg",
            parent_cycle: 1,
            attempt_no: 1,
            child_item_id: Some("child-rev"),
            bot_id: Some("bot-reviewer"),
            placement_id: None,
            harness: Some("codex"),
            model: Some("o3"),
            status: WfAttemptStatus::Dispatched,
            dispatched_at_revision: fin.new_run_revision + 1,
            error_code: None,
            error_message: None,
        })?;
        WorkflowRuns(w).stage_attempt_closing("child-rev", 1, r#"{"approved":true}"#, "[]")?;
        WorkflowRuns(w).finalize_attempt("child-rev", 1, WfChildOutcome::Completed, None, None)?;
        Ok((run.id, work_call.id, rev_call.id))
    })?;

    f.read(|r| {
        assert_eq!(WorkflowRuns(r).count_cycle_attempts("item-pg", 1)?, 2);
        assert_eq!(WorkflowRuns(r).count_call_attempts(&work_call_id)?, 1);
        assert_eq!(
            WorkflowRuns(r).verify_independent_review(&run_id)?,
            ReviewGateVerdict::Verified {
                review_call_id: rev_call_id.clone()
            }
        );
        Ok(())
    })?;

    // Verify stale/same-bot checks fail cleanly on PG as well.
    let same_bot_run = f.write(|w| {
        let run = WorkflowRuns(w).create_run("w", "item-pg-2", 1, 1, "s", "sha2", None)?;
        let (wc, _) = WorkflowRuns(w).ensure_call(&NewWfCall {
            run_id: &run.id,
            workspace_id: "w",
            identity_hash: "hw",
            phase: None,
            title: None,
            prompt: "w",
            options_canonical_json: "{}",
            schema_json: None,
            occurrence: 0,
            is_review: false,
            mutex_key: None,
        })?;
        WorkflowRuns(w).create_attempt(&NewWfAttempt {
            call_id: &wc.id,
            run_id: &run.id,
            parent_item_id: "item-pg-2",
            parent_cycle: 1,
            attempt_no: 1,
            child_item_id: Some("c2-w"),
            bot_id: Some("bot-a"),
            placement_id: None,
            harness: None,
            model: None,
            status: WfAttemptStatus::Dispatched,
            dispatched_at_revision: 1,
            error_code: None,
            error_message: None,
        })?;
        WorkflowRuns(w).stage_attempt_closing("c2-w", 1, r#"{"ok":true}"#, "[]")?;
        let fin = WorkflowRuns(w)
            .finalize_attempt("c2-w", 1, WfChildOutcome::Completed, None, None)?
            .unwrap();
        let (rc, _) = WorkflowRuns(w).ensure_call(&NewWfCall {
            run_id: &run.id,
            workspace_id: "w",
            identity_hash: "hr",
            phase: None,
            title: None,
            prompt: "r",
            options_canonical_json: r#"{"review":true}"#,
            schema_json: None,
            occurrence: 0,
            is_review: true,
            mutex_key: None,
        })?;
        WorkflowRuns(w).create_attempt(&NewWfAttempt {
            call_id: &rc.id,
            run_id: &run.id,
            parent_item_id: "item-pg-2",
            parent_cycle: 1,
            attempt_no: 1,
            child_item_id: Some("c2-r"),
            bot_id: Some("bot-a"),
            placement_id: None,
            harness: None,
            model: None,
            status: WfAttemptStatus::Dispatched,
            dispatched_at_revision: fin.new_run_revision + 1,
            error_code: None,
            error_message: None,
        })?;
        WorkflowRuns(w).stage_attempt_closing("c2-r", 1, r#"{"approved":true}"#, "[]")?;
        WorkflowRuns(w).finalize_attempt("c2-r", 1, WfChildOutcome::Completed, None, None)?;
        Ok(run.id)
    })?;
    f.read(|r| {
        assert_eq!(
            WorkflowRuns(r).verify_independent_review(&same_bot_run)?,
            ReviewGateVerdict::Blocked {
                reason: ReviewGateFailure::SameBotAsWorker {
                    bot_id: "bot-a".into()
                }
            }
        );
        Ok(())
    })?;

    // Verify parent item's assigned Bot (`items.bot_id`) is excluded on PG as well.
    let parent_bot_run = f.write(|w| {
        w.db().batch(
            "INSERT INTO items (id, workspace_id, bot_id) VALUES ('item-pg-parent', 'w', 'bot-parent');",
        )?;
        let run =
            WorkflowRuns(w).create_run("w", "item-pg-parent", 1, 1, "s", "sha3", None)?;
        let (wc, _) = WorkflowRuns(w).ensure_call(&NewWfCall {
            run_id: &run.id,
            workspace_id: "w",
            identity_hash: "hw-p",
            phase: None,
            title: None,
            prompt: "w",
            options_canonical_json: "{}",
            schema_json: None,
            occurrence: 0,
            is_review: false,
            mutex_key: None,
        })?;
        WorkflowRuns(w).create_attempt(&NewWfAttempt {
            call_id: &wc.id,
            run_id: &run.id,
            parent_item_id: "item-pg-parent",
            parent_cycle: 1,
            attempt_no: 1,
            child_item_id: Some("cp-w"),
            bot_id: Some("bot-w"),
            placement_id: None,
            harness: None,
            model: None,
            status: WfAttemptStatus::Dispatched,
            dispatched_at_revision: 1,
            error_code: None,
            error_message: None,
        })?;
        WorkflowRuns(w).stage_attempt_closing("cp-w", 1, r#"{"ok":true}"#, "[]")?;
        let fin = WorkflowRuns(w)
            .finalize_attempt("cp-w", 1, WfChildOutcome::Completed, None, None)?
            .unwrap();
        let (rc, _) = WorkflowRuns(w).ensure_call(&NewWfCall {
            run_id: &run.id,
            workspace_id: "w",
            identity_hash: "hr-p",
            phase: None,
            title: None,
            prompt: "r",
            options_canonical_json: r#"{"review":true}"#,
            schema_json: None,
            occurrence: 0,
            is_review: true,
            mutex_key: None,
        })?;
        WorkflowRuns(w).create_attempt(&NewWfAttempt {
            call_id: &rc.id,
            run_id: &run.id,
            parent_item_id: "item-pg-parent",
            parent_cycle: 1,
            attempt_no: 1,
            child_item_id: Some("cp-r"),
            bot_id: Some("bot-parent"),
            placement_id: None,
            harness: None,
            model: None,
            status: WfAttemptStatus::Dispatched,
            dispatched_at_revision: fin.new_run_revision + 1,
            error_code: None,
            error_message: None,
        })?;
        WorkflowRuns(w).stage_attempt_closing("cp-r", 1, r#"{"approved":true}"#, "[]")?;
        WorkflowRuns(w).finalize_attempt("cp-r", 1, WfChildOutcome::Completed, None, None)?;
        Ok(run.id)
    })?;
    f.read(|r| {
        assert_eq!(
            WorkflowRuns(r).independent_review_excluded_bots("item-pg-parent", 1)?,
            vec!["bot-parent".to_string(), "bot-w".to_string()]
        );
        assert_eq!(
            WorkflowRuns(r).verify_independent_review(&parent_bot_run)?,
            ReviewGateVerdict::Blocked {
                reason: ReviewGateFailure::SameBotAsWorker {
                    bot_id: "bot-parent".into()
                }
            }
        );
        Ok(())
    })?;

    // Verify dedicated wf_deferred_wakeups table round-trip & clear on PG.
    let wakeup = crate::workflow_runs::DeferredWfWakeup {
        timeline_note: "脚本工作流已完成".into(),
        prompt: "workflow completed".into(),
    };
    f.write(|w| WorkflowRuns(w).stage_deferred_wakeup("item-pg-parent", 1, &wakeup))?;
    f.read(|r| {
        assert!(WorkflowRuns(r).has_deferred_wakeup("item-pg-parent", 1)?);
        assert!(!WorkflowRuns(r).has_deferred_wakeup("item-pg-parent", 2)?);
        Ok(())
    })?;
    assert_eq!(
        f.write(|w| WorkflowRuns(w).take_deferred_wakeup("item-pg-parent", 1))?,
        Some(wakeup.clone())
    );
    f.read(|r| {
        assert!(!WorkflowRuns(r).has_deferred_wakeup("item-pg-parent", 1)?);
        Ok(())
    })?;
    f.write(|w| WorkflowRuns(w).stage_deferred_wakeup("item-pg-parent", 1, &wakeup))?;
    assert!(f.write(|w| WorkflowRuns(w).clear_deferred_wakeup("item-pg-parent", 1))?);
    assert!(!f.write(|w| WorkflowRuns(w).clear_deferred_wakeup("item-pg-parent", 1))?);
    Ok(())
}

#[test]
#[ignore = "requires an isolated PostgreSQL server"]
fn postgres_contract_backup_policy() -> Result<()> {
    use crate::backup_policy::{DailySettings, daily, set_daily};
    let url = std::env::var("STEVE_TEST_POSTGRES_URL").expect("isolated PostgreSQL URL");
    let mut f = Fixture::open(&url)?;
    migrate(&mut f.pg)?;
    f.write(|w| {
        w.db()
            .batch("INSERT INTO workspaces (id, name, created) VALUES ('default','Default',0)")
    })?;
    assert_eq!(f.read(|r| daily(r))?, DailySettings::default());
    let policy = DailySettings {
        enabled: false,
        keep_days: 19,
    };
    f.write(|w| set_daily(w, policy, "owner"))?;
    assert_eq!(f.read(|r| daily(r))?, policy);
    let updated = DailySettings {
        enabled: true,
        ..policy
    };
    f.write(|w| set_daily(w, updated, "owner"))?;
    assert_eq!(f.read(|r| daily(r))?, updated);
    Ok(())
}

const FOREIGN_BOT_AND_ADAPTER_SEED_SQL: &str = "
    INSERT INTO parties (id, workspace_id, type, contact_kind) VALUES
        ('p-human', 'w', 'person', NULL),
        ('p-sender', 'w', 'person', NULL),
        ('p-own-ok', 'w', 'person', NULL),
        ('p-own-err', 'w', 'person', NULL),
        ('p-ext-kind', 'w', 'person', NULL),
        ('p-ext-contact', 'w', 'person', 'bot'),
        ('p-ext-type', 'w', 'bot', NULL);
    INSERT INTO accounts (id, workspace_id, party_id, kind) VALUES
        ('a-human', 'w', 'p-human', 'personal'),
        ('a-sender-bot', 'w', 'p-sender', 'app_bot'),
        ('a-own-ok-bot', 'w', 'p-own-ok', 'app_bot'),
        ('a-own-err-bot', 'w', 'p-own-err', 'bot'),
        ('a-ext-kind', 'w', 'p-ext-kind', 'app_bot'),
        ('a-ext-contact', 'w', 'p-ext-contact', 'other'),
        ('a-ext-type', 'w', 'p-ext-type', 'other');
    INSERT INTO connections (id, workspace_id, account_id, status, adapter) VALUES
        ('conn-ok', 'w', 'a-own-ok-bot', 'ok', NULL),
        ('conn-err', 'w', 'a-own-err-bot', 'error', NULL),
        ('conn-gh-ok', 'w', NULL, 'ok', 'github'),
        ('conn-mail-revoked', 'w', NULL, 'revoked', 'gmail');
    INSERT INTO space_members (workspace_id, space_id, account_id, role, joined) VALUES
        ('w', 'sp-clean', 'a-human', 'member', 1),
        ('w', 'sp-clean', 'a-sender-bot', 'bot', 2),
        ('w', 'sp-clean', 'a-own-ok-bot', 'bot', 3),
        ('w', 'sp-err-conn', 'a-sender-bot', 'bot', 1),
        ('w', 'sp-err-conn', 'a-own-err-bot', 'bot', 2),
        ('w', 'sp-ext-kind', 'a-ext-kind', 'bot', 1),
        ('w', 'sp-ext-contact', 'a-ext-contact', 'member', 1),
        ('w', 'sp-ext-type', 'a-ext-type', 'member', 1);
";

fn stat_rebuilds_and_foreign_bot_round_trip(f: &mut Fixture) -> Result<()> {
    use crate::channel_spaces::members;
    use crate::statistics::StatRebuilds;

    f.read(|r| {
        assert!(!StatRebuilds(r).is_pending("w")?);
        assert!(StatRebuilds(r).pending()?.is_empty());
        Ok(())
    })?;
    f.write(|w| StatRebuilds(w).flag("w", "tz_change", 100))?;
    f.write(|w| StatRebuilds(w).flag("w", "tz_change_2", 200))?;
    f.read(|r| {
        assert!(StatRebuilds(r).is_pending("w")?);
        assert_eq!(StatRebuilds(r).pending()?, vec!["w".to_string()]);
        Ok(())
    })?;
    f.write(|w| StatRebuilds(w).clear("w"))?;
    f.read(|r| {
        assert!(!StatRebuilds(r).is_pending("w")?);
        assert!(StatRebuilds(r).pending()?.is_empty());
        Ok(())
    })?;

    f.write(|w| w.db().batch(FOREIGN_BOT_AND_ADAPTER_SEED_SQL))?;
    f.read(|r| {
        assert!(!members::has_foreign_bot(
            r,
            "w",
            "sp-clean",
            "a-sender-bot"
        )?);
        // Same members queried against another workspace do not match w's healthy connection.
        assert!(members::has_foreign_bot(
            r,
            "w-other",
            "sp-clean",
            "a-sender-bot"
        )?);
        assert!(members::has_foreign_bot(
            r,
            "w",
            "sp-err-conn",
            "a-sender-bot"
        )?);
        assert!(members::has_foreign_bot(
            r,
            "w",
            "sp-ext-kind",
            "a-sender-bot"
        )?);
        assert!(members::has_foreign_bot(
            r,
            "w",
            "sp-ext-contact",
            "a-sender-bot"
        )?);
        assert!(members::has_foreign_bot(
            r,
            "w",
            "sp-ext-type",
            "a-sender-bot"
        )?);
        let mut conns = super::super::connections::Connections::new(r);
        assert!(!conns.has_active_adapter("w", &[])?);
        assert!(conns.has_active_adapter("w", &["github"])?);
        assert!(!conns.has_active_adapter("w", &["gmail"])?);
        assert!(conns.has_active_adapter("w", &["gmail", "github"])?);
        assert!(!conns.has_active_adapter("w-other", &["github"])?);
        Ok(())
    })
}

#[test]
fn postgres_queries_avoid_untyped_select_literals() -> Result<()> {
    use super::super::backend::Dialect;
    use crate::statistics::StatRebuilds;

    let (pending_sql, pending_values) =
        Dialect::Postgres.render(&crate::statistics::is_pending_query("w"))?;
    assert!(
        pending_sql.contains(r#"SELECT 1 FROM "stat_rebuild_pending""#),
        "expected literal 1 in StatRebuilds::is_pending SQL: {pending_sql}"
    );
    assert!(
        !pending_sql.contains("SELECT $"),
        "StatRebuilds::is_pending must not bind SELECT parameter on PG: {pending_sql}"
    );
    assert_eq!(pending_values.0.len(), 1);
    assert!(matches!(pending_values.0[0], sea_query::Value::String(_)));
    for value in &pending_values.0 {
        super::Param::try_from(value)?;
    }

    let (bot_sql, bot_values) = Dialect::Postgres.render(
        &crate::channel_spaces::members::has_foreign_bot_query("w", "sp", "a-sender"),
    )?;
    assert!(
        bot_sql.contains(r#"EXISTS(SELECT 1 FROM "connections""#),
        "expected literal 1 inside EXISTS subquery in has_foreign_bot SQL: {bot_sql}"
    );
    assert!(
        !bot_sql.contains("SELECT $"),
        "has_foreign_bot must not bind SELECT parameter on PG: {bot_sql}"
    );
    assert_eq!(bot_values.0.len(), 9);
    assert_eq!(bot_values.0[8], sea_query::Value::BigInt(Some(1)));
    for value in &bot_values.0 {
        super::Param::try_from(value)?;
    }

    let (adapter_sql, adapter_values) = Dialect::Postgres.render(
        &super::super::connections::has_active_adapter_query("w", &["github", "gmail"]),
    )?;
    assert!(
        adapter_sql.contains(r#"SELECT 1 FROM "connections""#),
        "expected literal 1 in Connections::has_active_adapter SQL: {adapter_sql}"
    );
    assert!(
        !adapter_sql.contains("SELECT $"),
        "Connections::has_active_adapter must not bind SELECT parameter on PG: {adapter_sql}"
    );
    assert_eq!(adapter_values.0.len(), 5);
    assert_eq!(adapter_values.0[4], sea_query::Value::BigInt(Some(1)));
    for value in &adapter_values.0 {
        super::Param::try_from(value)?;
    }

    let (recent_tasks_sql, recent_tasks_values) = Dialect::Postgres.render(
        &crate::conversation_scopes::list_recent_tasks_by_scope_query("a".repeat(64).as_str(), 20),
    )?;
    assert!(
        recent_tasks_sql.contains("THEN 0 ELSE 1 END"),
        "expected literal 0 and 1 in list_recent_tasks_by_scope CASE on PG: {recent_tasks_sql}"
    );
    assert!(
        !recent_tasks_sql.contains("THEN $") && !recent_tasks_sql.contains("ELSE $"),
        "list_recent_tasks_by_scope must not bind untyped CASE literals on PG: {recent_tasks_sql}"
    );
    assert_eq!(recent_tasks_values.0.len(), 3);
    for value in &recent_tasks_values.0 {
        super::Param::try_from(value)?;
    }

    let (task_by_sess_sql, task_by_sess_values) = Dialect::Postgres
        .render(&crate::conversation_scopes::get_latest_task_by_session_query("w", "sess_1"))?;
    assert!(
        !task_by_sess_sql.contains("SELECT $"),
        "get_latest_task_by_session must not bind untyped SELECT literal on PG: {task_by_sess_sql}"
    );
    for value in &task_by_sess_values.0 {
        super::Param::try_from(value)?;
    }

    let (prior_turns_sql, prior_turns_values) = Dialect::Postgres.render(
        &crate::conversation_scopes::list_prior_turns_in_generation_query(
            "w",
            "a".repeat(64).as_str(),
            0,
            5,
            12,
        ),
    )?;
    assert!(
        !prior_turns_sql.contains("SELECT $"),
        "list_prior_turns_in_generation must not bind untyped SELECT literal on PG: {prior_turns_sql}"
    );
    for value in &prior_turns_values.0 {
        super::Param::try_from(value)?;
    }

    let dir = tempfile::tempdir().map_err(|e| StoreError::Storage(e.to_string()))?;
    let store = Store::open(dir.path().join("store.sqlite3"), FnPublisher(|_| {}))?;
    store.write(|w| Workspaces(w).insert("w", "Workspace", 1))?;
    assert!(!store.read(|r| StatRebuilds(r).is_pending("w"))?);
    store.write(|w| StatRebuilds(w).flag("w", "tz_change", 10))?;
    assert!(store.read(|r| StatRebuilds(r).is_pending("w"))?);
    store.write(|w| StatRebuilds(w).clear("w"))?;
    assert!(!store.read(|r| StatRebuilds(r).is_pending("w"))?);

    let check_conn =
        Connection::open_in_memory().map_err(|e| StoreError::Storage(e.to_string()))?;
    check_conn
        .execute_batch("PRAGMA foreign_keys = ON;")
        .map_err(|e| StoreError::Storage(e.to_string()))?;
    let schema_001 =
        include_str!("001.sql").replace("BIGINT GENERATED BY DEFAULT AS IDENTITY", "INTEGER");
    check_conn
        .execute_batch(&schema_001)
        .map_err(|e| StoreError::Storage(e.to_string()))?;
    check_conn
        .execute_batch(
            "INSERT INTO workspaces (id, name, created) VALUES ('w', 'Workspace', 1);
             INSERT INTO connections (id, workspace_id) VALUES ('c', 'w');",
        )
        .map_err(|e| StoreError::Storage(e.to_string()))?;
    check_conn
        .execute_batch(FOREIGN_BOT_AND_ADAPTER_SEED_SQL)
        .map_err(|e| StoreError::Storage(e.to_string()))?;
    for (table, expected) in [
        ("parties", 7_i64),
        ("accounts", 7_i64),
        ("connections", 5_i64),
        ("space_members", 8_i64),
    ] {
        let count: i64 = check_conn
            .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
                row.get(0)
            })
            .map_err(|e| StoreError::Storage(e.to_string()))?;
        assert_eq!(count, expected, "unexpected row count in {table}");
    }
    let ext_type_row: (String, String, Option<String>) = check_conn
        .query_row(
            "SELECT workspace_id, type, contact_kind FROM parties WHERE id = 'p-ext-type'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .map_err(|e| StoreError::Storage(e.to_string()))?;
    assert_eq!(ext_type_row, ("w".to_string(), "bot".to_string(), None));

    // Verify Postgres 001.sql `profile_facts` and `profile_source_exclusions` conflict/constraint paths.
    check_conn
        .execute(
            "INSERT INTO profile_facts (workspace_id, user_id, field, origin_class, value_json, computed_at, sample_days, updated_at)
             VALUES ('w', 'u1', 'online_hours', 'computed', '{\"total_active_days\":5}', 1000, 5, 1000)",
            [],
        )
        .map_err(|e| StoreError::Storage(e.to_string()))?;
    check_conn
        .execute(
            "INSERT INTO profile_facts (workspace_id, user_id, field, origin_class, value_json, computed_at, sample_days, updated_at)
             VALUES ('w', 'u1', 'online_hours', 'owner_explicit', '{\"total_active_days\":0}', 2000, 0, 2000)
             ON CONFLICT (workspace_id, user_id, field) DO UPDATE SET
               origin_class = excluded.origin_class,
               value_json = excluded.value_json,
               computed_at = excluded.computed_at,
               sample_days = excluded.sample_days,
               updated_at = excluded.updated_at",
            [],
        )
        .map_err(|e| StoreError::Storage(e.to_string()))?;
    let (oh_origin, oh_updated): (String, i64) = check_conn
        .query_row(
            "SELECT origin_class, updated_at FROM profile_facts WHERE workspace_id = 'w' AND user_id = 'u1' AND field = 'online_hours'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .map_err(|e| StoreError::Storage(e.to_string()))?;
    assert_eq!(oh_origin, "owner_explicit");
    assert_eq!(oh_updated, 2000);
    check_conn
        .execute(
            "INSERT INTO profile_source_exclusions (workspace_id, user_id, source_kind, source_id, created_at)
             VALUES ('w', 'u1', 'channel_space', 'sp_1', 1000)
             ON CONFLICT (workspace_id, user_id, source_kind, source_id) DO NOTHING",
            [],
        )
        .map_err(|e| StoreError::Storage(e.to_string()))?;
    check_conn
        .execute(
            "INSERT INTO profile_source_exclusions (workspace_id, user_id, source_kind, source_id, created_at)
             VALUES ('w', 'u1', 'channel_space', 'sp_1', 2000)
             ON CONFLICT (workspace_id, user_id, source_kind, source_id) DO NOTHING",
            [],
        )
        .map_err(|e| StoreError::Storage(e.to_string()))?;
    let excl_count: i64 = check_conn
        .query_row(
            "SELECT COUNT(*) FROM profile_source_exclusions WHERE workspace_id = 'w' AND user_id = 'u1'",
            [],
            |row| row.get(0),
        )
        .map_err(|e| StoreError::Storage(e.to_string()))?;
    assert_eq!(excl_count, 1);

    // Verify PostgreSQL dialect rendering for row-level `FOR NO KEY UPDATE` locking and atomic `record_turn_send`.
    let scope_h = "a".repeat(64);
    let (ws_lock_sql, ws_lock_vals) = Dialect::Postgres.render(
        &super::super::lock_row_exclusive_query("workspaces", None, "id", "w"),
    )?;
    assert_eq!(
        ws_lock_sql,
        r#"SELECT "id" FROM "workspaces" WHERE "id" = $1 FOR NO KEY UPDATE"#
    );
    assert_eq!(ws_lock_vals.0.len(), 1);
    for value in &ws_lock_vals.0 {
        super::Param::try_from(value)?;
    }
    let (scope_lock_sql, scope_lock_vals) =
        Dialect::Postgres.render(&super::super::lock_row_exclusive_query(
            "conversation_scopes",
            Some(("workspace_id", "w")),
            "scope_hash",
            &scope_h,
        ))?;
    assert_eq!(
        scope_lock_sql,
        r#"SELECT "scope_hash" FROM "conversation_scopes" WHERE "workspace_id" = $1 AND "scope_hash" = $2 FOR NO KEY UPDATE"#
    );
    assert_eq!(scope_lock_vals.0.len(), 2);
    for value in &scope_lock_vals.0 {
        super::Param::try_from(value)?;
    }
    for (is_milestone, is_final, ts) in [(true, false, None), (false, true, Some(42_i64))] {
        let (send_sql, send_vals) =
            Dialect::Postgres.render(&crate::conversation_scopes::record_turn_send_query(
                "w",
                "cst_pg",
                1,
                is_milestone,
                is_final,
                ts,
            ))?;
        assert!(
            !send_sql.contains("SELECT $"),
            "untyped SELECT literal: {send_sql}"
        );
        for value in &send_vals.0 {
            super::Param::try_from(value)?;
        }
    }

    // Verify Postgres 001.sql portable LIKE CHECK constraints on `conversation_scopes.suffix`
    // and `conversation_scope_tasks.workspace_key`.
    check_conn
        .execute(
            "INSERT INTO items (id, workspace_id) VALUES ('it_cs_1', 'w')",
            [],
        )
        .map_err(|e| StoreError::Storage(e.to_string()))?;
    for bad_suffix in [
        "2-550e8400-e29b-41d4-a716-446655440000",
        "1-",
        "1-   ",
        "not-prefixed",
    ] {
        let res = check_conn.execute(
            "INSERT INTO conversation_scopes (
                scope_hash, workspace_id, surface, container_id, scope_kind, scope_key,
                owner_user_id, generation, suffix, last_activity_at, created_at, updated_at
             ) VALUES (?1, 'w', 'web', 'steve', 'topic', 'bad_sfx', 'u1', 1, ?2, 1, 1, 1)",
            rusqlite::params![scope_h, bad_suffix],
        );
        assert!(
            res.is_err(),
            "001.sql must reject invalid generation=1 suffix {bad_suffix:?}"
        );
    }
    check_conn
        .execute(
            "INSERT INTO conversation_scopes (
                scope_hash, workspace_id, surface, container_id, scope_kind, scope_key,
                owner_user_id, generation, suffix, last_activity_at, created_at, updated_at
             ) VALUES (?1, 'w', 'web', 'steve', 'topic', 'ok_sfx', 'u1', 1, '1-550e8400-e29b-41d4-a716-446655440000', 1, 1, 1)",
            rusqlite::params![scope_h],
        )
        .map_err(|e| StoreError::Storage(e.to_string()))?;
    for bad_wk in ["nocolon", ":/repo/a", "nod_1:"] {
        let res = check_conn.execute(
            "INSERT INTO conversation_scope_tasks (
                id, scope_hash, generation, task_kind, item_id, ref_code, origin,
                workspace_key, trigger_message_id, created_at, updated_at
             ) VALUES ('csk_bad', ?1, 1, 'item', 'it_cs_1', 'abcdef123456', 'auto', ?2, 'cm_1', 1, 1)",
            rusqlite::params![scope_h, bad_wk],
        );
        assert!(
            res.is_err(),
            "001.sql must reject invalid workspace_key {bad_wk:?}"
        );
    }

    // Verify Postgres 001.sql `projects` includes `build_artifact_paths` defaulting to '[]'.
    check_conn
        .execute(
            "INSERT INTO projects (id, workspace_id) VALUES ('prj_default', 'w')",
            [],
        )
        .map_err(|e| StoreError::Storage(e.to_string()))?;
    let default_paths: String = check_conn
        .query_row(
            "SELECT build_artifact_paths FROM projects WHERE id = 'prj_default'",
            [],
            |row| row.get(0),
        )
        .map_err(|e| StoreError::Storage(e.to_string()))?;
    assert_eq!(default_paths, "[]");
    check_conn
        .execute(
            "INSERT INTO projects (id, workspace_id, build_artifact_paths) VALUES ('prj_custom', 'w', '[\"dist\",\"out\"]')",
            [],
        )
        .map_err(|e| StoreError::Storage(e.to_string()))?;
    let custom_paths: String = check_conn
        .query_row(
            "SELECT build_artifact_paths FROM projects WHERE id = 'prj_custom'",
            [],
            |row| row.get(0),
        )
        .map_err(|e| StoreError::Storage(e.to_string()))?;
    assert_eq!(custom_paths, "[\"dist\",\"out\"]");
    Ok(())
}

fn profile_round_trip(f: &mut Fixture) -> Result<()> {
    use steve_types::{ProfileFactOrigin, ProfileSourceKind};

    use crate::profile::{ProfileFactKey, ProfileFactRow, ProfileFacts, ProfileSourceExclusions};

    let at = 4_000_000_300_i64;
    f.write(|w| {
        ProfileFacts(w).upsert(&ProfileFactRow {
            workspace_id: "w".into(),
            user_id: "user".into(),
            field: ProfileFactKey::OnlineHours,
            origin_class: ProfileFactOrigin::Computed,
            value_json: "{\"total_active_days\":12}".into(),
            computed_at: at,
            sample_days: 12,
            updated_at: at,
        })?;
        // Repeat upsert updates existing row cleanly on conflict.
        let changed = ProfileFacts(w).upsert_if_not_owner_explicit(&ProfileFactRow {
            workspace_id: "w".into(),
            user_id: "user".into(),
            field: ProfileFactKey::OnlineHours,
            origin_class: ProfileFactOrigin::Computed,
            value_json: "{\"total_active_days\":14}".into(),
            computed_at: at + 1000,
            sample_days: 14,
            updated_at: at + 1000,
        })?;
        assert!(changed);

        ProfileSourceExclusions(w).set_excluded(
            "w",
            "user",
            ProfileSourceKind::ChannelSpace,
            "sp_1",
            true,
            at,
        )?;
        // Repeat exclusion hits ON CONFLICT DO NOTHING without failing.
        ProfileSourceExclusions(w).set_excluded(
            "w",
            "user",
            ProfileSourceKind::ChannelSpace,
            "sp_1",
            true,
            at + 1000,
        )?;
        ProfileSourceExclusions(w).set_excluded(
            "w",
            "user",
            ProfileSourceKind::SteveChat,
            crate::profile::STEVE_CHAT_SOURCE_ID,
            true,
            at + 1000,
        )?;
        Ok(())
    })?;

    f.read(|r| {
        let row = ProfileFacts(r)
            .get("w", "user", ProfileFactKey::OnlineHours)?
            .expect("online_hours row");
        assert_eq!(row.sample_days, 14);
        assert_eq!(row.computed_at, at + 1000);
        let listed = ProfileFacts(r).list_for_user("w", "user")?;
        assert_eq!(listed.len(), 1);
        let excl = ProfileSourceExclusions(r).list_for_user("w", "user")?;
        assert_eq!(
            excl,
            vec![
                (ProfileSourceKind::ChannelSpace, "sp_1".into()),
                (
                    ProfileSourceKind::SteveChat,
                    crate::profile::STEVE_CHAT_SOURCE_ID.into()
                ),
            ]
        );
        Ok(())
    })?;

    f.write(|w| {
        assert!(ProfileFacts(w).delete("w", "user", ProfileFactKey::OnlineHours)?);
        ProfileSourceExclusions(w).set_excluded(
            "w",
            "user",
            ProfileSourceKind::ChannelSpace,
            "sp_1",
            false,
            at + 2000,
        )?;
        Ok(())
    })?;

    f.read(|r| {
        assert!(
            ProfileFacts(r)
                .get("w", "user", ProfileFactKey::OnlineHours)?
                .is_none()
        );
        let excl = ProfileSourceExclusions(r).list_for_user("w", "user")?;
        assert_eq!(
            excl,
            vec![(
                ProfileSourceKind::SteveChat,
                crate::profile::STEVE_CHAT_SOURCE_ID.into()
            )]
        );
        Ok(())
    })?;
    Ok(())
}

fn goals_round_trip(f: &mut Fixture) -> Result<()> {
    use crate::digest::{TodoFields, TodoInput, Todos};
    use crate::goals::{
        GoalPendingTicks, GoalProposals, NewGoalProposal, maybe_emit_decision_watch,
    };

    let at = 4_000_000_400_i64;
    let (goal_id, step_id, prop_id, dec_id) = f.write(|w| {
        let goal_id = Todos(w).insert(TodoInput {
            ws: "w",
            owner: "user",
            fields: &TodoFields {
                text: "PG Goal".into(),
                kind: "goal".into(),
                assignee: "steve".into(),
                ..Default::default()
            },
            origin: steve_types::TodoOrigin::requested_owner(),
            writer: "user",
            packet: None,
            inferred_kind: None,
            sync: Default::default(),
            now: at,
        })?;
        let step_id = Todos(w).insert(TodoInput {
            ws: "w",
            owner: "user",
            fields: &TodoFields {
                text: "PG Step".into(),
                kind: "todo".into(),
                assignee: "steve".into(),
                parent: Some(goal_id.clone()),
                ..Default::default()
            },
            origin: steve_types::TodoOrigin::derived(goal_id.clone()),
            writer: "steve",
            packet: None,
            inferred_kind: None,
            sync: Default::default(),
            now: at + 1,
        })?;
        let prop_id = GoalProposals(w).insert(&NewGoalProposal {
            ws: "w",
            owner: "user",
            text: "Proposed PG Goal",
            target_date: Some("2026-12-20"),
            matter_id: None,
            reason: Some("Detected repeat work"),
            now: at + 2,
        })?;
        let (dec, _) = DecisionRows(w).open_in(&NewDecision {
            workspace_id: "w".into(),
            kind: "propose".into(),
            subject_type: steve_types::GOAL_PROPOSAL_SUBJECT_TYPE.into(),
            subject_id: prop_id.clone(),
            question: "Create goal?".into(),
            options: Some(vec!["accept".into(), "dismiss".into()]),
            requested_by: "steve".into(),
            ..Default::default()
        })?;
        GoalProposals(w).set_decision(&prop_id, &dec.id, at + 3)?;
        assert!(Todos(w).add_wait(&step_id, "decision", &dec.id, at + 4)?);
        assert!(maybe_emit_decision_watch(w, "w", &dec.id, None, true)?);
        assert!(!GoalPendingTicks(w).upsert_coalesced(
            "w",
            &goal_id,
            "user",
            "step_ready",
            at + 5,
            60_000,
        )?);
        assert!(GoalPendingTicks(w).upsert_coalesced(
            "w",
            &goal_id,
            "user",
            "decision_opened",
            at + 10,
            60_000,
        )?);
        Ok((goal_id, step_id, prop_id, dec.id))
    })?;

    f.read(|r| {
        let gp = GoalProposals(r)
            .by_decision(&dec_id)?
            .expect("proposal by decision");
        assert_eq!(gp.id, prop_id);
        assert_eq!(gp.state, "open");
        assert_eq!(Todos(r).waits(&step_id)?.len(), 1);
        let due = GoalPendingTicks(r).due(at + 65_000, 10)?;
        assert_eq!(due.len(), 1);
        assert_eq!(due[0].goal_id, goal_id);
        assert_eq!(due[0].triggers, vec!["step_ready", "decision_opened"]);
        Ok(())
    })?;

    f.write(|w| {
        GoalProposals(w).mark_accepted(&prop_id, &goal_id, at + 20)?;
        GoalProposals(w).reopen(&prop_id, at + 21)?;
        GoalProposals(w).mark_rejected(&prop_id, at + 22)?;
        assert!(GoalPendingTicks(w).take("w", &goal_id)?.is_some());
        assert!(GoalPendingTicks(w).get("w", &goal_id)?.is_none());

        // Attention P3 (#1207): typed Inferred todo, StepWait::Source, settings, tombstone, ledger, review.
        let src = steve_types::SourceRef::GithubRepo {
            connection_id: "conn_gh_pg".into(),
            repo_id: "ghr_pg".into(),
            repo_full_name: "acme/pg".into(),
            event_type: "review_requested".into(),
        };
        let inf_id = Todos(w).insert(TodoInput {
            ws: "w",
            owner: "user",
            fields: &TodoFields {
                text: "Review PG PR".into(),
                kind: "todo".into(),
                ..Default::default()
            },
            origin: steve_types::TodoOrigin::inferred(src.clone()),
            writer: "source:conn_gh_pg",
            packet: None,
            inferred_kind: Some(steve_types::InferredTodoKind::ApprovalWaiting),
            sync: crate::digest::TodoSyncMeta {
                connection: Some("conn_gh_pg"),
                dedupe_key: Some("pr:pg:1"),
                candidate_type: Some("review_requested"),
                link: Some("https://github.com/acme/pg/pull/1"),
                link_label: Some("acme/pg#1"),
                closed_label: None,
                upstream_state: Some(steve_types::UpstreamState::Open),
                requester: Some("alice"),
            },
            now: at + 30,
        })?;
        assert!(Todos(w).add_wait(&step_id, "source", &serde_json::to_string(&src)?, at + 31)?);
        crate::attention_intake::upsert_type_setting(
            w,
            "w",
            "user",
            "github",
            "review_requested",
            true,
            false,
            at + 32,
        )?;
        crate::attention_intake::insert_tombstone(
            w,
            "w",
            "user",
            &src.scope_key(),
            "pr_assigned",
            at + 33,
        )?;
        crate::attention_intake::record_candidate(
            w,
            &crate::attention_intake::NewCandidateLog {
                ws: "w",
                owner: "user",
                source_id: "github",
                source_connection: "conn_gh_pg",
                source_kind: "github",
                source_label: "GitHub",
                scope_key: &src.scope_key(),
                candidate_type: "review_requested",
                kind: "owner_todo",
                dedupe_key: "pr:pg:1",
                title: "Review PG PR",
                link: Some("https://github.com/acme/pg/pull/1"),
                outcome: "created",
                reason: None,
                todo_id: Some(&inf_id),
                now: at + 34,
            },
        )?;
        assert_eq!(
            crate::attention_intake::mark_todo_acted(w, "w", &inf_id, at + 35)?,
            1
        );
        // Active capped dedupe, dismiss, retention prune, expired review state, and cooldown by updated_at.
        let capped_entry = crate::attention_intake::NewCandidateLog {
            ws: "w",
            owner: "user",
            source_id: "github",
            source_connection: "conn_gh_pg",
            source_kind: "github",
            source_label: "GitHub",
            scope_key: &src.scope_key(),
            candidate_type: "review_requested",
            kind: "owner_todo",
            dedupe_key: "pr:pg:capped",
            title: "Capped PG PR v1",
            link: Some("https://github.com/acme/pg/pull/2"),
            outcome: "capped",
            reason: None,
            todo_id: None,
            now: at + 36,
        };
        assert!(crate::attention_intake::upsert_active_capped(
            w,
            &capped_entry
        )?);
        assert!(!crate::attention_intake::upsert_active_capped(
            w,
            &crate::attention_intake::NewCandidateLog {
                title: "Capped PG PR v2",
                now: at + 37,
                ..capped_entry
            },
        )?);
        assert_eq!(
            crate::attention_intake::count_active_noted_for_connection(
                w,
                "w",
                "user",
                "conn_gh_pg",
            )?,
            1
        );
        assert_eq!(
            crate::attention_intake::list_noted_buckets(w, "w", "user")?.len(),
            1
        );
        // Pruning with limit 0 deletes nothing, and pruning never removes active undismissed capped rows.
        assert_eq!(
            crate::attention_intake::prune_candidate_log(w, "w", at + 100, 0)?,
            0
        );
        assert_eq!(
            crate::attention_intake::prune_candidate_log(w, "w", at + 100, 10)?,
            1
        );
        assert_eq!(
            crate::attention_intake::dismiss_capped_for_dedupe(
                w,
                "w",
                "user",
                "conn_gh_pg",
                "pr:pg:capped",
                at + 38,
            )?,
            1
        );
        crate::attention_intake::insert_type_review(
            w,
            &crate::attention_intake::NewTypeReview {
                id: "atr_pg_1",
                ws: "w",
                owner: "user",
                source_id: "github",
                candidate_type: "review_requested",
                decision_id: None,
                acted_count: 0,
                total_count: 5,
                window_start: at,
                now: at,
            },
        )?;
        assert!(crate::attention_intake::set_type_review_state(
            w,
            "w",
            "atr_pg_1",
            "expired",
            at + 1000,
        )?);
        assert!(crate::attention_intake::has_recent_or_open_review(
            w,
            "w",
            "user",
            "github",
            "review_requested",
            at + 500,
        )?);
        assert!(!crate::attention_intake::has_recent_or_open_review(
            w,
            "w",
            "user",
            "github",
            "review_requested",
            at + 1001,
        )?);
        // Indexed EXISTS query for open_asked_me_for_conv works identically on PostgreSQL.
        Todos(w).add_source(&inf_id, "space:pg_conv", "msg_pg_1")?;
        assert!(
            Todos(w)
                .open_asked_me_for_conv("w", "user", "space:pg_conv")?
                .is_empty()
        );
        Ok(())
    })?;
    Ok(())
}

#[test]
#[ignore = "requires an isolated PostgreSQL server"]
fn postgres_contract_proposals() -> Result<()> {
    use steve_types::{
        CreateProposalFilterRuleRequest, CreateProposalRequest, ProjectId, ProposalAuditAction,
        ProposalExternalProvider, ProposalExternalRemoteState, ProposalExternalSyncStatus,
        ProposalFilterRuleKind, ProposalIngestOutcome, ProposalSourceKind, ProposalStatus,
        ProposalWakeKind, ProposalWeeklyCapMode, UpdateProposalRequest,
        UpdateProposalSettingsRequest,
    };
    let url = std::env::var("STEVE_TEST_POSTGRES_URL").expect("isolated PostgreSQL URL");
    let mut f = Fixture::open(&url)?;
    migrate(&mut f.pg)?;
    f.write(|w| {
        w.db().batch(
            "INSERT INTO workspaces (id, name, created) VALUES ('default','Default',0);
             INSERT INTO projects (id, workspace_id, name, kind, path, archived, device_id)
             VALUES ('proj-pg', 'default', 'PG Project', 'general', '/tmp/pg', 0, 'hub');
             INSERT INTO items (id, workspace_id, bot_id, title)
             VALUES ('ST-PG', 'default', 'bot-1', 'PG parent');
             INSERT INTO chan_messages (id, workspace_id, space_id, direction, sender_party_id, status, created)
             VALUES ('cm-pg-1', 'default', 'sp-pg', 'in', 'pty-pg', 'received', 1);",
        )
    })?;
    let mk = |title: &str, project: Option<&str>, is_auto: bool| CreateProposalRequest {
        title: title.into(),
        source_kind: ProposalSourceKind::Manual,
        source_quote: "quote".into(),
        source_link: "#/".into(),
        source_thread_key: None,
        source_external_ref: None,
        project_id: project.map(ProjectId::from),
        project_assign_mode: None,
        tags: vec!["pg".into()],
        suggested_tag: None,
        proposer_party_id: None,
        proposer_name: "Alice".into(),
        beneficiary_party_id: None,
        beneficiary_name: String::new(),
        owner_party_id: None,
        owner_name: "Steve".into(),
        conclusion: String::new(),
        known_context: String::new(),
        options: Vec::new(),
        recommendation: String::new(),
        why_parked: "later".into(),
        capability_kind: None,
        capability_hint: String::new(),
        capability_connect_target: None,
        wake_kind: Some(ProposalWakeKind::None),
        wake_at: None,
        wake_lead_ms: None,
        wake_condition_label: String::new(),
        wake_target_ref: None,
        link_reason: String::new(),
        related_item_id: None,
        related_proposal_id: None,
        origin_offer_message_id: None,
        origin_offer_id: None,
        is_auto,
        is_maintenance: false,
        maintenance_reason: String::new(),
    };
    let now = 10_000_000_i64;
    let res = f.write(|w| {
        crate::proposals::ingest_proposal(
            w,
            "default",
            "owner",
            &mk("PG proposal check", Some("proj-pg"), false),
            now,
        )
    })?;
    assert_eq!(res.outcome, ProposalIngestOutcome::CreatedResting);
    assert_eq!(res.audit.action, ProposalAuditAction::Recorded);
    let pid = res.proposal.unwrap().id;
    let list = f.read(|r| crate::proposals::list_proposals(r, "default", now))?;
    assert_eq!(list.resting.len(), 1);
    assert_eq!(list.weekly_auto_used, 0);

    let cleared = f.write(|w| {
        crate::proposals::update_proposal(
            w,
            "default",
            pid.as_str(),
            &UpdateProposalRequest {
                project_id: Some(None),
                wake_at: Some(None),
                wake_condition_label: Some(None),
                ..Default::default()
            },
            now + 1,
        )
    })?;
    assert!(cleared.project_id.is_none());

    let assigned = f.write(|w| {
        crate::proposals::batch_assign_project(
            w,
            "default",
            std::slice::from_ref(&pid),
            "proj-pg",
            now + 2,
        )
    })?;
    assert_eq!(assigned, 1);

    let p2 = f
        .write(|w| {
            crate::proposals::ingest_proposal(
                w,
                "default",
                "owner",
                &mk("PG merge source", Some("proj-pg"), true),
                now + 3,
            )
        })?
        .proposal
        .unwrap()
        .id;
    let p3 = f
        .write(|w| {
            crate::proposals::ingest_proposal(
                w,
                "default",
                "owner",
                &mk("PG synth sibling", Some("proj-pg"), true),
                now + 4,
            )
        })?
        .proposal
        .unwrap()
        .id;
    let merged = f.write(|w| {
        crate::proposals::merge_into(
            w,
            "default",
            "owner",
            p2.as_str(),
            pid.as_str(),
            "dup",
            now + 5,
        )
    })?;
    assert_eq!(merged.occurrences, 2);

    let synth = f.write(|w| {
        crate::proposals::mark_started_parent_synthesis(
            w,
            "default",
            "owner",
            &[pid.clone(), p3.clone()],
            "ST-PG",
            now + 6,
        )
    })?;
    assert_eq!(synth.len(), 2);
    let for_item = f.read(|r| crate::proposals::proposals_for_item(r, "default", "ST-PG"))?;
    assert!(for_item.is_parent_synthesis);
    assert_eq!(for_item.active_count, 2);

    let returned = f.write(|w| {
        crate::proposals::return_from_parent(
            w,
            "default",
            "owner",
            p3.as_str(),
            Some("ST-PG"),
            "defer",
            now + 7,
        )
    })?;
    assert_eq!(returned.status, ProposalStatus::Resting);

    let (settings, settings_audit) = f.write(|w| {
        crate::proposals::update_settings(
            w,
            "default",
            "owner",
            &UpdateProposalSettingsRequest {
                weekly_cap_mode: ProposalWeeklyCapMode::Unlimited,
                weekly_cap_limit: 35,
                weekly_digest_enabled: false,
                auto_archive_days: Some(7),
                repetition_wake_threshold: None,
                expected_revision: Some(0),
            },
            now + 8,
        )
    })?;
    assert_eq!(settings.weekly_cap_mode, ProposalWeeklyCapMode::Unlimited);
    f.write(|w| crate::proposals::mark_digest_sent(w, "default", now + 9))?;
    let after_digest = f.read(|r| crate::proposals::get_settings(r, "default"))?;
    assert_eq!(after_digest.revision, settings.revision);
    assert_eq!(after_digest.last_digest_sent_at, Some(now + 9));

    let rule = f.write(|w| {
        crate::proposals::upsert_filter_rule(
            w,
            "default",
            &CreateProposalFilterRuleRequest {
                rule_kind: ProposalFilterRuleKind::ExcludeMaintenanceReview,
                target_value: String::new(),
                reason: "skip maintenance".into(),
            },
            now + 10,
        )
    })?;
    assert_eq!(rule.target_value, "");

    let ext = f.write(|w| {
        crate::proposals::upsert_external_link(
            w,
            "default",
            pid.as_str(),
            ProposalExternalProvider::GithubIssue,
            "acme/app#7",
            "https://github.com/acme/app/issues/7",
            ProposalExternalRemoteState::Open,
            ProposalExternalSyncStatus::Synced,
            "",
            now + 11,
        )
    })?;
    assert_eq!(ext.external_id, "acme/app#7");

    let wake_targets =
        f.read(|r| crate::proposals::chan_message_wake_targets(r, "default", "cm-pg-1"))?;
    assert!(wake_targets.contains(&"pty-pg".to_owned()));
    assert!(wake_targets.contains(&"sp-pg".to_owned()));

    let archived =
        f.write(|w| crate::proposals::auto_archive_stale(w, "default", now + 10 * 86_400_000))?;
    assert_eq!(archived.len(), 1);
    assert_eq!(archived[0].id, p3);

    let settings_audit_id = settings_audit.unwrap().id;
    let undone = f.write(|w| {
        crate::proposals::undo_audit(w, "default", "owner", &settings_audit_id, now + 12)
    })?;
    assert!(undone.undone_at.is_some());
    assert!(matches!(
        f.write(|w| crate::proposals::undo_audit(
            w,
            "default",
            "owner",
            &settings_audit_id,
            now + 13
        )),
        Err(crate::StoreError::Conflict(_))
    ));
    let after_undo = f.read(|r| crate::proposals::get_settings(r, "default"))?;
    assert_eq!(after_undo.last_digest_sent_at, Some(now + 9));
    Ok(())
}

fn preauth_and_plugin_install_effects_round_trip(f: &mut Fixture) -> Result<()> {
    use crate::{approval, plugin_install_effects as fx};

    let at = 4_000_000_500_i64;
    let dec_id = f.write(|w| {
        w.db().batch(
            "INSERT INTO approval_policies (workspace_id, mode, revision, actor)
             VALUES ('w', 'ask', 1, 'usr_owner');",
        )?;
        let (dec, _) = DecisionRows(w).open_in(&NewDecision {
            workspace_id: "w".into(),
            kind: "approve".into(),
            subject_type: "plugin_install".into(),
            subject_id: "plug_pg".into(),
            question: "Install plugin?".into(),
            options: Some(vec!["yes".into(), "no".into()]),
            requested_by: "steve".into(),
            ..Default::default()
        })?;
        fx::enqueue(w, &dec.id, "w", "yes", at)?;
        // Idempotent duplicate enqueue is ignored.
        fx::enqueue(w, &dec.id, "w", "yes", at + 1)?;
        Ok(dec.id)
    })?;

    f.read(|r| {
        let pol = approval::policy(r, "w")?;
        assert_eq!(pol.revision, 1);
        assert!(pol.preauthorized.public_repo_push);
        assert!(pol.preauthorized.plugin_repo_merge);
        assert!(pol.preauthorized.plugin_install);
        assert_eq!(fx::pending_ids(r, 10)?, vec![dec_id.clone()]);
        Ok(())
    })?;

    f.write(|w| {
        assert_eq!(fx::claim(w, &dec_id, at + 2)?, Some(1));
        assert_eq!(fx::claim(w, &dec_id, at + 3)?, None);
        assert_eq!(fx::recover_interrupted_running(w, at + 4)?, 1);
        assert_eq!(fx::claim(w, &dec_id, at + 5)?, Some(2));
        fx::mark_done(w, &dec_id, at + 6)?;
        assert_eq!(fx::mark_failed_if_pending(w, &dec_id, "late", at + 7)?, 0);
        Ok(())
    })?;

    f.read(|r| {
        assert_eq!(
            fx::get_status(r, &dec_id)?,
            Some((fx::STATE_DONE.into(), 2, None))
        );
        Ok(())
    })?;
    Ok(())
}

fn postgres_contract_conversation_scopes(f: &mut Fixture) -> Result<()> {
    use steve_types::{ConversationScopeRef, Level, ScopeKnowledgeRecord, mutation_hash};

    use crate::conversation_scopes::{
        self, NewScopeTask, NewScopeTurn, OpenScope, RecordKnowledgeOutcome, RecordMutationOutcome,
        ResetGeneration, ResetGenerationOutcome, ScopeTaskKind, ScopeTaskOrigin, ScopeTaskStatus,
        TurnRouteKind, TurnStatus,
    };

    const WS: &str = "w";
    const UUID_G1: &str = "550e8400-e29b-41d4-a716-446655440101";
    const UUID_G2: &str = "550e8400-e29b-41d4-a716-446655440102";
    let at = 4_000_000_600_i64;
    let ref_a = ConversationScopeRef::web_topic(WS, "pg_scope_a");
    let ref_b = ConversationScopeRef::web_topic(WS, "pg_scope_b");

    let (sh_a, sh_b, turn_id, task_id) = f.write(|w| {
        w.db().batch(
            "INSERT INTO items (id, workspace_id) VALUES ('it_pg_scope', 'w') ON CONFLICT DO NOTHING;
             INSERT INTO sessions (id, workspace_id) VALUES ('sess_pg_scope', 'w') ON CONFLICT DO NOTHING;
             INSERT INTO sessions (id, workspace_id, item_id) VALUES ('sess_pg_item', 'w', 'it_pg_scope') ON CONFLICT DO NOTHING;
             INSERT INTO sessions (id, workspace_id, readonly) VALUES ('sess_pg_ro', 'w', 1) ON CONFLICT DO NOTHING;
             INSERT INTO sessions (id, workspace_id, status) VALUES ('sess_pg_ended', 'w', 'ended') ON CONFLICT DO NOTHING;
             INSERT INTO sessions (id, workspace_id) VALUES ('sess_pg_bound', 'w') ON CONFLICT DO NOTHING;",
        )?;
        let a = conversation_scopes::open_or_get(
            w,
            &OpenScope {
                scope_ref: &ref_a,
                title: Some("PG Scope A"),
                connection_id: None,
                owner_user_id: "usr_owner",
                parent_scope_hash: None,
                tool_scope: None,
                now_ms: at,
            },
        )?;
        assert!(a.created);
        let b = conversation_scopes::open_or_get(
            w,
            &OpenScope {
                scope_ref: &ref_b,
                title: Some("PG Scope B"),
                connection_id: None,
                owner_user_id: "usr_owner",
                parent_scope_hash: None,
                tool_scope: None,
                now_ms: at + 1,
            },
        )?;
        let sh_a = a.scope.scope_hash;
        let sh_b = b.scope.scope_hash;

        let mh_mut = mutation_hash(&sh_a, "pg_mut_1").unwrap();
        assert_eq!(
            conversation_scopes::record_mutation(w, WS, &sh_a, &mh_mut, at + 2)?,
            RecordMutationOutcome::Inserted { seq: 1 }
        );
        assert_eq!(
            conversation_scopes::record_mutation(w, WS, &sh_a, &mh_mut, at + 3)?,
            RecordMutationOutcome::Duplicate
        );

        let turn0 = conversation_scopes::enqueue_turn(
            w,
            WS,
            &NewScopeTurn {
                scope_hash: &sh_a,
                generation: 0,
                turn_seq: None,
                trigger_message_id: "pg_msg_0",
                trigger_external_id: None,
                route_kind: TurnRouteKind::Answer,
                target_item_id: Some("it_pg_scope"),
                reaction_emoji: None,
                now_ms: at + 4,
            },
        )?;
        assert!(matches!(
            conversation_scopes::enqueue_turn(
                w,
                WS,
                &NewScopeTurn {
                    scope_hash: &sh_a,
                    generation: 0,
                    turn_seq: None,
                    trigger_message_id: "pg_msg_0",
                    trigger_external_id: None,
                    route_kind: TurnRouteKind::Answer,
                    target_item_id: None,
                    reaction_emoji: None,
                    now_ms: at + 5,
                },
            ),
            Err(StoreError::Conflict(_))
        ));

        let mh_reset = mutation_hash(&sh_a, "pg_reset_1").unwrap();
        assert!(matches!(
            conversation_scopes::reset_generation(
                w,
                WS,
                &ResetGeneration {
                    scope_hash: &sh_a,
                    mutation_hash: &mh_reset,
                    suffix_tail: UUID_G1,
                    now_ms: at + 6,
                },
            )?,
            ResetGenerationOutcome::Reset {
                previous_generation: 0,
                ..
            }
        ));
        assert!(matches!(
            conversation_scopes::reset_generation(
                w,
                WS,
                &ResetGeneration {
                    scope_hash: &sh_a,
                    mutation_hash: &mh_reset,
                    suffix_tail: UUID_G2,
                    now_ms: at + 7,
                },
            )?,
            ResetGenerationOutcome::Duplicate { .. }
        ));
        assert_eq!(
            conversation_scopes::get_turn(w, WS, &turn0.id)?
                .unwrap()
                .status,
            TurnStatus::Cancelled
        );
        assert!(matches!(
            conversation_scopes::enqueue_turn(
                w,
                WS,
                &NewScopeTurn {
                    scope_hash: &sh_a,
                    generation: 0,
                    turn_seq: None,
                    trigger_message_id: "pg_msg_stale",
                    trigger_external_id: None,
                    route_kind: TurnRouteKind::Answer,
                    target_item_id: None,
                    reaction_emoji: None,
                    now_ms: at + 8,
                },
            ),
            Err(StoreError::Conflict(_))
        ));

        let turn1 = conversation_scopes::enqueue_turn(
            w,
            WS,
            &NewScopeTurn {
                scope_hash: &sh_a,
                generation: 1,
                turn_seq: None,
                trigger_message_id: "pg_msg_1",
                trigger_external_id: None,
                route_kind: TurnRouteKind::Research,
                target_item_id: None,
                reaction_emoji: None,
                now_ms: at + 9,
            },
        )?;
        assert!(!conversation_scopes::record_turn_send(
            w,
            WS,
            &turn1.id,
            1,
            true,
            true,
            Some(at + 10)
        )?);

        let rec_fg = ScopeKnowledgeRecord {
            source_type: "tool".into(),
            source_id: "pg_1".into(),
            source_label: "Doc".into(),
            level: Level::Conclusion,
            visibility: "private".into(),
            text: "fg fact".into(),
            seq: None,
        };
        assert!(matches!(
            conversation_scopes::record_foreground_knowledge(w, WS, &sh_a, 0, &rec_fg, at + 11),
            Err(StoreError::Conflict(_))
        ));
        assert!(matches!(
            conversation_scopes::record_foreground_knowledge(w, WS, &sh_a, 1, &rec_fg, at + 12)?,
            RecordKnowledgeOutcome::Inserted { .. }
        ));
        assert!(matches!(
            conversation_scopes::record_foreground_knowledge(w, WS, &sh_a, 1, &rec_fg, at + 13)?,
            RecordKnowledgeOutcome::Duplicate { .. }
        ));

        let task = conversation_scopes::create_task(
            w,
            WS,
            &NewScopeTask {
                scope_hash: &sh_a,
                generation: 1,
                task_kind: ScopeTaskKind::Research,
                item_id: None,
                session_id: Some("sess_pg_scope"),
                ref_code: "pgtaskref001",
                origin: ScopeTaskOrigin::Promoted,
                title: "PG research task",
                workspace_key: None,
                trigger_message_id: "pg_msg_1",
                trigger_external_id: None,
                now_ms: at + 14,
            },
        )?;
        assert!(conversation_scopes::increment_task_milestone(
            w,
            WS,
            &task.id,
            at + 15
        )?);
        assert!(conversation_scopes::update_task_status(
            w,
            WS,
            &task.id,
            ScopeTaskStatus::Completed,
            Some(at + 16),
            at + 16,
        )?);
        assert!(matches!(
            conversation_scopes::record_task_knowledge(w, WS, &task.id, &rec_fg, at + 17)?,
            RecordKnowledgeOutcome::Inserted { .. }
        ));
        assert!(matches!(
            conversation_scopes::record_task_knowledge(w, WS, &task.id, &rec_fg, at + 18)?,
            RecordKnowledgeOutcome::Duplicate { .. }
        ));

        assert!(!conversation_scopes::set_active_session_if_generation(
            w,
            WS,
            &sh_a,
            0,
            Some("sess_pg_scope"),
            at + 18,
        )?);
        assert!(conversation_scopes::set_active_session_if_generation(
            w,
            WS,
            &sh_a,
            1,
            Some("sess_pg_scope"),
            at + 18,
        )?);
        for bad_sid in ["sess_pg_item", "sess_pg_ro", "sess_pg_ended"] {
            assert!(
                matches!(
                    conversation_scopes::set_active_session_if_generation(
                        w,
                        WS,
                        &sh_a,
                        1,
                        Some(bad_sid),
                        at + 18,
                    ),
                    Err(StoreError::Rejected(_))
                ),
                "expected set_active_session_if_generation to reject {bad_sid}"
            );
        }
        assert_eq!(
            conversation_scopes::read_scope_session_binding_in(w, WS, "sess_pg_scope")?,
            conversation_scopes::ScopeSessionLookup::NotScope
        );
        let binding_json = serde_json::json!({
            "scope_session": true,
            "scope_hash": sh_a,
            "generation": 1,
            "read_only": true,
            "tool_scope": serde_json::Value::Null,
        })
        .to_string();
        w.exec(
            sea_query::Query::insert()
                .into_table("events")
                .columns(["session_id", "ts", "kind", "data", "format"])
                .values_panic([
                    "sess_pg_bound".into(),
                    (at + 19).into(),
                    "system".into(),
                    binding_json.into(),
                    "steve.v1".into(),
                ]),
        )?;
        assert!(matches!(
            conversation_scopes::read_scope_session_binding_in(w, WS, "sess_pg_bound")?,
            conversation_scopes::ScopeSessionLookup::Valid(ref b)
                if b.scope_hash == sh_a && b.generation == 1 && b.read_only
        ));
        assert!(!conversation_scopes::transition_turn_status(
            w,
            WS,
            &turn1.id,
            TurnStatus::Queued,
            0,
            TurnStatus::Running,
            None,
            None,
        )?);
        assert!(conversation_scopes::transition_turn_status(
            w,
            WS,
            &turn1.id,
            TurnStatus::Queued,
            1,
            TurnStatus::Running,
            None,
            None,
        )?);
        assert!(conversation_scopes::record_turn_send(
            w,
            WS,
            &turn1.id,
            1,
            true,
            false,
            None
        )?);
        assert!(conversation_scopes::record_turn_send(
            w,
            WS,
            &turn1.id,
            1,
            false,
            true,
            Some(at + 10)
        )?);
        assert!(!conversation_scopes::record_turn_send(
            w,
            WS,
            &turn1.id,
            1,
            false,
            false,
            None
        )?);
        assert!(!conversation_scopes::transition_turn_status(
            w,
            WS,
            &turn1.id,
            TurnStatus::Queued,
            1,
            TurnStatus::Running,
            None,
            None,
        )?);
        assert_eq!(
            conversation_scopes::list_pending_turns_in_workspace(w, WS, None, 10)?.len(),
            1
        );
        assert!(
            conversation_scopes::list_pending_turns_in_workspace(w, "other_ws", None, 10)?
                .is_empty()
        );
        assert!(conversation_scopes::list_running_tasks_in_workspace(w, WS, 10)?.is_empty());
        assert!(conversation_scopes::transition_turn_status(
            w,
            WS,
            &turn1.id,
            TurnStatus::Running,
            1,
            TurnStatus::Queued,
            None,
            None,
        )?);

        // PR 4a helpers: try_record_turn_send, create_task_bounded (cap, Closed/Expired, same-ws
        // vs cross-ws WorkspaceBusy inside nested savepoint), list_recent_tasks_by_scope,
        // list_running_tasks_in_workspace_after, and transition_task_status CAS.
        w.db().batch(
            "INSERT INTO workspaces (id, name, created) VALUES ('w_other', 'Other', 1) ON CONFLICT DO NOTHING;
             INSERT INTO items (id, workspace_id) VALUES ('it_pg_bg_1', 'w') ON CONFLICT DO NOTHING;
             INSERT INTO items (id, workspace_id) VALUES ('it_pg_bg_2', 'w') ON CONFLICT DO NOTHING;
             INSERT INTO items (id, workspace_id) VALUES ('it_pg_bg_3', 'w') ON CONFLICT DO NOTHING;
             INSERT INTO items (id, workspace_id) VALUES ('it_pg_bg_other', 'w_other') ON CONFLICT DO NOTHING;",
        )?;
        let turn_send = conversation_scopes::enqueue_turn(
            w,
            WS,
            &NewScopeTurn {
                scope_hash: &sh_b,
                generation: 0,
                turn_seq: None,
                trigger_message_id: "pg_msg_send",
                trigger_external_id: None,
                route_kind: TurnRouteKind::Answer,
                target_item_id: None,
                reaction_emoji: None,
                now_ms: at + 18,
            },
        )?;
        assert!(conversation_scopes::transition_turn_status(
            w,
            WS,
            &turn_send.id,
            TurnStatus::Queued,
            0,
            TurnStatus::Running,
            None,
            None,
        )?);
        assert_eq!(
            conversation_scopes::try_record_turn_send(
                w,
                WS,
                &turn_send.id,
                0,
                true,
                false,
                2,
                1,
                Some(at + 18),
            )?,
            conversation_scopes::RecordTurnSendOutcome::Recorded
        );
        assert_eq!(
            conversation_scopes::try_record_turn_send(
                w,
                WS,
                &turn_send.id,
                0,
                true,
                false,
                2,
                1,
                Some(at + 18),
            )?,
            conversation_scopes::RecordTurnSendOutcome::MilestoneLimitReached
        );
        assert_eq!(
            conversation_scopes::try_record_turn_send(
                w,
                WS,
                &turn_send.id,
                0,
                false,
                true,
                2,
                1,
                Some(at + 18),
            )?,
            conversation_scopes::RecordTurnSendOutcome::Recorded
        );
        assert_eq!(
            conversation_scopes::try_record_turn_send(
                w,
                WS,
                &turn_send.id,
                0,
                false,
                false,
                6,
                5,
                Some(at + 18),
            )?,
            conversation_scopes::RecordTurnSendOutcome::AlreadyFinal
        );
        assert!(conversation_scopes::transition_turn_status(
            w,
            WS,
            &turn_send.id,
            TurnStatus::Running,
            0,
            TurnStatus::Delivered,
            None,
            Some(at + 18),
        )?);

        let wk = steve_types::format_workspace_key("node_pg", "/repo/shared").unwrap();
        let bg1 = match conversation_scopes::create_task_bounded(
            w,
            WS,
            &NewScopeTask {
                scope_hash: &sh_b,
                generation: 0,
                task_kind: ScopeTaskKind::Item,
                item_id: Some("it_pg_bg_1"),
                session_id: None,
                ref_code: "pgbgref00001",
                origin: ScopeTaskOrigin::Explicit,
                title: "PG bg 1",
                workspace_key: Some(&wk),
                trigger_message_id: "pg_msg_send",
                trigger_external_id: None,
                now_ms: at + 18,
            },
            2,
        )? {
            conversation_scopes::CreateTaskOutcome::Created(t) => t,
            other => panic!("expected Created bg1, got {other:?}"),
        };
        assert_eq!(
            conversation_scopes::create_task_bounded(
                w,
                WS,
                &NewScopeTask {
                    scope_hash: &sh_b,
                    generation: 0,
                    task_kind: ScopeTaskKind::Item,
                    item_id: Some("it_pg_bg_2"),
                    session_id: None,
                    ref_code: "pgbgref00002",
                    origin: ScopeTaskOrigin::Explicit,
                    title: "PG bg busy same ws",
                    workspace_key: Some(&wk),
                    trigger_message_id: "pg_msg_send",
                    trigger_external_id: None,
                    now_ms: at + 18,
                },
                2,
            )?,
            conversation_scopes::CreateTaskOutcome::WorkspaceBusy {
                conflicting_ref: Some("pgbgref00001".to_string()),
            }
        );
        let ref_other = ConversationScopeRef::web_topic("w_other", "pg_scope_other");
        let other_scope = conversation_scopes::open_or_get(
            w,
            &OpenScope {
                scope_ref: &ref_other,
                title: Some("PG Other"),
                connection_id: None,
                owner_user_id: "usr_other",
                parent_scope_hash: None,
                tool_scope: None,
                now_ms: at + 18,
            },
        )?;
        assert_eq!(
            conversation_scopes::create_task_bounded(
                w,
                "w_other",
                &NewScopeTask {
                    scope_hash: &other_scope.scope.scope_hash,
                    generation: 0,
                    task_kind: ScopeTaskKind::Item,
                    item_id: Some("it_pg_bg_other"),
                    session_id: None,
                    ref_code: "pgbgref00099",
                    origin: ScopeTaskOrigin::Explicit,
                    title: "PG bg busy cross ws",
                    workspace_key: Some(&wk),
                    trigger_message_id: "pg_msg_other",
                    trigger_external_id: None,
                    now_ms: at + 18,
                },
                2,
            )?,
            conversation_scopes::CreateTaskOutcome::WorkspaceBusy {
                conflicting_ref: None,
            }
        );
        let bg2 = match conversation_scopes::create_task_bounded(
            w,
            WS,
            &NewScopeTask {
                scope_hash: &sh_b,
                generation: 0,
                task_kind: ScopeTaskKind::Item,
                item_id: Some("it_pg_bg_2"),
                session_id: None,
                ref_code: "pgbgref00002",
                origin: ScopeTaskOrigin::Explicit,
                title: "PG bg 2",
                workspace_key: None,
                trigger_message_id: "pg_msg_send",
                trigger_external_id: None,
                now_ms: at + 19,
            },
            2,
        )? {
            conversation_scopes::CreateTaskOutcome::Created(t) => t,
            other => panic!("expected Created bg2, got {other:?}"),
        };
        assert_eq!(
            conversation_scopes::create_task_bounded(
                w,
                WS,
                &NewScopeTask {
                    scope_hash: &sh_b,
                    generation: 0,
                    task_kind: ScopeTaskKind::Item,
                    item_id: Some("it_pg_bg_3"),
                    session_id: None,
                    ref_code: "pgbgref00003",
                    origin: ScopeTaskOrigin::Explicit,
                    title: "PG bg cap",
                    workspace_key: None,
                    trigger_message_id: "pg_msg_send",
                    trigger_external_id: None,
                    now_ms: at + 19,
                },
                2,
            )?,
            conversation_scopes::CreateTaskOutcome::CapExceeded
        );
        let page1 = conversation_scopes::list_running_tasks_in_workspace_after(w, WS, None, 1)?;
        assert_eq!(page1.len(), 1);
        let page2 = conversation_scopes::list_running_tasks_in_workspace_after(
            w,
            WS,
            Some((page1[0].created_at, page1[0].id.as_str())),
            10,
        )?;
        assert_eq!(page2.len(), 1);
        assert_ne!(page1[0].id, page2[0].id);
        assert!(conversation_scopes::transition_task_status(
            w,
            WS,
            &bg1.id,
            ScopeTaskStatus::Running,
            ScopeTaskStatus::Completed,
            Some(at + 20),
            at + 20,
        )?);
        assert!(!conversation_scopes::transition_task_status(
            w,
            WS,
            &bg1.id,
            ScopeTaskStatus::Running,
            ScopeTaskStatus::Failed,
            Some(at + 21),
            at + 21,
        )?);
        let recent = conversation_scopes::list_recent_tasks_by_scope(w, WS, &sh_b, 10)?;
        assert_eq!(recent[0].id, bg2.id);
        assert_eq!(recent[1].id, bg1.id);
        assert!(conversation_scopes::transition_task_status(
            w,
            WS,
            &bg2.id,
            ScopeTaskStatus::Running,
            ScopeTaskStatus::Cancelled,
            Some(at + 20),
            at + 20,
        )?);

        let ref_closed = ConversationScopeRef::web_topic(WS, "pg_scope_closed");
        let closed_scope = conversation_scopes::open_or_get(
            w,
            &OpenScope {
                scope_ref: &ref_closed,
                title: Some("PG Closed"),
                connection_id: None,
                owner_user_id: "usr_owner",
                parent_scope_hash: None,
                tool_scope: None,
                now_ms: at,
            },
        )?;
        assert!(conversation_scopes::set_state(
            w,
            WS,
            &closed_scope.scope.scope_hash,
            conversation_scopes::ScopeState::Closed,
            at + 1,
        )?);
        assert_eq!(
            conversation_scopes::create_task_bounded(
                w,
                WS,
                &NewScopeTask {
                    scope_hash: &closed_scope.scope.scope_hash,
                    generation: 0,
                    task_kind: ScopeTaskKind::Item,
                    item_id: Some("it_pg_bg_3"),
                    session_id: None,
                    ref_code: "pgbgref00004",
                    origin: ScopeTaskOrigin::Explicit,
                    title: "PG closed reject",
                    workspace_key: None,
                    trigger_message_id: "pg_msg_send",
                    trigger_external_id: None,
                    now_ms: at + 2,
                },
                2,
            )?,
            conversation_scopes::CreateTaskOutcome::ScopeNotOpen
        );
        let ref_expired = ConversationScopeRef::web_topic(WS, "pg_scope_expired");
        let expired_scope = conversation_scopes::open_or_get(
            w,
            &OpenScope {
                scope_ref: &ref_expired,
                title: Some("PG Expired"),
                connection_id: None,
                owner_user_id: "usr_owner",
                parent_scope_hash: None,
                tool_scope: None,
                now_ms: at,
            },
        )?;
        assert!(conversation_scopes::set_state(
            w,
            WS,
            &expired_scope.scope.scope_hash,
            conversation_scopes::ScopeState::Expired,
            at + 1,
        )?);
        assert_eq!(
            conversation_scopes::create_task_bounded(
                w,
                WS,
                &NewScopeTask {
                    scope_hash: &expired_scope.scope.scope_hash,
                    generation: 0,
                    task_kind: ScopeTaskKind::Item,
                    item_id: Some("it_pg_bg_3"),
                    session_id: None,
                    ref_code: "pgbgref00005",
                    origin: ScopeTaskOrigin::Explicit,
                    title: "PG expired reject",
                    workspace_key: None,
                    trigger_message_id: "pg_msg_send",
                    trigger_external_id: None,
                    now_ms: at + 2,
                },
                2,
            )?,
            conversation_scopes::CreateTaskOutcome::ScopeNotOpen
        );

        assert!(conversation_scopes::merge_into(w, WS, &sh_a, &sh_b, at + 19)?);
        assert_eq!(
            conversation_scopes::expire_scope_if_idle(w, WS, &sh_a, at + 10_000, at + 10_000)?,
            None
        );
        assert!(!conversation_scopes::set_active_session_if_generation(
            w,
            WS,
            &sh_a,
            1,
            Some("sess_pg_scope"),
            at + 19,
        )?);
        assert_eq!(
            conversation_scopes::expire_scope_if_idle(w, WS, &sh_b, at + 1, at + 20)?,
            None
        );
        assert!(
            conversation_scopes::expire_scope_if_idle(w, WS, &sh_b, at + 10_000, at + 10_000)?
                .is_some()
        );
        assert!(matches!(
            conversation_scopes::merge_into(w, WS, &sh_b, &sh_a, at + 20),
            Err(StoreError::Rejected(_))
        ));

        // PR 4b helpers on an isolated scope (`sh_pr4b`) leaving zero pending turns or running tasks.
        let ts_pr4b_priv = steve_types::CommandToolScope {
            tier: steve_types::CommandToolTier::FullReadOnly,
            boundary: steve_types::CommandBoundary::Private,
            space_disclosure: steve_types::Level::Conclusion,
            ws: WS.to_string(),
            space_id: "sp_pr4b".to_string(),
            connection_id: "conn_pr4b".to_string(),
            user_id: "u_owner".to_string(),
            owner_only: true,
            has_cal_read: true,
            external_or_unknown: false,
        };
        let ts_pr4b_wide = steve_types::CommandToolScope {
            boundary: steve_types::CommandBoundary::External,
            owner_only: false,
            external_or_unknown: true,
            ..ts_pr4b_priv.clone()
        };
        w.db().batch(
            "INSERT INTO connections (id, workspace_id) VALUES ('conn_pr4b', 'w') ON CONFLICT DO NOTHING;",
        )?;
        let ref_pr4b = ConversationScopeRef::im_topic(WS, "sp_pr4b", "th_pr4b");
        let sh_pr4b = conversation_scopes::open_or_get(
            w,
            &OpenScope {
                scope_ref: &ref_pr4b,
                title: Some("PG PR4b"),
                connection_id: Some("conn_pr4b"),
                owner_user_id: "u_owner",
                parent_scope_hash: None,
                tool_scope: Some(&ts_pr4b_priv),
                now_ms: at + 30,
            },
        )?
        .scope
        .scope_hash;
        w.db().batch(
            "INSERT INTO sessions (id, workspace_id) VALUES ('sess_pg_pr4b_1', 'w') ON CONFLICT DO NOTHING;
             INSERT INTO sessions (id, workspace_id) VALUES ('sess_pg_pr4b_2', 'w') ON CONFLICT DO NOTHING;
             INSERT INTO sessions (id, workspace_id) VALUES ('sess_pg_pr4b_nobind', 'w') ON CONFLICT DO NOTHING;",
        )?;
        let bind_payload = serde_json::json!({
            "scope_session": true,
            "scope_hash": sh_pr4b,
            "generation": 0,
            "read_only": true,
            "tool_scope": ts_pr4b_priv,
        })
        .to_string();
        for sid in ["sess_pg_pr4b_1", "sess_pg_pr4b_2"] {
            w.exec(
                sea_query::Query::insert()
                    .into_table("events")
                    .columns(["session_id", "ts", "kind", "data", "format"])
                    .values_panic([
                        sid.into(),
                        (at + 30).into(),
                        "system".into(),
                        bind_payload.as_str().into(),
                        "steve.v1".into(),
                    ]),
            )?;
        }
        // Pre-CAS `active_session_id = None` window stays `Active { role: Foreground }`.
        assert!(matches!(
            conversation_scopes::validate_live_scope_session_in(w, WS, "sess_pg_pr4b_1")?,
            conversation_scopes::LiveScopeSessionState::Active {
                role: conversation_scopes::ScopeSessionRole::Foreground,
                ..
            }
        ));
        assert!(conversation_scopes::set_active_session_if_generation(
            w,
            WS,
            &sh_pr4b,
            0,
            Some("sess_pg_pr4b_2"),
            at + 31,
        )?);
        assert!(matches!(
            conversation_scopes::validate_live_scope_session_in(w, WS, "sess_pg_pr4b_1")?,
            conversation_scopes::LiveScopeSessionState::Denied {
                reason: "scope_session_superseded"
            }
        ));
        let pt1 = conversation_scopes::enqueue_turn(
            w,
            WS,
            &NewScopeTurn {
                scope_hash: &sh_pr4b,
                generation: 0,
                turn_seq: None,
                trigger_message_id: "pg_pr4b_m1",
                trigger_external_id: Some("ext_pr4b_1"),
                route_kind: TurnRouteKind::Answer,
                target_item_id: None,
                reaction_emoji: None,
                now_ms: at + 31,
            },
        )?;
        let pt2 = conversation_scopes::enqueue_turn(
            w,
            WS,
            &NewScopeTurn {
                scope_hash: &sh_pr4b,
                generation: 0,
                turn_seq: None,
                trigger_message_id: "pg_pr4b_m2",
                trigger_external_id: Some("ext_pr4b_2"),
                route_kind: TurnRouteKind::Answer,
                target_item_id: None,
                reaction_emoji: None,
                now_ms: at + 32,
            },
        )?;
        let prior = conversation_scopes::list_prior_turns_in_generation(
            w,
            WS,
            &sh_pr4b,
            0,
            pt2.turn_seq,
            12,
        )?;
        assert_eq!(prior.len(), 1);
        assert_eq!(prior[0].id, pt1.id);
        assert!(matches!(
            conversation_scopes::claim_next_queued_turn(w, WS, &sh_pr4b)?,
            conversation_scopes::ClaimNextTurnOutcome::Claimed { .. }
        ));
        assert!(conversation_scopes::update_turn_route(
            w,
            WS,
            &pt1.id,
            0,
            TurnRouteKind::Research,
            None,
        )?);
        assert_eq!(
            conversation_scopes::promote_running_turn_to_research_task(
                w,
                WS,
                &sh_pr4b,
                &pt1.id,
                0,
                "pgprom000001",
                "PG promoted research",
                0,
                at + 33,
            )?,
            conversation_scopes::PromoteTurnOutcome::CapExceeded
        );
        let promoted_task = match conversation_scopes::promote_running_turn_to_research_task(
            w,
            WS,
            &sh_pr4b,
            &pt1.id,
            0,
            "pgprom000001",
            "PG promoted research",
            2,
            at + 33,
        )? {
            conversation_scopes::PromoteTurnOutcome::Promoted { task, session_id } => {
                assert_eq!(session_id, "sess_pg_pr4b_2");
                task
            }
            other => panic!("expected Promoted, got {other:?}"),
        };
        assert_eq!(
            conversation_scopes::get_latest_task_by_session(w, WS, "sess_pg_pr4b_2")?
                .map(|t| t.id),
            Some(promoted_task.id.clone())
        );
        assert!(conversation_scopes::try_increment_task_milestone(
            w,
            WS,
            &promoted_task.id,
            1,
            at + 34,
        )?);
        assert!(!conversation_scopes::try_increment_task_milestone(
            w,
            WS,
            &promoted_task.id,
            1,
            at + 35,
        )?);
        // Resetting generation (G = 0 -> 1) keeps promoted research task Active.
        let mh_pr4b = mutation_hash(&sh_pr4b, "pg_pr4b_reset").unwrap();
        let _ = conversation_scopes::reset_generation(
            w,
            WS,
            &ResetGeneration {
                scope_hash: &sh_pr4b,
                mutation_hash: &mh_pr4b,
                suffix_tail: UUID_G1,
                now_ms: at + 36,
            },
        )?;
        assert!(matches!(
            conversation_scopes::validate_live_scope_session_in(w, WS, "sess_pg_pr4b_2")?,
            conversation_scopes::LiveScopeSessionState::Active {
                role: conversation_scopes::ScopeSessionRole::PromotedResearch { ref task_id, task_generation: 0 },
                ..
            } if task_id == &promoted_task.id
        ));
        assert!(conversation_scopes::set_tool_scope(
            w,
            WS,
            &sh_pr4b,
            Some(&ts_pr4b_wide),
            at + 37,
        )?);
        assert!(matches!(
            conversation_scopes::validate_live_scope_session_in(w, WS, "sess_pg_pr4b_2")?,
            conversation_scopes::LiveScopeSessionState::Denied {
                reason: "scope_audience_widened"
            }
        ));
        assert!(conversation_scopes::set_tool_scope(
            w,
            WS,
            &sh_pr4b,
            Some(&ts_pr4b_priv),
            at + 38,
        )?);
        assert!(conversation_scopes::try_mark_task_final_delivered(
            w,
            WS,
            &promoted_task.id,
            at + 39,
        )?);
        assert!(!conversation_scopes::try_mark_task_final_delivered(
            w,
            WS,
            &promoted_task.id,
            at + 40,
        )?);
        assert!(conversation_scopes::transition_task_status(
            w,
            WS,
            &promoted_task.id,
            ScopeTaskStatus::Running,
            ScopeTaskStatus::Completed,
            None,
            at + 41,
        )?);
        assert!(matches!(
            conversation_scopes::validate_live_scope_session_in(w, WS, "sess_pg_pr4b_2")?,
            conversation_scopes::LiveScopeSessionState::Denied {
                reason: "scope_task_not_running"
            }
        ));
        // Unmarked session attached to `conversation_scope_tasks.session_id` must fail closed.
        let nobind_task = conversation_scopes::create_task(
            w,
            WS,
            &NewScopeTask {
                scope_hash: &sh_pr4b,
                generation: 1,
                task_kind: ScopeTaskKind::Research,
                item_id: None,
                session_id: Some("sess_pg_pr4b_nobind"),
                ref_code: "pgprom000002",
                origin: ScopeTaskOrigin::Promoted,
                title: "Unmarked session",
                workspace_key: None,
                trigger_message_id: "pg_pr4b_m3",
                trigger_external_id: None,
                now_ms: at + 42,
            },
        )?;
        assert!(matches!(
            conversation_scopes::validate_live_scope_session_in(w, WS, "sess_pg_pr4b_nobind")?,
            conversation_scopes::LiveScopeSessionState::Denied {
                reason: "task_scope_session_missing_binding"
            }
        ));
        assert!(conversation_scopes::transition_task_status(
            w,
            WS,
            &nobind_task.id,
            ScopeTaskStatus::Running,
            ScopeTaskStatus::Cancelled,
            None,
            at + 43,
        )?);
        Ok((sh_a, sh_b, turn1.id, task.id))
    })?;

    f.read(|r| {
        assert_eq!(
            conversation_scopes::get_by_ref(r, &ref_a)?
                .unwrap()
                .scope_hash,
            sh_a
        );
        assert_eq!(conversation_scopes::get(r, "other_ws", &sh_b)?, None);
        let turn1 = conversation_scopes::get_turn(r, WS, &turn_id)?.unwrap();
        assert_eq!(turn1.sent_message_count, 2);
        assert_eq!(turn1.milestone_count, 1);
        assert!(turn1.final_sent);
        let queued = conversation_scopes::list_turns_by_scope_status(
            r,
            WS,
            &sh_a,
            TurnStatus::Queued,
            Some(1),
            10,
        )?;
        assert_eq!(queued.len(), 1);
        let bundle = conversation_scopes::list_effective_task_knowledge(r, WS, &task_id)?;
        assert_eq!(bundle.records.len(), 1);
        assert!(!bundle.truncated);
        Ok(())
    })?;
    Ok(())
}
