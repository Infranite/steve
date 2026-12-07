use steve_store::testkit::SqliteFixtures;
mod common;
use common::*;
use rusqlite::{Connection, params};
use serde_json::json;
use steve_store::{Result, StoreError, db, runtime::*};

fn seed(c: &Connection) {
    c.execute_batch("INSERT INTO sessions(id,workspace_id,harness,cwd,status,created,updated) VALUES ('s','default','test','.','active',1,1),('legacy','default','test','.','active',1,1);
        INSERT INTO queued(id,session_id,text,via,created,files) VALUES ('q','s','hello','user',1,'[]');").unwrap();
}
fn ready(t: &T) {
    t.store
        .write::<_, StoreError>(|tx| {
            seed(steve_store::testkit::sqlite_writer(tx));
            assert!(bind_session_in(
                tx,
                &SessionBinding {
                    session: "s",
                    node: "n",
                    workspace: &json!({"id":"w"}),
                    node_session: "ns",
                    config_revision: "c"
                },
                1
            )?);
            assert!(session_cas_in(
                tx,
                "s",
                0,
                &SessionUpdate {
                    phase: "ready",
                    active_attempt: None,
                    release_pending: false
                },
                1
            )?);
            Ok(())
        })
        .unwrap();
}
fn attempt(tx: &mut steve_store::W<'_>) -> Result<()> {
    assert!(insert_attempt_in(
        steve_store::testkit::sqlite_writer(tx),
        &NewAttempt {
            id: "a",
            turn: "t",
            ordinal: 0,
            node: "n",
            operation: "op",
            execution: &json!({"attempt":"a"}),
            spec: &json!({"prompt":"hello"}),
            digest: "digest",
            cancel_mode: None,
        },
        2
    )?);
    Ok(())
}
fn command(tx: &mut steve_store::W<'_>, op: &str, dependency: Option<&str>) -> Result<bool> {
    insert_command_in(
        tx,
        &NewCommand {
            operation: op,
            node: "n",
            method: "run_attempt",
            request: &json!({"a":1}),
            digest: "digest",
            target_attempt: None,
            dependency,
        },
        1,
    )
}

#[test]
fn upgrade_preserves_old_rows_and_requires_new_reader() {
    let c = Connection::open_in_memory().unwrap();
    c.execute_batch(
        "CREATE TABLE schema_version(v INTEGER NOT NULL); INSERT INTO schema_version VALUES(33);",
    )
    .unwrap();
    for m in &db::MIGRATIONS[..33] {
        c.execute_batch(m).unwrap();
    }
    seed(&c);
    c.execute_batch("INSERT INTO session_dispatch(id,session_id,text,via,created,state,updated) VALUES ('old','legacy','old text','user',1,'submitted',1);
      INSERT INTO events(session_id,ts,kind,data) VALUES ('legacy',1,'system','{}');
      INSERT INTO agent_turns(id,workspace_id,session_id,harness,started) VALUES ('tn','default','legacy','test',1);").unwrap();
    db::migrate(&c).unwrap();
    db::migrate(&c).unwrap();
    assert_eq!(db::compat(&c).unwrap().min_reader, db::SCHEMA_VERSION);
    assert_eq!(
        count(
            &c,
            "SELECT count(*) FROM queued WHERE id='q' AND text='hello' AND files='[]'"
        ),
        1
    );
    assert_eq!(
        count(
            &c,
            "SELECT count(*) FROM session_dispatch WHERE id='old' AND text='old text' AND backend='legacy' AND turn_id IS NULL AND state='submitted'"
        ),
        1
    );
    // Migration 034 tags pre-v34 events as `legacy.acp`; migration 134 removes retired non-steve.v1 rows.
    assert_eq!(
        count(
            &c,
            "SELECT count(*) FROM events WHERE format='legacy.acp' AND source_node IS NULL AND data='{}'"
        ),
        0
    );
    assert_eq!(
        count(
            &c,
            "SELECT count(*) FROM agent_turns WHERE id='tn' AND node_attempt_id IS NULL AND logical_turn_id IS NULL"
        ),
        1
    );
    assert_eq!(
        count(&c, "SELECT count(*) FROM pragma_foreign_key_check"),
        0
    );
}

#[test]
fn same_session_concurrent_claim_has_one_winner_and_one_durable_batch() {
    let t = fresh();
    ready(&t);
    let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
    let joins: Vec<_> = (0..2)
        .map(|n| {
            let s = t.store.clone();
            let b = barrier.clone();
            std::thread::spawn(move || {
                b.wait();
                s.write::<_, StoreError>(|tx| claim_in(tx, "s", &format!("t{n}"), 2))
            })
        })
        .collect();
    let results: Vec<_> = joins.into_iter().map(|j| j.join().unwrap()).collect();
    assert_eq!(results.iter().filter(|r| r.is_ok()).count(), 1);
    t.store
        .fixture_write(|c| {
            assert_eq!(count(c, "SELECT count(*) FROM runtime_turns"), 1);
            assert_eq!(
                count(
                    c,
                    "SELECT count(*) FROM session_dispatch WHERE backend='node'"
                ),
                1
            );
            assert_eq!(count(c, "SELECT count(*) FROM queued"), 0);
            Ok(())
        })
        .unwrap();
}

#[test]
fn plan_rolls_back_as_a_unit_and_reclaim_is_idempotent() {
    let t = fresh();
    ready(&t);
    let failed: Result<()> = t.store.write(|tx| {
        claim_in(tx, "s", "t", 2)?;
        attempt(tx)?;
        command(tx, "op", None)?;
        Err(StoreError::Conflict("injected before commit".into()))
    });
    assert!(failed.is_err());
    t.store
        .fixture_write(|c| {
            assert_eq!(count(c, "SELECT count(*) FROM queued"), 1);
            assert_eq!(count(c, "SELECT count(*) FROM runtime_turns"), 0);
            assert_eq!(count(c, "SELECT count(*) FROM runtime_attempts"), 0);
            assert_eq!(count(c, "SELECT count(*) FROM node_commands"), 0);
            Ok(())
        })
        .unwrap();
    t.store
        .write::<_, StoreError>(|tx| {
            let xs = claim_in(tx, "s", "t", 2)?;
            assert_eq!(xs.len(), 1);
            assert_eq!(claim_in(tx, "s", "t", 3)?, xs);
            attempt(tx)?;
            assert!(attempt_cas_in(
                steve_store::testkit::sqlite_writer(tx),
                "a",
                0,
                "unknown",
                None,
                None,
                3
            )?);
            assert!(!attempt_cas_in(
                steve_store::testkit::sqlite_writer(tx),
                "a",
                0,
                "running",
                None,
                None,
                4
            )?);
            assert!(!attempt_cas_in(
                steve_store::testkit::sqlite_writer(tx),
                "a",
                1,
                "running",
                None,
                None,
                4
            )?);
            assert!(claim_in(tx, "s", "next", 4).is_err());
            Ok(())
        })
        .unwrap();
}

#[test]
fn maybe_sent_stays_once_a_send_was_uncertain() {
    let t = fresh();
    let maybe_sent = |tx: &mut steve_store::W<'_>| -> Result<i64> {
        Ok(steve_store::testkit::sqlite_writer(tx).query_row(
            "SELECT maybe_sent FROM node_commands WHERE operation_id='op'",
            [],
            |r| r.get(0),
        )?)
    };
    t.store
        .write::<_, StoreError>(|tx| {
            command(tx, "op", None)?;
            assert_eq!(maybe_sent(tx)?, 0);
            // refused before acceptance: never sent
            let l = lease_command_in(tx, "n", "w", 1, 10)?.unwrap();
            assert!(!l.maybe_sent);
            assert_eq!(maybe_sent(tx)?, 1, "in flight");
            assert!(retry_command_in(tx, &l, 2, 2, false)?);
            assert_eq!(maybe_sent(tx)?, 0);
            // uncertain, then refused: still maybe sent
            let l = lease_command_in(tx, "n", "w", 3, 10)?.unwrap();
            assert!(retry_command_in(tx, &l, 4, 4, true)?);
            assert_eq!(maybe_sent(tx)?, 1);
            let l = lease_command_in(tx, "n", "w", 5, 10)?.unwrap();
            assert!(l.maybe_sent);
            assert!(retry_command_in(tx, &l, 6, 6, false)?);
            assert_eq!(maybe_sent(tx)?, 1);
            Ok(())
        })
        .unwrap();
}

#[test]
fn receipts_never_regress_and_terminal_conflicts_are_visible() {
    let t = fresh();
    t.store
        .write::<_, StoreError>(|tx| {
            assert!(command(tx, "op", None)?);
            assert!(!command(tx, "op", None)?);
            assert!(
                insert_command_in(
                    tx,
                    &NewCommand {
                        operation: "op",
                        node: "n",
                        method: "cancel",
                        request: &json!({"a":1}),
                        digest: "digest",
                        target_attempt: None,
                        dependency: None
                    },
                    1
                )
                .is_err()
            );
            assert!(merge_receipt_in(
                tx,
                "op",
                ReceiptState::Active,
                false,
                &json!({"running":true}),
                2
            )?);
            assert!(!merge_receipt_in(
                tx,
                "op",
                ReceiptState::Accepted,
                false,
                &json!({}),
                3
            )?);
            assert!(
                merge_receipt_in(tx, "op", ReceiptState::Rejected, false, &json!({}), 3).is_err()
            );
            assert!(merge_receipt_in(
                tx,
                "op",
                ReceiptState::Unknown,
                false,
                &json!({}),
                3
            )?);
            assert!(!merge_receipt_in(
                tx,
                "op",
                ReceiptState::Active,
                false,
                &json!({}),
                4
            )?);
            assert!(merge_receipt_in(
                tx,
                "op",
                ReceiptState::Finished,
                true,
                &json!({"ok":true}),
                4
            )?);
            assert!(!merge_receipt_in(
                tx,
                "op",
                ReceiptState::Accepted,
                false,
                &json!({}),
                5
            )?);
            assert!(!merge_receipt_in(
                tx,
                "op",
                ReceiptState::Finished,
                true,
                &json!({"ok":true}),
                5
            )?);
            assert!(
                merge_receipt_in(
                    tx,
                    "op",
                    ReceiptState::Finished,
                    false,
                    &json!({"error":true}),
                    5
                )
                .is_err()
            );
            Ok(())
        })
        .unwrap();
}

#[test]
fn leases_fence_stale_workers_and_wait_for_successful_dependencies() {
    let t = fresh();
    t.store
        .write::<_, StoreError>(|tx| {
            command(tx, "open", None)?;
            command(tx, "run", Some("open"))?;
            let a = lease_command_in(tx, "n", "worker", 1, 10)?.unwrap();
            assert_eq!(a.operation, "open");
            assert!(lease_command_in(tx, "n", "other", 2, 11)?.is_none());
            let b = lease_command_in(tx, "n", "worker", 10, 20)?.unwrap();
            assert!(b.generation > a.generation);
            assert!(!retry_command_in(tx, &a, 11, 12, true)?);
            assert!(retry_command_in(tx, &b, 11, 12, true)?);
            assert!(lease_command_in(tx, "n", "x", 11, 20)?.is_none());
            merge_receipt_in(tx, "open", ReceiptState::Finished, true, &json!({}), 12)?;
            assert_eq!(
                lease_command_in(tx, "n", "x", 12, 22)?.unwrap().operation,
                "run"
            );
            command(tx, "failed", None)?;
            command(tx, "blocked", Some("failed"))?;
            merge_receipt_in(tx, "failed", ReceiptState::Finished, false, &json!({}), 13)?;
            assert!(lease_command_in(tx, "n", "x", 13, 23)?.is_none());
            // another Node's coordinator never leases this Node's commands
            command(tx, "mine", None)?;
            assert!(lease_command_in(tx, "other_node", "y", 14, 24)?.is_none());
            assert_eq!(
                lease_command_in(tx, "n", "y", 14, 24)?.unwrap().operation,
                "mine"
            );
            Ok(())
        })
        .unwrap();
}

#[test]
fn source_and_statistics_keys_cannot_double_apply() {
    let t = fresh();
    ready(&t);
    t.store.write::<_,StoreError>(|tx| {
        claim_in(tx,"s","t",2)?;attempt(tx)?;
        steve_store::testkit::sqlite_writer(tx).execute("INSERT INTO events(session_id,ts,kind,data,format,source_node,source_stream,source_epoch,source_seq) VALUES ('s',1,'text','{}','steve.v1','n','s','e',1)",[])?;
        assert!(steve_store::testkit::sqlite_writer(tx).execute("INSERT INTO events(session_id,ts,kind,data,format,source_node,source_stream,source_epoch,source_seq) VALUES ('s',1,'text','{}','steve.v1','n','s','e',1)",[]).is_err());
        for id in ["tn1","tn2"] {
            let r=steve_store::testkit::sqlite_writer(tx).execute("INSERT INTO agent_turns(id,workspace_id,session_id,harness,started,node_attempt_id,logical_turn_id) VALUES (?,'default','s','test',1,'a','t')",params![id]);
            assert_eq!(r.is_ok(),id=="tn1");
        }
        Ok(())
    }).unwrap();
}

#[test]
fn projection_cas_terminal_and_identity_guards() {
    let t = fresh();
    ready(&t);
    t.store
        .write::<_, StoreError>(|tx| {
            claim_in(tx, "s", "t", 2)?;
            attempt(tx)?;
            let active = SessionUpdate {
                phase: "active",
                active_attempt: Some("a"),
                release_pending: false,
            };
            assert!(!session_cas_in(tx, "s", 1, &active, 3)?); // claim already advanced revision
            assert!(session_cas_in(tx, "s", 2, &active, 3)?);
            assert!(
                session_cas_in(
                    tx,
                    "s",
                    3,
                    &SessionUpdate {
                        phase: "ready",
                        active_attempt: None,
                        release_pending: false
                    },
                    3
                )
                .is_err()
            );
            let running = TurnUpdate {
                state: "running",
                active_attempt: Some("a"),
                retry_ordinal: 0,
                applied: false,
            };
            assert!(turn_cas_in(tx, "t", 0, &running, 3)?);
            assert!(!turn_cas_in(tx, "t", 0, &running, 4)?);
            let end = TurnUpdate {
                state: "finished",
                active_attempt: None,
                retry_ordinal: 0,
                applied: true,
            };
            assert!(turn_cas_in(tx, "t", 1, &end, 4).is_err());
            assert!(cancel_attempt_in(
                steve_store::testkit::sqlite_writer(tx),
                "a",
                0,
                4
            )?);
            assert!(attempt_cas_in(
                steve_store::testkit::sqlite_writer(tx),
                "a",
                1,
                "finished",
                None,
                Some(&json!({"cancelled":true})),
                5
            )?);
            assert!(!attempt_cas_in(
                steve_store::testkit::sqlite_writer(tx),
                "a",
                2,
                "running",
                None,
                None,
                6
            )?);
            assert!(turn_cas_in(tx, "t", 1, &end, 5)?);
            assert!(!turn_cas_in(tx, "t", 2, &running, 6)?);
            assert!(session_cas_in(
                tx,
                "s",
                3,
                &SessionUpdate {
                    phase: "ready",
                    active_attempt: None,
                    release_pending: false
                },
                6
            )?);
            command(tx, "op", None)?;
            assert_eq!(
                t.store
                    .read(|r| steve_store::node_commands::record(r, "op", None))?
                    .unwrap()
                    .state,
                "pending"
            );
            Ok(())
        })
        .unwrap();
}

#[test]
fn cancel_attempt_with_mode_is_monotonic_and_persists_after_prompt() {
    use steve_node_api::{Cancel, CancelMode, Command, GrantId, OperationId, Timestamp};

    let t = fresh();
    ready(&t);
    t.store
        .write::<_, StoreError>(|tx| {
            claim_in(tx, "s", "t", 2)?;
            attempt(tx)?;
            let read_mode =
                |tx: &mut steve_store::W<'_>| -> Result<Option<CancelMode>, StoreError> {
                    Ok(steve_store::node_turns::started_by(tx, "op")?
                        .unwrap()
                        .cancel_mode)
                };
            assert_eq!(read_mode(tx)?, None);
            assert!(steve_store::node_write::cancel_attempt_with_mode_in(
                tx,
                "a",
                0,
                CancelMode::AfterPrompt,
                3
            )?);
            assert_eq!(read_mode(tx)?, Some(CancelMode::AfterPrompt));
            let r1 = steve_store::node_turns::retry_state(tx, "t")?;
            assert_eq!(r1.ordinal, 0);
            assert_eq!(r1.cancel_mode, Some(CancelMode::AfterPrompt));

            // Immediate dominates AfterPrompt.
            assert!(steve_store::node_write::cancel_attempt_with_mode_in(
                tx,
                "a",
                1,
                CancelMode::Immediate,
                4
            )?);
            assert_eq!(read_mode(tx)?, Some(CancelMode::Immediate));
            let r2 = steve_store::node_turns::retry_state(tx, "t")?;
            assert_eq!(r2.cancel_mode, Some(CancelMode::Immediate));

            // Later AfterPrompt never downgrades Immediate.
            assert!(steve_store::node_write::cancel_attempt_with_mode_in(
                tx,
                "a",
                2,
                CancelMode::AfterPrompt,
                5
            )?);
            assert_eq!(read_mode(tx)?, Some(CancelMode::Immediate));

            // `dispatch::cancel_command_summary` deserializes typed `Command<Cancel>` payloads
            // (covering both omitted default Immediate and explicit Immediate / AfterPrompt).
            let cancel_cmd = |op: &str, mode: CancelMode| {
                serde_json::to_value(Command {
                    id: OperationId::try_from(op.to_owned()).unwrap(),
                    issued_at: Timestamp(10),
                    accept_before: Timestamp(20),
                    grant: GrantId::try_from("g1".to_owned()).unwrap(),
                    body: Cancel {
                        target: OperationId::try_from("op".to_owned()).unwrap(),
                        reason: "test".into(),
                        mode,
                    },
                })
                .unwrap()
            };
            let after_req = cancel_cmd("c_after", CancelMode::AfterPrompt);
            assert!(
                after_req["body"].get("mode").is_some(),
                "AfterPrompt must serialize explicitly"
            );
            assert!(insert_command_in(
                tx,
                &NewCommand {
                    operation: "c_after",
                    node: "n",
                    method: "cancel",
                    request: &after_req,
                    digest: "d_after",
                    target_attempt: Some("a"),
                    dependency: None,
                },
                6
            )?);
            let s1 = steve_store::node_commands::dispatch::cancel_command_summary(tx, "a")?;
            assert_eq!((s1.total, s1.immediate), (1, false));

            let imm_req = cancel_cmd("c_imm", CancelMode::Immediate);
            assert!(
                imm_req["body"].get("mode").is_none(),
                "Immediate omits wire mode field via serde default"
            );
            assert!(insert_command_in(
                tx,
                &NewCommand {
                    operation: "c_imm",
                    node: "n",
                    method: "cancel",
                    request: &imm_req,
                    digest: "d_imm",
                    target_attempt: Some("a"),
                    dependency: None,
                },
                7
            )?);
            let s2 = steve_store::node_commands::dispatch::cancel_command_summary(tx, "a")?;
            assert_eq!((s2.total, s2.immediate), (2, true));
            Ok(())
        })
        .unwrap();
    t.store
        .fixture_write(|c| {
            let err_range = c
                .execute(
                    "UPDATE runtime_attempts SET cancel_after_prompt=2 WHERE attempt_id='a'",
                    [],
                )
                .unwrap_err();
            assert!(
                err_range.to_string().contains("CHECK"),
                "unexpected check error: {err_range}"
            );
            let err_pair = c
                .execute(
                    "UPDATE runtime_attempts SET cancel_requested=0, cancel_after_prompt=1 WHERE attempt_id='a'",
                    [],
                )
                .unwrap_err();
            assert!(
                err_pair.to_string().contains("CHECK"),
                "CHECK must reject cancel_after_prompt=1 with cancel_requested=0: {err_pair}"
            );
            Ok(())
        })
        .unwrap();
}

#[test]
fn after_prompt_attempt_inserts_cleanly_stays_stall_visible_and_expedites_retry() {
    use steve_node_api::CancelMode;

    let t = fresh();
    ready(&t);
    t.store
        .write::<_, StoreError>(|tx| {
            claim_in(tx, "s", "t", 2)?;
            assert!(insert_attempt_in(
                steve_store::testkit::sqlite_writer(tx),
                &NewAttempt {
                    id: "a",
                    turn: "t",
                    ordinal: 0,
                    node: "n",
                    operation: "op",
                    execution: &json!({"attempt": "a"}),
                    spec: &json!({"prompt": "hello"}),
                    digest: "digest",
                    cancel_mode: Some(CancelMode::AfterPrompt),
                },
                2,
            )?);
            assert!(turn_cas_in(
                tx,
                "t",
                0,
                &TurnUpdate {
                    state: "running",
                    active_attempt: Some("a"),
                    retry_ordinal: 0,
                    applied: false,
                },
                2,
            )?);
            assert!(session_cas_in(
                tx,
                "s",
                2,
                &SessionUpdate {
                    phase: "active",
                    active_attempt: Some("a"),
                    release_pending: false,
                },
                2,
            )?);
            assert!(attempt_cas_in(
                steve_store::testkit::sqlite_writer(tx),
                "a",
                0,
                "running",
                None,
                None,
                3,
            )?);

            let mode = steve_store::node_turns::started_by(tx, "op")?
                .unwrap()
                .cancel_mode;
            assert_eq!(mode, Some(CancelMode::AfterPrompt));

            // Stall observation excludes Immediate cancels only; AfterPrompt remains observed.
            let active = steve_store::node_write::stall::running(tx, "n")?;
            assert_eq!(active.len(), 1);
            assert_eq!(active[0].attempt, "a");

            assert!(steve_store::node_write::cancel_attempt_with_mode_in(
                tx,
                "a",
                1,
                CancelMode::Immediate,
                4,
            )?);
            assert!(steve_store::node_write::stall::running(tx, "n")?.is_empty());

            // `expedite_start_turn` pulls future `retry_at` back to `now` without delaying past due.
            assert!(insert_command_in(
                tx,
                &NewCommand {
                    operation: "op",
                    node: "n",
                    method: "start_turn",
                    request: &json!({"op": "op"}),
                    digest: "d_op",
                    target_attempt: Some("a"),
                    dependency: None,
                },
                100,
            )?);
            steve_store::node_commands::dispatch::postpone(tx, "op", 50_000, 100)?;
            assert_eq!(
                steve_store::node_commands::dispatch::next_retry(tx, "n", 100)?,
                Some(50_000)
            );
            steve_store::node_commands::dispatch::expedite_start_turn(tx, "op", 200)?;
            assert_eq!(
                steve_store::node_commands::dispatch::next_retry(tx, "n", 200)?,
                None,
                "expedite_start_turn must make future retry immediately due"
            );
            let updated_after: i64 = steve_store::testkit::sqlite_writer(tx)
                .query_row(
                    "SELECT updated FROM node_commands WHERE operation_id='op'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(updated_after, 200);
            steve_store::node_commands::dispatch::expedite_start_turn(tx, "op", 999)?;
            assert_eq!(
                steve_store::node_commands::dispatch::next_retry(tx, "n", 150)?,
                Some(200),
                "expedite_start_turn must not push an already-due retry_at forward"
            );

            // Send-level backoff after leasing (`lease_generation > 0`) must stay intact.
            steve_store::testkit::sqlite_writer(tx)
                .execute(
                    "UPDATE node_commands SET lease_generation = 1 WHERE operation_id = 'op'",
                    [],
                )
                .unwrap();
            steve_store::node_commands::dispatch::postpone(tx, "op", 60_000, 250)?;
            steve_store::node_commands::dispatch::expedite_start_turn(tx, "op", 300)?;
            assert_eq!(
                steve_store::node_commands::dispatch::next_retry(tx, "n", 300)?,
                Some(60_000),
                "expedite_start_turn must not override Node-requested send backoff"
            );
            let (retry_after, updated_leased): (i64, i64) = steve_store::testkit::sqlite_writer(tx)
                .query_row(
                    "SELECT retry_at, updated FROM node_commands WHERE operation_id='op'",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap();
            assert_eq!((retry_after, updated_leased), (60_000, 250));
            Ok(())
        })
        .unwrap();
}

#[test]
fn permission_rows_replay_cas_due_and_per_attempt() {
    let t = fresh();
    ready(&t);
    t.store
        .write::<_, StoreError>(|tx| {
            claim_in(tx, "s", "t", 2)?;
            attempt(tx)?;
            let p =
                |decision: &'static str, permission: &'static str, expires_at: i64| NewPermission {
                    decision,
                    node: "n",
                    session: "s",
                    attempt: "a",
                    permission,
                    request: &serde_json::Value::Null,
                    expires_at,
                    resolver: "ask_owner",
                };
            assert!(insert_permission_in(
                steve_store::testkit::sqlite_writer(tx),
                &p("d1", "p1", 100),
                1
            )?);
            // the same request of the same attempt again (a replay) is not a second card
            assert!(!insert_permission_in(
                steve_store::testkit::sqlite_writer(tx),
                &p("d1b", "p1", 100),
                1
            )?);
            assert!(insert_permission_in(
                steve_store::testkit::sqlite_writer(tx),
                &p("d2", "p2", 500),
                1
            )?);
            let r =
                permission_in(steve_store::testkit::sqlite_writer(tx), "n", "a", "p1")?.unwrap();
            assert_eq!((r.decision.as_str(), r.state.as_str()), ("d1", "waiting"));
            assert!(
                permission_in(steve_store::testkit::sqlite_writer(tx), "n", "other", "p1")?
                    .is_none()
            );
            let due: Vec<String> =
                due_permissions_in(steve_store::testkit::sqlite_writer(tx), "n", 200, 10)?
                    .into_iter()
                    .map(|r| r.decision)
                    .collect();
            assert_eq!(due, ["d1"]);
            assert!(
                due_permissions_in(
                    steve_store::testkit::sqlite_writer(tx),
                    "other_node",
                    200,
                    10
                )?
                .is_empty()
            );
            assert!(permission_cas_in(
                steve_store::testkit::sqlite_writer(tx),
                "d1",
                r.revision,
                "answering",
                None,
                2
            )?);
            // a stale revision changes nothing
            assert!(!permission_cas_in(
                steve_store::testkit::sqlite_writer(tx),
                "d1",
                r.revision,
                "expired",
                None,
                2
            )?);
            assert!(
                due_permissions_in(steve_store::testkit::sqlite_writer(tx), "n", 1_000, 10)?
                    .iter()
                    .all(|r| r.decision == "d2")
            );
            assert_eq!(
                permissions_of_attempt_in(steve_store::testkit::sqlite_writer(tx), "a")?.len(),
                2
            );
            let r2 =
                permission_of_decision_in(steve_store::testkit::sqlite_writer(tx), "d2")?.unwrap();
            assert!(permission_cas_in(
                steve_store::testkit::sqlite_writer(tx),
                "d2",
                r2.revision,
                "applied",
                None,
                3
            )?);
            let open: Vec<String> =
                permissions_of_attempt_in(steve_store::testkit::sqlite_writer(tx), "a")?
                    .into_iter()
                    .map(|r| r.decision)
                    .collect();
            assert_eq!(open, ["d1"]);
            Ok(())
        })
        .unwrap();
}

#[test]
fn desired_config_round_trip_leaves_the_revision_and_configuring_is_a_phase() {
    let t = fresh();
    ready(&t);
    t.store
        .write::<_, StoreError>(|tx| {
            assert_eq!(
                t.store.read(
                    |r| steve_store::node_sessions::desired_config::<serde_json::Value>(r, "s")
                )?,
                None
            );
            let rev: i64 = steve_store::testkit::sqlite_writer(tx).query_row(
                "SELECT revision FROM runtime_sessions WHERE session_id='s'",
                [],
                |r| r.get(0),
            )?;
            t.store.write(|w| {
                steve_store::node_sessions::set_desired_config(w, "s", Some(&json!({"x": 1})), 5)
            })?;
            assert_eq!(
                t.store.read(
                    |r| steve_store::node_sessions::desired_config::<serde_json::Value>(r, "s")
                )?,
                Some(json!({"x": 1}))
            );
            let after: i64 = steve_store::testkit::sqlite_writer(tx).query_row(
                "SELECT revision FROM runtime_sessions WHERE session_id='s'",
                [],
                |r| r.get(0),
            )?;
            assert_eq!(rev, after);
            t.store.write(|w| {
                steve_store::node_sessions::set_desired_config::<serde_json::Value>(w, "s", None, 6)
            })?;
            assert_eq!(
                t.store.read(
                    |r| steve_store::node_sessions::desired_config::<serde_json::Value>(r, "s")
                )?,
                None
            );
            let configuring = SessionUpdate {
                phase: "configuring",
                active_attempt: None,
                release_pending: false,
            };
            assert!(session_cas_in(tx, "s", after, &configuring, 7)?);
            let bad = SessionUpdate {
                phase: "nonsense",
                active_attempt: None,
                release_pending: false,
            };
            assert!(session_cas_in(tx, "s", after + 1, &bad, 7).is_err());
            Ok(())
        })
        .unwrap();
}

/// Minimal command fixture: scheduling counts actual turn operations, never the UI's status rows.
fn room_command(
    tx: &mut steve_store::W<'_>,
    op: &str,
    node: &str,
    method: &str,
    dep: Option<&str>,
) -> Result<()> {
    assert!(insert_command_in(
        tx,
        &NewCommand {
            operation: op,
            node,
            method,
            request: &json!({"body":{"session":op}}),
            digest: "digest",
            target_attempt: None,
            dependency: dep,
        },
        1
    )?);
    Ok(())
}

#[test]
fn capacity_defaults_to_32_and_only_unsent_turns_queue_in_order() {
    let t = fresh();
    t.store
        .write::<_, StoreError>(|tx| {
            assert_eq!(session_limit(tx, HUB_NODE)?, 32);
            assert_eq!(session_limit(tx, "n")?, 32);
            for i in 0..33 {
                room_command(tx, &format!("turn_{i}"), "n", "start_turn", None)?;
            }
            for i in 0..32 {
                let l = lease_command_in(tx, "n", "w", 2, 100)?.unwrap();
                assert_eq!(l.operation, format!("turn_{i}"));
                merge_receipt_in(tx, &l.operation, ReceiptState::Active, false, &json!({}), 2)?;
            }
            assert_eq!(
                session_room(tx, "n")?,
                SessionRoom {
                    running: 32,
                    max: 32,
                    waiting: 1
                }
            );
            assert!(lease_command_in(tx, "n", "w", 2, 100)?.is_none());
            assert_eq!(sessions_waiting_for_room(tx)?[0].0, "turn_32");
            // Commands that can free room or answer a running harness must pass the waiting turn.
            for method in [
                "cancel",
                "resolve_permission",
                "release_session",
                "start_job",
                "exec",
            ] {
                room_command(tx, method, "n", method, None)?;
                assert_eq!(
                    lease_command_in(tx, "n", "w", 2, 100)?.unwrap().operation,
                    method
                );
            }
            // Other Nodes have their own room.
            room_command(tx, "other", "other", "start_turn", None)?;
            assert_eq!(
                lease_command_in(tx, "other", "w", 2, 100)?
                    .unwrap()
                    .operation,
                "other"
            );
            merge_receipt_in(tx, "turn_0", ReceiptState::Finished, true, &json!({}), 3)?;
            let l = lease_command_in(tx, "n", "w", 3, 100)?.unwrap();
            assert_eq!(l.operation, "turn_32");
            assert_eq!(
                l.digest, "digest",
                "waiting never rewrites the execution identity"
            );
            assert!(sessions_waiting_for_room(tx)?.is_empty());
            Ok(())
        })
        .unwrap();
}

#[test]
fn capacity_changes_apply_at_dispatch_without_interrupting_current_turns() {
    let t = fresh();
    t.store.write::<_, StoreError>(|tx| {
        steve_store::testkit::sqlite_writer(tx).execute("INSERT INTO devices(id,name,roles,max_sessions,seen,created) VALUES ('hub','Hub','[]',1,1,1)", [])?;
        for op in ["first", "second", "third"] { room_command(tx, op, HUB_NODE, "start_turn", None)?; }
        let first = lease_command_in(tx, HUB_NODE, "w", 2, 100)?.unwrap();
        // An in-flight/uncertain send occupies a slot; a definitive refusal releases it.
        assert_eq!(session_room(tx, HUB_NODE)?.running, 1);
        assert!(lease_command_in(tx, HUB_NODE, "w", 2, 100)?.is_none());
        assert!(retry_command_in(tx, &first, 2, 2, false)?);
        let again = lease_command_in(tx, HUB_NODE, "w", 2, 100)?.unwrap();
        assert_eq!(again.operation, first.operation);
        assert!(retry_command_in(tx, &again, 2, 2, true)?);
        // An unknown send may be looked up/resent under the same id, even while full.
        let known = lease_command_in(tx, HUB_NODE, "w", 2, 100)?.unwrap();
        assert!(known.maybe_sent);
        merge_receipt_in(tx, &known.operation, ReceiptState::Unknown, false, &json!({}), 2)?;
        assert!(lease_command_in(tx, HUB_NODE, "w", 2, 100)?.is_none());
        steve_store::testkit::sqlite_writer(tx).execute("UPDATE devices SET max_sessions=2 WHERE id='hub'", [])?;
        let second = lease_command_in(tx, HUB_NODE, "w", 3, 100)?.unwrap();
        assert_eq!(second.operation, "second");
        merge_receipt_in(tx, "second", ReceiptState::Active, false, &json!({}), 3)?;
        steve_store::testkit::sqlite_writer(tx).execute("UPDATE devices SET max_sessions=1 WHERE id='hub'", [])?;
        assert_eq!(session_room(tx, HUB_NODE)?.running, 2, "lowering does not end work");
        assert!(lease_command_in(tx, HUB_NODE, "w", 3, 100)?.is_none());
        merge_receipt_in(tx, "first", ReceiptState::Finished, true, &json!({}), 4)?;
        assert!(lease_command_in(tx, HUB_NODE, "w", 4, 100)?.is_none());
        merge_receipt_in(tx, "second", ReceiptState::Finished, true, &json!({}), 5)?;
        assert_eq!(lease_command_in(tx, HUB_NODE, "w", 5, 100)?.unwrap().operation, "third");
        Ok(())
    }).unwrap();
}

#[test]
fn capacity_wait_reasons_exclude_unready_dependencies_and_preserve_node_refusals() {
    let t = fresh();
    t.store
        .write::<_, StoreError>(|tx| {
            room_command(tx, "prepare", "n", "prepare_workspace", None)?;
            room_command(tx, "unready", "n", "start_turn", Some("prepare"))?;
            room_command(tx, "storage", "n", "start_turn", None)?;
            steve_store::testkit::sqlite_writer(tx).execute(
                "UPDATE node_commands SET receipt=? WHERE operation_id='storage'",
                [json!({"last_error":{"safe_detail":"journal storage full"}}).to_string()],
            )?;
            let waits = sessions_waiting_for_room(tx)?;
            assert_eq!(waits.len(), 1);
            assert_eq!(waits[0].0, "storage");
            assert_eq!(waits[0].1.reason, "node");
            assert_eq!(waits[0].1.detail.as_deref(), Some("journal storage full"));
            assert_eq!(
                session_room(tx, "n")?.waiting,
                1,
                "preparation is not a capacity wait"
            );
            merge_receipt_in(tx, "storage", ReceiptState::Active, false, &json!({}), 2)?;
            assert!(
                sessions_waiting_for_room(tx)?.is_empty(),
                "accepted work loses the old retry reason"
            );
            Ok(())
        })
        .unwrap();
}

#[test]
fn concurrent_capacity_leases_have_only_32_winners_and_survive_reopen() {
    let t = fresh();
    t.store
        .write::<_, StoreError>(|tx| {
            for i in 0..34 {
                room_command(tx, &format!("turn_{i}"), "n", "start_turn", None)?;
            }
            Ok(())
        })
        .unwrap();
    let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
    let joins: Vec<_> = (0..2)
        .map(|worker| {
            let s = t.store.clone();
            let b = barrier.clone();
            std::thread::spawn(move || {
                b.wait();
                let mut won = 0;
                for _ in 0..34 {
                    if s.write::<_, StoreError>(|tx| {
                        lease_command_in(tx, "n", &format!("w{worker}"), 2, 100)
                    })
                    .unwrap()
                    .is_some()
                    {
                        won += 1;
                    }
                }
                won
            })
        })
        .collect();
    assert_eq!(
        joins.into_iter().map(|j| j.join().unwrap()).sum::<i32>(),
        32
    );
    let reopened = steve_store::Store::open(t.store.path(), steve_store::NoPublisher).unwrap();
    reopened
        .write::<_, StoreError>(|tx| {
            assert_eq!(
                session_room(tx, "n")?,
                SessionRoom {
                    running: 32,
                    max: 32,
                    waiting: 2
                }
            );
            assert!(lease_command_in(tx, "n", "restarted", 3, 100)?.is_none());
            Ok(())
        })
        .unwrap();
}
