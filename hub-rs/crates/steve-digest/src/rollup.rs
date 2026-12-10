//! Deterministic daily digest parent/child rollups and human-readable progress formatting (#1202).

use std::collections::BTreeMap;

use steve_store::digest::{Todos, batches_on, changes_on, packets_on};
use steve_store::{Read, Result, W, auto_outputs, item_repo};
use steve_types::{
    AskKind, AudienceKind, AutoOutput, AutoOutputSeverity, DigestBatchSummary, DigestInputConv,
    DigestRollup, DigestRollupAuditChange, DigestRollupChild, DigestRollupExposure,
    DigestRollupNeedsOwner, DigestRollupProgress, DigestRollupRecorded, DomainEvent, WorkEvent,
};

const MAX_CHILD_CHANGES_PER_BATCH: usize = 5_000;

fn build_exposures_and_needs(
    r: &mut impl Read,
    ws: &str,
    outputs: &[AutoOutput],
) -> Result<(Vec<DigestRollupExposure>, Vec<DigestRollupNeedsOwner>)> {
    let mut exposures = Vec::new();
    let mut needs_owner = Vec::new();
    for out in outputs {
        if out.severity == AutoOutputSeverity::SecurityExposure {
            exposures.push(DigestRollupExposure {
                output_id: out.id.clone(),
                headline: out.headline.clone(),
                source_label: out.source_label.clone(),
                source_href: out.source_href.clone(),
                child_item_id: out.child_item_id.clone(),
                acted_at: out.acted_at,
                created: out.created,
            });
            continue;
        }
        if out.audience_kind == AudienceKind::Owner
            && matches!(out.ask_kind, AskKind::Decide | AskKind::Do)
        {
            let (todo_id, todo_state, inferred_kind, due_quote) = if out.target_kind.as_deref()
                == Some("todo")
                && let Some(tid) = out.target_id.as_deref()
            {
                match Todos(r).get(ws, tid)? {
                    Some(td) => (
                        Some(td.id),
                        Some(td.state),
                        td.inferred_kind,
                        td.fields.due_quote,
                    ),
                    None => (Some(tid.to_owned()), Some("deleted".to_owned()), None, None),
                }
            } else {
                (None, None, None, None)
            };
            needs_owner.push(DigestRollupNeedsOwner {
                output_id: out.id.clone(),
                headline: out.headline.clone(),
                ask_kind: out.ask_kind,
                todo_id,
                todo_state,
                inferred_kind,
                due: out.due,
                due_quote,
                source_label: out.source_label.clone(),
                source_href: out.source_href.clone(),
                child_item_id: out.child_item_id.clone(),
            });
        }
    }
    Ok((exposures, needs_owner))
}

fn aggregate_inputs<'a>(
    batches: impl Iterator<Item = &'a [DigestInputConv]>,
) -> Vec<DigestInputConv> {
    let mut by_conv: BTreeMap<String, DigestInputConv> = BTreeMap::new();
    for list in batches {
        for item in list {
            by_conv
                .entry(item.conv.clone())
                .and_modify(|e| e.packets += item.packets)
                .or_insert_with(|| item.clone());
        }
    }
    by_conv.into_values().collect()
}

pub fn compute_parent(
    r: &mut impl Read,
    ws: &str,
    parent_item_id: &str,
) -> Result<Option<DigestRollup>> {
    let Some(parent) = batches_on(r).parent_by_item(ws, parent_item_id)? else {
        return Ok(None);
    };
    let parent_phase = item_repo::item_brief(r, ws, parent_item_id)?
        .map(|(_, ph)| ph)
        .unwrap_or_else(|| "active".to_owned());
    let batches = batches_on(r).batches_for_parent(ws, parent_item_id)?;
    let heads = batches_on(r).child_item_heads(ws, parent_item_id)?;
    let (queued, leased_ws, _) = packets_on(r).backlog_counts(ws)?;
    let outputs = auto_outputs::list_for_parent(r, ws, parent_item_id)?;
    let (exposures, needs_owner) = build_exposures_and_needs(r, ws, &outputs)?;

    let mut children = Vec::with_capacity(batches.len());
    let mut audit_changes = Vec::new();
    let mut packets_done = 0_i64;
    let mut packets_leased = 0_i64;
    let mut packets_failed = 0_i64;
    let mut running_batches = 0_i64;
    let mut todos_count = 0_i64;
    let mut memories_count = 0_i64;
    let mut summaries_count = 0_i64;
    let mut segments_count = 0_i64;
    let mut changes_count = 0_i64;

    for b in &batches {
        let (title, phase, outcome) = heads
            .get(&b.child_item_id)
            .cloned()
            .unwrap_or_else(|| (format!("第 {} 批", b.batch_no), "closed".to_owned(), None));
        if phase != "closed" {
            running_batches += 1;
        }
        packets_done += b.packets_done;
        packets_leased += b.packets_leased;
        packets_failed += b.packets_failed;

        let child_changes = changes_on(r).list(
            ws,
            Some(&b.child_item_id),
            None,
            MAX_CHILD_CHANGES_PER_BATCH,
            Some(0),
        )?;
        let mut child_todos = 0_i64;
        let mut child_changes_applied = 0_i64;
        for ch in &child_changes {
            audit_changes.push(DigestRollupAuditChange {
                id: ch.id.clone(),
                op: ch.op.clone(),
                target: ch.target.clone(),
                packet_id: ch.packet.clone(),
                state: ch.state.clone(),
                child_item_id: b.child_item_id.clone(),
                created: ch.created,
            });
            if ch.state != "applied" {
                continue;
            }
            child_changes_applied += 1;
            match ch.op.as_str() {
                "todo" => child_todos += 1,
                "mem_new" | "mem_link" => memories_count += 1,
                "summary" => summaries_count += 1,
                "segment" => segments_count += 1,
                _ => {}
            }
        }
        todos_count += child_todos;
        changes_count += child_changes_applied;
        children.push(DigestRollupChild {
            item_id: b.child_item_id.clone(),
            batch_no: b.batch_no,
            title,
            phase,
            outcome,
            packets_leased: b.packets_leased,
            packets_done: b.packets_done,
            packets_failed: b.packets_failed,
            todos_count: child_todos,
            changes_count: child_changes_applied,
            inputs: b.inputs.clone(),
            created: b.created,
            updated: b.updated,
        });
    }
    audit_changes.sort_by_key(|c| (c.created, c.id.clone()));

    let packets_waiting = if parent_phase == "closed" && running_batches == 0 {
        0
    } else {
        queued + leased_ws
    };
    let total_segments = packets_done + packets_waiting + packets_failed;
    let inputs = aggregate_inputs(batches.iter().map(|b| b.inputs.as_slice()));

    Ok(Some(DigestRollup {
        parent_item_id: parent.parent_item_id,
        flow_id: parent.flow_id,
        schedule_name: parent.schedule_name,
        local_day: parent.local_day,
        progress: DigestRollupProgress {
            packets_done,
            packets_leased,
            packets_failed,
            packets_waiting,
            total_segments,
            batch_count: batches.len() as i64,
            running_batches,
            backlog_initial: parent.backlog_initial,
        },
        exposures,
        needs_owner,
        recorded: DigestRollupRecorded {
            todos_count,
            memories_count,
            summaries_count,
            segments_count,
            changes_count,
        },
        inputs,
        children,
        audit_changes,
    }))
}

pub fn compute_child(
    r: &mut impl Read,
    ws: &str,
    child_item_id: &str,
) -> Result<Option<DigestBatchSummary>> {
    let Some(batch) = batches_on(r).batch_by_child(ws, child_item_id)? else {
        return Ok(None);
    };
    let parent = batches_on(r).parent_by_item(ws, &batch.parent_item_id)?;
    let (parent_title, _) = item_repo::item_brief(r, ws, &batch.parent_item_id)?
        .unwrap_or_else(|| (batch.parent_item_id.clone(), "active".to_owned()));
    let outputs = auto_outputs::list_for_child(r, ws, child_item_id)?;
    let (exposures, needs_owner) = build_exposures_and_needs(r, ws, &outputs)?;
    let changes = changes_on(r).list(
        ws,
        Some(child_item_id),
        None,
        MAX_CHILD_CHANGES_PER_BATCH,
        Some(0),
    )?;
    let mut todos_count = 0_i64;
    let mut changes_count = 0_i64;
    let mut audit_changes = Vec::with_capacity(changes.len());
    for ch in changes {
        if ch.state == "applied" {
            changes_count += 1;
            if ch.op == "todo" {
                todos_count += 1;
            }
        }
        audit_changes.push(DigestRollupAuditChange {
            id: ch.id,
            op: ch.op,
            target: ch.target,
            packet_id: ch.packet,
            state: ch.state,
            child_item_id: batch.child_item_id.clone(),
            created: ch.created,
        });
    }
    Ok(Some(DigestBatchSummary {
        child_item_id: batch.child_item_id,
        parent_item_id: batch.parent_item_id,
        parent_title,
        flow_id: batch.flow_id,
        schedule_name: parent
            .as_ref()
            .map(|p| p.schedule_name.clone())
            .unwrap_or_else(|| "对话整理".to_owned()),
        local_day: parent
            .as_ref()
            .map(|p| p.local_day.clone())
            .unwrap_or_default(),
        batch_no: batch.batch_no,
        packets_leased: batch.packets_leased,
        packets_done: batch.packets_done,
        packets_failed: batch.packets_failed,
        backlog_at_start: batch.backlog_at_start,
        todos_count,
        changes_count,
        inputs: batch.inputs,
        needs_owner,
        exposures,
        audit_changes,
    }))
}

pub fn progress_line(r: &DigestRollup) -> String {
    let mut parts = vec![format!(
        "已整理 {} / {} 段（{} 批）",
        r.progress.packets_done,
        r.progress.total_segments.max(r.progress.packets_done),
        r.progress.batch_count,
    )];
    let open_needs = r
        .needs_owner
        .iter()
        .filter(|n| n.todo_state.as_deref().unwrap_or("open") == "open")
        .count();
    if !r.exposures.is_empty() {
        parts.push(format!("安全暴露 {}", r.exposures.len()));
    }
    if r.progress.packets_failed > 0 {
        parts.push(format!("失败 {} 段", r.progress.packets_failed));
    }
    if open_needs > 0 {
        parts.push(format!("需你处理 {open_needs}"));
    }
    parts.join(" · ")
}

pub fn format_parent_markdown(r: &DigestRollup) -> String {
    let mut out = Vec::new();
    if !r.exposures.is_empty() {
        out.push("## 安全提醒".to_owned());
        for ex in &r.exposures {
            let src = ex.source_label.as_deref().unwrap_or("来源会话");
            out.push(format!("- **{}**（来自 {}）", ex.headline, src));
        }
    }
    out.push(format!(
        "## 整理进度\n已整理 **{} / {}** 段对话，共 **{}** 批。",
        r.progress.packets_done,
        r.progress.total_segments.max(r.progress.packets_done),
        r.progress.batch_count
    ));
    let active_needs: Vec<_> = r
        .needs_owner
        .iter()
        .filter(|n| !matches!(n.todo_state.as_deref(), Some("dropped" | "deleted")))
        .collect();
    if !active_needs.is_empty() {
        out.push("## 需要你处理".to_owned());
        for item in active_needs {
            let src = item.source_label.as_deref().unwrap_or("对话来源");
            out.push(format!("- {}（{}）", item.headline, src));
        }
    }
    out.push(format!(
        "## 已记录\n待办 {} 条 · 记忆 {} 条 · 会话摘要 {} 份 · 片段 {} 条",
        r.recorded.todos_count,
        r.recorded.memories_count,
        r.recorded.summaries_count,
        r.recorded.segments_count
    ));
    if !r.audit_changes.is_empty() {
        out.push("<details>\n<summary>审计详情</summary>\n".to_owned());
        for ch in &r.audit_changes {
            out.push(format!(
                "- `{}` {} → `{}`{}",
                ch.op,
                ch.id,
                ch.target,
                ch.packet_id
                    .as_deref()
                    .map(|p| format!(" (packet `{p}`)"))
                    .unwrap_or_default()
            ));
        }
        out.push("\n</details>".to_owned());
    }
    out.join("\n\n")
}

/// Recompute daily parent progress, persist a progress timeline line when changed, and emit Item event.
pub fn refresh_parent_progress(
    w: &mut W<'_>,
    ws: &str,
    parent_item_id: &str,
    trigger: &'static str,
    now: i64,
) -> Result<Option<DigestRollup>> {
    let Some(rollup) = compute_parent(w, ws, parent_item_id)? else {
        return Ok(None);
    };
    let line = progress_line(&rollup);
    if item_repo::latest_progress(w, parent_item_id)?.as_deref() == Some(line.as_str()) {
        return Ok(Some(rollup));
    }
    item_repo::add_progress(w, parent_item_id, "steve", &line, now)?;
    w.emit(DomainEvent::from(WorkEvent::Item {
        ws: ws.into(),
        id: parent_item_id.into(),
    }));
    metrics::counter!(
        "steve_digest_parent_summary_updates_total",
        "trigger" => trigger,
    )
    .increment(1);
    Ok(Some(rollup))
}

pub fn refresh_for_child(
    w: &mut W<'_>,
    ws: &str,
    child_item_id: &str,
    trigger: &'static str,
    now: i64,
) -> Result<Option<DigestRollup>> {
    let Some(batch) = batches_on(w).batch_by_child(ws, child_item_id)? else {
        return Ok(None);
    };
    refresh_parent_progress(w, ws, &batch.parent_item_id, trigger, now)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ConvRef;
    use serde_json::{Value, json};
    use steve_modules::testkit::{ME, TestEnv, WS};
    use steve_store::digest::{NewBatchRun, NewDailyParent};
    use steve_store::testkit::digest as fixture;
    use steve_store::{
        FlowRows, LifecycleWrite, NewAutoOutput, NewFlowRow, NewItem, Parent, StoreError,
        lifecycle_write_in,
    };
    use steve_types::{InferredTodoKind, ItemPhase, ProducerKind};

    const NOW: i64 = 1_800_000_000_000;

    fn seed_schedule(env: &TestEnv, flow_id: &str) {
        env.store()
            .write(|w| {
                FlowRows(w).create(&NewFlowRow {
                    id: flow_id,
                    ws: WS,
                    actor: ME,
                    kind: "schedule",
                    name: "对话整理",
                    description: "",
                    enabled: true,
                    graph: &json!({}),
                    origin: "manual",
                    origin_label: "Manual",
                    schedule: None,
                    now: NOW,
                })
            })
            .unwrap();
    }

    #[test]
    fn parent_rollup_equals_sum_of_children_and_closed_day_zeros_waiting() {
        let env = TestEnv::new(|_| {});
        seed_schedule(&env, "flw_digest");
        env.store().write(|w| fixture::bot_space(w)).unwrap();

        let parent = env
            .store()
            .items()
            .create(
                WS,
                &NewItem {
                    title: "对话整理 · 12-07".into(),
                    goal: "每日整理汇总".into(),
                    bot_id: String::new(),
                    project_id: None,
                    kind: None,
                    phase: Some(ItemPhase::Active),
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
            .unwrap()
            .unwrap();
        let child1 = env
            .store()
            .items()
            .create(
                WS,
                &NewItem {
                    title: "对话整理 · 12-07 · 第 1 批".into(),
                    goal: "第 1 批".into(),
                    bot_id: String::new(),
                    project_id: None,
                    kind: None,
                    phase: Some(ItemPhase::Closed),
                    source: None,
                    parent: Some(Parent {
                        item: Some(Some(parent.id.clone())),
                        ..Default::default()
                    }),
                    tags: Vec::new(),
                    requested_by: None,
                    title_fallback: false,
                    origin: steve_types::ItemOrigin::Derived {
                        parent: parent.id.clone(),
                    },
                },
            )
            .unwrap()
            .unwrap();
        let child2 = env
            .store()
            .items()
            .create(
                WS,
                &NewItem {
                    title: "对话整理 · 12-07 · 第 2 批".into(),
                    goal: "第 2 批".into(),
                    bot_id: String::new(),
                    project_id: None,
                    kind: None,
                    phase: Some(ItemPhase::Active),
                    source: None,
                    parent: Some(Parent {
                        item: Some(Some(parent.id.clone())),
                        ..Default::default()
                    }),
                    tags: Vec::new(),
                    requested_by: None,
                    title_fallback: false,
                    origin: steve_types::ItemOrigin::Derived {
                        parent: parent.id.clone(),
                    },
                },
            )
            .unwrap()
            .unwrap();

        env.store()
            .write(|w| -> Result<()> {
                let _ = batches_on(w).insert_daily_parent(&NewDailyParent {
                    ws: WS,
                    flow_id: "flw_digest",
                    local_day: "2026-12-07",
                    parent_item_id: &parent.id,
                    schedule_name: "对话整理",
                    backlog_initial: 5,
                    now: NOW,
                })?;
                batches_on(w).insert_batch_run(&NewBatchRun {
                    child_item_id: &child1.id,
                    parent_item_id: &parent.id,
                    ws: WS,
                    flow_id: "flw_digest",
                    flow_run_id: "run_1",
                    batch_no: 1,
                    backlog_at_start: 5,
                    now: NOW,
                })?;
                batches_on(w).insert_batch_run(&NewBatchRun {
                    child_item_id: &child2.id,
                    parent_item_id: &parent.id,
                    ws: WS,
                    flow_id: "flw_digest",
                    flow_run_id: "run_2",
                    batch_no: 2,
                    backlog_at_start: 3,
                    now: NOW + 1000,
                })?;

                let inputs1 = vec![DigestInputConv {
                    conv: "space:s1".into(),
                    name: "产品群".into(),
                    href: "/channels/s1".into(),
                    packets: 2,
                }];
                let inputs2 = vec![DigestInputConv {
                    conv: "space:s1".into(),
                    name: "产品群".into(),
                    href: "/channels/s1".into(),
                    packets: 1,
                }];
                batches_on(w).record_leased(WS, &child1.id, 2, &inputs1, NOW + 10)?;
                batches_on(w).record_packet_done(WS, &child1.id, NOW + 20)?;
                batches_on(w).record_packet_done(WS, &child1.id, NOW + 30)?;
                batches_on(w).record_leased(WS, &child2.id, 2, &inputs2, NOW + 1010)?;
                batches_on(w).record_packet_done(WS, &child2.id, NOW + 1020)?;
                batches_on(w).record_packet_failed(WS, &child2.id, NOW + 1030)?;

                changes_on(w).record(steve_store::digest::NewChange {
                    ws: WS,
                    run: &child1.id,
                    writer: "steve",
                    op: "todo",
                    target: "td_1",
                    packet: Some("pkt_1"),
                    before: &Value::Null,
                    after: &json!({"text":"Review docs"}),
                    now: NOW + 25,
                })?;
                changes_on(w).record(steve_store::digest::NewChange {
                    ws: WS,
                    run: &child2.id,
                    writer: "steve",
                    op: "todo",
                    target: "td_2",
                    packet: Some("pkt_3"),
                    before: &Value::Null,
                    after: &json!({"text":"Reply supplier"}),
                    now: NOW + 1025,
                })?;
                changes_on(w).record(steve_store::digest::NewChange {
                    ws: WS,
                    run: &child2.id,
                    writer: "steve",
                    op: "summary",
                    target: "space:s1",
                    packet: Some("pkt_3"),
                    before: &Value::Null,
                    after: &Value::Null,
                    now: NOW + 1026,
                })?;
                Ok(())
            })
            .unwrap();

        let rollup = env
            .store()
            .read(|r| compute_parent(r, WS, &parent.id))
            .unwrap()
            .unwrap();
        assert_eq!(rollup.children.len(), 2);
        let sum_done: i64 = rollup.children.iter().map(|c| c.packets_done).sum();
        let sum_failed: i64 = rollup.children.iter().map(|c| c.packets_failed).sum();
        let sum_todos: i64 = rollup.children.iter().map(|c| c.todos_count).sum();
        let sum_changes: i64 = rollup.children.iter().map(|c| c.changes_count).sum();
        assert_eq!(rollup.progress.packets_done, sum_done);
        assert_eq!(rollup.progress.packets_done, 3);
        assert_eq!(rollup.progress.packets_failed, sum_failed);
        assert_eq!(rollup.progress.packets_failed, 1);
        assert_eq!(rollup.recorded.todos_count, sum_todos);
        assert_eq!(rollup.recorded.todos_count, 2);
        assert_eq!(rollup.recorded.summaries_count, 1);
        assert_eq!(rollup.recorded.changes_count, sum_changes);
        assert_eq!(rollup.inputs.len(), 1);
        assert_eq!(rollup.inputs[0].packets, 3);
        assert!(progress_line(&rollup).contains("失败 1 段"));

        // Mark child2 & parent closed + seed a new workspace packet; historical closed parent reports 0 waiting.
        env.store()
            .write(|w| -> Result<()> {
                let closed = LifecycleWrite {
                    phase: ItemPhase::Closed,
                    outcome: Some("completed".into()),
                    ..Default::default()
                };
                lifecycle_write_in(w, &child2.id, &closed)?;
                lifecycle_write_in(w, &parent.id, &closed)?;
                fixture::seed_message(
                    w,
                    fixture::ChannelInput {
                        id: "m_next_day",
                        space: "s1",
                        at: NOW + 90_000_000,
                        reply: None,
                        thread: None,
                        text: "Next day message",
                        mentions: &json!([]),
                    },
                )
            })
            .unwrap();
        crate::window::cut_now(
            env.store(),
            WS,
            &ConvRef::new("space", "s1"),
            NOW + 90_000_000,
        )
        .unwrap();

        let historical = env
            .store()
            .read(|r| compute_parent(r, WS, &parent.id))
            .unwrap()
            .unwrap();
        assert_eq!(historical.progress.packets_waiting, 0);
        assert_eq!(historical.progress.running_batches, 0);
    }

    #[test]
    fn inferred_todo_kinds_and_security_exposures_dedupe_and_rollup() {
        let env = TestEnv::new(|_| {});
        seed_schedule(&env, "flw_sec");
        let parent = env
            .store()
            .items()
            .create(
                WS,
                &NewItem {
                    title: "对话整理 · 12-07".into(),
                    goal: "汇总".into(),
                    bot_id: String::new(),
                    project_id: None,
                    kind: None,
                    phase: Some(ItemPhase::Active),
                    source: None,
                    parent: None,
                    tags: Vec::new(),
                    requested_by: None,
                    title_fallback: false,
                    origin: steve_types::ItemOrigin::Requested {
                        by: steve_types::RequestedBy::Schedule {
                            flow_id: "flw_sec".into(),
                        },
                    },
                },
            )
            .unwrap()
            .unwrap();
        let child = env
            .store()
            .items()
            .create(
                WS,
                &NewItem {
                    title: "对话整理 · 12-07 · 第 1 批".into(),
                    goal: "第 1 批".into(),
                    bot_id: String::new(),
                    project_id: None,
                    kind: None,
                    phase: Some(ItemPhase::Active),
                    source: None,
                    parent: Some(Parent {
                        item: Some(Some(parent.id.clone())),
                        ..Default::default()
                    }),
                    tags: Vec::new(),
                    requested_by: None,
                    title_fallback: false,
                    origin: steve_types::ItemOrigin::Derived {
                        parent: parent.id.clone(),
                    },
                },
            )
            .unwrap()
            .unwrap();

        let (t1, t2, t3) = env
            .store()
            .write(|w| -> Result<(String, String, String)> {
                let digest_src = steve_types::SourceRef::FlowSource {
                    connection_id: None,
                    source: "digest".into(),
                    scope_ext_id: Some("space:sp_test".into()),
                };
                let t1 = crate::todo::create(
                    w,
                    &crate::todo::NewTodo {
                        ws: WS,
                        owner: ME,
                        text: "Send spec to team",
                        writer: "steve",
                        inferred_kind: Some(InferredTodoKind::SelfCommitment),
                        ..crate::todo::NewTodo::with_origin(steve_types::TodoOrigin::inferred(
                            digest_src.clone(),
                        ))
                    },
                    NOW,
                )?;
                let t2 = crate::todo::create(
                    w,
                    &crate::todo::NewTodo {
                        ws: WS,
                        owner: ME,
                        text: "Approve release budget",
                        writer: "steve",
                        inferred_kind: Some(InferredTodoKind::ApprovalWaiting),
                        ..crate::todo::NewTodo::with_origin(steve_types::TodoOrigin::inferred(
                            digest_src.clone(),
                        ))
                    },
                    NOW + 1,
                )?;
                let t3 = crate::todo::create(
                    w,
                    &crate::todo::NewTodo {
                        ws: WS,
                        owner: ME,
                        text: "Share API docs",
                        writer: "steve",
                        inferred_kind: Some(InferredTodoKind::RequestToOwner),
                        ..crate::todo::NewTodo::with_origin(steve_types::TodoOrigin::inferred(
                            digest_src,
                        ))
                    },
                    NOW + 2,
                )?;
                Ok((t1, t2, t3))
            })
            .unwrap();

        env.store()
            .write(|w| -> std::result::Result<(), StoreError> {
                let _ = batches_on(w).insert_daily_parent(&NewDailyParent {
                    ws: WS,
                    flow_id: "flw_sec",
                    local_day: "2026-12-07",
                    parent_item_id: &parent.id,
                    schedule_name: "对话整理",
                    backlog_initial: 1,
                    now: NOW,
                })?;
                batches_on(w).insert_batch_run(&NewBatchRun {
                    child_item_id: &child.id,
                    parent_item_id: &parent.id,
                    ws: WS,
                    flow_id: "flw_sec",
                    flow_run_id: "run_sec",
                    batch_no: 1,
                    backlog_at_start: 1,
                    now: NOW,
                })?;
                for (id, kind, ask, text) in [
                    (
                        t1.as_str(),
                        InferredTodoKind::SelfCommitment,
                        AskKind::Do,
                        "Send spec to team",
                    ),
                    (
                        t2.as_str(),
                        InferredTodoKind::ApprovalWaiting,
                        AskKind::Decide,
                        "Approve release budget",
                    ),
                    (
                        t3.as_str(),
                        InferredTodoKind::RequestToOwner,
                        AskKind::Do,
                        "Share API docs",
                    ),
                ] {
                    auto_outputs::insert(
                        w,
                        &NewAutoOutput {
                            ws: WS,
                            producer_kind: ProducerKind::Digest,
                            producer_id: "flw_sec",
                            audience_kind: AudienceKind::Owner,
                            audience_ref: Some(ME),
                            ask_kind: ask,
                            due: None,
                            severity: AutoOutputSeverity::Normal,
                            headline: text,
                            source_conv: Some("space:s1"),
                            source_message_id: Some("m1"),
                            source_label: Some("产品群"),
                            source_href: Some("/channels/s1"),
                            target_kind: Some("todo"),
                            target_id: Some(id),
                            parent_item_id: Some(&parent.id),
                            child_item_id: Some(&child.id),
                            dedupe_key: Some(&format!("todo:{id}:{}", kind.as_str())),
                            now: NOW,
                        },
                    )
                    .map_err(|e| StoreError::Hook(e.to_string()))?;
                }
                for _ in 0..2 {
                    auto_outputs::insert(
                        w,
                        &NewAutoOutput {
                            ws: WS,
                            producer_kind: ProducerKind::Digest,
                            producer_id: "flw_sec",
                            audience_kind: AudienceKind::Owner,
                            audience_ref: Some(ME),
                            ask_kind: AskKind::Know,
                            due: None,
                            severity: AutoOutputSeverity::SecurityExposure,
                            headline: "疑似明文 GitHub 令牌暴露（已脱敏，建议立即吊销并轮换）",
                            source_conv: Some("space:s1"),
                            source_message_id: Some("m_tok"),
                            source_label: Some("产品群"),
                            source_href: Some("/channels/s1"),
                            target_kind: Some("packet"),
                            target_id: Some("pkt_sec"),
                            parent_item_id: Some(&parent.id),
                            child_item_id: Some(&child.id),
                            dedupe_key: Some("sec:default:space:s1:m_tok:github_token"),
                            now: NOW,
                        },
                    )
                    .map_err(|e| StoreError::Hook(e.to_string()))?;
                }
                Ok(())
            })
            .unwrap();

        // Dropping t3 via set_todo_state sets acted_at on auto_outputs and removes it from active needs.
        env.store()
            .write(|w| {
                crate::api::set_todo_state(
                    w,
                    WS,
                    ME,
                    ME,
                    &t3,
                    "dropped",
                    None,
                    None,
                    "you",
                    NOW + 50,
                )
                .map_err(|e| StoreError::Hook(e.to_string()))
            })
            .unwrap();

        let rollup = env
            .store()
            .read(|r| compute_parent(r, WS, &parent.id))
            .unwrap()
            .unwrap();
        assert_eq!(rollup.exposures.len(), 1);
        assert_eq!(rollup.needs_owner.len(), 3);
        let dropped = rollup
            .needs_owner
            .iter()
            .find(|n| n.todo_id.as_deref() == Some(t3.as_str()))
            .unwrap();
        assert_eq!(dropped.todo_state.as_deref(), Some("dropped"));
        let md = format_parent_markdown(&rollup);
        assert!(md.starts_with("## 安全提醒"));
        assert!(!md.contains("Share API docs"));
        assert!(md.contains("Approve release budget"));
        assert!(progress_line(&rollup).contains("安全暴露 1"));
        assert!(progress_line(&rollup).contains("需你处理 2"));
    }
}
