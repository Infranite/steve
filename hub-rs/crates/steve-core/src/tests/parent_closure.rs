use crate::cycle::CloseKind;
use crate::repo::{NewItem, Parent, WS};
use crate::runtime::AgentRuntime;
use crate::testkit::Kit;
use crate::{ItemAction, patch};

fn child(k: &Kit, parent: &str) -> String {
    k.db()
        .item_create(
            WS,
            &NewItem {
                title: "child".into(),
                goal: "unfinished".into(),
                bot_id: "dev".into(),
                project_id: None,
                kind: None,
                phase: None,
                source: None,
                parent: Some(Parent {
                    item: Some(Some(parent.into())),
                    ..Default::default()
                }),
                tags: k.task_tags(WS),
                requested_by: None,
                title_fallback: false,
                origin: steve_types::ItemOrigin::Derived {
                    parent: parent.to_owned(),
                },
            },
        )
        .unwrap()
        .id
}

#[test]
fn completed_and_abandoned_parents_retire_children_without_claiming_their_success() {
    for finish in [true, false] {
        let k = Kit::new();
        let parent = k.item("run", "执行", None);
        let open = child(&k, &parent);
        let failed = child(&k, &parent);
        k.core
            .tx()
            .request_cycle_stop(&failed, CloseKind::Fail, "workflow", "review failed", None)
            .unwrap();
        let success = child(&k, &parent);
        k.finish(&success).unwrap();
        let cancelled = child(&k, &parent);
        k.core
            .tx()
            .request_cycle_stop(
                &cancelled,
                CloseKind::Cancel,
                "me",
                "independently cancelled",
                None,
            )
            .unwrap();
        let archived = child(&k, &parent);
        k.core
            .tx()
            .request_cycle_stop(&archived, CloseKind::Fail, "workflow", "old failure", None)
            .unwrap();
        k.db()
            .item_patch(&archived, patch![archived: true])
            .unwrap();
        let untouched = [success.clone(), cancelled.clone(), archived.clone()]
            .map(|id| k.db().item(&id).unwrap().unwrap());
        let sid = k.session(&open, "idle");
        k.decision(&open, Some(&sid), "ask", "item", &["yes"]);
        k.db().queue_add(&sid, "stale start", "steve", &[]).unwrap();
        if finish {
            k.finish(&parent).unwrap();
            k.pump_outbox();
        } else {
            k.core.item_action(&parent, ItemAction::Drop, "me").unwrap();
        }
        for id in [&open, &failed] {
            let i = k.db().item(id).unwrap().unwrap();
            assert_eq!(i.phase.as_str(), "closed");
            assert!(i.archived);
            assert!(
                k.timeline_texts(id)
                    .iter()
                    .any(|message| message.contains(&format!("随父事项 {parent} 结束")))
            );
            assert_ne!(i.outcome.as_deref(), Some("completed"));
            assert!(k.open_kinds(id).is_empty());
        }
        assert_eq!(
            k.db().item(&open).unwrap().unwrap().outcome.as_deref(),
            Some("cancelled")
        );
        // The historical review verdict is immutable; archiving records why it is no longer work.
        assert_eq!(
            k.db().item(&failed).unwrap().unwrap().outcome.as_deref(),
            Some("failed")
        );
        assert_eq!(k.db().session(&sid).unwrap().unwrap().status, "ended");
        assert!(k.db().queued(&sid).unwrap().is_empty());
        for i in untouched {
            let after = k.db().item(&i.id).unwrap().unwrap();
            assert_eq!(after.closed_reason, i.closed_reason);
            assert_eq!(after.archived, i.archived);
            assert_eq!(after.outcome, i.outcome);
        }
    }
}

#[test]
fn upgrade_reconciles_nested_retired_attempts_idempotently_even_with_resume_disabled() {
    let k = Kit::with(|c| {
        c.no_resume = true;
    });
    // Fixture represents a database from an older installation, with no in-memory graph.
    let parent = k.item("done", "收尾", None);
    let old = child(&k, &parent);
    k.core
        .tx()
        .request_cycle_stop(&old, CloseKind::Fail, "workflow", "old failure", None)
        .unwrap();
    let nested = child(&k, &old);
    let unrelated = k.item("run", "执行", None);
    let reopened = k.reopened();
    reopened.lifecycle_tick().unwrap();
    let before = k.timeline_texts(&nested);
    reopened.lifecycle_tick().unwrap();
    assert_eq!(k.timeline_texts(&nested), before);
    for id in [&old, &nested] {
        let i = k.db().item(id).unwrap().unwrap();
        assert!(i.archived);
        assert_eq!(i.phase.as_str(), "closed");
        assert!(
            k.timeline_texts(id)
                .iter()
                .any(|message| message.contains("随父事项"))
        );
    }
    assert_eq!(
        k.db().item(&unrelated).unwrap().unwrap().phase.as_str(),
        "active"
    );
    assert!(k.rt.st().prompts.is_empty());
}

#[test]
fn a_child_turn_or_unknown_effect_must_settle_before_parent_cleanup_hides_it() {
    let k = Kit::new();
    let parent = k.item("run", "执行", None);
    let running = child(&k, &parent);
    let sid = k.session(&running, "idle");
    k.rt.prompt(&sid, "work", "steve", &[]).unwrap();
    let stop_gate = k.rt.stop_gate.write().unwrap();
    k.core.item_action(&parent, ItemAction::Drop, "me").unwrap();
    let i = k.db().item(&running).unwrap().unwrap();
    assert_eq!(i.phase.as_str(), "closing");
    assert!(!i.archived);
    drop(stop_gate);
    k.rt.end_turn(&k.core, &sid, "cancelled", None);
    k.core.lifecycle_tick().unwrap();
    assert!(k.db().item(&running).unwrap().unwrap().archived);

    let other = child(&k, &parent);
    let i = k.db().item(&other).unwrap().unwrap();
    let (op, _) = k
        .core
        .tx()
        .record_item_operation(
            &i,
            "external",
            None,
            true,
            "unknown",
            "external effect",
            serde_json::json!({}),
        )
        .unwrap();
    k.core.lifecycle_tick().unwrap();
    let i = k.db().item(&other).unwrap().unwrap();
    assert_eq!(i.phase.as_str(), "closing");
    assert!(!i.archived);
    k.core
        .tx()
        .settle_item_operation(&op.id, "succeeded", serde_json::json!({}))
        .unwrap();
    k.core.lifecycle_tick().unwrap();
    assert!(k.db().item(&other).unwrap().unwrap().archived);
}

#[test]
fn converge_digest_parent_closes_when_digest_disabled_despite_due_backlog() {
    let day_ms = 1_796_640_000_000_i64; // 2026-12-07T10:40:00Z
    let k = Kit::new();
    let parent = k
        .db()
        .item_create(
            WS,
            &NewItem {
                title: "对话整理 · 12-07".into(),
                goal: "每日汇总".into(),
                bot_id: "dev".into(),
                project_id: None,
                kind: None,
                phase: Some(steve_types::ItemPhase::Active),
                source: Some(("定时整理".into(), steve_types::ItemSourceKind::DigestParent)),
                parent: None,
                tags: Vec::new(),
                requested_by: None,
                title_fallback: false,
                origin: steve_types::ItemOrigin::Requested {
                    by: steve_types::RequestedBy::Schedule {
                        flow_id: "flw_digest".into(),
                    },
                },
            },
        )
        .unwrap();

    k.db()
        .store()
        .write(|w| -> steve_store::Result<()> {
            steve_store::FlowRows(w).create(&steve_store::NewFlowRow {
                id: "flw_digest",
                ws: WS,
                actor: "me",
                kind: "schedule",
                name: "对话整理",
                description: "",
                enabled: true,
                graph: &serde_json::json!({}),
                origin: "me",
                origin_label: "me",
                schedule: Some(&serde_json::json!({ "tz": "UTC" })),
                now: day_ms,
            })?;
            steve_store::digest::batches_on(w).insert_daily_parent(
                &steve_store::digest::NewDailyParent {
                    ws: WS,
                    flow_id: "flw_digest",
                    local_day: "2026-12-07",
                    parent_item_id: &parent.id,
                    schedule_name: "对话整理",
                    backlog_initial: 1,
                    now: day_ms,
                },
            )?;
            w.digest_packets()
                .bind_schedule(WS, Some("flw_digest"), day_ms)?;
            steve_store::WorkspaceSettings(w).set(
                WS,
                "digest",
                r#"{"enabled":true,"every_min":1,"packets":1}"#,
                day_ms,
            )?;
            w.digest_packets().insert(
                &steve_store::digest::NewPacket {
                    ws: WS,
                    conv: "space:fixture",
                    seq: 1,
                    kind: "window",
                    trigger: "quiet",
                    first_id: "m1",
                    last_id: "m1",
                    first_at: day_ms - 600_000,
                    last_at: day_ms - 600_000,
                    count: 1,
                    priority: 1,
                    facts: &serde_json::json!({}),
                    candidates: &serde_json::json!([]),
                },
                &[],
                day_ms - 600_000,
            )?;
            Ok(())
        })
        .unwrap();

    assert!(
        !k.core
            .converge_digest_parent(WS, &parent.id, false, day_ms + 5)
            .unwrap(),
        "enabled digest with due packet keeps daily parent active"
    );
    assert_eq!(k.phase(&parent.id), "active");

    k.db()
        .store()
        .write(|w| {
            steve_store::WorkspaceSettings(w).set(
                WS,
                "digest",
                r#"{"enabled":false,"every_min":1,"packets":1}"#,
                day_ms + 1,
            )
        })
        .unwrap();

    assert!(
        k.core
            .converge_digest_parent(WS, &parent.id, false, day_ms + 5)
            .unwrap(),
        "disabling digest closes daily parent even when due packet remains queued"
    );
    assert_eq!(k.phase(&parent.id), "closed");
}

#[test]
fn converge_digest_parent_commit_guard_refuses_close_on_concurrent_open_batch() {
    let day_ms = 1_796_640_000_000_i64; // 2026-12-07T10:40:00Z
    let k = Kit::new();
    let parent = k
        .db()
        .item_create(
            WS,
            &NewItem {
                title: "对话整理 · 12-07".into(),
                goal: "每日汇总".into(),
                bot_id: "dev".into(),
                project_id: None,
                kind: None,
                phase: Some(steve_types::ItemPhase::Active),
                source: Some(("定时整理".into(), steve_types::ItemSourceKind::DigestParent)),
                parent: None,
                tags: Vec::new(),
                requested_by: None,
                title_fallback: false,
                origin: steve_types::ItemOrigin::Requested {
                    by: steve_types::RequestedBy::Schedule {
                        flow_id: "flw_digest".into(),
                    },
                },
            },
        )
        .unwrap();

    k.db()
        .store()
        .write(|w| -> steve_store::Result<()> {
            steve_store::FlowRows(w).create(&steve_store::NewFlowRow {
                id: "flw_digest",
                ws: WS,
                actor: "me",
                kind: "schedule",
                name: "对话整理",
                description: "",
                enabled: true,
                graph: &serde_json::json!({}),
                origin: "me",
                origin_label: "me",
                schedule: Some(&serde_json::json!({ "tz": "UTC" })),
                now: day_ms,
            })?;
            steve_store::digest::batches_on(w).insert_daily_parent(
                &steve_store::digest::NewDailyParent {
                    ws: WS,
                    flow_id: "flw_digest",
                    local_day: "2026-12-07",
                    parent_item_id: &parent.id,
                    schedule_name: "对话整理",
                    backlog_initial: 0,
                    now: day_ms,
                },
            )?;
            Ok(())
        })
        .unwrap();

    // Snapshot the active daily parent before a concurrent child batch commits without bumping
    // the parent's `cas_revision`.
    let stale_parent = k.db().item(&parent.id).unwrap().unwrap();
    let child_id = child(&k, &parent.id);
    k.db()
        .store()
        .write(|w| {
            steve_store::digest::batches_on(w).insert_batch_run(&steve_store::digest::NewBatchRun {
                child_item_id: &child_id,
                parent_item_id: &parent.id,
                ws: WS,
                flow_id: "flw_digest",
                flow_run_id: "run_concurrent",
                batch_no: 1,
                backlog_at_start: 1,
                now: day_ms + 1,
            })
        })
        .unwrap();
    assert_eq!(
        k.db().item(&parent.id).unwrap().unwrap().cas_revision,
        stale_parent.cas_revision,
        "concurrent batch insert leaves parent cas_revision unchanged"
    );

    let close = crate::cycle::CloseRequest {
        kind: CloseKind::Complete,
        reason: "digest_day_drained".into(),
        policy: Some(crate::cycle::ClosePolicy::Automatic),
        ..crate::cycle::CloseRequest::default()
    };
    let committed = k
        .core
        .tx()
        .commit_cycle_with_guard(&stale_parent, &close, None, None, |tx| {
            Ok(!steve_store::digest::batches_on(tx).has_open_batches(WS, &parent.id)?)
        })
        .unwrap();
    assert!(
        !committed,
        "in-tx guard refuses closing parent once a concurrent open batch committed"
    );
    assert!(
        !k.core
            .converge_digest_parent(WS, &parent.id, false, day_ms + 5)
            .unwrap()
    );
    assert_eq!(k.phase(&parent.id), "active");
}
