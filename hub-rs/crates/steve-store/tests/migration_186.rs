//! 186: daily digest parent items, child batch tracking, typed auto_outputs contract, and todo inferred_kind (#1202).

use rusqlite::{Connection, params};
use steve_store::auto_outputs::{self, AutoOutputError, NewAutoOutput};
use steve_store::digest::{BatchRun, DailyParent, NewBatchRun, NewDailyParent};
use steve_store::{NoPublisher, Store, db};
use steve_types::{AskKind, AudienceKind, AutoOutputSeverity, InferredTodoKind, ProducerKind};

#[test]
fn migration_186_creates_digest_hierarchy_and_enforces_auto_output_contracts() {
    let migration_sql = include_str!("../migrations/186.sql");
    let before = db::MIGRATIONS
        .iter()
        .position(|sql| *sql == migration_sql)
        .expect("186.sql registered in db::MIGRATIONS");
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("steve_186.sqlite3");
    db::testkit::migrate_to(&path, before).unwrap();

    {
        let c = Connection::open(&path).unwrap();
        c.execute_batch(
            "INSERT INTO workspaces(id,name,created) VALUES('default','Fixture',1);
             INSERT INTO bots(id,workspace_id,name,harness,updated)
               VALUES('bot_digest','default','Digest Bot','codex',1);
             INSERT INTO flows(id,workspace_id,kind,name,description,enabled,graph,version,origin,origin_label,deleted,created_by,created,updated)
               VALUES('flw_digest','default','schedule','对话整理','',1,'{}',1,'me','',0,'owner',1,1);
             INSERT INTO items(id,workspace_id,no,title,bot_id,phase,created,updated)
               VALUES('ST-P','default',1,'对话整理 · 12-07',NULL,'active',1,1),
                     ('ST-C','default',2,'对话整理 · 12-07 · 第 1 批','bot_digest','active',2,2);
             INSERT INTO todos(id,workspace_id,owner,text,source,writer,created,updated)
               VALUES('td_legacy','default','owner','Existing todo','you','owner',1,1);",
        )
        .unwrap();
    }

    let store = Store::open(&path, NoPublisher).unwrap();
    assert_eq!(store.schema_compat().unwrap().schema, db::SCHEMA_VERSION);

    // Pre-existing todos keep NULL inferred_kind.
    let legacy_todo = store
        .read(|r| steve_store::digest::Todos(r).get("default", "td_legacy"))
        .unwrap()
        .unwrap();
    assert_eq!(legacy_todo.inferred_kind, None);

    // Contract rejects empty headline and missing owner ref.
    let err_empty = store
        .write(|w| {
            auto_outputs::insert(
                w,
                &NewAutoOutput {
                    ws: "default",
                    producer_kind: ProducerKind::Digest,
                    producer_id: "flw_digest",
                    audience_kind: AudienceKind::Owner,
                    audience_ref: Some("owner"),
                    ask_kind: AskKind::Do,
                    due: None,
                    severity: AutoOutputSeverity::Normal,
                    headline: "   ",
                    source_conv: None,
                    source_message_id: None,
                    source_label: None,
                    source_href: None,
                    target_kind: None,
                    target_id: None,
                    parent_item_id: Some("ST-P"),
                    child_item_id: Some("ST-C"),
                    dedupe_key: None,
                    now: 10,
                },
            )
        })
        .unwrap_err();
    assert!(matches!(err_empty, AutoOutputError::EmptyHeadline));

    let err_owner = store
        .write(|w| {
            auto_outputs::insert(
                w,
                &NewAutoOutput {
                    ws: "default",
                    producer_kind: ProducerKind::Digest,
                    producer_id: "flw_digest",
                    audience_kind: AudienceKind::Owner,
                    audience_ref: None,
                    ask_kind: AskKind::Decide,
                    due: None,
                    severity: AutoOutputSeverity::Normal,
                    headline: "Approval waiting",
                    source_conv: None,
                    source_message_id: None,
                    source_label: None,
                    source_href: None,
                    target_kind: None,
                    target_id: None,
                    parent_item_id: Some("ST-P"),
                    child_item_id: Some("ST-C"),
                    dedupe_key: None,
                    now: 10,
                },
            )
        })
        .unwrap_err();
    assert!(matches!(err_owner, AutoOutputError::MissingOwnerRef));

    // Parent/child repository CRUD + deduped auto_outputs.
    let (ao1, ao_null_1, ao_null_2) = store
        .write(|w| {
            let parent_id = w.digest_batches().insert_daily_parent(&NewDailyParent {
                ws: "default",
                flow_id: "flw_digest",
                local_day: "2026-12-07",
                parent_item_id: "ST-P",
                schedule_name: "对话整理",
                backlog_initial: 50,
                now: 10,
            })?;
            assert_eq!(parent_id, "ST-P");
            let winning = w.digest_batches().insert_daily_parent(&NewDailyParent {
                ws: "default",
                flow_id: "flw_digest",
                local_day: "2026-12-07",
                parent_item_id: "ST-P-DUP",
                schedule_name: "对话整理",
                backlog_initial: 50,
                now: 11,
            })?;
            assert_eq!(winning, "ST-P");
            assert_eq!(w.digest_batches().next_batch_no("default", "ST-P")?, 1);
            w.digest_batches().insert_batch_run(&NewBatchRun {
                child_item_id: "ST-C",
                parent_item_id: "ST-P",
                ws: "default",
                flow_id: "flw_digest",
                flow_run_id: "run_1",
                batch_no: 1,
                backlog_at_start: 50,
                now: 11,
            })?;
            assert_eq!(w.digest_batches().next_batch_no("default", "ST-P")?, 2);
            let id = auto_outputs::insert(
                w,
                &NewAutoOutput {
                    ws: "default",
                    producer_kind: ProducerKind::Digest,
                    producer_id: "flw_digest",
                    audience_kind: AudienceKind::Owner,
                    audience_ref: Some("owner"),
                    ask_kind: AskKind::Do,
                    due: None,
                    severity: AutoOutputSeverity::SecurityExposure,
                    headline: "Detected plaintext secret",
                    source_conv: Some("chan:sp_1"),
                    source_message_id: Some("m_1"),
                    source_label: Some("General"),
                    source_href: Some("#/channels/space/sp_1"),
                    target_kind: Some("todo"),
                    target_id: Some("td_1"),
                    parent_item_id: Some("ST-P"),
                    child_item_id: Some("ST-C"),
                    dedupe_key: Some("sec:m_1"),
                    now: 12,
                },
            )
            .map_err(|e| steve_store::StoreError::Hook(e.to_string()))?;
            let dup = auto_outputs::insert(
                w,
                &NewAutoOutput {
                    ws: "default",
                    producer_kind: ProducerKind::Digest,
                    producer_id: "flw_digest",
                    audience_kind: AudienceKind::Owner,
                    audience_ref: Some("owner"),
                    ask_kind: AskKind::Do,
                    due: None,
                    severity: AutoOutputSeverity::SecurityExposure,
                    headline: "Detected plaintext secret",
                    source_conv: Some("chan:sp_1"),
                    source_message_id: Some("m_1"),
                    source_label: Some("General"),
                    source_href: Some("#/channels/space/sp_1"),
                    target_kind: Some("todo"),
                    target_id: Some("td_1"),
                    parent_item_id: Some("ST-P"),
                    child_item_id: Some("ST-C"),
                    dedupe_key: Some("sec:m_1"),
                    now: 13,
                },
            )
            .map_err(|e| steve_store::StoreError::Hook(e.to_string()))?;
            assert_eq!(id, dup);
            let n1 = auto_outputs::insert(
                w,
                &NewAutoOutput {
                    ws: "default",
                    producer_kind: ProducerKind::Digest,
                    producer_id: "flw_digest",
                    audience_kind: AudienceKind::Record,
                    audience_ref: None,
                    ask_kind: AskKind::None,
                    due: None,
                    severity: AutoOutputSeverity::Normal,
                    headline: "Summary packet 1",
                    source_conv: None,
                    source_message_id: None,
                    source_label: None,
                    source_href: None,
                    target_kind: None,
                    target_id: None,
                    parent_item_id: Some("ST-P"),
                    child_item_id: Some("ST-C"),
                    dedupe_key: None,
                    now: 14,
                },
            )
            .map_err(|e| steve_store::StoreError::Hook(e.to_string()))?;
            let n2 = auto_outputs::insert(
                w,
                &NewAutoOutput {
                    ws: "default",
                    producer_kind: ProducerKind::Digest,
                    producer_id: "flw_digest",
                    audience_kind: AudienceKind::Record,
                    audience_ref: None,
                    ask_kind: AskKind::None,
                    due: None,
                    severity: AutoOutputSeverity::Normal,
                    headline: "Summary packet 2",
                    source_conv: None,
                    source_message_id: None,
                    source_label: None,
                    source_href: None,
                    target_kind: None,
                    target_id: None,
                    parent_item_id: Some("ST-P"),
                    child_item_id: Some("ST-C"),
                    dedupe_key: None,
                    now: 15,
                },
            )
            .map_err(|e| steve_store::StoreError::Hook(e.to_string()))?;
            assert_ne!(n1, n2);
            Ok::<_, steve_store::StoreError>((id, n1, n2))
        })
        .unwrap();

    let (parent, batches, outputs): (Option<DailyParent>, Vec<BatchRun>, _) = store
        .read(|r| {
            Ok::<_, steve_store::StoreError>((
                r.digest_batches()
                    .daily_parent("default", "flw_digest", "2026-12-07")?,
                r.digest_batches().batches_for_parent("default", "ST-P")?,
                auto_outputs::list_for_parent(r, "default", "ST-P")?,
            ))
        })
        .unwrap();
    assert_eq!(parent.unwrap().backlog_initial, 50);
    assert_eq!(batches.len(), 1);
    assert_eq!(batches[0].batch_no, 1);
    assert_eq!(outputs.len(), 3);
    assert_eq!(outputs[0].id, ao1);
    assert_eq!(outputs[0].severity, AutoOutputSeverity::SecurityExposure);
    assert_eq!(outputs[1].id, ao_null_1);
    assert_eq!(outputs[2].id, ao_null_2);
    drop(store);

    // SQLite CHECK constraints reject invalid inferred_kind / blank headline directly.
    {
        let c = Connection::open(&path).unwrap();
        let bad_kind = c
            .execute(
                "INSERT INTO todos(id,workspace_id,owner,text,origin_kind,origin_source_ref,writer,created,updated,inferred_kind)
                 VALUES('td_bad','default','owner','x','inferred','{\"kind\":\"flow_source\",\"source\":\"digest\"}','steve',1,1,'noise')",
                [],
            )
            .unwrap_err();
        assert!(
            bad_kind.to_string().contains("CHECK constraint"),
            "{bad_kind}"
        );

        let bad_headline = c
            .execute(
                "INSERT INTO auto_outputs(id,workspace_id,producer_kind,producer_id,audience_kind,audience_ref,ask_kind,severity,headline,created)
                 VALUES('ao_bad','default','digest','flw_digest','record',NULL,'none','normal','   ',1)",
                [],
            )
            .unwrap_err();
        assert!(
            bad_headline.to_string().contains("CHECK constraint"),
            "{bad_headline}"
        );

        c.execute(
            "INSERT INTO todos(id,workspace_id,owner,text,origin_kind,origin_source_ref,writer,created,updated,inferred_kind)
             VALUES(?1,'default','owner','Please review','inferred','{\"kind\":\"flow_source\",\"source\":\"digest\"}','steve',1,1,?2)",
            params!["td_ok", InferredTodoKind::RequestToOwner.as_str()],
        )
        .unwrap();
    }

    // Reopening Store is idempotent.
    let reopened = Store::open(&path, NoPublisher).unwrap();
    let td = reopened
        .read(|r| steve_store::digest::Todos(r).get("default", "td_ok"))
        .unwrap()
        .unwrap();
    assert_eq!(td.inferred_kind, Some(InferredTodoKind::RequestToOwner));
}
